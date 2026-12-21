//! Binary-field BLAKE3 state commitment tree (`pq-tct`), Tachyon epoch-bounded nullifier
//! accumulator, and prunable DEX `BatchSwapOutputData` accumulator.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::keys::{blake3_hash, AssetId, Hash32, NoteCommitment, Nullifier};

/// Fixed depth of the `penumbra-2` state commitment tree (2^24 = 16.7M notes per tree).
pub const TREE_DEPTH: usize = 24;

/// Maximum leaf capacity of `PqStateTree` (`2^TREE_DEPTH`).
pub const MAX_TREE_LEAVES: u64 = 1u64 << TREE_DEPTH;

#[inline]
fn hash_pair(left: &Hash32, right: &Hash32) -> Hash32 {
    // v2: Vision-4 MMO compression, recomputed in-circuit
    crate::vision::compress_bytes(left, right)
}

fn empty_hashes() -> [Hash32; TREE_DEPTH + 1] {
    let mut h = [[0u8; 32]; TREE_DEPTH + 1];
    h[0] = crate::vision::digest_to_bytes(crate::tx_circuit::empty_leaf());
    for lvl in 1..=TREE_DEPTH {
        h[lvl] = hash_pair(&h[lvl - 1], &h[lvl - 1]);
    }
    h
}

/// Merkle authentication path for a note in `PqStateTree`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerklePath {
    pub position: u64,
    pub siblings: Vec<Hash32>,
}

impl MerklePath {
    pub fn verify(&self, leaf: &Hash32, expected_root: &Hash32) -> bool {
        if self.siblings.len() != TREE_DEPTH || self.position >= MAX_TREE_LEAVES {
            return false;
        }
        let mut cur = *leaf;
        let mut idx = self.position;
        for sib in &self.siblings {
            cur = if idx & 1 == 0 {
                hash_pair(&cur, sib)
            } else {
                hash_pair(sib, &cur)
            };
            idx >>= 1;
        }
        &cur == expected_root
    }
}

/// Sparse append-only 24-level BLAKE3 Merkle tree (`pq-tct`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqStateTree {
    leaves: Vec<NoteCommitment>,
    zeros: [Hash32; TREE_DEPTH + 1],
    /// Level -> (node_index -> hash) sparse cache for O(depth) inserts & witnesses.
    nodes: Vec<BTreeMap<u64, Hash32>>,
}

impl Default for PqStateTree {
    fn default() -> Self {
        Self::new()
    }
}

impl PqStateTree {
    pub fn new() -> Self {
        Self {
            leaves: Vec::new(),
            zeros: empty_hashes(),
            nodes: (0..=TREE_DEPTH).map(|_| BTreeMap::new()).collect(),
        }
    }

    pub fn len(&self) -> u64 {
        self.leaves.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.leaves.is_empty()
    }

    pub fn root(&self) -> Hash32 {
        self.nodes[TREE_DEPTH]
            .get(&0)
            .copied()
            .unwrap_or(self.zeros[TREE_DEPTH])
    }

    pub fn try_insert(&mut self, cm: NoteCommitment) -> Option<u64> {
        let pos = self.leaves.len() as u64;
        if pos >= MAX_TREE_LEAVES {
            return None;
        }
        self.leaves.push(cm);
        let mut idx = pos;
        let mut cur = cm;
        self.nodes[0].insert(idx, cur);
        for lvl in 0..TREE_DEPTH {
            let sib_idx = idx ^ 1;
            let sib = self.nodes[lvl]
                .get(&sib_idx)
                .copied()
                .unwrap_or(self.zeros[lvl]);
            cur = if idx & 1 == 0 {
                hash_pair(&cur, &sib)
            } else {
                hash_pair(&sib, &cur)
            };
            idx >>= 1;
            self.nodes[lvl + 1].insert(idx, cur);
        }
        Some(pos)
    }

    pub fn insert(&mut self, cm: NoteCommitment) -> u64 {
        self.try_insert(cm).expect("PqStateTree capacity (2^24) exceeded")
    }

    /// Append a leaf to `self.leaves` and `self.nodes[0]` without recomputing upper levels.
    /// Call [`Self::recompute_range`] once after pushing a block's leaves to hash only unique
    /// dirty parents (and parallelize across cores).
    pub fn push_leaf_deferred(&mut self, cm: NoteCommitment) -> Option<u64> {
        let pos = self.leaves.len() as u64;
        if pos >= MAX_TREE_LEAVES {
            return None;
        }
        self.leaves.push(cm);
        self.nodes[0].insert(pos, cm);
        Some(pos)
    }

