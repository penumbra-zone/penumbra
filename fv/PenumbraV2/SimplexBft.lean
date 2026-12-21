namespace PenumbraV2

/-- Stake-weighted validator set configuration (`weight : Fin n → Nat`). -/
structure ValidatorSet (n : Nat) where
  weight : Fin n → Nat

namespace ValidatorSet

/-- Sum of stake weights over a subset predicate on `Fin n`. -/
def stakeSum {n : Nat} (vs : ValidatorSet n) (p : Fin n → Bool) : Nat :=
  ((List.finRange n).map (fun i => if p i then vs.weight i else 0)).sum

/-- Total active stake across all validators. -/
def totalStake {n : Nat} (vs : ValidatorSet n) : Nat :=
  vs.stakeSum (fun _ => true)

/-- Strict `> 2/3` supermajority quorum predicate matching `replicated.rs`
    (`3 * quorum_stake > 2 * total_stake`). -/
def IsQuorum {n : Nat} (vs : ValidatorSet n) (q : Fin n → Bool) : Prop :=
  3 * vs.stakeSum q > 2 * vs.totalStake

/-- Union of two validator subsets. -/
def unionSub {n : Nat} (a b : Fin n → Bool) : Fin n → Bool :=
  fun i => a i || b i

/-- Intersection of two validator subsets. -/
def interSub {n : Nat} (a b : Fin n → Bool) : Fin n → Bool :=
  fun i => a i && b i

/-- Inclusion-exclusion for stake weights: `W(A) + W(B) = W(A ∪ B) + W(A ∩ B)`. -/
theorem stakeSum_add_eq_union_add_inter {n : Nat} (vs : ValidatorSet n)
    (a b : Fin n → Bool) :
    vs.stakeSum a + vs.stakeSum b =
      vs.stakeSum (unionSub a b) + vs.stakeSum (interSub a b) := by
  unfold stakeSum unionSub interSub
  have aux : ∀ (l : List (Fin n)),
      (l.map (fun i => if a i then vs.weight i else 0)).sum +
      (l.map (fun i => if b i then vs.weight i else 0)).sum =
      (l.map (fun i => if (a i || b i) then vs.weight i else 0)).sum +
      (l.map (fun i => if (a i && b i) then vs.weight i else 0)).sum := by
    intro l
    induction l with
    | nil => simp
    | cons i is ih =>
      simp only [List.map_cons, List.sum_cons]
      cases ha : a i <;> cases hb : b i <;>
        simp only [Bool.false_or, Bool.true_or, Bool.false_and, Bool.true_and,
                   Bool.false_eq_true, ↓reduceIte] <;>
        omega
  exact aux (List.finRange n)

/-- Monotonicity: every subset has stake at most `totalStake`. -/
theorem stakeSum_le_total {n : Nat} (vs : ValidatorSet n) (p : Fin n → Bool) :
    vs.stakeSum p ≤ vs.totalStake := by
  unfold totalStake stakeSum
  have aux : ∀ (l : List (Fin n)),
      (l.map (fun i => if p i then vs.weight i else 0)).sum ≤
      (l.map (fun i => vs.weight i)).sum := by
    intro l
    induction l with
    | nil => simp
    | cons i is ih =>
      simp only [List.map_cons, List.sum_cons]
      cases p i <;> simp only [Bool.false_eq_true, ↓reduceIte] <;> omega
  have heq : (List.finRange n).map (fun i => if true = true then vs.weight i else 0) =
      (List.finRange n).map (fun i => vs.weight i) := by
    apply List.map_congr_left
    intro i _
    simp
  rw [heq]
  exact aux (List.finRange n)

/-- **Quorum Intersection Theorem (`quorum_intersection_gt_one_third`):**
    Any two strict `> 2/3`-stake quorums intersect in strictly `> 1/3` of total stake. -/
