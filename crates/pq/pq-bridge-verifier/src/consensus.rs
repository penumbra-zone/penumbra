//! `#![no_std]` Simplex BFT PQ finality (`ligerito-wots 0.10.0`) and Bonsai-160 threshold
//! custody quorum verifier for Arbitrum Stylus (WASM) and Polkadot Asset Hub (PolkaVM).

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use ligerito_wots::bonsai::{
    verify_bonsai, BonsaiPublicKey, BonsaiSignature, BONSAI_PK_BYTES,
};
use ligerito_wots::consensus::{
    verify_finalize_fast, verify_notarize_batch, EpochRegistration, FinalizeFastVote,
    NotarizeVote,
};
use ligerito_wots::Hash16;
use serde::{Deserialize, Serialize};

use crate::hash::{blake3_hash, Hash32};
use crate::qmdb::{verify_qmdb_inclusion, QmdbInclusionProof};
use crate::VerifyError;

/// Hard pre-decode size cap on serialized [`BridgePacketProof`] payloads (512 KiB).
pub const MAX_BRIDGE_PACKET_PROOF_BYTES: usize = 512 * 1024;

/// Wire-compatible mirror of `penumbra_consensus_simplex::SimplexBlockHeader` (exact field order).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimplexHeader {
    pub height: u64,
    pub view: u64,
    pub parent_hash: Hash32,
    pub app_state_root: Hash32,
    pub zoda_root: Hash32,
    pub da_payload_bytes: u64,
    pub tx_count: u32,
}

impl SimplexHeader {
    /// Compute the exact 32-byte block header digest signed by Simplex `NotarizeVote`s.
    pub fn digest(&self) -> Result<Hash32, VerifyError> {
        let bytes = postcard::to_allocvec(self).map_err(|_| VerifyError::CodecError)?;
        Ok(blake3_hash(b"penumbra2-simplex-header-v1", &bytes))
    }
}

/// Public epoch registration and stake weight for one PQ Simplex validator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatorEntry {
    pub validator_id: Hash16,
    pub base_view: u64,
    pub upper_depth: u8,
    pub epoch_root: Hash16,
    pub voting_power: u64,
}

impl ValidatorEntry {
    #[inline]
    pub fn registration(&self) -> EpochRegistration {
        EpochRegistration {
            validator_id: self.validator_id,
            base_view: self.base_view,
            upper_depth: self.upper_depth,
            root: self.epoch_root,
        }
    }
}

/// Serialized PQ Simplex finality proof carrying raw `NotarizeVote` and `FinalizeFastVote` bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimplexFinalityProof {
    pub header: SimplexHeader,
    pub notarizations: Vec<(u32, Vec<u8>)>,
    pub finalizations: Vec<(u32, Vec<u8>)>,
}

/// Verify a `> 2/3` stake-weighted PQ Simplex finality certificate against `validators`.
///
/// Returns the authenticated `header.app_state_root` on success.
pub fn verify_simplex_finality(
    proof: &SimplexFinalityProof,
    validators: &[ValidatorEntry],
) -> Result<Hash32, VerifyError> {
    if validators.is_empty() {
        return Err(VerifyError::EmptyValidatorSet);
    }
    let mut total_power: u128 = 0;
    for v in validators {
        total_power = total_power
            .checked_add(v.voting_power as u128)
            .ok_or(VerifyError::InsufficientQuorum)?;
    }
    if total_power == 0 {
        return Err(VerifyError::EmptyValidatorSet);
    }
    let quorum_power: u128 = (total_power * 2) / 3 + 1;
    let view = proof.header.view;

    // 1. Decode, deduplicate, and check >2/3 stake for NotarizeVotes.
    let mut seen_not = BTreeSet::new();
    let mut not_power: u128 = 0;
    let mut parsed_not: Vec<(usize, NotarizeVote)> = Vec::with_capacity(proof.notarizations.len());
    for (idx_u32, raw) in &proof.notarizations {
        let idx = *idx_u32 as usize;
        if idx >= validators.len() {
            return Err(VerifyError::ValidatorOutOfBounds);
        }
        if !seen_not.insert(*idx_u32) {
            return Err(VerifyError::DuplicateSigner);
        }
        let reg = validators[idx].registration();
        if !reg.contains(view) {
            return Err(VerifyError::ViewOutOfEpoch);
        }
        let vote =
            NotarizeVote::from_bytes(raw, reg.path_len()).ok_or(VerifyError::InvalidVoteBytes)?;
        not_power = not_power
            .checked_add(validators[idx].voting_power as u128)
            .ok_or(VerifyError::InsufficientQuorum)?;
        parsed_not.push((idx, vote));
    }
    if not_power < quorum_power {
        return Err(VerifyError::InsufficientQuorum);
    }

    // 2. Decode, deduplicate, and check >2/3 stake for FinalizeFastVotes.
    let mut seen_fin = BTreeSet::new();
    let mut fin_power: u128 = 0;
    let mut parsed_fin: Vec<(usize, FinalizeFastVote)> =
        Vec::with_capacity(proof.finalizations.len());
    for (idx_u32, raw) in &proof.finalizations {
        let idx = *idx_u32 as usize;
        if idx >= validators.len() {
            return Err(VerifyError::ValidatorOutOfBounds);
        }
        if !seen_fin.insert(*idx_u32) {
            return Err(VerifyError::DuplicateSigner);
        }
        let reg = validators[idx].registration();
        if !reg.contains(view) {
            return Err(VerifyError::ViewOutOfEpoch);
        }
        let fvote = FinalizeFastVote::from_bytes(raw, reg.path_len())
            .ok_or(VerifyError::InvalidVoteBytes)?;
        fin_power = fin_power
            .checked_add(validators[idx].voting_power as u128)
            .ok_or(VerifyError::InsufficientQuorum)?;
        parsed_fin.push((idx, fvote));
    }
    if fin_power < quorum_power {
        return Err(VerifyError::InsufficientQuorum);
    }

    // 3. Batch-verify all NotarizeVotes against the canonical header digest.
    let digest = proof.header.digest()?;
    let regs: Vec<EpochRegistration> = validators.iter().map(|v| v.registration()).collect();
    let items: Vec<(&EpochRegistration, &NotarizeVote)> = parsed_not
        .iter()
        .map(|(idx, vote)| (&regs[*idx], vote))
        .collect();
    if !verify_notarize_batch(view, &digest, &items) {
        return Err(VerifyError::InvalidNotarizeSignature);
    }

    // 4. Verify all FinalizeFastVotes against each validator's epoch registration.
    for (idx, fvote) in &parsed_fin {
        if !verify_finalize_fast(&regs[*idx], view, fvote) {
            return Err(VerifyError::InvalidFinalizeSignature);
        }
    }

    Ok(proof.header.app_state_root)
}