    /// Recompute only the unique dirty internal nodes covering leaf indices `[start_pos, len - 1]`.
    pub fn recompute_range(&mut self, start_pos: u64) {
        let len = self.leaves.len() as u64;
        if start_pos >= len {
            return;
        }
        let end_pos = len - 1;
        for lvl in 0..TREE_DEPTH {
            let p_start = start_pos >> (lvl + 1);
            let p_end = end_pos >> (lvl + 1);
            let count = (p_end - p_start + 1) as usize;
            let mut pairs: Vec<(u64, Hash32, Hash32)> = Vec::with_capacity(count);
            for p in p_start..=p_end {
                let left = self.nodes[lvl]
                    .get(&(p * 2))
                    .copied()
                    .unwrap_or(self.zeros[lvl]);
                let right = self.nodes[lvl]
                    .get(&(p * 2 + 1))
                    .copied()
                    .unwrap_or(self.zeros[lvl]);
                pairs.push((p, left, right));
            }
            let hashed: Vec<(u64, Hash32)> = {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if pairs.len() >= 16 {
                        let n_workers = std::thread::available_parallelism()
                            .map(|n| n.get())
                            .unwrap_or(4)
                            .min(pairs.len() / 4)
                            .max(1);
                        if n_workers > 1 {
                            let chunk_size = (pairs.len() + n_workers - 1) / n_workers;
                            let mut out = Vec::with_capacity(pairs.len());
                            std::thread::scope(|s| {
                                let handles: Vec<_> = pairs
                                    .chunks(chunk_size)
                                    .map(|chunk| {
                                        s.spawn(move || {
                                            chunk
                                                .iter()
                                                .map(|&(p, l, r)| (p, hash_pair(&l, &r)))
                                                .collect::<Vec<_>>()
                                        })
                                    })
                                    .collect();
                                for h in handles {
                                    out.extend(h.join().expect("PqStateTree hash worker panicked"));
                                }
                            });
                            out
                        } else {
                            pairs.iter().map(|&(p, l, r)| (p, hash_pair(&l, &r))).collect()
                        }
                    } else {
                        pairs.iter().map(|&(p, l, r)| (p, hash_pair(&l, &r))).collect()
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    pairs.iter().map(|&(p, l, r)| (p, hash_pair(&l, &r))).collect()
                }
            };
            for (p, h) in hashed {
                self.nodes[lvl + 1].insert(p, h);
            }
        }
    }

    /// Insert a batch of leaf commitments, hashing each dirty internal node only once.
    /// Returns the position of the first inserted leaf, or `None` if capacity would be exceeded.
    pub fn try_insert_batch(&mut self, cms: &[NoteCommitment]) -> Option<u64> {
        if (self.leaves.len() as u64)
            .checked_add(cms.len() as u64)
            .map_or(true, |n| n > MAX_TREE_LEAVES)
        {
            return None;
        }
        let first_pos = self.leaves.len() as u64;
        for &cm in cms {
            self.push_leaf_deferred(cm)?;
        }
        self.recompute_range(first_pos);
        Some(first_pos)
    }

    pub fn witness(&self, pos: u64) -> Option<MerklePath> {
        if pos >= self.leaves.len() as u64 {
            return None;
        }
        let mut siblings = Vec::with_capacity(TREE_DEPTH);
        let mut idx = pos;
        for lvl in 0..TREE_DEPTH {
            let sib_idx = idx ^ 1;
            let sib = self.nodes[lvl]
                .get(&sib_idx)
                .copied()
                .unwrap_or(self.zeros[lvl]);
            siblings.push(sib);
            idx >>= 1;
        }
        Some(MerklePath {
            position: pos,
            siblings,
        })
    }
}

