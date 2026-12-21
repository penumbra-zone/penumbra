/-
  Formal Verification of `crates/pq/pq-pool/src/pool.rs` DeFi & Consensus-Mint Invariants:
  1. `SyndicateRedeem` pro-rata NAV preservation (and counterexample for the old 1-share drain bug).
  2. `SyndicateSubscribe` non-dilution invariant.
  3. Same-tx `LoanOfferCancel` + `MarginPositionOpen` mutual exclusion (and counterexample).
  4. `EscrowRelease` payout conservation and single-settlement invariant.
  5. `consensus_mint_ibc_note` atomicity on `TreeFull`.

  Uses zero `sorry`s and zero custom axioms.
-/

namespace PenumbraV2.PoolDeFi

/-- Keyless syndicate treasury pool state (single quote asset slice). -/
structure SyndicateState where
  treasury : Nat
  totalShares : Nat
  deriving DecidableEq, Repr

/-- Counterexample: the OLD check (`quote ≤ treasury ∧ shares ≤ totalShares`) allowed
    burning a single share (`shares = 1`) to drain 100% of a 100-unit treasury. -/
theorem syndicate_buggy_redeem_drains_treasury :
    let s : SyndicateState := ⟨100, 1000⟩
    let shares := 1
    let quote := 100
    (quote ≤ s.treasury ∧ shares ≤ s.totalShares) ∧
      ¬ (quote * s.totalShares ≤ shares * s.treasury) ∧
      s.treasury - quote = 0 := by
  decide

/-- Guarded `SyndicateRedeem` strictly preserves or improves NAV per share for all
    remaining holders: `(treasury - quote) / totalShares' ≥ treasury / totalShares`
    (cleared of denominators: `treasury * (totalShares - shares) ≤ (treasury - quote) * totalShares`). -/
theorem syndicate_redeem_preserves_nav
    (s : SyndicateState) (shares quote : Nat)
    (_h_q : quote ≤ s.treasury)
    (_h_s : shares ≤ s.totalShares)
    (h_nav : quote * s.totalShares ≤ shares * s.treasury) :
    s.treasury * (s.totalShares - shares) ≤ (s.treasury - quote) * s.totalShares := by
  have h1 : s.treasury * (s.totalShares - shares) = s.treasury * s.totalShares - s.treasury * shares :=
    Nat.mul_sub_left_distrib s.treasury s.totalShares shares
  have h2 : (s.treasury - quote) * s.totalShares = s.treasury * s.totalShares - quote * s.totalShares :=
    Nat.mul_sub_right_distrib s.treasury quote s.totalShares
  have hcomm : shares * s.treasury = s.treasury * shares := Nat.mul_comm shares s.treasury
  rw [h1, h2]
  omega

/-- Guarded `SyndicateSubscribe` never dilutes existing shareholders' NAV per share:
    `treasury * (totalShares + shares) ≤ (treasury + quote) * totalShares`. -/
theorem syndicate_subscribe_no_dilution
    (s : SyndicateState) (shares quote : Nat)
    (h_nav : shares * s.treasury ≤ quote * s.totalShares) :
    s.treasury * (s.totalShares + shares) ≤ (s.treasury + quote) * s.totalShares := by
  have h1 : s.treasury * (s.totalShares + shares) = s.treasury * s.totalShares + s.treasury * shares :=
    Nat.mul_add s.treasury s.totalShares shares
  have h2 : (s.treasury + quote) * s.totalShares = s.treasury * s.totalShares + quote * s.totalShares :=
    Nat.add_mul s.treasury quote s.totalShares
  have hcomm : shares * s.treasury = s.treasury * shares := Nat.mul_comm shares s.treasury
  rw [h1, h2]
  omega

/-- State of one shielded loan offer inside `PqShieldedPool`. -/
structure LoanOfferRec where
  locked : Nat
  borrowed : Nat
  active : Bool
  deriving DecidableEq, Repr

def LoanOfferInv (r : LoanOfferRec) : Prop :=
  r.borrowed ≤ r.locked ∧ (r.active = false → r.locked = 0 ∧ r.borrowed = 0)

/-- Counterexample: WITHOUT mutual exclusion between same-tx `LoanOfferCancel` and
    `MarginPositionOpen`, a batch could refund `locked = 100` while also borrowing `50`
    from the cancelled offer, creating `50` units of unbacked liquidity. -/
theorem loan_buggy_cancel_borrow_violates_solvency :
    let r : LoanOfferRec := ⟨100, 0, true⟩
    let refund := 100
    let newBorrow := 50
    (r.borrowed = 0 ∧ refund = r.locked ∧ newBorrow ≤ r.locked - r.borrowed) ∧
      ¬ (r.borrowed + newBorrow ≤ r.locked - refund) := by
  decide

/-- Apply one pre-validated batch transition with cancel/borrow mutual exclusion. -/
def applyLoanBatch (r : LoanOfferRec) (cancel : Bool) (newBorrow : Nat) : Option LoanOfferRec :=
  if cancel then
    if r.active = true ∧ r.borrowed = 0 ∧ newBorrow = 0 then
      some ⟨0, 0, false⟩
    else
      none
  else if newBorrow = 0 then
    some r
  else if r.active = true ∧ r.borrowed + newBorrow ≤ r.locked then
    some ⟨r.locked, r.borrowed + newBorrow, true⟩
  else
    none

