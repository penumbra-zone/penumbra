import PenumbraV2.TxCircuit

namespace PenumbraV2.TxBinding

/-- Abstract model covering every `ExternalValueFlow` category in `crates/pq/pq-pool/src/tx.rs`. -/
inductive ExternalFlowModel (Asset : Type) where
  | mint (asset : Asset) (amount : Nat)
  | burn (asset : Asset) (amount : Nat)
  | twoLegExchange (outAsset : Asset) (outAmount : Nat) (inAsset : Asset) (inAmount : Nat)
  | dexPositionWithdraw (closedNft withdrawnNft a1 a2 : Asset) (r1 r2 : Nat)
  | dutchAuctionWithdraw (nft outAsset refAsset : Asset) (outAmt refAmt : Nat)
  | govOrLqtVote
  | fee (asset : Asset) (amount : Nat)
  | swapOutflow (a1 a2 : Asset) (d1 d2 : Nat)

/-- Signed balance delta contributed by one external flow to `a`, mirroring
    `verify_tx_independent_with_min_profile` (`crates/pq/pq-pool/src/tx.rs:1596-2166`).
    Note: `swapOutflow` is tracked separately in `internal`, not `visible_balance`. -/
def flowVisibleDelta {Asset : Type} [DecidableEq Asset] (a : Asset) : ExternalFlowModel Asset → Int
  | .mint asset amt => if asset = a then (amt : Int) else 0
  | .burn asset amt => if asset = a then -(amt : Int) else 0
  | .twoLegExchange outA outAmt inA inAmt =>
      (if inA = a then (inAmt : Int) else 0) - (if outA = a then (outAmt : Int) else 0)
  | .dexPositionWithdraw closedNft withdrawnNft a1 a2 r1 r2 =>
      (if withdrawnNft = a then (1 : Int) else 0)
      - (if closedNft = a then (1 : Int) else 0)
      + (if a1 = a then (r1 : Int) else 0)
      + (if a2 = a then (r2 : Int) else 0)
  | .dutchAuctionWithdraw nft outAsset refAsset outAmt refAmt =>
      -(if nft = a then (1 : Int) else 0)
      + (if outAsset = a then (outAmt : Int) else 0)
      + (if refAsset = a then (refAmt : Int) else 0)
  | .govOrLqtVote => 0
  | .fee asset amt => if asset = a then -(amt : Int) else 0
  | .swapOutflow _ _ _ _ => 0

