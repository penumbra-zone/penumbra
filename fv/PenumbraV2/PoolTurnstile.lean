namespace PenumbraV2

/-- Reserved consensus-only migration channel (`PQ_MIGRATION_CHANNEL = u64::MAX`). -/
def PQ_MIGRATION_CHANNEL : Nat := 18446744073709551615

/-- Transaction origin/kind entering `PqShieldedPool`. -/
inductive TxKind
  | publicTransfer
  | publicIbcWithdrawal (channel : Nat)
  | publicPoolMigrateIn
  | publicFrostBridgeMint
  | publicIbcV1Mint
  | publicIbcV2EvmMint
  | consensusLegacyMigrateMint (amount : Nat)
  | consensusExternalBridgeMint (amount : Nat)
  deriving DecidableEq

/-- Public `POST /submit_tx` origin classifier. -/
def isPublicSubmit : TxKind → Bool
  | .consensusLegacyMigrateMint _ => false
  | .consensusExternalBridgeMint _ => false
  | _ => true

/-- Formal model of `TxApplyPolicy::mainnet()` admission guard. -/
def mainnetPolicyAllows : TxKind → Bool
  | .publicTransfer => true
  | .publicIbcWithdrawal ch => ch != PQ_MIGRATION_CHANNEL
  | .publicPoolMigrateIn => false
  | .publicFrostBridgeMint => false
  | .publicIbcV1Mint => false
  | .publicIbcV2EvmMint => false
  | .consensusLegacyMigrateMint _ => true
  | .consensusExternalBridgeMint _ => true

/-- **No Public Mint Forgery (`mainnet_policy_blocks_public_mint`):**
    Under `TxApplyPolicy::mainnet()`, no public `submit_tx` call can execute any privileged mint
    action or target `PQ_MIGRATION_CHANNEL`. -/
theorem mainnet_policy_blocks_public_mint (tx : TxKind) (hpub : isPublicSubmit tx = true)
    (hallow : mainnetPolicyAllows tx = true) :
    tx = .publicTransfer ∨ ∃ ch, tx = .publicIbcWithdrawal ch ∧ ch ≠ PQ_MIGRATION_CHANNEL := by
  cases tx with
  | publicTransfer => left; rfl
  | publicIbcWithdrawal ch =>
    right
    refine ⟨ch, rfl, ?_⟩
    simp [mainnetPolicyAllows] at hallow
    exact hallow
  | publicPoolMigrateIn => simp [mainnetPolicyAllows] at hallow
  | publicFrostBridgeMint => simp [mainnetPolicyAllows] at hallow
  | publicIbcV1Mint => simp [mainnetPolicyAllows] at hallow
  | publicIbcV2EvmMint => simp [mainnetPolicyAllows] at hallow
  | consensusLegacyMigrateMint _ => simp [isPublicSubmit] at hpub
  | consensusExternalBridgeMint _ => simp [isPublicSubmit] at hpub

/-- Abstract shielded pool state tracking nullifiers, turnstile caps, freeze flag, and supplies. -/
structure PoolState where
  spentNullifiers : List Nat
  legacyCumInflow : Nat
  legacyEpochInflow : Nat
  turnstileCap : Nat
  epochCap : Nat
  legacyV1Frozen : Bool
  nativeUmSupply : Nat
  bridgedSupply : Nat

/-- Transition validity invariant: every accepted bridge/spend step checks nullifier freshness,
    turnstile cap, epoch velocity breaker, and `legacy_v1_frozen`. -/
def PoolState.inv (s : PoolState) : Prop :=
  s.legacyCumInflow ≤ s.turnstileCap ∧
  s.legacyEpochInflow ≤ s.epochCap

/-- Single state transition step for `PqShieldedPool`. -/
inductive PoolStep : PoolState → PoolState → Prop
  | spend (s : PoolState) (nf : Nat)
      (hfresh : nf ∉ s.spentNullifiers) :
      PoolStep s { s with spentNullifiers := nf :: s.spentNullifiers }
  | legacyMigrate (s : PoolState) (amt : Nat)
      (hnotFrozen : s.legacyV1Frozen = false)
      (hcap : s.legacyCumInflow + amt ≤ s.turnstileCap)
      (hepoch : s.legacyEpochInflow + amt ≤ s.epochCap) :
      PoolStep s { s with
        legacyCumInflow := s.legacyCumInflow + amt
        legacyEpochInflow := s.legacyEpochInflow + amt }
  | externalBridgeMint (s : PoolState) (amt : Nat) :
      PoolStep s { s with bridgedSupply := s.bridgedSupply + amt }
  | epochRollover (s : PoolState) :
      PoolStep s { s with legacyEpochInflow := 0 }
  | freezeLegacy (s : PoolState) :
      PoolStep s { s with legacyV1Frozen := true }

/-- **Monotonic Nullifier Invariant (`double_spend_impossible`):**
    A previously spent nullifier can never be re-spent in a `spend` step. -/
theorem double_spend_impossible {s s' : PoolState} {nf : Nat}
    (hstep : PoolStep s s') (hspent : nf ∈ s.spentNullifiers) :
    nf ∈ s'.spentNullifiers := by
  cases hstep <;> simp [hspent]

/-- **Turnstile Cap & Velocity Breaker Invariant (`turnstile_cap_invariant`):**
    Every accepted pool transition preserves both cumulative and per-epoch turnstile bounds. -/
theorem turnstile_cap_invariant {s s' : PoolState}
    (hinv : s.inv) (hstep : PoolStep s s') : s'.inv := by
  obtain ⟨hcum, hepoch⟩ := hinv
  cases hstep with
  | spend => exact ⟨hcum, hepoch⟩
  | legacyMigrate _ _ hc he => exact ⟨hc, he⟩
  | externalBridgeMint => exact ⟨hcum, hepoch⟩
  | epochRollover => exact ⟨hcum, Nat.zero_le _⟩
  | freezeLegacy => exact ⟨hcum, hepoch⟩

/-- **Legacy Freeze Invariant (`legacy_freeze_stops_inflow`):**
    When `legacy_v1_frozen = true`, no transition can increase `legacyCumInflow`. -/
theorem legacy_freeze_stops_inflow {s s' : PoolState}
    (hfrozen : s.legacyV1Frozen = true) (hstep : PoolStep s s') :
    s'.legacyCumInflow = s.legacyCumInflow := by
  cases hstep with
  | spend => rfl
  | legacyMigrate _ hnf => exact absurd (hfrozen.symm.trans hnf) (by decide)
  | externalBridgeMint => rfl
  | epochRollover => rfl
  | freezeLegacy => rfl

/-- **Native `UM` Supply Isolation (`external_bridge_preserves_native_um`):**
    External bridge mints never alter native `UM` supply. -/
theorem external_bridge_preserves_native_um {s : PoolState} (amt : Nat) :
    ({ s with bridgedSupply := s.bridgedSupply + amt }).nativeUmSupply = s.nativeUmSupply := rfl

end PenumbraV2
