//! `#![no_std]` verifier for `penumbra_consensus_simplex::QmdbInclusionProof`
//! (BLAKE3 Merkle Mountain Range + active-location bitmap).

use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::hash::{blake3_hash, Hash32};
use crate::VerifyError;

/// Pre-decode byte cap for serialized `QmdbInclusionProof` payloads (prevents DoS).
pub const MAX_QMDB_PROOF_BYTES: usize = 16 * 1024;

/// Maximum valid `bitmap_word_count` so `word_count * 64` never overflows `u64`.
const MAX_BITMAP_WORD_COUNT: u64 = 1u64 << 58;

/// Wire-compatible mirror of `penumbra_consensus_simplex::QmdbOp` (exact variant order).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum QmdbOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

impl QmdbOp {
    fn leaf_hash(&self, location: u64) -> Result<Hash32, VerifyError> {
        let encoded = postcard::to_allocvec(self).map_err(|_| VerifyError::CodecError)?;
        let mut payload = Vec::with_capacity(8 + encoded.len());
        payload.extend_from_slice(&location.to_le_bytes());
        payload.extend_from_slice(&encoded);
        Ok(blake3_hash(b"penumbra2-qmdb-mmr-leaf-v1", &payload))
    }
}

/// Wire-compatible mirror of `penumbra_consensus_simplex::QmdbInclusionProof`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QmdbInclusionProof {
    pub location: u64,
    pub leaf_count: u64,
    pub peak_height: u8,
    pub siblings: Vec<Hash32>,
    /// All non-empty MMR peaks in ascending height order (`<= 63` entries).
    pub peaks_asc: Vec<(u8, Hash32)>,
    pub bitmap_root: Hash32,
    /// Exact 64-bit active-bitmap word containing bit `location % 64` (proves key is live).
    pub bitmap_word: u64,
    pub bitmap_word_count: u64,
    pub bitmap_active_count: u64,
    pub bitmap_siblings: Vec<Hash32>,
}

fn mmr_hash_parent(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left);
    buf[32..].copy_from_slice(right);
    blake3_hash(b"penumbra2-qmdb-mmr-node-v1", &buf)
}

fn bag_mmr_peaks(leaf_count: u64, peaks_asc: &[(u8, Hash32)]) -> Hash32 {
    let mut bag = Vec::with_capacity(8 + peaks_asc.len() * 33);
    bag.extend_from_slice(&leaf_count.to_le_bytes());
    for (h, p) in peaks_asc {
        bag.push(*h);
        bag.extend_from_slice(p);
    }
    blake3_hash(b"penumbra2-qmdb-mmr-bag-v1", &bag)
}

fn bitmap_leaf_hash(word_idx: u64, word: u64) -> Hash32 {
    let mut buf = [0u8; 16];
    buf[..8].copy_from_slice(&word_idx.to_le_bytes());
    buf[8..16].copy_from_slice(&word.to_le_bytes());
    blake3_hash(b"penumbra2-qmdb-bm-leaf-v1", &buf)
}

fn bitmap_node_hash(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left);
    buf[32..].copy_from_slice(right);
    blake3_hash(b"penumbra2-qmdb-bm-node-v1", &buf)
}

fn bitmap_root_from_merkle(active_count: u64, word_count: u64, tree_root: &Hash32) -> Hash32 {
    let mut buf = [0u8; 48];
    buf[..8].copy_from_slice(&active_count.to_le_bytes());
    buf[8..16].copy_from_slice(&word_count.to_le_bytes());
    buf[16..48].copy_from_slice(tree_root);
    blake3_hash(b"penumbra2-qmdb-bitmap-v2", &buf)
}

