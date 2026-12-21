//! Ethereum Consensus Spec SHA-256 SSZ Merkleization for Deneb and Electra.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::Error;
use crate::{Address, Hash};

pub const SYNC_COMMITTEE_SIZE: usize = 512;
pub const SLOTS_PER_EPOCH: u64 = 32;
pub const EPOCHS_PER_SYNC_COMMITTEE_PERIOD: u64 = 256;
pub const SLOTS_PER_SYNC_COMMITTEE_PERIOD: u64 =
    SLOTS_PER_EPOCH * EPOCHS_PER_SYNC_COMMITTEE_PERIOD;
pub const DOMAIN_SYNC_COMMITTEE: [u8; 4] = [0x07, 0x00, 0x00, 0x00];

/// Ethereum consensus fork parameters governing BeaconState / BeaconBlockBody generalized indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForkSpec {
    Deneb,
    Electra,
}

impl ForkSpec {
    /// `(depth, index)` for `BeaconState.finalized_checkpoint.root`.
    /// - Deneb: gindex 105 -> depth 6, index 41
    /// - Electra: gindex 169 -> depth 7, index 41
    pub const fn finalized_root_gindex(self) -> (usize, u64) {
        match self {
            Self::Deneb => (6, 41),
            Self::Electra => (7, 41),
        }
    }

    /// `(depth, index)` for `BeaconState.next_sync_committee`.
    /// - Deneb: gindex 55 -> depth 5, index 23
    /// - Electra: gindex 87 -> depth 6, index 23
    pub const fn next_sync_committee_gindex(self) -> (usize, u64) {
        match self {
            Self::Deneb => (5, 23),
            Self::Electra => (6, 23),
        }
    }

    /// `(depth, index)` for `BeaconBlockBody.execution_payload`.
    /// - Deneb & Electra: gindex 25 -> depth 4, index 9
    pub const fn execution_payload_gindex(self) -> (usize, u64) {
        match self {
            Self::Deneb | Self::Electra => (4, 9),
        }
    }
}

#[inline]
pub fn sync_committee_period(slot: u64) -> u64 {
    slot / SLOTS_PER_SYNC_COMMITTEE_PERIOD
}

#[inline]
pub fn sha256_pair(a: &Hash, b: &Hash) -> Hash {
    let mut h = Sha256::new();
    h.update(a);
    h.update(b);
    let out = h.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

/// Precomputed SSZ zero-hash ladder `Z_0 = [0; 32]`, `Z_{k+1} = SHA256(Z_k || Z_k)`.
pub fn zero_hashes() -> &'static [Hash; 32] {
    static Z: OnceLock<[Hash; 32]> = OnceLock::new();
    Z.get_or_init(|| {
        let mut arr = [[0u8; 32]; 32];
        for i in 1..32 {
            arr[i] = sha256_pair(&arr[i - 1], &arr[i - 1]);
        }
        arr
    })
}

/// Merkleize `chunks`, padding up to `max(chunks.len(), min_chunks).next_power_of_two()` with zero hashes.
pub fn merkleize(chunks: &[Hash], min_chunks: usize) -> Hash {
    let target = chunks.len().max(min_chunks).max(1).next_power_of_two();
    let z = zero_hashes();
    let mut layer = Vec::with_capacity(target);
    layer.extend_from_slice(chunks);
    layer.resize(target, z[0]);
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len() / 2);
        for pair in layer.chunks_exact(2) {
            next.push(sha256_pair(&pair[0], &pair[1]));
        }
        layer = next;
    }
    layer[0]
}

/// Verify an SSZ Merkle branch proving `leaf` sits at `(depth, index)` under `root`.
/// Enforces exact `branch.len() == depth`, `depth < 64`, and `(index >> depth) == 0`.
pub fn verify_merkle_branch(
    leaf: &Hash,
    branch: &[Hash],
    depth: usize,
    index: u64,
    root: &Hash,
) -> bool {
    if branch.len() != depth || depth >= 64 || (index >> depth) != 0 {
        return false;
    }
    let mut cur = *leaf;
    for (i, sib) in branch.iter().enumerate() {
        cur = if ((index >> i) & 1) == 1 {
            sha256_pair(sib, &cur)
        } else {
            sha256_pair(&cur, sib)
        };
    }
    cur == *root
}

#[inline]
pub fn chunk_u64(v: u64) -> Hash {
    let mut out = [0u8; 32];
    out[..8].copy_from_slice(&v.to_le_bytes());
    out
}