/// Tachyon-style epoch-bounded nullifier accumulator:
/// - Hot validator state keeps ONLY the active epoch's nullifiers + a 32-byte rolling
///   accumulator root committing all pruned historical epochs!
/// - At `seal_epoch()`, raw nullifiers from the finished epoch are sorted, folded into a
///   compact epoch root, chained into `historical_accumulator_root`, and PRUNED from RAM.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TachyonNullifierAccumulator {
    pub current_epoch: u64,
    active_nullifiers: BTreeSet<Nullifier>,
    /// Rolling 32-byte anchor chain over all pruned epoch nullifier roots.
    pub historical_accumulator_root: Hash32,
    pub total_pruned_nullifiers: u64,
    pub sealed_epoch_roots: Vec<(u64, Hash32, u64)>,
}

impl TachyonNullifierAccumulator {
    pub fn new() -> Self {
        Self {
            current_epoch: 0,
            active_nullifiers: BTreeSet::new(),
            historical_accumulator_root: blake3_hash(b"penumbra2-nf-genesis", &[]),
            total_pruned_nullifiers: 0,
            sealed_epoch_roots: Vec::new(),
        }
    }

    pub fn active_len(&self) -> usize {
        self.active_nullifiers.len()
    }

    pub fn contains_active(&self, nf: &Nullifier) -> bool {
        self.active_nullifiers.contains(nf)
    }

    pub fn insert(&mut self, nf: Nullifier) -> bool {
        self.active_nullifiers.insert(nf)
    }

    /// Seal the active epoch: compute the sorted Merkle root over its nullifiers, chain it into
    /// `historical_accumulator_root`, and PRUNE the active nullifier table!
    /// Returns `(sealed_epoch, epoch_nf_root, pruned_count, sorted_nullifiers_for_zoda_da)`.
    pub fn seal_and_prune_epoch(&mut self) -> (u64, Hash32, u64, Vec<Nullifier>) {
        let sorted: Vec<Nullifier> = std::mem::take(&mut self.active_nullifiers)
            .into_iter()
            .collect();
        let count = sorted.len() as u64;
        let epoch_root = merkle_root_slice(&sorted, b"penumbra2-nf-epoch-empty");

        let mut chain = Vec::with_capacity(72);
        chain.extend_from_slice(&self.historical_accumulator_root);
        chain.extend_from_slice(&self.current_epoch.to_le_bytes());
        chain.extend_from_slice(&epoch_root);
        self.historical_accumulator_root = blake3_hash(b"penumbra2-nf-anchor-chain", &chain);

        let sealed_epoch = self.current_epoch;
        self.total_pruned_nullifiers += count;
        self.sealed_epoch_roots.push((sealed_epoch, epoch_root, count));
        self.current_epoch += 1;
        (sealed_epoch, epoch_root, count, sorted)
    }
}

/// Compact DEX batch swap clearing output committed into the prunable `BatchSwapOutputAccumulator`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchSwapOutputData {
    pub height: u64,
    pub asset_1: AssetId,
    pub asset_2: AssetId,
    pub delta_1: u64,
    pub delta_2: u64,
    pub lambda_1: u64,
    pub lambda_2: u64,
}

impl BatchSwapOutputData {
    pub fn digest(&self) -> Hash32 {
        let mut buf = Vec::with_capacity(104);
        buf.extend_from_slice(&self.height.to_le_bytes());
        buf.extend_from_slice(&self.asset_1);
        buf.extend_from_slice(&self.asset_2);
        buf.extend_from_slice(&self.delta_1.to_le_bytes());
        buf.extend_from_slice(&self.delta_2.to_le_bytes());
        buf.extend_from_slice(&self.lambda_1.to_le_bytes());
        buf.extend_from_slice(&self.lambda_2.to_le_bytes());
        blake3_hash(b"penumbra2-bsod", &buf)
    }
}

/// Prunable accumulator over historical DEX `BatchSwapOutputData` records.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BatchSwapOutputAccumulator {
    tree: PqStateTree,
    pub pruned_records: u64,
}

impl BatchSwapOutputAccumulator {
    pub fn new() -> Self {
        Self {
            tree: PqStateTree::new(),
            pruned_records: 0,
        }
    }

    pub fn record(&mut self, bsod: &BatchSwapOutputData) -> u64 {
        self.tree.insert(bsod.digest())
    }

    pub fn root(&self) -> Hash32 {
        self.tree.root()
    }

    pub fn witness(&self, pos: u64) -> Option<MerklePath> {
        self.tree.witness(pos)
    }

    pub fn len(&self) -> u64 {
        self.tree.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tree.len() == 0
    }
}

