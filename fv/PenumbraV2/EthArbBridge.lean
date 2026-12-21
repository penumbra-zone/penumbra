import PenumbraV2.KmsCustody

namespace PenumbraV2.EthArbBridge

open PenumbraV2.KmsCustody (countTrue custody_quorum_intersection)

/-- Ethereum Beacon Sync Committee size and period length (`ssz.rs`). -/
def SYNC_COMMITTEE_SIZE : Nat := 512
def SLOTS_PER_PERIOD : Nat := 8192

/-- **Theorem (`eth_sync_committee_quorum_exact`):**
    The `>= 2/3` supermajority guard in `bls.rs:30` matches `votes >= 342` exactly. -/
theorem eth_sync_committee_quorum_exact (votes : Nat) :
    3 * votes ≥ 2 * SYNC_COMMITTEE_SIZE ↔ votes ≥ 342 := by
  unfold SYNC_COMMITTEE_SIZE
  omega

/-- **Capstone Theorem (`eth_sync_committee_overlap_172`):**
    Any two `>= 342/512` Ethereum sync committee subsets overlap in at least `172`
    validators (strictly more than `512 / 3`). -/
theorem eth_sync_committee_overlap_172 {q1 q2 : Fin 512 → Bool}
    (h1 : countTrue q1 ≥ 342) (h2 : countTrue q2 ≥ 342) :
    countTrue (fun i => q1 i && q2 i) ≥ 172 := by
  have hi := custody_quorum_intersection h1 h2
  omega

/-- Abstract Ethereum light client period-tracking state (`verify.rs`). -/
structure EthPeriodState where
  finalizedSlot : Nat
  currentPeriod : Nat
  nextPeriod : Option Nat
  frozen : Bool

/-- Period consistency invariant:
    `currentPeriod = finalizedSlot / 8192` and any queued `nextPeriod` equals `currentPeriod + 1`. -/
def EthPeriodInv (s : EthPeriodState) : Prop :=
  s.currentPeriod = s.finalizedSlot / SLOTS_PER_PERIOD ∧
  (∀ p, s.nextPeriod = some p → p = s.currentPeriod + 1)

/-- Buggy rotation rule that rotates on `signaturePeriod == currentPeriod + 1` instead of
    `finalizedPeriod == currentPeriod + 1` (the real bug we caught during FV audit!). -/
def buggyApply (s : EthPeriodState) (finalizedSlot signatureSlot : Nat) : EthPeriodState :=
  let sigPeriod := signatureSlot / SLOTS_PER_PERIOD
  let rotated := if sigPeriod == s.currentPeriod + 1 then s.currentPeriod + 1 else s.currentPeriod
  { finalizedSlot := finalizedSlot,
    currentPeriod := rotated,
    nextPeriod := s.nextPeriod,
    frozen := false }

/-- **Counterexample Theorem (`eth_buggy_sig_rotation_breaks_inv`):**
    At the exact period boundary `finalizedSlot = 8191` (period 0), `signatureSlot = 8193` (period 1),
    rotating on `signaturePeriod` breaks `EthPeriodInv` (`currentPeriod = 1 ≠ 8191 / 8192 = 0`). -/
theorem eth_buggy_sig_rotation_breaks_inv :
    let s0 : EthPeriodState := { finalizedSlot := 8100, currentPeriod := 0, nextPeriod := some 1, frozen := false }
    EthPeriodInv s0 ∧ ¬ EthPeriodInv (buggyApply s0 8191 8193) := by
  refine ⟨?_, ?_⟩
  · unfold EthPeriodInv SLOTS_PER_PERIOD
    refine ⟨by decide, ?_⟩
    intro p hp
    cases hp
    rfl
  · intro hinv
    have h := hinv.1
    simp [buggyApply, SLOTS_PER_PERIOD] at h

/-- Fixed `apply_update` transition matching `crates/util/ibc-client-eth/src/verify.rs`:
    rotates `currentPeriod` iff `finalizedPeriod == currentPeriod + 1`, and records
    `nextSyncCommittee` (at `attestedPeriod + 1`) iff `attestedPeriod == finalizedPeriod`. -/
inductive EthStep : EthPeriodState → EthPeriodState → Prop where
  | applyUpdate (s : EthPeriodState) (newFinSlot attestedSlot : Nat)
      (hasNext : Bool)
      (hnotFrozen : s.frozen = false)
      (hadv : newFinSlot > s.finalizedSlot)
      (hperiod : newFinSlot / SLOTS_PER_PERIOD = s.currentPeriod ∨
                 newFinSlot / SLOTS_PER_PERIOD = s.currentPeriod + 1)
      (hqueued : newFinSlot / SLOTS_PER_PERIOD = s.currentPeriod + 1 →
                 s.nextPeriod = some (s.currentPeriod + 1)) :
      EthStep s { finalizedSlot := newFinSlot,
                  currentPeriod := newFinSlot / SLOTS_PER_PERIOD,
                  nextPeriod :=
                    let finP := newFinSlot / SLOTS_PER_PERIOD
                    let attP := attestedSlot / SLOTS_PER_PERIOD
                    if finP == s.currentPeriod + 1 then
                      if hasNext && attP == finP then some (finP + 1) else none
                    else
                      if hasNext && attP == finP then some (finP + 1) else s.nextPeriod,
                  frozen := false }
  | freeze (s : EthPeriodState) :
      EthStep s { s with frozen := true }

