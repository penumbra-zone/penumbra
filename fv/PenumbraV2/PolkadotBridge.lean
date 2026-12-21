import PenumbraV2.KmsCustody

namespace PenumbraV2.PolkadotBridge

open PenumbraV2.KmsCustody (countTrue custody_quorum_intersection)

/-- Strict Polkadot BEEFY supermajority threshold matching `beefy.rs:197`. -/
def beefyQuorum (n : Nat) : Nat := (2 * n) / 3 + 1

/-- **Theorem (`beefy_quorum_intersection_gt_one_third`):**
    Any two BEEFY quorums (`>= floor(2n/3) + 1`) over `n` authorities intersect in
    strictly more than `n / 3` authorities (`3 * overlap > n`). -/
theorem beefy_quorum_intersection_gt_one_third {n : Nat} {q1 q2 : Fin n → Bool}
    (h1 : countTrue q1 ≥ beefyQuorum n) (h2 : countTrue q2 ≥ beefyQuorum n) :
    3 * countTrue (fun i => q1 i && q2 i) > n := by
  have hi := custody_quorum_intersection h1 h2
  unfold beefyQuorum at hi
  omega

/-- **Capstone Theorem (`beefy_accountable_safety`):**
    If two valid `> 2/3` BEEFY commitments at the same `(relayBlock, setId)` certify
    distinct MMR roots `r1 ≠ r2`, then strictly `> n / 3` authorities provably signed both. -/
theorem beefy_accountable_safety {n : Nat} {relayBlock setId : Nat}
    {signed : Nat → Nat → Fin n → Nat → Bool}
    {r1 r2 : Nat} (_hne : r1 ≠ r2)
    (hq1 : countTrue (fun i => signed relayBlock setId i r1) ≥ beefyQuorum n)
    (hq2 : countTrue (fun i => signed relayBlock setId i r2) ≥ beefyQuorum n) :
    3 * countTrue (fun i => signed relayBlock setId i r1 && signed relayBlock setId i r2) > n :=
  beefy_quorum_intersection_gt_one_third hq1 hq2

/-- Authority set summary (`id`, `len`). -/
structure AuthoritySet where
  id : Nat
  len : Nat

/-- Abstract state of `penumbra-ibc-client-polkadot`. -/
structure PolkadotClientModel where
  latestRelayBlock : Nat
  currentSet : AuthoritySet
  nextSet : Option AuthoritySet
  frozen : Bool

/-- State invariant enforced by our hardened `verify_update_inner` & `apply_update`:
    active authority set is non-empty, and any queued `nextSet` has strictly consecutive
    ID `currentSet.id + 1` and non-zero size. -/
def PolkadotClientInv (s : PolkadotClientModel) : Prop :=
  s.currentSet.len > 0 ∧
  (∀ nxt, s.nextSet = some nxt → nxt.id = s.currentSet.id + 1 ∧ nxt.len > 0)

/-- Transition relation for `penumbra-ibc-client-polkadot`. -/
inductive PolkadotStep : PolkadotClientModel → PolkadotClientModel → Prop where
  | updateSameSet (s : PolkadotClientModel) (newBlock : Nat) (nextAfter : AuthoritySet)
      (hnotFrozen : s.frozen = false)
      (hadv : newBlock > s.latestRelayBlock)
      (hnextId : nextAfter.id = s.currentSet.id + 1)
      (hnextLen : nextAfter.len > 0) :
      PolkadotStep s { latestRelayBlock := newBlock,
                       currentSet := s.currentSet,
                       nextSet := some nextAfter,
                       frozen := false }
  | updateRotateSet (s : PolkadotClientModel) (newBlock : Nat)
      (queued nextAfter : AuthoritySet)
      (hnotFrozen : s.frozen = false)
      (hadv : newBlock > s.latestRelayBlock)
      (hqueued : s.nextSet = some queued)
      (hnextId : nextAfter.id = queued.id + 1)
      (hnextLen : nextAfter.len > 0) :
      PolkadotStep s { latestRelayBlock := newBlock,
                       currentSet := queued,
                       nextSet := some nextAfter,
                       frozen := false }
  | freeze (s : PolkadotClientModel) :
      PolkadotStep s { s with frozen := true }

/-- **Theorem (`polkadot_step_preserves_inv`):**
    Every valid BEEFY update or misbehaviour freeze preserves `PolkadotClientInv` and
    monotonically non-decreasing `latestRelayBlock`. -/