/// Compute a second-preimage-resistant Merkle root over `items`.
///
/// Unlike Bitcoin's CVE-2012-2459 odd-leaf duplication (where `[A, B, C]` and `[A, B, C, C]`
/// collide), an odd trailing node is promoted directly to the next level and the exact item
/// count is committed into the final domain-separated root.
pub fn merkle_root_slice(items: &[Hash32], empty_domain: &[u8]) -> Hash32 {
    if items.is_empty() {
        return blake3_hash(empty_domain, &[]);
    }
    let mut layer = items.to_vec();
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        for pair in layer.chunks(2) {
            if pair.len() == 2 {
                next.push(hash_pair(&pair[0], &pair[1]));
            } else {
                next.push(pair[0]);
            }
        }
        layer = next;
    }
    let mut final_buf = [0u8; 40];
    final_buf[..8].copy_from_slice(&(items.len() as u64).to_le_bytes());
    final_buf[8..40].copy_from_slice(&layer[0]);
    blake3_hash(b"penumbra2-merkle-root-v2", &final_buf)
}

/// Exact-length inclusion proof against `merkle_root_slice` (matches odd-node promotion bit-for-bit).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortedEpochInclusionProof {
    pub index: u64,
    pub leaf: Nullifier,
    /// `(sibling_hash, sibling_is_right)` for each level where a sibling existed (odd promoted nodes have no step).
    pub steps: Vec<(Hash32, bool)>,
}

/// Tachyon cross-epoch non-membership proof proving `target_nf` is strictly ABSENT from a pruned
/// epoch's sorted nullifier Merkle tree committed by `(epoch_root, count)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortedEpochNonMembershipProof {
    EmptyEpoch,
    BelowMin {
        min_proof: SortedEpochInclusionProof,
    },
    AboveMax {
        max_proof: SortedEpochInclusionProof,
    },
    BetweenAdjacent {
        left_proof: SortedEpochInclusionProof,
        right_proof: SortedEpochInclusionProof,
    },
}

/// Generate a sorted-epoch inclusion proof for `sorted[index]` matching `merkle_root_slice`.
pub fn prove_sorted_inclusion(sorted: &[Hash32], index: usize) -> Option<SortedEpochInclusionProof> {
    if index >= sorted.len() {
        return None;
    }
    let leaf = sorted[index];
    let mut layer = sorted.to_vec();
    let mut idx = index;
    let mut steps = Vec::new();
    while layer.len() > 1 {
        if idx & 1 == 0 {
            if idx + 1 < layer.len() {
                steps.push((layer[idx + 1], true));
            }
        } else {
            steps.push((layer[idx - 1], false));
        }
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        for pair in layer.chunks(2) {
            if pair.len() == 2 {
                next.push(hash_pair(&pair[0], &pair[1]));
            } else {
                next.push(pair[0]);
            }
        }
        layer = next;
        idx >>= 1;
    }
    Some(SortedEpochInclusionProof {
        index: index as u64,
        leaf,
        steps,
    })
}

/// Verify a `SortedEpochInclusionProof` against `(epoch_root, count)` in O(log count) time.
pub fn verify_sorted_inclusion(
    epoch_root: &Hash32,
    count: u64,
    proof: &SortedEpochInclusionProof,
) -> bool {
    if count == 0 || proof.index >= count {
        return false;
    }
    let mut cur = proof.leaf;
    let mut idx = proof.index;
    let mut len = count;
    let mut step_iter = proof.steps.iter();
    while len > 1 {
        if idx & 1 == 0 {
            if idx + 1 < len {
                let Some(&(sib, sib_is_right)) = step_iter.next() else {
                    return false;
                };
                if !sib_is_right {
                    return false;
                }
                cur = hash_pair(&cur, &sib);
            }
        } else {
            let Some(&(sib, sib_is_right)) = step_iter.next() else {
                return false;
            };
            if sib_is_right {
                return false;
            }
            cur = hash_pair(&sib, &cur);
        }
        len = len.div_ceil(2);
        idx >>= 1;
    }
    if step_iter.next().is_some() {
        return false;
    }
    let mut final_buf = [0u8; 40];
    final_buf[..8].copy_from_slice(&count.to_le_bytes());
    final_buf[8..40].copy_from_slice(&cur);
    &blake3_hash(b"penumbra2-merkle-root-v2", &final_buf) == epoch_root
}

