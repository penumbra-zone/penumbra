import PenumbraV2.Gadgets

namespace PenumbraV2.AdmissionPolicy

/-- Mirror of `SecurityProfile` in `crates/pq/pq-pool/src/tx.rs:558-568`. -/
inductive SecurityProfile where
  | classical100
  | qrom128
  deriving DecidableEq

/-- Mirror of `ligerito::AdmissionPolicy` in `ligerito-0.10.0/src/security.rs:100-111`. -/
inductive Policy where
  | experimental
  | release100
  | release128
  deriving DecidableEq

/-- Mirror of `SecurityProfile::admission_policy` (`tx.rs:589-594`). -/
def profilePolicy : SecurityProfile → Policy
  | .classical100 => .release100
  | .qrom128 => .release128

/-- Ordering matching `derive(PartialOrd, Ord)` on `SecurityProfile` (`Classical100 < Qrom128`). -/
def profileLe : SecurityProfile → SecurityProfile → Bool
  | .classical100, _ => true
  | .qrom128, .qrom128 => true
  | .qrom128, .classical100 => false

/-- Per-level soundness figures in milli-bits (integer representation of `f64 * 1000`). -/
structure LevelReport where
  bitsMilli : Nat
  queryBitsMilli : Nat

/-- Security report mirroring `ligerito::SecurityReport` (`security.rs:157-160`). -/
structure SecurityReport where
  levels : List LevelReport
  totalMilli : Nat
  avgMilli : Nat

/-- Union-bound consistency: the total union-bounded soundness across all levels never exceeds
    any individual level's combined soundness. -/
def UnionBoundValid (r : SecurityReport) : Prop :=
  ∀ l ∈ r.levels, r.totalMilli ≤ l.bitsMilli

/-- Mirror of `MAX_GRIND_BITS` and `ligerito::admit` (`security.rs:243-314`). -/
def MAX_GRIND_BITS : Nat := 32

def admitSpec (shapeValid : Bool) (grindBits : Nat) (r : SecurityReport) (p : Policy) : Prop :=
  grindBits ≤ MAX_GRIND_BITS ∧
  shapeValid = true ∧
  match p with
  | .experimental => r.totalMilli ≥ 80000
  | .release100 => (∀ l ∈ r.levels, l.bitsMilli ≥ 99000) ∧ r.totalMilli ≥ 97000
  | .release128 =>
      (∀ l ∈ r.levels, l.queryBitsMilli ≥ 127000) ∧ r.totalMilli ≥ 108000 ∧ r.avgMilli ≥ 108000

/-- **Theorem (`release128_implies_release100`):**
    Any union-bound-consistent proof satisfying `Release128` strictly satisfies `Release100`. -/
theorem release128_implies_release100 {shapeValid : Bool} {grindBits : Nat} {r : SecurityReport}
    (hunion : UnionBoundValid r)
    (h128 : admitSpec shapeValid grindBits r .release128) :
    admitSpec shapeValid grindBits r .release100 := by
  obtain ⟨hgrind, hshape, _, htot, _⟩ := h128
  refine ⟨hgrind, hshape, ?_, by omega⟩
  intro l hl
  have hle := hunion l hl
  omega

/-- **Theorem (`release100_implies_experimental`):**
    Any proof satisfying `Release100` strictly satisfies `Experimental`. -/
theorem release100_implies_experimental {shapeValid : Bool} {grindBits : Nat} {r : SecurityReport}
    (h100 : admitSpec shapeValid grindBits r .release100) :
    admitSpec shapeValid grindBits r .experimental := by
  obtain ⟨hgrind, hshape, _, htot⟩ := h100
  exact ⟨hgrind, hshape, by omega⟩

/-- **Capstone Theorem (`min_profile_admission_monotonic`):**
    If `minProf ≤ txProf` and a proof satisfies `txProf`'s certified `AdmissionPolicy`,
    it automatically satisfies `minProf`'s certified policy. -/
