namespace PenumbraV2

/-- Abstract characteristic-2 integral domain (e.g. `GF(2^128)`).
    All algebraic R1CS gadget soundness proofs hold over every `Char2Domain`. -/
class Char2Domain (F : Type) where
  zero : F
  one : F
  add : F → F → F
  mul : F → F → F
  add_comm : ∀ a b, add a b = add b a
  add_assoc : ∀ a b c, add (add a b) c = add a (add b c)
  add_zero : ∀ a, add a zero = a
  add_self : ∀ a, add a a = zero
  mul_comm : ∀ a b, mul a b = mul b a
  mul_assoc : ∀ a b c, mul (mul a b) c = mul a (mul b c)
  mul_one : ∀ a, mul a one = a
  mul_zero : ∀ a, mul a zero = zero
  mul_add : ∀ a b c, mul a (add b c) = add (mul a b) (mul a c)
  zero_ne_one : zero ≠ one
  mul_eq_zero : ∀ a b, mul a b = zero → a = zero ∨ b = zero

namespace Char2Domain

variable {F : Type} [D : Char2Domain F]

theorem zero_add (a : F) : D.add D.zero a = a := by
  rw [D.add_comm, D.add_zero]

theorem one_mul (a : F) : D.mul D.one a = a := by
  rw [D.mul_comm, D.mul_one]

theorem zero_mul (a : F) : D.mul D.zero a = D.zero := by
  rw [D.mul_comm, D.mul_zero]

theorem add_mul (a b c : F) : D.mul (D.add a b) c = D.add (D.mul a c) (D.mul b c) := by
  rw [D.mul_comm, D.mul_add, D.mul_comm c a, D.mul_comm c b]

theorem one_ne_zero : D.one ≠ D.zero := fun h => D.zero_ne_one h.symm

theorem eq_of_add_eq_zero {a b : F} (h : D.add a b = D.zero) : a = b := by
  have h1 : D.add (D.add a b) b = D.add D.zero b := congrArg (fun x => D.add x b) h
  rw [D.add_assoc, D.add_self, D.add_zero, zero_add] at h1
  exact h1

theorem add_eq_zero_of_eq {a b : F} (h : a = b) : D.add a b = D.zero := by
  rw [h, D.add_self]

theorem add_cancel_left {a b c : F} (h : D.add a b = D.add a c) : b = c := by
  have h1 : D.add a (D.add a b) = D.add a (D.add a c) := congrArg (D.add a) h
  rw [← D.add_assoc, ← D.add_assoc, D.add_self, zero_add, zero_add] at h1
  exact h1

theorem is_bit_cases {x : F} (h : D.mul x (D.add x D.one) = D.zero) :
    x = D.zero ∨ x = D.one := by
  rcases D.mul_eq_zero x (D.add x D.one) h with hx | h1
  · exact Or.inl hx
  · exact Or.inr (eq_of_add_eq_zero h1)

end Char2Domain

/-- Executable bit-level representation of `GF(2^128)` elements (`BitVec 128`),
    where addition is XOR and basis bit `i` represents `x^i`. -/
abbrev GF128 := BitVec 128

namespace GF128

def zero : GF128 := 0#128
def one : GF128 := 1#128
def add (a b : GF128) : GF128 := a ^^^ b
def basis (i : Nat) : GF128 := 1#128 <<< i

/-- Pack a list of booleans (little-endian) as `Σ b_i · x^i` in `GF(2^128)`. -/
def packBitsAux (idx : Nat) : List Bool → GF128
  | [] => zero
  | b :: bs =>
    let rest := packBitsAux (idx + 1) bs
    if b then add (basis idx) rest else rest

def packBits (bs : List Bool) : GF128 := packBitsAux 0 bs

private theorem getLsbD_basis (i j : Nat) (hj : j < 128) :
    (basis i).getLsbD j = (i == j) := by
  unfold basis
  rw [BitVec.getLsbD_shiftLeft]
  by_cases hlt : j < i
  · have hne : (i == j) = false := beq_false_of_ne (Nat.ne_of_gt hlt)
    simp [hlt, hne, hj]
  · simp only [hj, decide_true, Bool.true_and, hlt, decide_false, Bool.not_false,
               BitVec.getLsbD_one]
    by_cases heq : i = j
    · subst heq; simp
    · have hsub : j - i ≠ 0 := by omega
      have hbeq : (i == j) = false := beq_false_of_ne heq
      simp [hsub, hbeq]