/// Zero-trust `#![no_std]` verifier for a [`QmdbInclusionProof`] against `expected_qmdb_root`.
///
/// Rejects malformed heights, overflowing bitmap word counts, inactive/deleted bits, non-strictly
/// ascending peak lists, and any leaf/sibling/root mismatch without panicking.
pub fn verify_qmdb_inclusion(
    expected_qmdb_root: &Hash32,
    key: &[u8],
    value: &[u8],
    proof: &QmdbInclusionProof,
) -> Result<(), VerifyError> {
    if proof.location >= proof.leaf_count
        || proof.peak_height >= 63
        || proof.siblings.len() != proof.peak_height as usize
        || proof.peaks_asc.len() > 63
    {
        return Err(VerifyError::InvalidMmrProof);
    }

    // 1. Validate active-bitmap bounds & bit flag before any shift or allocation.
    if proof.bitmap_word_count == 0 || proof.bitmap_word_count > MAX_BITMAP_WORD_COUNT {
        return Err(VerifyError::InvalidBitmap);
    }
    let word_idx = proof.location / 64;
    let bit_idx = (proof.location % 64) as u32;
    if word_idx >= proof.bitmap_word_count || ((proof.bitmap_word >> bit_idx) & 1) == 0 {
        return Err(VerifyError::InactiveLocation);
    }
    let padded_words = proof
        .bitmap_word_count
        .checked_next_power_of_two()
        .ok_or(VerifyError::InvalidBitmap)?;
    let expected_bm_depth = padded_words.trailing_zeros() as usize;
    if proof.bitmap_siblings.len() != expected_bm_depth {
        return Err(VerifyError::InvalidBitmap);
    }
    let mut bm_cur = bitmap_leaf_hash(word_idx, proof.bitmap_word);
    let mut bm_idx = word_idx;
    for sib in &proof.bitmap_siblings {
        bm_cur = if bm_idx & 1 == 0 {
            bitmap_node_hash(&bm_cur, sib)
        } else {
            bitmap_node_hash(sib, &bm_cur)
        };
        bm_idx >>= 1;
    }
    if bitmap_root_from_merkle(proof.bitmap_active_count, proof.bitmap_word_count, &bm_cur)
        != proof.bitmap_root
    {
        return Err(VerifyError::InvalidBitmap);
    }

    // 2. Check `peaks_asc` is strictly ascending and mountain sizes sum to `leaf_count`.
    let mut prev_h: Option<u8> = None;
    let mut total_leaves = 0u64;
    for &(h, _) in &proof.peaks_asc {
        if h >= 63 {
            return Err(VerifyError::InvalidMmrProof);
        }
        if let Some(p) = prev_h {
            if h <= p {
                return Err(VerifyError::InvalidMmrProof);
            }
        }
        prev_h = Some(h);
        total_leaves = total_leaves
            .checked_add(1u64 << (h as u32))
            .ok_or(VerifyError::InvalidMmrProof)?;
    }
    if total_leaves != proof.leaf_count {
        return Err(VerifyError::InvalidMmrProof);
    }

    // 3. Locate the mountain containing `location` by scanning `peaks_asc` in reverse (descending).
    let mut start = 0u64;
    let mut expected_peak = None;
    for &(h, p) in proof.peaks_asc.iter().rev() {
        let size = 1u64 << (h as u32);
        let end = start.checked_add(size).ok_or(VerifyError::InvalidMmrProof)?;
        if proof.location < end {
            if h == proof.peak_height {
                expected_peak = Some(p);
            }
            break;
        }
        start = end;
    }
    let expected_peak = expected_peak.ok_or(VerifyError::InvalidMmrProof)?;

    // 4. Fold the `QmdbOp::Put { key, value }` leaf hash up to the target mountain peak.
    let mut cur = (QmdbOp::Put {
        key: key.to_vec(),
        value: value.to_vec(),
    })
    .leaf_hash(proof.location)?;
    let mut idx = proof.location;
    for sib in &proof.siblings {
        cur = if idx & 1 == 0 {
            mmr_hash_parent(&cur, sib)
        } else {
            mmr_hash_parent(sib, &cur)
        };
        idx >>= 1;
    }
    if cur != expected_peak {
        return Err(VerifyError::InvalidMmrProof);
    }

    // 5. Verify full QMDB root (`mmr_root || bitmap_root || leaf_count`).
    let mmr_root = bag_mmr_peaks(proof.leaf_count, &proof.peaks_asc);
    let mut buf = [0u8; 72];
    buf[..32].copy_from_slice(&mmr_root);
    buf[32..64].copy_from_slice(&proof.bitmap_root);
    buf[64..72].copy_from_slice(&proof.leaf_count.to_le_bytes());
    if blake3_hash(b"penumbra2-qmdb-root-v1", &buf) != *expected_qmdb_root {
        return Err(VerifyError::RootMismatch);
    }
    Ok(())
}

/// Bounded decode + verify helper for raw postcard-encoded [`QmdbInclusionProof`] bytes.
pub fn verify_qmdb_inclusion_bytes(
    expected_qmdb_root: &Hash32,
    key: &[u8],
    value: &[u8],
    proof_bytes: &[u8],
) -> Result<(), VerifyError> {
    if proof_bytes.len() > MAX_QMDB_PROOF_BYTES {
        return Err(VerifyError::PayloadTooLarge);
    }
    let proof: QmdbInclusionProof =
        postcard::from_bytes(proof_bytes).map_err(|_| VerifyError::CodecError)?;
    verify_qmdb_inclusion(expected_qmdb_root, key, value, &proof)
}