/-- **Capstone Theorem (`eth_fixed_apply_preserves_inv`):**
    The hardened `apply_update` ALWAYS preserves `EthPeriodInv`, including across exact
    period-boundary updates where `finalizedSlot = 8191`, `attestedSlot = 8192`, `signatureSlot = 8193`. -/
theorem eth_fixed_apply_preserves_inv {s s' : EthPeriodState}
    (hinv : EthPeriodInv s) (hstep : EthStep s s') :
    EthPeriodInv s' ∧ s'.finalizedSlot ≥ s.finalizedSlot := by
  obtain ⟨hcur, hnext⟩ := hinv
  cases hstep with
  | applyUpdate newFinSlot attestedSlot hasNext _ hadv hperiod _ =>
    refine ⟨⟨rfl, ?_⟩, Nat.le_of_lt hadv⟩
    intro p hp
    dsimp only at hp
    split at hp
    · split at hp
      · cases hp; rfl
      · cases hp
    · split at hp
      · cases hp; rfl
      · have hp' := hnext p hp
        rcases hperiod with hsame | hcross
        · rw [hsame]; exact hp'
        · have : (newFinSlot / SLOTS_PER_PERIOD == s.currentPeriod + 1) = true := by
            simp [hcross]
          contradiction
  | freeze =>
    exact ⟨⟨hcur, hnext⟩, Nat.le_refl _⟩

/-- **Theorem (`eth_frozen_is_absorbing`):**
    Once frozen by equivocating finalized roots, `EthPeriodState` cannot unfreeze or advance. -/
theorem eth_frozen_is_absorbing {s s' : EthPeriodState}
    (hfrozen : s.frozen = true) (hstep : EthStep s s') :
    s'.frozen = true ∧ s'.finalizedSlot = s.finalizedSlot := by
  cases hstep with
  | applyUpdate _ _ _ hnf => exact absurd (hfrozen.symm.trans hnf) (by decide)
  | freeze => exact ⟨rfl, rfl⟩

/-- Recursive SSZ Merkle branch fold matching `ssz.rs::verify_merkle_branch`. -/
def foldSszBranch (pairHash : Nat → Nat → Nat) (leaf : Nat) : Nat → List Nat → Nat
  | _, [] => leaf
  | idx, sib :: rest =>
      let parent := if idx % 2 == 1 then pairHash sib leaf else pairHash leaf sib
      foldSszBranch pairHash parent (idx / 2) rest

/-- **Theorem (`ssz_branch_unique_leaf`):**
    Under injective `SHA256` pair compression, if two leaves verify against the exact same
    `(branch, index, root)`, they are strictly equal (`leaf1 = leaf2`). -/
theorem ssz_branch_unique_leaf {pairHash : Nat → Nat → Nat}
    (hinj : ∀ a1 b1 a2 b2, pairHash a1 b1 = pairHash a2 b2 → a1 = a2 ∧ b1 = b2)
    (branch : List Nat) (idx root leaf1 leaf2 : Nat)
    (h1 : foldSszBranch pairHash leaf1 idx branch = root)
    (h2 : foldSszBranch pairHash leaf2 idx branch = root) :
    leaf1 = leaf2 := by
  induction branch generalizing idx leaf1 leaf2 with
  | nil =>
    simp [foldSszBranch] at h1 h2
    exact h1.trans h2.symm
  | cons sib rest ih =>
    simp only [foldSszBranch] at h1 h2
    have hp := ih (idx / 2) _ _ h1 h2
    split at hp
    · exact (hinj sib leaf1 sib leaf2 hp).2
    · exact (hinj leaf1 sib leaf2 sib hp).1

/-- **Capstone Theorem (`arbitrum_two_hop_binding`):**
    Under injective L1 `RollupCore` hash anchoring, canonical L2 header hashing (`keccak256`),
    and L2 Vault MPT lookup, a fixed finalized Ethereum L1 `stateRoot` uniquely binds the
    verified Arbitrum One L2 vault storage value (`v1 = v2`). -/
theorem arbitrum_two_hop_binding
    {rollupConfirmedHash : Nat → Nat → Nat}
    {keccak256 : Nat → Nat}
    {headerStateRoot : Nat → Nat}
    {mptValue : Nat → Nat → Nat}
    (hkeccak_inj : ∀ a b, keccak256 a = keccak256 b → a = b)
    {l1StateRoot assertionKey hdrRlp1 hdrRlp2 slot v1 v2 : Nat}
    (h1 : rollupConfirmedHash l1StateRoot assertionKey = keccak256 hdrRlp1)
    (h2 : rollupConfirmedHash l1StateRoot assertionKey = keccak256 hdrRlp2)
    (hv1 : mptValue (headerStateRoot hdrRlp1) slot = v1)
    (hv2 : mptValue (headerStateRoot hdrRlp2) slot = v2) :
    v1 = v2 := by
  have hhdr : hdrRlp1 = hdrRlp2 := hkeccak_inj hdrRlp1 hdrRlp2 (h1.symm.trans h2)
  rw [hhdr] at hv1
  exact hv1.symm.trans hv2

end PenumbraV2.EthArbBridge