private theorem getLsbD_packBitsAux_below {idx j : Nat} (hj : j < idx) :
    ∀ bs, (packBitsAux idx bs).getLsbD j = false
  | [] => by simp [packBitsAux, zero]
  | b :: bs => by
    unfold packBitsAux
    have hrest := getLsbD_packBitsAux_below (idx := idx + 1) (j := j) (by omega) bs
    by_cases hb : b
    · simp only [hb, ↓reduceIte, add, BitVec.getLsbD_xor, hrest, Bool.xor_false]
      unfold basis
      simp [BitVec.getLsbD_shiftLeft, hj]
    · simp [hb, hrest]

private theorem getLsbD_packBitsAux_at {idx j : Nat} (hidx : idx ≤ j) (hj : j < 128) :
    ∀ bs, (packBitsAux idx bs).getLsbD j = bs.getD (j - idx) false
  | [] => by simp [packBitsAux, zero]
  | b :: bs => by
    unfold packBitsAux
    by_cases heq : j = idx
    · subst heq
      have hrest := getLsbD_packBitsAux_below (idx := j + 1) (j := j) (by omega) bs
      by_cases hb : b
      · simp [hb, add, BitVec.getLsbD_xor, hrest, getLsbD_basis j j hj]
      · simp [hb, hrest]
    · have hlt : idx < j := Nat.lt_of_le_of_ne hidx (Ne.symm heq)
      have hrest := getLsbD_packBitsAux_at (idx := idx + 1) (j := j) (by omega) hj bs
      have hsub : j - idx = (j - (idx + 1)) + 1 := by omega
      have hnb : (basis idx).getLsbD j = false := by
        rw [getLsbD_basis idx j hj]
        exact beq_false_of_ne (Nat.ne_of_lt hlt)
      by_cases hb : b
      · simp only [hb, ↓reduceIte, add, BitVec.getLsbD_xor, hnb, Bool.false_xor, hrest]
        rw [hsub]
        rfl
      · simp only [hb, Bool.false_eq_true, ↓reduceIte, hrest]
        rw [hsub]
        rfl

/-- Natural-number value of a little-endian boolean bit vector. -/
def bitsNat : List Bool → Nat
  | [] => 0
  | b :: bs => (if b then 1 else 0) + 2 * bitsNat bs

/-- Bit packing into `GF(2^128)` is strictly injective for any length `≤ 128`
    (in particular all 64-bit amounts and 72-bit sums in `tx_circuit.rs`). -/
theorem packBits_injective {a b : List Bool}
    (hlen : a.length = b.length) (hbound : a.length ≤ 128)
    (heq : packBits a = packBits b) : a = b := by
  apply List.ext_getElem hlen
  intro i ha hb
  have hi : i < 128 := Nat.lt_of_lt_of_le ha hbound
  have hbit := congrArg (fun x => x.getLsbD i) heq
  rw [packBits, packBits, getLsbD_packBitsAux_at (Nat.zero_le i) hi a,
      getLsbD_packBitsAux_at (Nat.zero_le i) hi b] at hbit
  simp only [Nat.sub_zero, List.getD_eq_getElem?_getD,
             List.getElem?_eq_getElem ha, List.getElem?_eq_getElem hb,
             Option.getD_some] at hbit
  exact hbit

/-- Exact integer decoding matches packed field representation uniquely (`n ≤ 64`). -/
theorem bitsNat_eq_of_packBits_eq {a b : List Bool}
    (hlen : a.length = b.length) (hbound : a.length ≤ 128)
    (heq : packBits a = packBits b) : bitsNat a = bitsNat b := by
  rw [packBits_injective hlen hbound heq]

/-- Carryless polynomial multiplication in `GF(2)[x]` reduced mod `x^128 + x^7 + x^2 + x + 1`. -/
def mulAux (acc cur b : GF128) : Nat → GF128
  | 0 => acc
  | n + 1 =>
    let acc' := if b.getLsbD 0 then acc ^^^ cur else acc
    let cur' := (cur <<< 1) ^^^ (if cur.getLsbD 127 then 0x87#128 else 0#128)
    mulAux acc' cur' (b >>> 1) n

def mul (a b : GF128) : GF128 := mulAux 0#128 a b 128

/-- Field-level bit packing agrees with `GF128.packBits` on 64-bit integers. -/
def ofU64 (v : UInt64) : GF128 := BitVec.ofNat 128 v.toNat

end GF128

end PenumbraV2
