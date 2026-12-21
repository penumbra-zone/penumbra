//! Ethereum Beacon Chain BLS12-381 Sync Committee fast-aggregate signature verification.

use blst::min_pk::{PublicKey, Signature};
use blst::BLST_ERROR;

use crate::error::Error;
use crate::ssz::SYNC_COMMITTEE_SIZE;
use crate::Hash;

pub const DST: &[u8] = b"BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_";

/// Verify a `>= 2/3` (`>= 342/512`) BLS12-381 sync committee aggregate signature over `signing_root`.
///
/// Validates every participating G1 public key via `key_validate` (non-infinity + subgroup check)
/// and verifies the G2 aggregate signature via `fast_aggregate_verify`.
pub fn verify_sync_committee_signature(
    pubkeys: &[[u8; 48]],
    bits: &[u8; 64],
    agg_signature: &[u8; 96],
    signing_root: &Hash,
) -> Result<usize, Error> {
    if pubkeys.len() != SYNC_COMMITTEE_SIZE {
        return Err(Error::InvalidSyncCommitteeSize);
    }

    let mut votes = 0usize;
    for byte in bits {
        votes += byte.count_ones() as usize;
    }
    let required = (SYNC_COMMITTEE_SIZE * 2).div_ceil(3); // 342
    if votes * 3 < SYNC_COMMITTEE_SIZE * 2 {
        return Err(Error::QuorumNotMet { votes, required });
    }

    let mut pks: Vec<PublicKey> = Vec::with_capacity(votes);
    for (i, pk_bytes) in pubkeys.iter().enumerate() {
        if ((bits[i / 8] >> (i % 8)) & 1) == 1 {
            let pk = PublicKey::key_validate(pk_bytes).map_err(|_| Error::BlsKey)?;
            pks.push(pk);
        }
    }
    let pk_refs: Vec<&PublicKey> = pks.iter().collect();
    let sig = Signature::from_bytes(agg_signature).map_err(|_| Error::BlsSignature)?;
    match sig.fast_aggregate_verify(true, signing_root, DST, &pk_refs) {
        BLST_ERROR::BLST_SUCCESS => Ok(votes),
        _ => Err(Error::BlsSignature),
    }
}
