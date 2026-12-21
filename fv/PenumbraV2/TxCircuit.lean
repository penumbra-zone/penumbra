import PenumbraV2.Gadgets

namespace PenumbraV2

/-- A value item entering the balance check in `tx_circuit.rs::synthesize`. -/
structure BalanceItem (Asset : Type) where
  asset : Asset
  amount : Nat
  amount_lt : amount < 2 ^ 64
  inflow : Bool

/-- A satisfied witness assignment of one item to a slot `chosen` under `enforce_one_hot`,
    `sel · (item.asset + slot_asset) = 0`, and `select(sel, item.bits)`. -/
structure SatisfiedItemAssignment (F : Type) [Char2Domain F] (k : Nat) (slotAssets : Fin k → F × F) where
  asset : F × F
  amount : Nat
  amount_lt : amount < 2 ^ 64
  inflow : Bool
  sels : List F
  sels_len : sels.length = k
  sels_bool : ∀ b ∈ sels, IsBit b
  sels_one_hot : EnforceOneHotSpec sels
  asset_bind_0 : ∀ i (hi : i < k),
    let sel := sels[i]'(by omega)
    Char2Domain.mul sel (Char2Domain.add asset.1 (slotAssets ⟨i, hi⟩).1) = Char2Domain.zero
  asset_bind_1 : ∀ i (hi : i < k),
    let sel := sels[i]'(by omega)
    Char2Domain.mul sel (Char2Domain.add asset.2 (slotAssets ⟨i, hi⟩).2) = Char2Domain.zero

/-- The unique slot index selected by a satisfied item assignment. -/
noncomputable def SatisfiedItemAssignment.chosenSlot
    {F : Type} [D : Char2Domain F] {k : Nat} {slotAssets : Fin k → F × F}
    (it : SatisfiedItemAssignment F k slotAssets) : Fin k :=
  let h := enforce_one_hot_sound it.sels_bool it.sels_one_hot
  ⟨Classical.choose h, Nat.lt_of_lt_of_eq (Classical.choose_spec h).1 it.sels_len⟩

/-- The chosen slot's asset equals the item's asset EXACTLY (both field halves). -/
theorem SatisfiedItemAssignment.asset_eq_slot
    {F : Type} [D : Char2Domain F] {k : Nat} {slotAssets : Fin k → F × F}
    (it : SatisfiedItemAssignment F k slotAssets) :
    it.asset = slotAssets it.chosenSlot := by
  have hspec := Classical.choose_spec (enforce_one_hot_sound it.sels_bool it.sels_one_hot)
  have hsel1 : it.sels[it.chosenSlot.val]'(it.sels_len.symm ▸ it.chosenSlot.isLt) = D.one := by
    have := hspec.2 it.chosenSlot.val hspec.1
    simpa [SatisfiedItemAssignment.chosenSlot] using this
  have h0 := it.asset_bind_0 it.chosenSlot.val it.chosenSlot.isLt
  have h1 := it.asset_bind_1 it.chosenSlot.val it.chosenSlot.isLt
  dsimp only at h0 h1
  rw [hsel1, Char2Domain.one_mul] at h0 h1
  exact Prod.ext (Char2Domain.eq_of_add_eq_zero h0) (Char2Domain.eq_of_add_eq_zero h1)

/-- Contribution of an item to slot `s` on side `isInflow` under the real R1CS `select` rule:
    `amount` iff `sels[s] = 1 ∧ it.inflow = isInflow`, else `0`. -/
noncomputable def slotContrib
    {F : Type} [D : Char2Domain F] [DecidableEq F] {k : Nat} {slotAssets : Fin k → F × F}
    (isInflow : Bool) (s : Fin k) (it : SatisfiedItemAssignment F k slotAssets) : Nat :=
  if it.inflow = isInflow ∧ it.sels[s.val]'(it.sels_len.symm ▸ s.isLt) = D.one then it.amount else 0

/-- Total value accumulated in slot `s` on side `isInflow` (no overflow since `carry_out = 0`
    at `SUM_BITS = 72` — proven exact by `addBitsSpec_sound`). -/
noncomputable def slotSum
    {F : Type} [D : Char2Domain F] [DecidableEq F] {k : Nat} {slotAssets : Fin k → F × F}
    (isInflow : Bool) (s : Fin k) (items : List (SatisfiedItemAssignment F k slotAssets)) : Nat :=
  (items.map (slotContrib isInflow s)).sum

/-- Total true value of asset `a` across all items on side `isInflow`. -/
noncomputable def assetSum
    {F : Type} [D : Char2Domain F] [DecidableEq F] {k : Nat} {slotAssets : Fin k → F × F}
    (isInflow : Bool) (a : F × F) (items : List (SatisfiedItemAssignment F k slotAssets)) : Nat :=
  (items.map (fun it => if it.inflow = isInflow ∧ it.asset = a then it.amount else 0)).sum

/-- Because `enforce_one_hot` forces every item into a UNIQUE slot matching its asset, summing
    `slotSum` across all slots whose `slotAsset = a` equals `assetSum` EXACTLY — even when
    multiple slots share the exact same asset ID `a`! -/
