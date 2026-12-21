namespace PenumbraV2.KmsCustody

/-! ### Part A: `kms_signer.rs` Anti-Double-Sign High-Water Mark -/

/-- Lexicographically ordered consensus vote coordinate `(height, round, vote_type)`. -/
structure VoteCoord where
  height : Nat
  round : Nat
  voteType : Nat
  deriving DecidableEq

/-- Strict lexicographic order matching `kms_signer.rs:306-352`. -/
def coordLt (a b : VoteCoord) : Prop :=
  a.height < b.height ∨
  (a.height = b.height ∧ a.round < b.round) ∨
  (a.height = b.height ∧ a.round = b.round ∧ a.voteType < b.voteType)

def coordLe (a b : VoteCoord) : Prop := coordLt a b ∨ a = b

theorem coordLt_irrefl (a : VoteCoord) : ¬ coordLt a a := by
  unfold coordLt; omega

theorem coordLt_trans {a b c : VoteCoord} (h1 : coordLt a b) (h2 : coordLt b c) :
    coordLt a c := by
  unfold coordLt at *
  omega

theorem coordLe_refl (a : VoteCoord) : coordLe a a := Or.inr rfl

theorem coordLe_trans {a b c : VoteCoord} (h1 : coordLe a b) (h2 : coordLe b c) :
    coordLe a c := by
  rcases h1 with h1 | rfl
  · rcases h2 with h2 | rfl
    · exact Or.inl (coordLt_trans h1 h2)
    · exact Or.inl h1
  · exact h2

theorem not_coordLt_of_coordLe {a b : VoteCoord} (h : coordLe a b) : ¬ coordLt b a := by
  intro hlt
  rcases h with h1 | rfl
  · exact coordLt_irrefl a (coordLt_trans h1 hlt)
  · exact coordLt_irrefl a hlt

/-- Record of one signed vote (coordinate, sign-bytes hash, signature). -/
structure KmsSignedEntry where
  coord : VoteCoord
  hash : Nat
  sig : Nat
  deriving DecidableEq

/-- KMS state: persisted watermark, bounded recent-retry cache, and ghost log of ALL emitted sigs. -/
structure KmsState where
  wm : Option KmsSignedEntry
  recent : List KmsSignedEntry
  allEmitted : List KmsSignedEntry

/-- Global anti-equivocation property: equal `(height, round, voteType)` implies identical
    payload hash and identical signature. -/
def NoEquivocation (log : List KmsSignedEntry) : Prop :=
  ∀ e1 ∈ log, ∀ e2 ∈ log, e1.coord = e2.coord → e1.hash = e2.hash ∧ e1.sig = e2.sig

/-- Inductive state invariant for `pd kms-signer`. -/
def KmsInv (s : KmsState) : Prop :=
  (s.wm = none → s.allEmitted = [] ∧ s.recent = []) ∧
  (∀ w, s.wm = some w → w ∈ s.allEmitted ∧ (∀ e ∈ s.allEmitted, coordLe e.coord w.coord)) ∧
  (∀ e ∈ s.recent, e ∈ s.allEmitted) ∧
  NoEquivocation s.allEmitted

/-- Initial empty KMS state before first vote. -/
def kmsInit : KmsState := { wm := none, recent := [], allEmitted := [] }

theorem kms_init_inv : KmsInv kmsInit := by
  refine ⟨fun _ => ⟨rfl, rfl⟩, ?_, ?_, ?_⟩
  · intro _ h; cases h
  · intro _ h; cases h
  · intro _ h; cases h

/-- Single atomic transition of `pd kms-signer`, including cache pruning (`prune_recent_signed`),
    failed disk writes (signature NOT emitted), and full process restarts from disk. -/
inductive KmsStep : KmsState → KmsState → Prop where
  | retryRecent (s : KmsState) (e : KmsSignedEntry) (hmem : e ∈ s.recent) :
      KmsStep s s
  | retryWatermark (s : KmsState) (w : KmsSignedEntry) (hwm : s.wm = some w) :
      KmsStep s s
  | signAdvance (s : KmsState) (e : KmsSignedEntry) (nextRecent : List KmsSignedEntry)
      (hadv : match s.wm with | none => True | some w => coordLt w.coord e.coord)
      (hprune : ∀ x ∈ nextRecent, x = e ∨ x ∈ s.recent) :
      KmsStep s { wm := some e, recent := nextRecent, allEmitted := e :: s.allEmitted }
  | persistFail (s : KmsState) :
      KmsStep s s
  | restartFromDisk (s : KmsState) (persistedRecent : List KmsSignedEntry)
      (hsub : ∀ x ∈ persistedRecent, x ∈ s.allEmitted) :
      KmsStep s { wm := s.wm, recent := persistedRecent, allEmitted := s.allEmitted }

/-- Reflexive-transitive reachability for `KmsStep`. -/
inductive KmsReachable : KmsState → KmsState → Prop where
  | refl (s : KmsState) : KmsReachable s s
  | step {s1 s2 s3 : KmsState} (h12 : KmsReachable s1 s2) (h23 : KmsStep s2 s3) :
      KmsReachable s1 s3