#[inline]
pub fn chunk_address(addr: &Address) -> Hash {
    let mut out = [0u8; 32];
    out[..20].copy_from_slice(addr);
    out
}

/// SSZ `hash_tree_root` of a 48-byte BLS12-381 public key (`pk[0..32]` || `pk[32..48] + 0^16`).
pub fn hash_pubkey(pk: &[u8; 48]) -> Hash {
    let mut c0 = [0u8; 32];
    let mut c1 = [0u8; 32];
    c0.copy_from_slice(&pk[..32]);
    c1[..16].copy_from_slice(&pk[32..48]);
    sha256_pair(&c0, &c1)
}

/// SSZ `hash_tree_root` of a `SyncCommittee` (Vector[BLSPubkey, 512] + aggregate BLSPubkey).
pub fn hash_sync_committee(pubkeys: &[[u8; 48]], aggregate_pubkey: &[u8; 48]) -> Result<Hash, Error> {
    if pubkeys.len() != SYNC_COMMITTEE_SIZE {
        return Err(Error::InvalidSyncCommitteeSize);
    }
    let leaves: Vec<Hash> = pubkeys.iter().map(hash_pubkey).collect();
    let pks_root = merkleize(&leaves, SYNC_COMMITTEE_SIZE);
    let agg_root = hash_pubkey(aggregate_pubkey);
    Ok(sha256_pair(&pks_root, &agg_root))
}

/// Ethereum Consensus `BeaconBlockHeader`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeaconBlockHeader {
    pub slot: u64,
    pub proposer_index: u64,
    pub parent_root: Hash,
    pub state_root: Hash,
    pub body_root: Hash,
}

impl BeaconBlockHeader {
    pub fn hash_tree_root(&self) -> Hash {
        let chunks = [
            chunk_u64(self.slot),
            chunk_u64(self.proposer_index),
            self.parent_root,
            self.state_root,
            self.body_root,
        ];
        merkleize(&chunks, 8)
    }
}

/// Ethereum Consensus `ForkData` root: `hash_tree_root(ForkData { current_version, genesis_validators_root })`.
pub fn compute_fork_data_root(fork_version: [u8; 4], genesis_validators_root: &Hash) -> Hash {
    let mut fv = [0u8; 32];
    fv[..4].copy_from_slice(&fork_version);
    sha256_pair(&fv, genesis_validators_root)
}

/// Ethereum Consensus `compute_domain(domain_type, fork_version, genesis_validators_root)`.
pub fn compute_domain(
    domain_type: [u8; 4],
    fork_version: [u8; 4],
    genesis_validators_root: &Hash,
) -> Hash {
    let fork_data_root = compute_fork_data_root(fork_version, genesis_validators_root);
    let mut domain = [0u8; 32];
    domain[..4].copy_from_slice(&domain_type);
    domain[4..32].copy_from_slice(&fork_data_root[..28]);
    domain
}

/// Ethereum Consensus `compute_signing_root(object_root, domain)`.
pub fn compute_signing_root(object_root: &Hash, domain: &Hash) -> Hash {
    sha256_pair(object_root, domain)
}

/// Ethereum Deneb/Electra `ExecutionPayloadHeader` (17 SSZ fields -> 32-leaf depth-5 tree).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPayloadHeader {
    pub parent_hash: Hash,
    pub fee_recipient: Address,
    pub state_root: Hash,
    pub receipts_root: Hash,
    pub logs_bloom_root: Hash,
    pub prev_randao: Hash,
    pub block_number: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub timestamp: u64,
    pub extra_data_root: Hash,
    pub base_fee_per_gas: [u8; 32], // uint256 little-endian
    pub block_hash: Hash,
    pub transactions_root: Hash,
    pub withdrawals_root: Hash,
    pub blob_gas_used: u64,
    pub excess_blob_gas: u64,
}

impl ExecutionPayloadHeader {
    pub fn hash_tree_root(&self) -> Hash {
        let chunks = [
            self.parent_hash,
            chunk_address(&self.fee_recipient),
            self.state_root,
            self.receipts_root,
            self.logs_bloom_root,
            self.prev_randao,
            chunk_u64(self.block_number),
            chunk_u64(self.gas_limit),
            chunk_u64(self.gas_used),
            chunk_u64(self.timestamp),
            self.extra_data_root,
            self.base_fee_per_gas,
            self.block_hash,
            self.transactions_root,
            self.withdrawals_root,
            chunk_u64(self.blob_gas_used),
            chunk_u64(self.excess_blob_gas),
        ];
        merkleize(&chunks, 32)
    }
}