theorem polkadot_step_preserves_inv {s s' : PolkadotClientModel}
    (hinv : PolkadotClientInv s) (hstep : PolkadotStep s s') :
    PolkadotClientInv s' ∧ s'.latestRelayBlock ≥ s.latestRelayBlock := by
  obtain ⟨hcurPos, hnextInv⟩ := hinv
  cases hstep with
  | updateSameSet newBlock nextAfter _ hadv hnextId hnextLen =>
    refine ⟨⟨hcurPos, ?_⟩, Nat.le_of_lt hadv⟩
    intro nxt h
    cases h
    exact ⟨hnextId, hnextLen⟩
  | updateRotateSet newBlock queued nextAfter _ hadv hqueued hnextId hnextLen =>
    have hqLen : queued.len > 0 := (hnextInv queued hqueued).2
    refine ⟨⟨hqLen, ?_⟩, Nat.le_of_lt hadv⟩
    intro nxt h
    cases h
    exact ⟨hnextId, hnextLen⟩
  | freeze =>
    exact ⟨⟨hcurPos, hnextInv⟩, Nat.le_refl _⟩

/-- **Theorem (`polkadot_frozen_is_absorbing`):**
    Once frozen by conflicting BEEFY commitments, no step can unfreeze or advance the client. -/
theorem polkadot_frozen_is_absorbing {s s' : PolkadotClientModel}
    (hfrozen : s.frozen = true) (hstep : PolkadotStep s s') :
    s'.frozen = true ∧ s'.latestRelayBlock = s.latestRelayBlock := by
  cases hstep with
  | updateSameSet _ _ hnf => exact absurd (hfrozen.symm.trans hnf) (by decide)
  | updateRotateSet _ _ _ hnf => exact absurd (hfrozen.symm.trans hnf) (by decide)
  | freeze => exact ⟨rfl, rfl⟩

/-- Outcome of resolving a key inside a Substrate `LayoutV0`/`LayoutV1` Blake2-256 trie. -/
inductive TrieOutcome where
  | absent
  | inline (val : Nat)
  | hashed (digest : Nat)

/-- Mirror of `verify_trie_membership` (`crates/util/ibc-client-polkadot/src/trie.rs`). -/
def verifyTrieMembership (hashFn : Nat → Nat) (out : TrieOutcome) (expected : Nat) : Prop :=
  match out with
  | .absent => False
  | .inline v => v = expected
  | .hashed h => h = hashFn expected

/-- Mirror of `verify_trie_non_membership` (`crates/util/ibc-client-polkadot/src/trie.rs`). -/
def verifyTrieNonMembership (out : TrieOutcome) : Prop :=
  out = .absent

/-- **Theorem (`substrate_trie_membership_unique`):**
    Under a collision-resistant / injective Blake2-256 hash, a resolved trie outcome (whether
    `LayoutV0` inline or `LayoutV1` hashed) matches at most one value. -/
theorem substrate_trie_membership_unique {hashFn : Nat → Nat}
    (hinj : ∀ a b, hashFn a = hashFn b → a = b)
    {out : TrieOutcome} {v1 v2 : Nat}
    (h1 : verifyTrieMembership hashFn out v1)
    (h2 : verifyTrieMembership hashFn out v2) :
    v1 = v2 := by
  cases out with
  | absent => exact False.elim h1
  | inline v => exact h1.symm.trans h2
  | hashed h => exact hinj v1 v2 (h1.symm.trans h2)

/-- **Theorem (`substrate_trie_inclusion_excludes_non_membership`):**
    A key cannot simultaneously pass both membership and non-membership verification. -/
theorem substrate_trie_inclusion_excludes_non_membership {hashFn : Nat → Nat}
    {out : TrieOutcome} {v : Nat}
    (hmem : verifyTrieMembership hashFn out v)
    (hnon : verifyTrieNonMembership out) : False := by
  rw [hnon] at hmem
  exact hmem

/-- **Capstone Theorem (`polkadot_two_hop_binding`):**
    Under injective parachain-head binding (`headCommit`) and Blake2-256 trie binding (`trieCommit`),
    a fixed finalized BEEFY `parachain_heads_root` and `(paraId, key)` uniquely determine the
    verified Asset Hub storage value (`v1 = v2`). -/
theorem polkadot_two_hop_binding
    {headCommit : Nat → Nat → Nat}
    {trieCommit : Nat → Nat → TrieOutcome}
    {blake2 : Nat → Nat}
    (hhead_inj : ∀ r h1 h2, headCommit r h1 = headCommit r h2 → h1 = h2)
    (hblake_inj : ∀ a b, blake2 a = blake2 b → a = b)
    {headsRoot stateRoot1 stateRoot2 key v1 v2 : Nat}
    (hp1 : headCommit headsRoot stateRoot1 = headCommit headsRoot stateRoot2)
    (hm1 : verifyTrieMembership blake2 (trieCommit stateRoot1 key) v1)
    (hm2 : verifyTrieMembership blake2 (trieCommit stateRoot2 key) v2) :
    v1 = v2 := by
  have hsr : stateRoot1 = stateRoot2 := hhead_inj headsRoot stateRoot1 stateRoot2 hp1
  rw [hsr] at hm1
  exact substrate_trie_membership_unique hblake_inj hm1 hm2

end PenumbraV2.PolkadotBridge