theorem min_profile_admission_monotonic
    {minProf txProf : SecurityProfile} {shapeValid : Bool} {grindBits : Nat} {r : SecurityReport}
    (hle : profileLe minProf txProf = true)
    (hunion : UnionBoundValid r)
    (hadmit : admitSpec shapeValid grindBits r (profilePolicy txProf)) :
    admitSpec shapeValid grindBits r (profilePolicy minProf) := by
  cases minProf <;> cases txProf
  · exact hadmit
  · exact release128_implies_release100 hunion hadmit
  · simp [profileLe] at hle
  · exact hadmit

/-- Mirror of pre-decode guard in `r1cs_proof.rs::verify_with_policy` (`r1cs_proof.rs:715-736`). -/
def MIN_LOG : Nat := 16
def MAX_LOG : Nat := 26

def verifyWithPolicyGuard
    (roundsLen m logSize layoutLog grindBits grindNoncesLen queries pcsLen maxProofBytes : Nat) :
    Bool :=
  (roundsLen == m) &&
  (MIN_LOG ≤ logSize) && (logSize ≤ MAX_LOG) &&
  (grindBits ≤ MAX_GRIND_BITS) &&
  (grindBits != 0 || grindNoncesLen == 0) &&
  (queries > 0) && (queries ≤ 1024) &&
  (layoutLog == logSize) &&
  (pcsLen ≤ maxProofBytes)

/-- **Theorem (`verify_with_policy_rejects_oversized_pcs`):**
    `verify_with_policy` strictly rejects any proof whose serialized `pcs` payload exceeds
    `max_proof_bytes_for_config` BEFORE deserializing `FinalizedLigeritoProof`. -/
theorem verify_with_policy_rejects_oversized_pcs
    (roundsLen m logSize layoutLog grindBits grindNoncesLen queries pcsLen maxProofBytes : Nat)
    (hoversize : pcsLen > maxProofBytes) :
    verifyWithPolicyGuard roundsLen m logSize layoutLog grindBits grindNoncesLen queries
      pcsLen maxProofBytes = false := by
  unfold verifyWithPolicyGuard
  have hfalse : decide (pcsLen ≤ maxProofBytes) = false := by
    simp only [decide_eq_false_iff_not]
    omega
  simp [hfalse]

/-- **Theorem (`verify_with_policy_rejects_ungrinded_nonces`):**
    When `grind_bits == 0`, any proof carrying non-empty `grind_nonces` is rejected. -/
theorem verify_with_policy_rejects_ungrinded_nonces
    (roundsLen m logSize layoutLog grindNoncesLen queries pcsLen maxProofBytes : Nat)
    (hnonempty : grindNoncesLen > 0) :
    verifyWithPolicyGuard roundsLen m logSize layoutLog 0 grindNoncesLen queries
      pcsLen maxProofBytes = false := by
  unfold verifyWithPolicyGuard
  have hne : (grindNoncesLen == 0) = false := by
    simp only [beq_eq_false_iff_ne]
    omega
  simp [hne]

/-- Mirror of `eval_mask_poly` in `crates/pq/pq-pool/src/r1cs_proof.rs:221-225`:
    `P_ℓ(x) = c0 + c1·(x + x²) + c2·(x + x³)`. -/
def evalMaskPoly {F : Type} [D : Char2Domain F] (c0 c1 c2 x : F) : F :=
  let x2 := D.mul x x
  let x3 := D.mul x2 x
  D.add (D.add c0 (D.mul c1 (D.add x x2))) (D.mul c2 (D.add x x3))

/-- **Capstone Theorem (`zerocheck_mask_poly_sum_zero`):**
    Over EVERY characteristic-2 domain (including `GF(2^128)`), the HVZK zerocheck masking
    polynomial `P_ℓ(x) = c0 + c1·(x + x²) + c2·(x + x³)` satisfies `P_ℓ(0) + P_ℓ(1) = 0`
    identically for ALL coefficients `(c0, c1, c2)`, preserving zerocheck completeness while
    masking every round polynomial uniformly. -/
theorem zerocheck_mask_poly_sum_zero {F : Type} [D : Char2Domain F] (c0 c1 c2 : F) :
    D.add (evalMaskPoly c0 c1 c2 D.zero) (evalMaskPoly c0 c1 c2 D.one) = D.zero := by
  unfold evalMaskPoly
  simp only [D.mul_zero, D.mul_one, D.add_zero, D.add_self]

end PenumbraV2.AdmissionPolicy