/// Complete cross-chain IBC v2 packet proof bundling Simplex finality + QMDB MMR inclusion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgePacketProof {
    pub finality: SimplexFinalityProof,
    pub qmdb_proof: QmdbInclusionProof,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

/// Verify a [`BridgePacketProof`] directly against the finalized `header.app_state_root`
/// (used when `app_state_root == qmdb_root`, e.g., QMDB-backed v2.1 state roots).
pub fn verify_bridge_packet_against_app_root(
    packet: &BridgePacketProof,
    validators: &[ValidatorEntry],
) -> Result<(SimplexHeader, Vec<u8>, Vec<u8>), VerifyError> {
    let app_state_root = verify_simplex_finality(&packet.finality, validators)?;
    verify_qmdb_inclusion(&app_state_root, &packet.key, &packet.value, &packet.qmdb_proof)?;
    Ok((
        packet.finality.header.clone(),
        packet.key.clone(),
        packet.value.clone(),
    ))
}

/// Verify a [`BridgePacketProof`] against an explicitly committed `qmdb_root` after verifying
/// Simplex finality over `packet.finality.header`.
pub fn verify_bridge_packet_with_qmdb_root(
    packet: &BridgePacketProof,
    validators: &[ValidatorEntry],
    expected_qmdb_root: &Hash32,
) -> Result<(SimplexHeader, Vec<u8>, Vec<u8>), VerifyError> {
    let _app_state_root = verify_simplex_finality(&packet.finality, validators)?;
    verify_qmdb_inclusion(
        expected_qmdb_root,
        &packet.key,
        &packet.value,
        &packet.qmdb_proof,
    )?;
    Ok((
        packet.finality.header.clone(),
        packet.key.clone(),
        packet.value.clone(),
    ))
}

/// Single-bytes entrypoint for Arbitrum Stylus (WASM) and Polkadot Asset Hub (PolkaVM) contracts.
///
/// Decodes a bounded [`BridgePacketProof`] and verifies both Simplex finality and QMDB MMR
/// inclusion directly against `header.app_state_root`.
pub fn verify_bridge_packet_bytes(
    payload: &[u8],
    validators: &[ValidatorEntry],
) -> Result<(SimplexHeader, Vec<u8>, Vec<u8>), VerifyError> {
    if payload.len() > MAX_BRIDGE_PACKET_PROOF_BYTES {
        return Err(VerifyError::PayloadTooLarge);
    }
    let packet: BridgePacketProof =
        postcard::from_bytes(payload).map_err(|_| VerifyError::CodecError)?;
    verify_bridge_packet_against_app_root(&packet, validators)
}

/// Pinned operator entry for post-quantum Bonsai-160 threshold custody quorum verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BonsaiOperator {
    pub bonsai_pk: [u8; BONSAI_PK_BYTES],
    pub weight: u64,
}

/// Verify at least `threshold_weight` of distinct pinned Bonsai-160 operator signatures over `digest`.
///
/// Returns the total verified weight on success.
pub fn verify_bonsai_quorum(
    digest: &Hash32,
    operators: &[BonsaiOperator],
    threshold_weight: u128,
    sigs: &[(u32, &[u8])],
) -> Result<u128, VerifyError> {
    if threshold_weight == 0 {
        return Err(VerifyError::InsufficientQuorum);
    }
    let mut seen = BTreeSet::new();
    let mut verified_weight: u128 = 0;
    for &(idx_u32, raw_sig) in sigs {
        let idx = idx_u32 as usize;
        if idx >= operators.len() {
            return Err(VerifyError::ValidatorOutOfBounds);
        }
        if !seen.insert(idx_u32) {
            return Err(VerifyError::DuplicateSigner);
        }
        let op = &operators[idx];
        let sig = BonsaiSignature::from_bytes(raw_sig).ok_or(VerifyError::InvalidBonsaiSignature)?;
        let pk = BonsaiPublicKey::from_bytes(&op.bonsai_pk);
        if !verify_bonsai(&pk, digest, &sig) {
            return Err(VerifyError::InvalidBonsaiSignature);
        }
        verified_weight = verified_weight
            .checked_add(op.weight as u128)
            .ok_or(VerifyError::InsufficientQuorum)?;
    }
    if verified_weight < threshold_weight {
        return Err(VerifyError::InsufficientQuorum);
    }
    Ok(verified_weight)
}
