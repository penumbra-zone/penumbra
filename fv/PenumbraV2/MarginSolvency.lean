/-
  Formal Verification of `crates/pq/consensus-simplex/src/margin.rs`:
  1. Offer liquidity conservation (`available + lent = initial`) across `post_offer`,
     `open_margin`, and `close_margin`.
  2. Atomicity of `open_margin` when Ligerito HVZK proof verification fails.
  3. Validator loop-staking slash immunity: `≤ 6.5x` leverage (`≤ 84.6%` LTV) leaves
     a strictly positive equity buffer even after Penumbra's max `10%` double-sign slash.
  4. Long and short liquidation threshold soundness (`maintBps ≥ 10_000` implies full
     debt coverage at liquidation).

  Uses zero `sorry`s and zero custom axioms.
-/

namespace PenumbraV2.MarginSolvency

/-- Lending offer accounting state (principal units). -/
structure OfferState where
  available : Nat
  lent : Nat
  initial : Nat
  deriving DecidableEq, Repr

/-- Exact principal conservation invariant on every lending offer. -/
def OfferInv (o : OfferState) : Prop :=
  o.available + o.lent = o.initial

/-- Atomic `open_margin`: offer state is mutated ONLY if `proofOk = true`. -/
def openMarginOffer (o : OfferState) (take : Nat) (proofOk : Bool) : Option OfferState :=
  if take ≤ o.available then
    if proofOk = true then
      some ⟨o.available - take, o.lent + take, o.initial⟩
    else
      none
  else
    none

/-- Atomic `close_margin`: full borrowed principal is returned from `lent` to `available`. -/
def closeMarginOffer (o : OfferState) (repay : Nat) : Option OfferState :=
  if repay ≤ o.lent then
    some ⟨o.available + repay, o.lent - repay, o.initial⟩
  else
    none

/-- If the HVZK solvency proof fails, `open_margin` returns `none` and leaves the offer
    unchanged with `OfferInv` preserved. -/
theorem margin_open_atomic_on_proof_fail
    (o : OfferState) (take : Nat)
    (hinv : OfferInv o) :
    openMarginOffer o take false = none ∧ OfferInv o := by
  unfold openMarginOffer
  by_cases h : take ≤ o.available
  · simp [h, hinv]
  · simp [h, hinv]

/-- Both `open_margin` (with verified proof) and `close_margin` conserve
    `available + lent = initial` identically. -/
theorem margin_offer_conservation
    {o o' : OfferState}
    (hinv : OfferInv o) :
    (∀ take, openMarginOffer o take true = some o' → OfferInv o') ∧
    (∀ repay, closeMarginOffer o repay = some o' → OfferInv o') := by
  refine ⟨?_, ?_⟩
  · intro take hstep
    unfold openMarginOffer at hstep
    by_cases hle : take ≤ o.available
    · simp only [hle, ↓reduceIte, Option.some.injEq] at hstep
      subst hstep
      unfold OfferInv at hinv ⊢
      dsimp only
      omega
    · simp only [hle, ↓reduceIte, reduceCtorEq] at hstep
  · intro repay hstep
    unfold closeMarginOffer at hstep
    by_cases hle : repay ≤ o.lent
    · simp only [hle, ↓reduceIte, Option.some.injEq] at hstep
      subst hstep
      unfold OfferInv at hinv ⊢
      dsimp only
      omega
    · simp only [hle, ↓reduceIte, reduceCtorEq] at hstep

/-- Exact integer proof of Penumbra validator loop-staking slash immunity:
    With leverage `≤ 6.5x` (`notional * 10 ≤ margin * 65`), `margin > 0`, and
    `debt = notional - margin`, even after a worst-case `10%` misbehavior slash
    (`remaining * 10 ≥ notional * 9`), `remaining` strictly exceeds `debt` (zero bad debt). -/
theorem loop_stake_slash_solvent
    (margin notional remaining : Nat)
    (h_pos : 0 < margin)
    (h_ge : margin ≤ notional)
    (h_lev : notional * 10 ≤ margin * 65)
    (h_slash : notional * 9 ≤ remaining * 10) :
    (notional - margin) * 10 < remaining * 10 := by
  omega

/-- Long liquidation soundness: whenever `maintBps ≥ 10000` (100%+ maintenance ratio),
    holding `collateral * price * 10000 ≥ debt * maintBps * MICRO` guarantees full
    collateral coverage of debt (`collateral * price ≥ debt * MICRO`). -/
theorem long_liq_covers_debt
    (collateral price debt maintBps micro : Nat)
    (h_maint : 10000 ≤ maintBps)
    (h_cond : debt * maintBps * micro ≤ collateral * price * 10000) :
    debt * micro ≤ collateral * price := by
  have hstep : debt * 10000 * micro ≤ debt * maintBps * micro :=
    Nat.mul_le_mul_right micro (Nat.mul_le_mul_left debt h_maint)
  have hcomb : debt * 10000 * micro ≤ collateral * price * 10000 :=
    Nat.le_trans hstep h_cond
  have hrearr : (debt * micro) * 10000 ≤ (collateral * price) * 10000 := by
    have : debt * 10000 * micro = (debt * micro) * 10000 := by
      rw [Nat.mul_assoc, Nat.mul_comm 10000 micro, ← Nat.mul_assoc]
    rwa [← this]
  exact Nat.le_of_mul_le_mul_right hrearr (by decide : 0 < 10000)

/-- Short liquidation soundness: whenever `maintBps ≥ 10000` (100%+ maintenance ratio),
    holding `collateral * MICRO * 10000 ≥ debt * price * maintBps` guarantees full
    collateral coverage of debt (`collateral * MICRO ≥ debt * price`). -/
theorem short_liq_covers_debt
    (collateral price debt maintBps micro : Nat)
    (h_maint : 10000 ≤ maintBps)
    (h_cond : debt * price * maintBps ≤ collateral * micro * 10000) :
    debt * price ≤ collateral * micro := by
  have hstep : debt * price * 10000 ≤ debt * price * maintBps :=
    Nat.mul_le_mul_left (debt * price) h_maint
  have hcomb : (debt * price) * 10000 ≤ (collateral * micro) * 10000 :=
    Nat.le_trans hstep h_cond
  exact Nat.le_of_mul_le_mul_right hcomb (by decide : 0 < 10000)

end PenumbraV2.MarginSolvency