private theorem sum_slots_eq_assetSum
    {F : Type} [D : Char2Domain F] [DecidableEq F] {k : Nat} {slotAssets : Fin k → F × F}
    (isInflow : Bool) (a : F × F) (items : List (SatisfiedItemAssignment F k slotAssets)) :
    ((List.finRange k).map (fun s => if slotAssets s = a then slotSum isInflow s items else 0)).sum =
      assetSum isInflow a items := by
  induction items with
  | nil =>
    simp only [slotSum, assetSum, List.map_nil, List.sum_nil, ite_self]
    induction (List.finRange k) with
    | nil => simp
    | cons _ _ ih => simp [ih]
  | cons it rest ih =>
    simp only [slotSum, assetSum, List.map_cons, List.sum_cons]
    have hsplit :
        ((List.finRange k).map (fun s =>
          if slotAssets s = a then slotContrib isInflow s it + (rest.map (slotContrib isInflow s)).sum else 0)).sum =
        ((List.finRange k).map (fun s => if slotAssets s = a then slotContrib isInflow s it else 0)).sum +
        ((List.finRange k).map (fun s => if slotAssets s = a then (rest.map (slotContrib isInflow s)).sum else 0)).sum := by
      have aux : ∀ (l : List (Fin k)),
          (l.map (fun s => if slotAssets s = a then slotContrib isInflow s it + (rest.map (slotContrib isInflow s)).sum else 0)).sum =
          (l.map (fun s => if slotAssets s = a then slotContrib isInflow s it else 0)).sum +
          (l.map (fun s => if slotAssets s = a then (rest.map (slotContrib isInflow s)).sum else 0)).sum := by
        intro l
        induction l with
        | nil => simp
        | cons s ss ihs =>
          by_cases hs : slotAssets s = a <;> simp [hs, ihs] <;> omega
      exact aux (List.finRange k)
    rw [hsplit]
    have hrest :
        ((List.finRange k).map (fun s => if slotAssets s = a then (rest.map (slotContrib isInflow s)).sum else 0)).sum =
        assetSum isInflow a rest := ih
    rw [hrest]
    -- Show the single-item sum over matching slots equals `if it.inflow = isInflow ∧ it.asset = a then it.amount else 0`.
    have hhot := Classical.choose_spec (enforce_one_hot_sound it.sels_bool it.sels_one_hot)
    have hchosen_eq : it.asset = slotAssets it.chosenSlot := it.asset_eq_slot
    have hsingle : ∀ (l : List (Fin k)), l.Nodup →
        (l.map (fun s => if slotAssets s = a then slotContrib isInflow s it else 0)).sum =
          if it.chosenSlot ∈ l ∧ it.inflow = isInflow ∧ it.asset = a then it.amount else 0 := by
      intro l hnd
      induction l with
      | nil => simp
      | cons s ss ihs =>
        rw [List.nodup_cons] at hnd
        obtain ⟨hnotmem, hnd_ss⟩ := hnd
        simp only [List.map_cons, List.sum_cons, ihs hnd_ss]
        by_cases hseq : s = it.chosenSlot
        · subst hseq
          have hsel1 : it.sels[it.chosenSlot.val]'(it.sels_len.symm ▸ it.chosenSlot.isLt) = D.one := by
            simpa [SatisfiedItemAssignment.chosenSlot] using hhot.2 it.chosenSlot.val hhot.1
          simp only [hnotmem, false_and, ↓reduceIte, Nat.add_zero, List.mem_cons_self, true_and,
                     slotContrib, hsel1, and_true, hchosen_eq]
          by_cases ha : slotAssets it.chosenSlot = a <;> by_cases hi : it.inflow = isInflow <;> simp [ha, hi]
        · have hsel0 : it.sels[s.val]'(it.sels_len.symm ▸ s.isLt) = D.zero := by
            have := hhot.2 s.val (it.sels_len.symm ▸ s.isLt)
            have hne : s.val ≠ Classical.choose (enforce_one_hot_sound it.sels_bool it.sels_one_hot) :=
              fun heq => hseq (Fin.ext heq)
            simpa [hne] using this
          have hzero : slotContrib isInflow s it = 0 := by
            simp [slotContrib, hsel0, D.zero_ne_one]
          simp [hzero, Ne.symm hseq]
    have hhead := hsingle (List.finRange k) (List.nodup_finRange k)
    simp only [List.mem_finRange, true_and] at hhead
    rw [hhead]
    rfl

/-- **Capstone Theorem 1 (`tx_circuit_value_conservation`):**
    If every item in a `penumbra-2` transaction satisfies `enforce_one_hot` and asset binding
    against `slotAssets`, and every slot's integer inflow sum equals its integer outflow sum
    (as enforced by `add_bits` with `carry_out = 0` and `enforce_bits_eq`), then for **EVERY**
    asset `a : F × F` — even if multiple slots share the exact same asset ID — total shielded
    inflows equal total shielded outflows in `ℕ`. Zero silent inflation is possible! -/