theorem kms_step_preserves_inv {s s' : KmsState} (hinv : KmsInv s) (hstep : KmsStep s s') :
    KmsInv s' := by
  obtain ⟨hnone, hsome, hrec, hnoeq⟩ := hinv
  cases hstep with
  | retryRecent _ _ => exact ⟨hnone, hsome, hrec, hnoeq⟩
  | retryWatermark _ _ => exact ⟨hnone, hsome, hrec, hnoeq⟩
  | persistFail => exact ⟨hnone, hsome, hrec, hnoeq⟩
  | restartFromDisk persistedRecent hsub =>
    refine ⟨?_, hsome, hsub, hnoeq⟩
    intro hw
    obtain ⟨hempty, _⟩ := hnone hw
    refine ⟨hempty, ?_⟩
    cases persistedRecent with
    | nil => rfl
    | cons x xs =>
      have hx := hsub x List.mem_cons_self
      rw [hempty] at hx
      cases hx
  | signAdvance e nextRecent hadv hprune =>
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro h; cases h
    · intro w hw
      cases hw
      refine ⟨List.mem_cons_self, ?_⟩
      intro x hx
      rcases List.mem_cons.mp hx with rfl | hx_old
      · exact coordLe_refl x.coord
      · cases hwm : s.wm with
        | none =>
          have hempty := (hnone hwm).1
          rw [hempty] at hx_old
          cases hx_old
        | some w0 =>
          rw [hwm] at hadv
          exact Or.inl (match (hsome w0 hwm).2 x hx_old with
            | Or.inl hlt => coordLt_trans hlt hadv
            | Or.inr heq => heq ▸ hadv)
    · intro x hx
      rcases hprune x hx with rfl | hx_rec
      · exact List.mem_cons_self
      · exact List.mem_cons_of_mem e (hrec x hx_rec)
    · -- Prove NO previously emitted entry shares `e.coord`!
      have hfresh : ∀ old ∈ s.allEmitted, old.coord ≠ e.coord := by
        intro old hold heq
        cases hwm : s.wm with
        | none =>
          have hempty := (hnone hwm).1
          rw [hempty] at hold
          cases hold
        | some w0 =>
          rw [hwm] at hadv
          have hle := (hsome w0 hwm).2 old hold
          rw [heq] at hle
          exact not_coordLt_of_coordLe hle hadv
      intro e1 h1 e2 h2 hceq
      rcases List.mem_cons.mp h1 with rfl | h1_old <;>
        rcases List.mem_cons.mp h2 with rfl | h2_old
      · exact ⟨rfl, rfl⟩
      · exact absurd hceq.symm (hfresh e2 h2_old)
      · exact absurd hceq (hfresh e1 h1_old)
      · exact hnoeq e1 h1_old e2 h2_old hceq

/-- **Capstone Theorem (`kms_multi_step_no_double_sign`):**
    Across ANY sequence of signings, idempotent retries, cache prunings, failed disk writes,
    and process restarts, `pd kms-signer` can NEVER emit two conflicting payloads or signatures
    for the same `(height, round, voteType)`. -/
theorem kms_multi_step_no_double_sign {s : KmsState} (hreach : KmsReachable kmsInit s) :
    NoEquivocation s.allEmitted := by
  suffices KmsInv s from this.2.2.2
  induction hreach with
  | refl => exact kms_init_inv
  | step _ hstep ih => exact kms_step_preserves_inv ih hstep

/-! ### Part B: `custody_daemon.rs` Anti-Equivocation Ledger & `67-of-100` Quorum Safety -/

/-- State of one isolated `pd custody-node` withdrawal anti-equivocation ledger. -/
structure CustodyLedgerState where
  persisted : List (Nat × Nat)
  allEmitted : List (Nat × Nat)

def LedgerNoEquiv (entries : List (Nat × Nat)) : Prop :=
  ∀ p1 ∈ entries, ∀ p2 ∈ entries, p1.1 = p2.1 → p1.2 = p2.2

def CustodyLedgerInv (s : CustodyLedgerState) : Prop :=
  (∀ p ∈ s.persisted, p ∈ s.allEmitted) ∧
  (∀ p ∈ s.allEmitted, p ∈ s.persisted) ∧
  LedgerNoEquiv s.allEmitted

def custodyInit : CustodyLedgerState := { persisted := [], allEmitted := [] }

inductive CustodySignerStep : CustodyLedgerState → CustodyLedgerState → Prop where
  | retryExisting (s : CustodyLedgerState) (wid digest : Nat)
      (hmem : (wid, digest) ∈ s.persisted) :
      CustodySignerStep s s
  | signFresh (s : CustodyLedgerState) (wid digest : Nat)
      (hfresh : ∀ p ∈ s.persisted, p.1 ≠ wid) :
      CustodySignerStep s { persisted := (wid, digest) :: s.persisted,
                            allEmitted := (wid, digest) :: s.allEmitted }
  | persistRollback (s : CustodyLedgerState) :
      CustodySignerStep s s
  | restartFromLedger (s : CustodyLedgerState) :
      CustodySignerStep s s

