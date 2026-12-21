//! Polkadot `pallet-mmr` Keccak256 MMR leaf + parachain head proof verifier.

use serde::{Deserialize, Serialize};

use crate::beefy::{verify_binary_merkle_proof, BeefyAuthoritySet};
use crate::error::Error;
use crate::scale::{self, SubstrateHeader};
use crate::{keccak256, keccak256_concat, Hash};

/// Polkadot BEEFY MMR leaf (`sp-consensus-beefy::mmr::MmrLeaf`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmrLeaf {
    pub version: u8,
    pub parent_number: u32,
    pub parent_hash: Hash,
    pub beefy_next_authority_set: BeefyAuthoritySet,
    pub parachain_heads_root: Hash,
}

impl MmrLeaf {
    pub fn scale_encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 4 + 32 + 44 + 32);
        out.push(self.version);
        out.extend_from_slice(&self.parent_number.to_le_bytes());
        out.extend_from_slice(&self.parent_hash);
        self.beefy_next_authority_set.scale_encode_into(&mut out);
        out.extend_from_slice(&self.parachain_heads_root);
        out
    }

    pub fn leaf_hash(&self) -> Hash {
        keccak256(&self.scale_encode())
    }
}

/// Keccak256 MMR inclusion proof with Polkadot right-to-left peak bagging.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmrInclusionProof {
    pub leaf_index: u64,
    pub leaf_count: u64,
    pub peak_height: u8,
    pub siblings: Vec<Hash>,
    /// All non-empty MMR peaks in strictly ascending height order (shortest first).
    pub peaks_asc: Vec<(u8, Hash)>,
}

/// Bag MMR peaks right-to-left (shortest to tallest): `bag = keccak256(peak_left || bag)`.
pub fn bag_mmr_peaks(peaks_asc: &[(u8, Hash)]) -> Result<Hash, Error> {
    let Some((_, first)) = peaks_asc.first() else {
        return Err(Error::InvalidMmrProof);
    };
    let mut bag = *first;
    for (_, peak) in &peaks_asc[1..] {
        bag = keccak256_concat(&[peak, &bag]);
    }
    Ok(bag)
}

/// Verify an [`MmrLeaf`] is committed inside `expected_mmr_root`.
pub fn verify_mmr_leaf(
    expected_mmr_root: &Hash,
    leaf: &MmrLeaf,
    proof: &MmrInclusionProof,
) -> Result<(), Error> {
    if proof.leaf_index >= proof.leaf_count
        || proof.peak_height >= 63
        || proof.siblings.len() != proof.peak_height as usize
        || proof.peaks_asc.is_empty()
        || proof.peaks_asc.len() > 63
    {
        return Err(Error::InvalidMmrProof);
    }

    let mut prev_h: Option<u8> = None;
    let mut total = 0u64;
    for &(h, _) in &proof.peaks_asc {
        if h >= 63 {
            return Err(Error::InvalidMmrProof);
        }
        if let Some(p) = prev_h {
            if h <= p {
                return Err(Error::InvalidMmrProof);
            }
        }
        prev_h = Some(h);
        total = total
            .checked_add(1u64 << (h as u32))
            .ok_or(Error::InvalidMmrProof)?;
    }
    if total != proof.leaf_count {
        return Err(Error::InvalidMmrProof);
    }

    // Find containing mountain by scanning descending heights (tallest first).
    let mut start = 0u64;
    let mut expected_peak = None;
    for &(h, p) in proof.peaks_asc.iter().rev() {
        let size = 1u64 << (h as u32);
        let end = start.checked_add(size).ok_or(Error::InvalidMmrProof)?;
        if proof.leaf_index < end {
            if h == proof.peak_height {
                expected_peak = Some(p);
            }
            break;
        }
        start = end;
    }
    let expected_peak = expected_peak.ok_or(Error::InvalidMmrProof)?;

    let mut cur = leaf.leaf_hash();
    let mut idx = proof.leaf_index;
    for sib in &proof.siblings {
        cur = if idx & 1 == 0 {
            keccak256_concat(&[&cur, sib])
        } else {
            keccak256_concat(&[sib, &cur])
        };
        idx >>= 1;
    }
    if cur != expected_peak {
        return Err(Error::InvalidMmrProof);
    }
    if bag_mmr_peaks(&proof.peaks_asc)? != *expected_mmr_root {
        return Err(Error::InvalidMmrProof);
    }
    Ok(())
}

/// Parachain head inclusion proof against `MmrLeaf::parachain_heads_root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParachainHeadProof {
    pub para_id: u32,
    pub head_data: Vec<u8>,
    pub leaf_index: u32,
    pub leaf_count: u32,
    pub merkle_proof: Vec<Hash>,
}

/// Compute the canonical Keccak256 leaf hash for a parachain `(para_id, head_data)` pair.
pub fn parachain_head_leaf(para_id: u32, head_data: &[u8]) -> Hash {
    let mut buf = Vec::with_capacity(4 + 5 + head_data.len());
    buf.extend_from_slice(&para_id.to_le_bytes());
    scale::encode_bytes(head_data, &mut buf);
    keccak256(&buf)
}

/// Verify a parachain head proof against `expected_heads_root` and decode its [`SubstrateHeader`].
pub fn verify_parachain_head(
    expected_heads_root: &Hash,
    expected_para_id: u32,
    proof: &ParachainHeadProof,
) -> Result<SubstrateHeader, Error> {
    if proof.para_id != expected_para_id {
        return Err(Error::InvalidParachainProof);
    }
    let leaf = parachain_head_leaf(proof.para_id, &proof.head_data);
    if !verify_binary_merkle_proof(
        &leaf,
        proof.leaf_index,
        proof.leaf_count,
        &proof.merkle_proof,
        expected_heads_root,
    ) {
        return Err(Error::InvalidParachainProof);
    }
    scale::decode_substrate_header(&proof.head_data)
}