/-- Signed balance delta including swap outflows (used by `tx_statement`'s `public_flow_items`). -/
def flowFullDelta {Asset : Type} [DecidableEq Asset] (a : Asset) : ExternalFlowModel Asset → Int
  | .swapOutflow a1 a2 d1 d2 =>
      -(if a1 = a then (d1 : Int) else 0) - (if a2 = a then (d2 : Int) else 0)
  | f => flowVisibleDelta a f

/-- Public items emitted for one flow, mirroring `public_flow_items`
    (`crates/pq/pq-pool/src/tx.rs:2262-2515`) filtered by `amount > 0` (`tx.rs:2208`). -/
def flowPublicItems {Asset : Type} : ExternalFlowModel Asset → List (Asset × Nat × Bool)
  | .mint asset amt => if amt > 0 then [(asset, amt, true)] else []
  | .burn asset amt => if amt > 0 then [(asset, amt, false)] else []
  | .twoLegExchange outA outAmt inA inAmt =>
      (if outAmt > 0 then [(outA, outAmt, false)] else [])
      ++ (if inAmt > 0 then [(inA, inAmt, true)] else [])
  | .dexPositionWithdraw closedNft withdrawnNft a1 a2 r1 r2 =>
      [(closedNft, 1, false), (withdrawnNft, 1, true)]
      ++ (if r1 > 0 then [(a1, r1, true)] else [])
      ++ (if r2 > 0 then [(a2, r2, true)] else [])
  | .dutchAuctionWithdraw nft outAsset refAsset outAmt refAmt =>
      [(nft, 1, false)]
      ++ (if outAmt > 0 then [(outAsset, outAmt, true)] else [])
      ++ (if refAmt > 0 then [(refAsset, refAmt, true)] else [])
  | .govOrLqtVote => []
  | .fee asset amt => if amt > 0 then [(asset, amt, false)] else []
  | .swapOutflow a1 a2 d1 d2 =>
      (if d1 > 0 then [(a1, d1, false)] else [])
      ++ (if d2 > 0 then [(a2, d2, false)] else [])

/-- Sum of `flowVisibleDelta` across a list of flows. -/
def visibleBalanceDelta {Asset : Type} [DecidableEq Asset]
    (flows : List (ExternalFlowModel Asset)) (a : Asset) : Int :=
  (flows.map (flowVisibleDelta a)).sum

/-- Sum of `flowFullDelta` across a list of flows (external flows + swaps). -/
def fullPublicDelta {Asset : Type} [DecidableEq Asset]
    (flows : List (ExternalFlowModel Asset)) (a : Asset) : Int :=
  (flows.map (flowFullDelta a)).sum

/-- Public flow items emitted across a list of flows. -/
def publicFlowItems {Asset : Type}
    (flows : List (ExternalFlowModel Asset)) : List (Asset × Nat × Bool) :=
  flows.flatMap flowPublicItems

/-- Net signed contribution of `(asset, amount, inflow)` items to asset `a`. -/
def itemsSignedNet {Asset : Type} [DecidableEq Asset]
    (items : List (Asset × Nat × Bool)) (a : Asset) : Int :=
  (items.map (fun it =>
    if it.1 = a then (if it.2.2 then (it.2.1 : Int) else -(it.2.1 : Int)) else 0)).sum

private theorem itemsSignedNet_append {Asset : Type} [DecidableEq Asset]
    (xs ys : List (Asset × Nat × Bool)) (a : Asset) :
    itemsSignedNet (xs ++ ys) a = itemsSignedNet xs a + itemsSignedNet ys a := by
  simp [itemsSignedNet, List.map_append, List.sum_append]

private theorem flowPublicItems_matches_fullDelta {Asset : Type} [DecidableEq Asset]
    (f : ExternalFlowModel Asset) (a : Asset) :
    itemsSignedNet (flowPublicItems f) a = flowFullDelta a f := by
  cases f with
  | mint asset amt =>
    by_cases hpos : amt > 0 <;> by_cases ha : asset = a <;>
      simp [flowPublicItems, flowFullDelta, flowVisibleDelta, itemsSignedNet, hpos, ha] <;> omega
  | burn asset amt =>
    by_cases hpos : amt > 0 <;> by_cases ha : asset = a <;>
      simp [flowPublicItems, flowFullDelta, flowVisibleDelta, itemsSignedNet, hpos, ha] <;> omega
  | twoLegExchange outA outAmt inA inAmt =>
    simp only [flowPublicItems, itemsSignedNet_append, flowFullDelta, flowVisibleDelta]
    by_cases h1 : outAmt > 0 <;> by_cases h2 : inAmt > 0 <;>
      by_cases ha1 : outA = a <;> by_cases ha2 : inA = a <;>
      simp [itemsSignedNet, h1, h2, ha1, ha2] <;> omega
  | dexPositionWithdraw closedNft withdrawnNft a1 a2 r1 r2 =>
    simp only [flowPublicItems, itemsSignedNet_append, flowFullDelta, flowVisibleDelta]
    by_cases h1 : r1 > 0 <;> by_cases h2 : r2 > 0 <;>
      by_cases hc : closedNft = a <;> by_cases hw : withdrawnNft = a <;>
      by_cases ha1 : a1 = a <;> by_cases ha2 : a2 = a <;>
      simp [itemsSignedNet, h1, h2, hc, hw, ha1, ha2] <;> omega
  | dutchAuctionWithdraw nft outAsset refAsset outAmt refAmt =>
    simp only [flowPublicItems, itemsSignedNet_append, flowFullDelta, flowVisibleDelta]
    by_cases h1 : outAmt > 0 <;> by_cases h2 : refAmt > 0 <;>
      by_cases hn : nft = a <;> by_cases ho : outAsset = a <;> by_cases hr : refAsset = a <;>
      simp [itemsSignedNet, h1, h2, hn, ho, hr] <;> omega
  | govOrLqtVote =>
    simp [flowPublicItems, flowFullDelta, flowVisibleDelta, itemsSignedNet]
  | fee asset amt =>
    by_cases hpos : amt > 0 <;> by_cases ha : asset = a <;>
      simp [flowPublicItems, flowFullDelta, flowVisibleDelta, itemsSignedNet, hpos, ha] <;> omega
  | swapOutflow a1 a2 d1 d2 =>
    simp only [flowPublicItems, itemsSignedNet_append, flowFullDelta]
    by_cases h1 : d1 > 0 <;> by_cases h2 : d2 > 0 <;>
      by_cases ha1 : a1 = a <;> by_cases ha2 : a2 = a <;>
      simp [itemsSignedNet, h1, h2, ha1, ha2] <;> omega

/-- **Theorem (`public_flow_items_matches_full_delta`):**
    Filtering zero-amount items and expanding every external flow & swap into
    `(asset, amount, inflow)` items in `tx_statement` preserves the EXACT signed balance
    for every asset `a`. -/
theorem public_flow_items_matches_full_delta {Asset : Type} [DecidableEq Asset]
    (flows : List (ExternalFlowModel Asset)) (a : Asset) :
    itemsSignedNet (publicFlowItems flows) a = fullPublicDelta flows a := by
  induction flows with
  | nil => simp [publicFlowItems, fullPublicDelta, itemsSignedNet]
  | cons f fs ih =>
    simp only [publicFlowItems, List.flatMap_cons, itemsSignedNet_append, fullPublicDelta,
               List.map_cons, List.sum_cons]
    rw [flowPublicItems_matches_fullDelta f a]
    exact congrArg (flowFullDelta a f + ·) ih

/-- Predicate: a list of flows contains no `swapOutflow` (external flows only). -/
def isExternalOnly {Asset : Type} (flows : List (ExternalFlowModel Asset)) : Prop :=
  ∀ f ∈ flows, match f with
    | .swapOutflow _ _ _ _ => False
    | _ => True

/-- **Theorem (`public_flow_items_matches_visible_balance`):**
    On external flows (no swaps), `publicFlowItems` matches `verify_tx_independent`'s
    `visible_balance` map EXACTLY for every asset `a`. -/
theorem public_flow_items_matches_visible_balance {Asset : Type} [DecidableEq Asset]
    (flows : List (ExternalFlowModel Asset)) (hext : isExternalOnly flows) (a : Asset) :
    itemsSignedNet (publicFlowItems flows) a = visibleBalanceDelta flows a := by
  rw [public_flow_items_matches_full_delta]
  unfold fullPublicDelta visibleBalanceDelta
  congr 1
  apply List.map_congr_left
  intro f hf
  have h := hext f hf
  cases f with
  | swapOutflow _ _ _ _ => exact False.elim h
  | _ => rfl

/-- **Capstone Theorem (`tx_body_to_circuit_value_conservation`):**
    Composing `public_flow_items_matches_full_delta` with `TxCircuit.tx_circuit_value_conservation`:
    if the circuit satisfies `slotSum true s items = slotSum false s items` for every slot `s`,
    and the circuit items decompose into shielded notes `(shieldedIn a, shieldedOut a)` plus
    `publicFlowItems flows`, then net shielded value change equals `-fullPublicDelta flows a`.
    Zero value can be silently minted between `tx.rs` body parsing and `tx_circuit.rs`! -/
theorem tx_body_to_circuit_value_conservation
    {F : Type} [D : Char2Domain F] [DecidableEq F] {k : Nat}
    {slotAssets : Fin k → F × F}
    (items : List (SatisfiedItemAssignment F k slotAssets))
    (hbal : ∀ s : Fin k, slotSum true s items = slotSum false s items)
    (flows : List (ExternalFlowModel (F × F)))
    (a : F × F)
    (shieldedIn shieldedOut : Nat)
    (hsplit :
      ((assetSum true a items : Int) - (assetSum false a items : Int)) =
        ((shieldedIn : Int) - (shieldedOut : Int)) + itemsSignedNet (publicFlowItems flows) a) :
    (shieldedOut : Int) - (shieldedIn : Int) = fullPublicDelta flows a := by
  have hcons := tx_circuit_value_conservation items hbal a
  rw [hcons] at hsplit
  rw [public_flow_items_matches_full_delta flows a] at hsplit
  omega

/-- Mirror of `MAX_BALANCE_SLOTS` in `crates/pq/pq-pool/src/tx.rs:2253`. -/
def MAX_BALANCE_SLOTS : Nat := 16

/-- Mirror of `tx_statement` slot-count admission check (`crates/pq/pq-pool/src/tx.rs:2213`). -/
def txStatementSlotCheck (nItems nSlots : Nat) : Bool :=
  (nSlots ≤ nItems) && (nItems == 0 || nSlots > 0) && (nSlots ≤ MAX_BALANCE_SLOTS)

/-- **Theorem (`tx_statement_slot_bounds_sound`):**
    Any non-empty transaction accepted by `tx_statement` has `1 ≤ nSlots ≤ min nItems 16`. -/
theorem tx_statement_slot_bounds_sound (nItems nSlots : Nat)
    (hcheck : txStatementSlotCheck nItems nSlots = true) (hpos : nItems > 0) :
    1 ≤ nSlots ∧ nSlots ≤ min nItems MAX_BALANCE_SLOTS := by
  unfold txStatementSlotCheck MAX_BALANCE_SLOTS at *
  simp only [Bool.and_eq_true, Bool.or_eq_true, decide_eq_true_eq, beq_iff_eq] at hcheck
  obtain ⟨⟨hle_items, hnz⟩, hle_max⟩ := hcheck
  rcases hnz with h0 | hgt
  · omega
  · omega

/-- Abstract representation of `PqTransactionBody` (`crates/pq/pq-pool/src/tx.rs:636-648`). -/
structure TxBodyFields where
  profile : Nat
  anchorRoot : Nat
  epoch : Nat
  nullifiers : List Nat
  outputCommitments : List Nat
  swaps : List Nat
  externalFlows : List Nat
  visibleBalance : List (Nat × Int)
  balanceSlots : Nat
  deriving DecidableEq

/-- **Theorem (`effect_hash_body_binding`):**
    Under a collision-resistant / injective `effectHash` bound into both the Ligerito transcript
    context and every WOTS+C spend auth, two distinct transaction bodies cannot share a hash. -/
theorem effect_hash_body_binding {Hash : Type} (effectHash : TxBodyFields → Hash)
    (hinj : ∀ b1 b2, effectHash b1 = effectHash b2 → b1 = b2)
    {b1 b2 : TxBodyFields} (hne : b1 ≠ b2) :
    effectHash b1 ≠ effectHash b2 :=
  fun h => hne (hinj b1 b2 h)

end PenumbraV2.TxBinding
