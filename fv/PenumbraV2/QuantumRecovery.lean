import PenumbraV2.Field

/-
  Formal Verification of `crates/pq/consensus-simplex/src/quantum_recovery.rs` and `zoda.rs`:
  1. `Gf32ShamirVault::reshare_dealerless` threshold & strict epoch monotonicity invariants
     (plus explicit counterexamples for the old unvalidated threshold bugs).
  2. ZODA-VSS one-time-pad blinding bijection over arbitrary `[Char2Domain F]`.
  3. ZODA-VSS honest evaluation check soundness.
  4. ZODA shard Merkle commitment binding uniqueness under collision resistance.

  Uses zero `sorry`s and zero custom axioms.
-/

namespace PenumbraV2.QuantumRecovery

/-- Abstract state of `Gf32ShamirVault`. -/
structure QrVaultState where
  epoch : Nat
  threshold : Nat
  totalShares : Nat
  deriving DecidableEq, Repr

/-- Vault well-formedness invariant: `1 ≤ threshold ≤ totalShares`. -/
def QrVaultInv (s : QrVaultState) : Prop :=
  1 ≤ s.threshold ∧ s.threshold ≤ s.totalShares

/-- Counterexample: without threshold validation, `reshare_dealerless` allowed `threshold = 0`. -/
theorem qr_buggy_zero_threshold_breaks_inv :
    let bad : QrVaultState := ⟨2, 0, 3⟩
    ¬ QrVaultInv bad := by
  simp [QrVaultInv]

/-- Counterexample: without threshold validation, `reshare_dealerless` allowed `threshold > totalShares`. -/
theorem qr_buggy_over_threshold_breaks_inv :
    let bad : QrVaultState := ⟨2, 4, 3⟩
    ¬ QrVaultInv bad := by
  simp [QrVaultInv]

/-- Guarded `reshare_dealerless` transition matching the fixed Rust implementation. -/
inductive QrReshareStep : QrVaultState → QrVaultState → Prop where
  | reshare {s : QrVaultState} {newEpoch newT newN : Nat}
      (h_epoch : s.epoch < newEpoch)
      (h_t_pos : 1 ≤ newT)
      (h_t_le : newT ≤ newN) :
      QrReshareStep s ⟨newEpoch, newT, newN⟩

/-- Multi-step non-empty reshare sequence. -/
inductive QrReshareChain : QrVaultState → QrVaultState → Prop where
  | single {s s' : QrVaultState} (h : QrReshareStep s s') : QrReshareChain s s'
  | step {s s' s'' : QrVaultState}
      (h1 : QrReshareStep s s')
      (h2 : QrReshareChain s' s'') : QrReshareChain s s''

/-- Every guarded `reshare_dealerless` transition preserves `1 ≤ threshold ≤ totalShares`
    and strictly advances `epoch`. -/
theorem qr_reshare_preserves_inv {s s' : QrVaultState}
    (hstep : QrReshareStep s s') :
    QrVaultInv s' ∧ s.epoch < s'.epoch := by
  cases hstep with
  | reshare h_epoch h_t_pos h_t_le =>
    exact ⟨⟨h_t_pos, h_t_le⟩, h_epoch⟩

/-- Any non-empty chain of dealerless reshares strictly increases `epoch` and maintains
    `1 ≤ threshold ≤ totalShares` at the final state. -/
theorem qr_multi_step_epoch_strictly_increasing {s s' : QrVaultState}
    (hchain : QrReshareChain s s') :
    QrVaultInv s' ∧ s.epoch < s'.epoch := by
  induction hchain with
  | single h => exact qr_reshare_preserves_inv h
  | step h1 _ ih =>
    have ⟨_, hlt1⟩ := qr_reshare_preserves_inv h1
    exact ⟨ih.1, Nat.lt_trans hlt1 ih.2⟩

/-- ZODA-VSS blinding map `b ↦ b + s` over any characteristic-2 field `F` is a bijection
    (injective and surjective — it is its own inverse), so `Q_m(x) = B_m(x) + ∑ α_{m,c} P_c(x)`
    is a perfect one-time pad. -/
theorem zoda_vss_blind_bijection {F : Type} [D : Char2Domain F] (s : F) :
    (∀ b1 b2, D.add b1 s = D.add b2 s → b1 = b2) ∧ (∀ q, ∃ b, D.add b s = q) := by
  refine ⟨?_, ?_⟩
  · intro b1 b2 h
    have h' : D.add (D.add b1 s) s = D.add (D.add b2 s) s := congrArg (fun x => D.add x s) h
    have lhs : D.add (D.add b1 s) s = b1 := by
      rw [D.add_assoc, D.add_self, D.add_comm b1 D.zero, Char2Domain.zero_add]
    have rhs : D.add (D.add b2 s) s = b2 := by
      rw [D.add_assoc, D.add_self, D.add_comm b2 D.zero, Char2Domain.zero_add]
    rw [lhs, rhs] at h'
    exact h'
  · intro q
    refine ⟨D.add q s, ?_⟩
    rw [D.add_assoc, D.add_self, D.add_comm q D.zero, Char2Domain.zero_add]

/-- Honest check-equation equivalence over characteristic-2 fields:
    `b + s = q ↔ q + s = b`. -/
theorem zoda_vss_honest_check_sound {F : Type} [D : Char2Domain F] (b s q : F) :
    D.add b s = q ↔ D.add q s = b := by
  constructor
  · intro h
    rw [← h, D.add_assoc, D.add_self, D.add_comm b D.zero, Char2Domain.zero_add]
  · intro h
    rw [← h, D.add_assoc, D.add_self, D.add_comm q D.zero, Char2Domain.zero_add]

/-- Verify a binary Merkle proof path with explicit left/right sibling orientation. -/
def verifyMerklePath (hashNode : Nat → Nat → Nat) : Nat → List (Nat × Bool) → Nat
  | cur, [] => cur
  | cur, (sib, isRight) :: rest =>
    let parent := if isRight then hashNode cur sib else hashNode sib cur
    verifyMerklePath hashNode parent rest

/-- Under collision resistance of `hashNode`, two Merkle paths of identical orientation
    to the same root must start from the exact same shard leaf hash. -/
theorem zoda_shard_merkle_unique
    {hashNode : Nat → Nat → Nat}
    (hcr : ∀ l1 r1 l2 r2, hashNode l1 r1 = hashNode l2 r2 → l1 = l2 ∧ r1 = r2)
    (leaf1 leaf2 : Nat) (path : List (Nat × Bool))
    (hroot : verifyMerklePath hashNode leaf1 path = verifyMerklePath hashNode leaf2 path) :
    leaf1 = leaf2 := by
  induction path generalizing leaf1 leaf2 with
  | nil => simpa [verifyMerklePath] using hroot
  | cons hd tl ih =>
    obtain ⟨sib, isRight⟩ := hd
    have hstep := ih _ _ (by simpa [verifyMerklePath] using hroot)
    cases isRight
    · simp only [Bool.false_eq_true, ↓reduceIte] at hstep
      exact (hcr sib leaf1 sib leaf2 hstep).2
    · simp only [↓reduceIte] at hstep
      exact (hcr leaf1 sib leaf2 sib hstep).1

end PenumbraV2.QuantumRecovery
