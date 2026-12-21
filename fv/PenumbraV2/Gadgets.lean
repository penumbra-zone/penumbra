import PenumbraV2.Field

namespace PenumbraV2

variable {F : Type} [D : Char2Domain F]

/-- Linear sum of a list of field elements in characteristic 2. -/
def sumList : List F → F
  | [] => D.zero
  | x :: xs => D.add x (sumList xs)

/-- `IsBit x` asserts `x ∈ {0, 1}`. -/
def IsBit (x : F) : Prop := x = D.zero ∨ x = D.one

/-- Soundness of `Cs::enforce_bit`: `x · (x + 1) = 0 → x ∈ {0, 1}`. -/
theorem enforce_bit_sound {x : F} (h : D.mul x (D.add x D.one) = D.zero) : IsBit x :=
  Char2Domain.is_bit_cases h

/-- Soundness of `gadgets::inv_or_zero`:
    `x·y = p ∧ x·(p+1) = 0 ∧ y·(p+1) = 0 → (x = 0 ∧ y = 0) ∨ (x ≠ 0 ∧ x·y = 1)`. -/
theorem inv_or_zero_sound {x y p : F}
    (hp : D.mul x y = p)
    (hx : D.mul x (D.add p D.one) = D.zero)
    (hy : D.mul y (D.add p D.one) = D.zero) :
    (x = D.zero ∧ y = D.zero) ∨ (x ≠ D.zero ∧ D.mul x y = D.one) := by
  by_cases hxz : x = D.zero
  · left
    refine ⟨hxz, ?_⟩
    have hp0 : p = D.zero := by rw [← hp, hxz, Char2Domain.zero_mul]
    rw [hp0, Char2Domain.zero_add, D.mul_one] at hy
    exact hy
  · right
    refine ⟨hxz, ?_⟩
    rcases D.mul_eq_zero x (D.add p D.one) hx with hx0 | hp1
    · exact absurd hx0 hxz
    · rw [hp]
      exact Char2Domain.eq_of_add_eq_zero hp1

/-- Constructive proof that naive `Σ b_i = 1` over ANY characteristic-2 domain is **UNSOUND**
    for `k = 3`: `[1, 1, 1]` satisfies every `enforce_bit` AND `sumList [1, 1, 1] = 1`! -/
theorem char2_sum_eq_one_unsound :
    let v : List F := [D.one, D.one, D.one]
    (∀ x ∈ v, IsBit x) ∧ sumList v = D.one ∧ v.countP (fun _ => true) = 3 := by
  refine ⟨?_, ?_, rfl⟩
  · intro x hx
    simp only [List.mem_cons, List.not_mem_nil, or_false] at hx
    rcases hx with rfl | rfl | rfl <;> exact Or.inr rfl
  · simp [sumList, D.add_zero, D.add_self]

/-- Prefix-disjointness invariant mirroring `gadgets::enforce_one_hot`:
    given running linear prefix `p` and remaining bits `bs`, every step enforces `p · b = 0`
    and updates `p := p + b`. -/
def PrefixDisjoint : F → List F → Prop
  | _, [] => True
  | p, b :: bs => D.mul p b = D.zero ∧ PrefixDisjoint (D.add p b) bs

/-- Exact number of `one` entries in a bit list (natural-number Hamming weight). -/
noncomputable def hammingWeight [DecidableEq F] : List F → Nat
  | [] => 0
  | b :: bs => (if b = D.one then 1 else 0) + hammingWeight bs

/-- Predicate: `bits` is strictly one-hot at index `hot`. -/
def IsOneHotAt (bits : List F) (hot : Nat) : Prop :=
  hot < bits.length ∧
  ∀ i (hi : i < bits.length), bits[i] = if i = hot then D.one else D.zero

/-- Core prefix-disjointness lemma: if `p` accurately tracks whether any prior bit was `1`
    (`(p = 0 ∧ no prior 1) ∨ (p = 1 ∧ exactly one prior 1)`), and all bits in `bs` are boolean
    and satisfy `PrefixDisjoint p bs`, then `D.add p (sumList bs) = D.one` forces exact weight 1. -/
