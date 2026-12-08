//! Binary-field BLAKE3 state commitment tree (`pq-tct`), Tachyon epoch-bounded nullifier
//! accumulator, and prunable DEX `BatchSwapOutputData` accumulator.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::keys::{blake3_hash, AssetId, Hash32, NoteCommitment, Nullifier};

/// Fixed depth of the `penumbra-2` state commitment tree (2^24 = 16.7M notes per tree).
pub const TREE_DEPTH: usize = 24;

/// Maximum leaf capacity of `PqStateTree` (`2^TREE_DEPTH`).
pub const MAX_TREE_LEAVES: u64 = 1u64 << TREE_DEPTH;

#[inline]
fn hash_pair(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left);
    buf[32..].copy_from_slice(right);
    blake3_hash(b"penumbra2-merkle-node", &buf)
}

fn empty_hashes() -> [Hash32; TREE_DEPTH + 1] {
    let mut h = [[0u8; 32]; TREE_DEPTH + 1];
    h[0] = blake3_hash(b"penumbra2-empty-leaf", &[]);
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
    active_nullifiers: HashSet<Nullifier>,
    /// Rolling 32-byte anchor chain over all pruned epoch nullifier roots.
    pub historical_accumulator_root: Hash32,
    pub total_pruned_nullifiers: u64,
    pub sealed_epoch_roots: Vec<(u64, Hash32, u64)>,
}

impl TachyonNullifierAccumulator {
    pub fn new() -> Self {
        Self {
            current_epoch: 0,
            active_nullifiers: HashSet::new(),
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
        let mut sorted: Vec<Nullifier> = self.active_nullifiers.drain().collect();
        sorted.sort_unstable();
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