theorem tx_circuit_value_conservation
    {F : Type} [D : Char2Domain F] [DecidableEq F] {k : Nat}
    {slotAssets : Fin k → F × F}
    (items : List (SatisfiedItemAssignment F k slotAssets))
    (hbal : ∀ s : Fin k, slotSum true s items = slotSum false s items)
    (a : F × F) :
    assetSum true a items = assetSum false a items := by
  rw [← sum_slots_eq_assetSum true a items, ← sum_slots_eq_assetSum false a items]
  congr 1
  apply List.map_congr_left
  intro s _
  simp [hbal s]

/-- **Capstone Theorem 2 (`vote_asset_membership_sound`):**
    For any governance/LQT vote satisfying `enforce_one_hot` over `allowed`, the proven note's
    asset is strictly equal to an element of `allowed` (eliminating char-2 XOR forgery
    `A ⊕ B ⊕ C`). -/
theorem vote_asset_membership_sound
    {F : Type} [D : Char2Domain F]
    {allowed : List (F × F)} {sels : List F} {asset : F × F}
    (hlen : sels.length = allowed.length)
    (hbool : ∀ b ∈ sels, IsBit b)
    (hhot : EnforceOneHotSpec sels)
    (hpick :
      asset.1 = sumList ((List.range sels.length).map (fun i =>
        Char2Domain.mul (sels.getD i D.zero) (allowed.getD i (D.zero, D.zero)).1)) ∧
      asset.2 = sumList ((List.range sels.length).map (fun i =>
        Char2Domain.mul (sels.getD i D.zero) (allowed.getD i (D.zero, D.zero)).2))) :
    asset ∈ allowed := by
  obtain ⟨hot, hlt, hidx⟩ := enforce_one_hot_sound hbool hhot
  have hsum_nodup : ∀ (proj : F × F → F) (l : List Nat), l.Nodup →
      (∀ i ∈ l, i < sels.length) →
      sumList (l.map (fun i => Char2Domain.mul (sels.getD i D.zero) (proj (allowed.getD i (D.zero, D.zero))))) =
        if hot ∈ l then proj (allowed.getD hot (D.zero, D.zero)) else D.zero := by
    intro proj l hnd hmem
    induction l with
    | nil => simp [sumList]
    | cons i is ih =>
      rw [List.nodup_cons] at hnd
      obtain ⟨hnotin, hnd_is⟩ := hnd
      have hi : i < sels.length := hmem i (List.mem_cons_self)
      have his : ∀ j ∈ is, j < sels.length := fun j hj => hmem j (List.mem_cons_of_mem i hj)
      simp only [List.map_cons, sumList, ih hnd_is his]
      have hsel : sels.getD i D.zero = if i = hot then D.one else D.zero := by
        simp [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem hi, hidx i hi]
      rw [hsel]
      by_cases heq : i = hot
      · subst heq
        simp [hnotin, Char2Domain.one_mul, D.add_zero]
      · simp [heq, Ne.symm heq, Char2Domain.zero_mul, Char2Domain.zero_add]
  have h1 := hsum_nodup Prod.fst (List.range sels.length) List.nodup_range (fun _ hj => List.mem_range.mp hj)
  have h2 := hsum_nodup Prod.snd (List.range sels.length) List.nodup_range (fun _ hj => List.mem_range.mp hj)
  simp only [List.mem_range, hlt, ↓reduceIte] at h1 h2
  have ha_eq : asset = allowed[hot]'(by omega) := by
    apply Prod.ext
    · rw [hpick.1, h1]
      simp [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem (by omega : hot < allowed.length)]
    · rw [hpick.2, h2]
      simp [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem (by omega : hot < allowed.length)]
  rw [ha_eq]
  exact List.getElem_mem (by omega)

/-- **Capstone Theorem 3 (`poker_card_onehot_sound`):**
    Any card in `poker_circuit.rs` satisfying `enforce_one_hot` on its 13 rank bits and 4 suit bits
    represents a UNIQUE valid `(rank < 13, suit < 4)` pair. -/
theorem poker_card_onehot_sound
    {F : Type} [D : Char2Domain F]
    {rankBits suitBits : List F}
    (hr_len : rankBits.length = 13)
    (hs_len : suitBits.length = 4)
    (hr_bool : ∀ b ∈ rankBits, IsBit b)
    (hs_bool : ∀ b ∈ suitBits, IsBit b)
    (hr_hot : EnforceOneHotSpec rankBits)
    (hs_hot : EnforceOneHotSpec suitBits) :
    ∃ r s, r < 13 ∧ s < 4 ∧ IsOneHotAt rankBits r ∧ IsOneHotAt suitBits s := by
  obtain ⟨r, hr⟩ := enforce_one_hot_sound hr_bool hr_hot
  obtain ⟨s, hs⟩ := enforce_one_hot_sound hs_bool hs_hot
  exact ⟨r, s, hr_len ▸ hr.1, hs_len ▸ hs.1, hr, hs⟩

end PenumbraV2