private theorem prefix_disjoint_zero_or_one {p : F} {bs : List F}
    (hp : IsBit p)
    (hbs : ∀ b ∈ bs, IsBit b)
    (hpd : PrefixDisjoint p bs) :
    (p = D.zero ∧ (∀ i (hi : i < bs.length), bs[i] = D.zero) ∧ sumList bs = D.zero) ∨
    (p = D.one ∧ (∀ i (hi : i < bs.length), bs[i] = D.zero) ∧ sumList bs = D.zero) ∨
    (p = D.zero ∧ ∃ j, IsOneHotAt bs j ∧ sumList bs = D.one) := by
  induction bs generalizing p with
  | nil =>
    rcases hp with rfl | rfl
    · left
      exact ⟨rfl, fun _ hi => absurd hi (Nat.not_lt_zero _), rfl⟩
    · right; left
      exact ⟨rfl, fun _ hi => absurd hi (Nat.not_lt_zero _), rfl⟩
  | cons b rest ih =>
    have hb : IsBit b := hbs b (List.mem_cons_self)
    have hrest : ∀ x ∈ rest, IsBit x := fun x hx => hbs x (List.mem_cons_of_mem b hx)
    obtain ⟨hmul, hpd_rest⟩ := hpd
    rcases hp with rfl | rfl
    · rcases hb with rfl | rfl
      · have hp' : IsBit (D.add D.zero D.zero) := by
          rw [D.add_zero]; exact Or.inl rfl
        have hstep := ih hp' hrest hpd_rest
        rw [D.add_zero] at hstep
        rcases hstep with ⟨_, hall, hsum⟩ | ⟨h10, _, _⟩ | ⟨_, ⟨j, hj, hsum⟩⟩
        · left
          refine ⟨rfl, ?_, by simp [sumList, Char2Domain.zero_add, hsum]⟩
          intro i hi
          cases i with
          | zero => rfl
          | succ k => exact hall k (Nat.lt_of_succ_lt_succ hi)
        · exact absurd h10 D.zero_ne_one
        · right; right
          refine ⟨rfl, j + 1, ⟨Nat.succ_lt_succ hj.1, ?_⟩, ?_⟩
          · intro i hi
            cases i with
            | zero => simp
            | succ k =>
              have hk := hj.2 k (Nat.lt_of_succ_lt_succ hi)
              simpa [Nat.succ_inj] using hk
          · simp [sumList, Char2Domain.zero_add, hsum]
      · have hp' : IsBit (D.add D.zero D.one) := by
          rw [Char2Domain.zero_add]; exact Or.inr rfl
        have hstep := ih hp' hrest hpd_rest
        rw [Char2Domain.zero_add] at hstep
        rcases hstep with ⟨h01, _, _⟩ | ⟨_, hall, hsum⟩ | ⟨h01, _⟩
        · exact absurd h01.symm D.zero_ne_one
        · right; right
          refine ⟨rfl, 0, ⟨Nat.zero_lt_succ _, ?_⟩, ?_⟩
          · intro i hi
            cases i with
            | zero => simp
            | succ k => simpa using hall k (Nat.lt_of_succ_lt_succ hi)
          · simp [sumList, hsum, D.add_zero]
        · exact absurd h01.symm D.zero_ne_one
    · rw [Char2Domain.one_mul] at hmul
      subst hmul
      have hp' : IsBit (D.add D.one D.zero) := by
        rw [D.add_zero]; exact Or.inr rfl
      have hstep := ih hp' hrest hpd_rest
      rw [D.add_zero] at hstep
      rcases hstep with ⟨h01, _, _⟩ | ⟨_, hall, hsum⟩ | ⟨h01, _⟩
      · exact absurd h01.symm D.zero_ne_one
      · right; left
        refine ⟨rfl, ?_, by simp [sumList, Char2Domain.zero_add, hsum]⟩
        intro i hi
        cases i with
        | zero => rfl
        | succ k => exact hall k (Nat.lt_of_succ_lt_succ hi)
      · exact absurd h01.symm D.zero_ne_one

/-- Constraint specification matching `gadgets::enforce_one_hot` verbatim. -/
def EnforceOneHotSpec : List F → Prop
  | [] => False
  | [b] => b = D.one
  | [b0, b1] => D.add b0 b1 = D.one
  | b0 :: b1 :: b2 :: rest =>
    PrefixDisjoint b0 (b1 :: b2 :: rest) ∧ sumList (b0 :: b1 :: b2 :: rest) = D.one

/-- **Soundness of `gadgets::enforce_one_hot`:** for ANY length `k` over ANY characteristic-2
    integral domain (including `GF(2^128)`), satisfying `EnforceOneHotSpec` implies there is a
    UNIQUE index `hot < k` with `bits[hot] = 1` and all other entries `0`. -/