inductive CustodySignerReachable : CustodyLedgerState → CustodyLedgerState → Prop where
  | refl (s : CustodyLedgerState) : CustodySignerReachable s s
  | step {s1 s2 s3 : CustodyLedgerState}
      (h12 : CustodySignerReachable s1 s2) (h23 : CustodySignerStep s2 s3) :
      CustodySignerReachable s1 s3

/-- **Capstone Theorem (`custody_signer_no_equivocation`):**
    Across ANY sequence of partial signings, idempotent retries, atomic-write rollbacks, and
    restarts, an isolated `pd custody-node` never emits two distinct withdrawal digests for the
    same `withdrawal_id`. -/
theorem custody_signer_no_equivocation {s : CustodyLedgerState}
    (hreach : CustodySignerReachable custodyInit s) :
    LedgerNoEquiv s.allEmitted := by
  suffices CustodyLedgerInv s from this.2.2
  induction hreach with
  | refl =>
    exact ⟨fun _ h => h, fun _ h => h, fun _ h => by cases h⟩
  | step _ hstep ih =>
    obtain ⟨hsub1, hsub2, hnoeq⟩ := ih
    cases hstep with
    | retryExisting _ _ _ => exact ⟨hsub1, hsub2, hnoeq⟩
    | persistRollback => exact ⟨hsub1, hsub2, hnoeq⟩
    | restartFromLedger => exact ⟨hsub1, hsub2, hnoeq⟩
    | signFresh wid digest hfresh =>
      refine ⟨?_, ?_, ?_⟩
      · intro p hp
        rcases List.mem_cons.mp hp with rfl | hp'
        · exact List.mem_cons_self
        · exact List.mem_cons_of_mem _ (hsub1 p hp')
      · intro p hp
        rcases List.mem_cons.mp hp with rfl | hp'
        · exact List.mem_cons_self
        · exact List.mem_cons_of_mem _ (hsub2 p hp')
      · intro p1 h1 p2 h2 heq
        rcases List.mem_cons.mp h1 with rfl | h1' <;>
          rcases List.mem_cons.mp h2 with rfl | h2'
        · rfl
        · exact absurd heq.symm (hfresh p2 (hsub2 p2 h2'))
        · exact absurd heq (hfresh p1 (hsub2 p1 h1'))
        · exact hnoeq p1 h1' p2 h2' heq

/-- Number of operators in `Fin n` satisfying predicate `p`. -/
def countTrue {n : Nat} (p : Fin n → Bool) : Nat :=
  ((List.finRange n).map (fun i => if p i then 1 else 0)).sum

private theorem countTrue_add_eq {n : Nat} (a b : Fin n → Bool) :
    countTrue a + countTrue b =
      countTrue (fun i => a i || b i) + countTrue (fun i => a i && b i) := by
  unfold countTrue
  have aux : ∀ (l : List (Fin n)),
      (l.map (fun i => if a i then 1 else 0)).sum +
      (l.map (fun i => if b i then 1 else 0)).sum =
      (l.map (fun i => if (a i || b i) then 1 else 0)).sum +
      (l.map (fun i => if (a i && b i) then 1 else 0)).sum := by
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

private theorem countTrue_le_n {n : Nat} (p : Fin n → Bool) : countTrue p ≤ n := by
  unfold countTrue
  have aux : ∀ (l : List (Fin n)), (l.map (fun i => if p i then 1 else 0)).sum ≤ l.length := by
    intro l
    induction l with
    | nil => simp
    | cons i is ih =>
      simp only [List.map_cons, List.sum_cons, List.length_cons]
      cases p i <;> simp <;> omega
  simpa using aux (List.finRange n)

/-- **Theorem (`custody_quorum_intersection`):**
    Any two verified operator quorums of size `≥ t` inside a pinned `n`-operator manifest
    overlap in at least `2*t - n` operators (`overlap + n ≥ 2*t`). -/
theorem custody_quorum_intersection {n t : Nat} {q1 q2 : Fin n → Bool}
    (h1 : countTrue q1 ≥ t) (h2 : countTrue q2 ≥ t) :
    countTrue (fun i => q1 i && q2 i) + n ≥ 2 * t := by
  have hie := countTrue_add_eq q1 q2
  have hbound := countTrue_le_n (fun i => q1 i || q2 i)
  omega

/-- **Capstone Theorem (`custody_67_of_100_safety`):**
    For the deployed `67-of-100` pinned custody manifest, any two verified quorums overlap in
    at least `34` distinct operators. With `≤ 33` Byzantine operators, at least one honest
    operator belongs to both quorums and blocks conflicting digests via its anti-equivocation
    withdrawal ledger! -/
theorem custody_67_of_100_safety {q1 q2 : Fin 100 → Bool}
    (h1 : countTrue q1 ≥ 67) (h2 : countTrue q2 ≥ 67) :
    countTrue (fun i => q1 i && q2 i) ≥ 34 := by
  have h := custody_quorum_intersection h1 h2
  omega

end PenumbraV2.KmsCustody