/// Construct a Tachyon non-membership proof for `target_nf` given a sealed epoch's sorted nullifiers.
/// Returns `None` if `target_nf` IS present in `sorted` (impossible to forge non-membership!).
pub fn prove_epoch_non_membership(
    sorted: &[Nullifier],
    target_nf: &Nullifier,
) -> Option<SortedEpochNonMembershipProof> {
    if sorted.is_empty() {
        return Some(SortedEpochNonMembershipProof::EmptyEpoch);
    }
    match sorted.binary_search(target_nf) {
        Ok(_) => None, // Already spent in this pruned epoch!
        Err(0) => Some(SortedEpochNonMembershipProof::BelowMin {
            min_proof: prove_sorted_inclusion(sorted, 0)?,
        }),
        Err(pos) if pos == sorted.len() => Some(SortedEpochNonMembershipProof::AboveMax {
            max_proof: prove_sorted_inclusion(sorted, sorted.len() - 1)?,
        }),
        Err(pos) => Some(SortedEpochNonMembershipProof::BetweenAdjacent {
            left_proof: prove_sorted_inclusion(sorted, pos - 1)?,
            right_proof: prove_sorted_inclusion(sorted, pos)?,
        }),
    }
}

/// Verify in O(log count) using ONLY the 32-byte pruned `epoch_root` that `target_nf` was NOT spent.
pub fn verify_epoch_non_membership(
    epoch_root: &Hash32,
    count: u64,
    target_nf: &Nullifier,
    proof: &SortedEpochNonMembershipProof,
) -> bool {
    match proof {
        SortedEpochNonMembershipProof::EmptyEpoch => {
            count == 0 && epoch_root == &blake3_hash(b"penumbra2-nf-epoch-empty", &[])
        }
        SortedEpochNonMembershipProof::BelowMin { min_proof } => {
            min_proof.index == 0
                && target_nf < &min_proof.leaf
                && verify_sorted_inclusion(epoch_root, count, min_proof)
        }
        SortedEpochNonMembershipProof::AboveMax { max_proof } => {
            count > 0
                && max_proof.index == count - 1
                && target_nf > &max_proof.leaf
                && verify_sorted_inclusion(epoch_root, count, max_proof)
        }
        SortedEpochNonMembershipProof::BetweenAdjacent {
            left_proof,
            right_proof,
        } => {
            left_proof.index.checked_add(1) == Some(right_proof.index)
                && &left_proof.leaf < target_nf
                && target_nf < &right_proof.leaf
                && verify_sorted_inclusion(epoch_root, count, left_proof)
                && verify_sorted_inclusion(epoch_root, count, right_proof)
        }
    }
}

#[cfg(test)]
mod non_membership_tests {
    use super::*;

    #[test]
    fn test_tachyon_cross_epoch_non_membership_rejects_spent_accepts_unspent() {
        let mut acc = TachyonNullifierAccumulator::new();
        let nf_a = [0x10u8; 32];
        let nf_b = [0x50u8; 32];
        let nf_c = [0x90u8; 32];
        acc.insert(nf_c);
        acc.insert(nf_a);
        acc.insert(nf_b);

        let (_ep, root, count, sorted) = acc.seal_and_prune_epoch();
        assert_eq!(acc.active_len(), 0);
        assert_eq!(count, 3);

        // Unspent below min, between adjacent, and above max ALL verify against the 32 B root!
        for unspent in [[0x05u8; 32], [0x30u8; 32], [0x70u8; 32], [0xFFu8; 32]] {
            let proof = prove_epoch_non_membership(&sorted, &unspent).expect("unspent proof");
            assert!(verify_epoch_non_membership(&root, count, &unspent, &proof));
        }

        // Spent nullifier CANNOT prove non-membership!
        assert!(prove_epoch_non_membership(&sorted, &nf_b).is_none());

        // Forged non-membership proof (passing adjacent leaves around nf_b for nf_b) MUST fail!
        let fake = SortedEpochNonMembershipProof::BetweenAdjacent {
            left_proof: prove_sorted_inclusion(&sorted, 0).expect("left"),
            right_proof: prove_sorted_inclusion(&sorted, 2).expect("right"),
        };
        assert!(!verify_epoch_non_membership(&root, count, &nf_b, &fake));
    }
}