theorem enforce_one_hot_sound {bits : List F}
    (hbits : ∀ b ∈ bits, IsBit b)
    (hspec : EnforceOneHotSpec bits) :
    ∃ hot, IsOneHotAt bits hot := by
  match bits with
  | [] => exact False.elim hspec
  | [b] =>
    simp only [EnforceOneHotSpec] at hspec
    refine ⟨0, by simp, ?_⟩
    intro i hi
    have : i = 0 := by simpa using hi
    subst this
    simpa using hspec
  | [b0, b1] =>
    simp only [EnforceOneHotSpec] at hspec
    have hb0 := hbits b0 (by simp)
    have hb1 := hbits b1 (by simp)
    rcases hb0 with rfl | rfl <;> rcases hb1 with rfl | rfl
    · rw [D.add_zero] at hspec; exact absurd hspec D.zero_ne_one
    · refine ⟨1, by simp, ?_⟩
      intro i hi
      match i with | 0 => simp | 1 => simp
    · refine ⟨0, by simp, ?_⟩
      intro i hi
      match i with | 0 => simp | 1 => simp
    · rw [D.add_self] at hspec; exact absurd hspec D.zero_ne_one
  | b0 :: b1 :: b2 :: rest =>
    obtain ⟨hpd, hsum⟩ := hspec
    have hb0 := hbits b0 (by simp)
    have hrest : ∀ x ∈ b1 :: b2 :: rest, IsBit x := fun x hx => hbits x (by simp [hx])
    have hcase := prefix_disjoint_zero_or_one hb0 hrest hpd
    rcases hcase with ⟨rfl, _, hsr⟩ | ⟨rfl, hall, _⟩ | ⟨rfl, ⟨j, hj, _⟩⟩
    · simp only [sumList] at hsum
      have hsr' : D.add b1 (D.add b2 (sumList rest)) = D.zero := by
        simpa [sumList] using hsr
      rw [hsr', D.add_zero] at hsum
      exact absurd hsum D.zero_ne_one
    · refine ⟨0, by simp, ?_⟩
      intro i hi
      cases i with
      | zero => simp
      | succ k => simpa using hall k (Nat.lt_of_succ_lt_succ hi)
    · refine ⟨j + 1, Nat.succ_lt_succ hj.1, ?_⟩
      intro i hi
      cases i with
      | zero => simp
      | succ k =>
        have hk := hj.2 k (Nat.lt_of_succ_lt_succ hi)
        simpa [Nat.succ_inj] using hk

/-- Uniqueness corollary: a one-hot vector cannot have `1` at two distinct indices. -/
theorem isOneHotAt_unique {bits : List F} {i j : Nat}
    (hi : IsOneHotAt bits i) (hj : IsOneHotAt bits j) : i = j := by
  exact Classical.byContradiction fun hne => by
    have h1 := hi.2 j hj.1
    have h2 := hj.2 j hj.1
    simp only [Ne.symm hne, ↓reduceIte] at h1 h2
    rw [h1] at h2
    exact D.zero_ne_one h2

/-- Interpret a boolean field element as `0` or `1 : Nat`. -/
def bitNat (b : Bool) : Nat := if b then 1 else 0

/-- Embed a `Bool` into a `Char2Domain`. -/
def ofBool (b : Bool) : F := if b then D.one else D.zero

theorem ofBool_isBit (b : Bool) : IsBit (ofBool (F := F) b) := by
  cases b <;> simp [ofBool, IsBit]

theorem ofBool_injective {a b : Bool} (h : ofBool (F := F) a = ofBool b) : a = b := by
  cases a <;> cases b <;> simp [ofBool] at h ⊢
  · exact absurd h D.zero_ne_one
  · exact absurd h.symm D.zero_ne_one

/-- Full-adder step matching `gadgets::add_bits` verbatim:
    `t = a·b`, `u = c·(a+b)`, `c' = t+u`, `s = (a+b)+c`. -/
theorem full_adder_sound (a b c : Bool) :
    let axb : F := D.add (ofBool a) (ofBool b)
    let t : F := D.mul (ofBool a) (ofBool b)
    let u : F := D.mul (ofBool c) axb
    let s : F := D.add axb (ofBool c)
    let c' : F := D.add t u
    let s_b : Bool := (a != b) != c
    let c'_b : Bool := (a && b) || (c && (a != b))
    s = ofBool s_b ∧ c' = ofBool c'_b ∧
    bitNat s_b + 2 * bitNat c'_b = bitNat a + bitNat b + bitNat c := by
  cases a <;> cases b <;> cases c <;>
    simp [ofBool, bitNat, D.add_zero, Char2Domain.zero_add, D.add_self,
          D.mul_zero, D.mul_one]

/-- Recursive ripple-carry addition matching `gadgets::add_bits`. -/
def addBitsSpec : Bool → List Bool → List Bool → List Bool × Bool
  | c, [], [] => ([], c)
  | c, a :: as, b :: bs =>
    let s := (a != b) != c
    let c' := (a && b) || (c && (a != b))
    let (rest, cout) := addBitsSpec c' as bs
    (s :: rest, cout)
  | c, _, _ => ([], c)

/-- **Exact Natural-Number Soundness of `gadgets::add_bits`:**
    for equal-length boolean bit vectors `a`, `b`, the ripple-carry adder computes
    exact integer addition with zero wraparound:
    `bitsNat s + 2^n * bitNat carry_out = bitsNat a + bitsNat b + bitNat carry_in`. -/
theorem addBitsSpec_sound (c : Bool) (a b : List Bool) (hlen : a.length = b.length) :
    let (s, cout) := addBitsSpec c a b
    s.length = a.length ∧
    GF128.bitsNat s + (2 ^ a.length) * bitNat cout =
      GF128.bitsNat a + GF128.bitsNat b + bitNat c := by
  induction a generalizing b c with
  | nil =>
    cases b with
    | nil => simp [addBitsSpec, GF128.bitsNat]
    | cons _ _ => cases hlen
  | cons ah as ih =>
    cases b with
    | nil => cases hlen
    | cons bh bt =>
      have hlen' : as.length = bt.length := Nat.succ.inj hlen
      let s := (ah != bh) != c
      let c' := (ah && bh) || (c && (ah != bh))
      have hrec := ih c' bt hlen'
      simp only [addBitsSpec]
      have hstep : bitNat s + 2 * bitNat c' = bitNat ah + bitNat bh + bitNat c := by
        cases ah <;> cases bh <;> cases c <;> decide
      have ⟨hslen, hval⟩ := hrec
      change (addBitsSpec c' as bt).fst.length = as.length at hslen
      change GF128.bitsNat (addBitsSpec c' as bt).fst + 2 ^ as.length * bitNat (addBitsSpec c' as bt).snd =
        GF128.bitsNat as + GF128.bitsNat bt + bitNat c' at hval
      refine ⟨by simpa [List.length_cons, s, c'] using congrArg Nat.succ hslen, ?_⟩
      simp only [GF128.bitsNat, List.length_cons, Nat.pow_succ]
      change bitNat s + 2 * GF128.bitsNat (addBitsSpec c' as bt).fst +
        2 ^ as.length * 2 * bitNat (addBitsSpec c' as bt).snd =
        bitNat ah + 2 * GF128.bitsNat as + (bitNat bh + 2 * GF128.bitsNat bt) + bitNat c
      have hmul2 : 2 ^ as.length * 2 * bitNat (addBitsSpec c' as bt).snd =
          2 * (2 ^ as.length * bitNat (addBitsSpec c' as bt).snd) := by
        rw [Nat.mul_comm (2 ^ as.length) 2, Nat.mul_assoc]
      omega

/-- Soundness of the Merkle swap gadget in `tx_circuit.rs:214-218`:
    `L = cur + p·(cur + sib)`, `R = (cur + sib) + L`. -/
theorem merkle_swap_sound (cur sib p : F) (hp : IsBit p) :
    let diff := D.add cur sib
    let l := D.add cur (D.mul p diff)
    let r := D.add diff l
    (p = D.zero → l = cur ∧ r = sib) ∧
    (p = D.one → l = sib ∧ r = cur) := by
  constructor
  · intro hz
    subst hz
    refine ⟨by simp [Char2Domain.zero_mul, D.add_zero], ?_⟩
    simp [Char2Domain.zero_mul, D.add_zero]
    rw [D.add_comm cur sib, D.add_assoc, D.add_self, D.add_zero]
  · intro ho
    subst ho
    refine ⟨?_, ?_⟩
    · rw [Char2Domain.one_mul, ← D.add_assoc, D.add_self, Char2Domain.zero_add]
    · have hl : D.add cur (D.mul D.one (D.add cur sib)) = sib := by
        rw [Char2Domain.one_mul, ← D.add_assoc, D.add_self, Char2Domain.zero_add]
      rw [hl, D.add_comm cur sib, D.add_comm (D.add sib cur) sib, ← D.add_assoc, D.add_self, Char2Domain.zero_add]

end PenumbraV2