/-- Mutual exclusion between `LoanOfferCancel` and `MarginPositionOpen` preserves
    the loan solvency invariant `borrowed ≤ locked` across all batches. -/
theorem loan_cancel_borrow_mutex_preserves_solvency
    {r r' : LoanOfferRec} {cancel : Bool} {newBorrow : Nat}
    (hinv : LoanOfferInv r)
    (hstep : applyLoanBatch r cancel newBorrow = some r') :
    LoanOfferInv r' := by
  unfold applyLoanBatch at hstep
  cases cancel
  · simp only [Bool.false_eq_true, ↓reduceIte] at hstep
    by_cases hz : newBorrow = 0
    · simp only [hz, ↓reduceIte, Option.some.injEq] at hstep
      subst hstep
      exact hinv
    · simp only [hz, ↓reduceIte] at hstep
      by_cases hok : r.active = true ∧ r.borrowed + newBorrow ≤ r.locked
      · simp only [hok, and_self, ↓reduceIte, Option.some.injEq] at hstep
        subst hstep
        exact ⟨hok.2, fun hf => by simp at hf⟩
      · simp only [hok, ↓reduceIte, reduceCtorEq] at hstep
  · simp only [↓reduceIte] at hstep
    by_cases hok : r.active = true ∧ r.borrowed = 0 ∧ newBorrow = 0
    · simp only [hok, and_self, ↓reduceIte, Option.some.injEq] at hstep
      subst hstep
      exact ⟨Nat.le_refl 0, fun _ => ⟨rfl, rfl⟩⟩
    · simp only [hok, ↓reduceIte, reduceCtorEq] at hstep

/-- Shielded escrow record state (active -> settled exactly once). -/
structure EscrowState where
  locked : Nat
  isActive : Bool
  isSettled : Bool
  deriving DecidableEq, Repr

def EscrowInv (e : EscrowState) : Prop :=
  ¬ (e.isActive = true ∧ e.isSettled = true)

def releaseEscrow (e : EscrowState) (payoutA payoutB : Nat) : Option EscrowState :=
  if e.isActive = true ∧ e.isSettled = false ∧ payoutA + payoutB = e.locked then
    some ⟨e.locked, false, true⟩
  else
    none

/-- `EscrowRelease` conserves locked value exactly (`payoutA + payoutB = locked`) and
    moves the escrow out of `active` into `settled`, preserving disjointness. -/
theorem escrow_payout_conservation
    {e e' : EscrowState} {payoutA payoutB : Nat}
    (hstep : releaseEscrow e payoutA payoutB = some e') :
    payoutA + payoutB = e.locked ∧ EscrowInv e' := by
  unfold releaseEscrow at hstep
  by_cases hok : e.isActive = true ∧ e.isSettled = false ∧ payoutA + payoutB = e.locked
  · simp only [hok, and_self, ↓reduceIte, Option.some.injEq] at hstep
    subst hstep
    refine ⟨hok.2.2, ?_⟩
    simp [EscrowInv]
  · simp only [hok, ↓reduceIte, reduceCtorEq] at hstep

/-- Once settled, an escrow can never be settled a second time. -/
theorem escrow_single_settlement
    {e e' : EscrowState} {a1 b1 a2 b2 : Nat}
    (hstep : releaseEscrow e a1 b1 = some e') :
    releaseEscrow e' a2 b2 = none := by
  unfold releaseEscrow at hstep
  by_cases hok : e.isActive = true ∧ e.isSettled = false ∧ a1 + b1 = e.locked
  · simp only [hok, and_self, ↓reduceIte, Option.some.injEq] at hstep
    subst hstep
    simp [releaseEscrow]
  · simp only [hok, ↓reduceIte, reduceCtorEq] at hstep

/-- Abstract state for `consensus_mint_ibc_note`. -/
structure IbcMintState where
  treeLen : Nat
  maxLeaves : Nat
  seen : Nat → Bool

/-- Fixed atomic `consensus_mint_ibc_note`: check replay set, attempt tree insertion,
    and mark `seen` ONLY after insertion succeeds. -/
def consensusMintIbcNote (s : IbcMintState) (pktId : Nat) : Option IbcMintState :=
  if s.seen pktId = true then
    none
  else if s.treeLen < s.maxLeaves then
    some ⟨s.treeLen + 1, s.maxLeaves, fun x => if x = pktId then true else s.seen x⟩
  else
    none

/-- When the commitment tree is full (`treeLen ≥ maxLeaves`), `consensus_mint_ibc_note`
    rejects cleanly and never burns the packet's replay-protection slot. -/
theorem consensus_mint_atomic_on_tree_full
    (s : IbcMintState) (pktId : Nat)
    (hfull : s.treeLen ≥ s.maxLeaves) :
    consensusMintIbcNote s pktId = none ∧
      (∀ x, (if _h : consensusMintIbcNote s pktId = none then s else s).seen x = s.seen x) := by
  unfold consensusMintIbcNote
  have hnotlt : ¬ s.treeLen < s.maxLeaves := by omega
  by_cases hseen : s.seen pktId = true
  · simp [hseen]
  · simp [hseen, hnotlt]

end PenumbraV2.PoolDeFi