theorem quorum_intersection_gt_one_third {n : Nat} (vs : ValidatorSet n)
    {q1 q2 : Fin n → Bool}
    (h1 : vs.IsQuorum q1) (h2 : vs.IsQuorum q2) :
    3 * vs.stakeSum (interSub q1 q2) > vs.totalStake := by
  have hie := vs.stakeSum_add_eq_union_add_inter q1 q2
  have hunion := vs.stakeSum_le_total (unionSub q1 q2)
  unfold IsQuorum at h1 h2
  omega

/-- **Simplex BFT Accountable Safety (`simplex_accountable_safety`):**
    If two distinct block digests `d1 ≠ d2` both achieve `> 2/3` notarization quorums in the
    same view `v`, then strictly `> 1/3` of total stake provably double-notarized (producing
    verifiable `ConsensusFaultEvidence::DoubleNotarize` slashing evidence). -/
theorem simplex_accountable_safety {n : Nat} (vs : ValidatorSet n)
    {Digest : Type} {view : Nat}
    {notarized : Nat → Fin n → Digest → Bool}
    {d1 d2 : Digest} (_hne : d1 ≠ d2)
    (hq1 : vs.IsQuorum (fun i => notarized view i d1))
    (hq2 : vs.IsQuorum (fun i => notarized view i d2)) :
    3 * vs.stakeSum (fun i => notarized view i d1 && notarized view i d2) > vs.totalStake :=
  vs.quorum_intersection_gt_one_third hq1 hq2

/-- **Nullify vs. Finalize Accountable Safety (`nullify_finalize_accountable_safety`):**
    If both a `Nullify` quorum and a `FinalizeFast` quorum exist in the same view `v`, then
    strictly `> 1/3` of total stake signed both (producing `NullifyAndFinalize` evidence). -/
theorem nullify_finalize_accountable_safety {n : Nat} (vs : ValidatorSet n)
    {view : Nat}
    {nullified finalized : Nat → Fin n → Bool}
    (hq_null : vs.IsQuorum (nullified view))
    (hq_fin : vs.IsQuorum (finalized view)) :
    3 * vs.stakeSum (fun i => nullified view i && finalized view i) > vs.totalStake :=
  vs.quorum_intersection_gt_one_third hq_null hq_fin

end ValidatorSet

/-- Timing model for the post-restart `sync_grace_until_ms` fix in `replicated.rs`. -/
def viewEnteredAtInit (nowInit slotMs : Nat) (restartedFromDisk : Bool) : Nat :=
  let grace := if restartedFromDisk then nowInit + max slotMs 1000 else nowInit
  max nowInit grace

def nullifyDeadline (slotOpen viewEnteredAt nullifyTimeout : Nat) : Nat :=
  max slotOpen viewEnteredAt + nullifyTimeout

/-- **Restart Grace Timing Theorem (`restart_sync_grace_no_premature_nullify`):**
    Anchoring `view_entered_at_ms := max(now_init, sync_grace_until_ms)` guarantees that a
    restarted validator NEVER fires `NullifyVote` before `sync_grace_until_ms + nullify_timeout_ms`,
    eliminating the post-upgrade 2-vs-2 split deadlock. -/
theorem restart_sync_grace_no_premature_nullify
    (nowInit slotMs slotOpen nullifyTimeout now : Nat)
    (hbefore : now < nowInit + max slotMs 1000 + nullifyTimeout) :
    now < nullifyDeadline slotOpen (viewEnteredAtInit nowInit slotMs true) nullifyTimeout := by
  unfold nullifyDeadline viewEnteredAtInit
  simp only [↓reduceIte]
  omega

/-- Refresh invariant inside `on_clock_tick`: while syncing (`now < grace`), refreshing
    `view_entered_at_ms := max(view_entered_at_ms, now)` preserves the full timeout window. -/
theorem on_clock_tick_grace_preserves_window
    (slotOpen prevEntered now nullifyTimeout : Nat)
    (htimeout : nullifyTimeout > 0) :
    now < nullifyDeadline slotOpen (max prevEntered now) nullifyTimeout := by
  unfold nullifyDeadline
  omega

end PenumbraV2
