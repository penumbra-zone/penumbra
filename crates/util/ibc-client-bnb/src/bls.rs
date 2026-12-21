//! BLS fast-aggregate verification of a vote attestation (parlia.go:547-577).
//!
//! Matches prysm v5.3.2 (bsc go.mod) `crypto/bls/blst`: min_pk (48-byte G1 public keys,
//! 96-byte G2 signatures), DST `BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_` (signature.go:17),
//! public keys via key_validate (non-infinity, subgroup), signature group-checked in
//! FastAggregateVerify. Same calls as the vector reference integration/tools/bsc-bls-check.
//!
//! Rogue-key safety relies on proof-of-possession, which BNB Chain checks when a vote address
//! is registered/edited in StakeHub (trust assumption, see README).

use crate::error::Error;
use crate::header::VoteAttestation;
use crate::validator_set::ValidatorSet;
use blst::min_pk::{PublicKey, Signature};
use blst::BLST_ERROR;
use std::sync::OnceLock;

pub const DST: &[u8] = b"BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_";

/// Lazily validated public keys, one slot per validator (only voters' keys are parsed,
/// like parlia.go:552-559, so an unrelated malformed key cannot stall the client).
#[derive(Clone, Debug)]
pub struct KeyCache(Vec<OnceLock<Option<PublicKey>>>);

impl KeyCache {
    pub fn new(n: usize) -> Self {
        Self(vec![OnceLock::new(); n])
    }
}

/// Verify `att` against validator set `set` (which must be snapshot(target-1)'s set).
///
/// Quorum: votes >= ceil(2n/3). Stricter than Go in one respect: any bit at index >= n is
/// rejected (Go ignores such bits, parlia.go:548-560); honest assemblers never set them.
pub fn verify_attestation(att: &VoteAttestation, set: &ValidatorSet) -> Result<(), Error> {
    let n = set.len();
    let bits = att.vote_address_set;
    if n < 64 && bits >> n != 0 {
        return Err(Error::VoteBitOutOfRange);
    }
    let votes = bits.count_ones() as usize;
    let required = set.quorum();
    if votes < required {
        return Err(Error::QuorumNotMet { votes, required });
    }
    let mut pks: Vec<&PublicKey> = Vec::with_capacity(votes);
    for i in 0..n {
        if bits >> i & 1 == 1 {
            let pk = set.keys.0[i].get_or_init(|| PublicKey::key_validate(&set.validators[i].1).ok());
            pks.push(pk.as_ref().ok_or(Error::BlsKey)?);
        }
    }
    let sig = Signature::from_bytes(&att.agg_signature).map_err(|_| Error::BlsSignature)?;
    let msg = att.data.hash();
    match sig.fast_aggregate_verify(true, &msg, DST, &pks) {
        BLST_ERROR::BLST_SUCCESS => Ok(()),
        _ => Err(Error::BlsSignature),
    }
}
