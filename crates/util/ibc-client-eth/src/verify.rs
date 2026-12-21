//! Ethereum Beacon Chain (Deneb/Electra) light client update verification & misbehaviour detection.

use crate::bls::verify_sync_committee_signature;
use crate::error::Error;
use crate::ssz::{
    compute_domain, compute_signing_root, hash_sync_committee, sync_committee_period,
    verify_merkle_branch, DOMAIN_SYNC_COMMITTEE,
};
use crate::types::{EthClientState, EthConsensusState, LightClientUpdate, SyncCommittee};

/// Verified light-client update output ready to be committed via [`apply_update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedUpdate {
    pub consensus_state: EthConsensusState,
    pub finalized_period: u64,
    pub attested_period: u64,
    pub signature_period: u64,
    pub verified_votes: usize,
    pub next_sync_committee: Option<SyncCommittee>,
}

/// Verify an Ethereum Beacon Chain light-client update against `cs` and `trusted`.
pub fn verify_light_client_update(
    cs: &EthClientState,
    trusted: &EthConsensusState,
    update: &LightClientUpdate,
    now_secs: u64,
) -> Result<VerifiedUpdate, Error> {
    verify_update_inner(cs, trusted, update, now_secs, true)
}

fn verify_update_inner(
    cs: &EthClientState,
    trusted: &EthConsensusState,
    update: &LightClientUpdate,
    now_secs: u64,
    require_slot_advance: bool,
) -> Result<VerifiedUpdate, Error> {
    if cs.frozen {
        return Err(Error::ClientFrozen);
    }
    if now_secs > trusted.timestamp.saturating_add(cs.trusting_period_secs) {
        return Err(Error::Expired {
            trusted_timestamp: trusted.timestamp,
            now_secs,
            trusting_period_secs: cs.trusting_period_secs,
        });
    }
    if require_slot_advance && update.finalized_header.slot <= cs.finalized_slot {
        return Err(Error::SlotNotAdvancing);
    }
    if update.signature_slot <= update.attested_header.slot
        || update.attested_header.slot < update.finalized_header.slot
    {
        return Err(Error::SlotNotAdvancing);
    }

    // Enforce sync committee period continuity (cannot skip periods).
    let current_period = sync_committee_period(cs.finalized_slot);
    let finalized_period = sync_committee_period(update.finalized_header.slot);
    let attested_period = sync_committee_period(update.attested_header.slot);
    let sig_period = sync_committee_period(update.signature_slot);
    if finalized_period != current_period && finalized_period != current_period + 1 {
        return Err(Error::InvalidPeriod);
    }

    // Select active sync committee for `signature_slot`.
    let committee = if sig_period == current_period {
        &cs.current_sync_committee
    } else if sig_period == current_period + 1 {
        cs.next_sync_committee.as_ref().ok_or(Error::InvalidPeriod)?
    } else {
        return Err(Error::InvalidPeriod);
    };

    // 1. Verify >= 342/512 BLS12-381 sync committee signature over attested header root.
    let domain = compute_domain(
        DOMAIN_SYNC_COMMITTEE,
        cs.fork_version,
        &cs.genesis_validators_root,
    );
    let attested_root = update.attested_header.hash_tree_root();
    let signing_root = compute_signing_root(&attested_root, &domain);
    let verified_votes = verify_sync_committee_signature(
        &committee.pubkeys,
        &update.sync_committee_bits,
        &update.sync_committee_signature,
        &signing_root,
    )?;

    // 2. Verify finalized header is committed inside `attested_header.state_root`.
    let finalized_root = update.finalized_header.hash_tree_root();
    let (fin_depth, fin_index) = cs.fork_spec.finalized_root_gindex();
    if !verify_merkle_branch(
        &finalized_root,
        &update.finality_branch,
        fin_depth,
        fin_index,
        &update.attested_header.state_root,
    ) {
        return Err(Error::InvalidSszBranch("finalized_checkpoint.root"));
    }

    // 3. Verify execution payload header is committed inside `finalized_header.body_root`.
    let exec_root = update.execution_payload.hash_tree_root();
    let (exec_depth, exec_index) = cs.fork_spec.execution_payload_gindex();
    if !verify_merkle_branch(
        &exec_root,
        &update.execution_branch,
        exec_depth,
        exec_index,
        &update.finalized_header.body_root,
    ) {
        return Err(Error::InvalidSszBranch("body.execution_payload"));
    }

    // 4. If provided, verify `next_sync_committee` against `attested_header.state_root`.
    if let Some(ref next_sc) = update.next_sync_committee {
        let next_sc_root = hash_sync_committee(&next_sc.pubkeys, &next_sc.aggregate_pubkey)?;
        let (sc_depth, sc_index) = cs.fork_spec.next_sync_committee_gindex();
        if !verify_merkle_branch(
            &next_sc_root,
            &update.next_sync_committee_branch,
            sc_depth,
            sc_index,
            &update.attested_header.state_root,
        ) {
            return Err(Error::InvalidSszBranch("state.next_sync_committee"));
        }
    }

    let consensus_state = EthConsensusState {
        slot: update.finalized_header.slot,
        block_number: update.execution_payload.block_number,
        timestamp: update.execution_payload.timestamp,
        beacon_header_root: finalized_root,
        state_root: update.execution_payload.state_root,
    };

    Ok(VerifiedUpdate {
        consensus_state,
        finalized_period,
        attested_period,
        signature_period: sig_period,
        verified_votes,
        next_sync_committee: update.next_sync_committee.clone(),
    })
}

/// Apply a [`VerifiedUpdate`] to produce the new `(EthClientState, EthConsensusState)`,
/// rotating `current_sync_committee` iff `finalized_period == current_period + 1` and
/// recording `next_sync_committee` iff `attested_period == finalized_period` so that
/// `next_sync_committee` always corresponds strictly to `new_finalized_period + 1`.
pub fn apply_update(
    cs: &EthClientState,
    verified: &VerifiedUpdate,
) -> (EthClientState, EthConsensusState) {
    let mut next_cs = cs.clone();
    let current_period = sync_committee_period(cs.finalized_slot);
    if verified.finalized_period == current_period + 1 {
        if let Some(next_sc) = next_cs.next_sync_committee.take() {
            next_cs.current_sync_committee = next_sc;
        }
    }
    if verified.attested_period == verified.finalized_period {
        if let Some(ref nsc) = verified.next_sync_committee {
            next_cs.next_sync_committee = Some(nsc.clone());
        }
    }
    next_cs.finalized_slot = verified.consensus_state.slot;
    (next_cs, verified.consensus_state.clone())
}

/// Freeze the client if two valid updates at the exact same finalized slot commit to
/// conflicting `beacon_header_root` or execution `state_root`.
pub fn verify_misbehaviour(
    cs: &EthClientState,
    trusted: &EthConsensusState,
    u1: &LightClientUpdate,
    u2: &LightClientUpdate,
    now_secs: u64,
) -> Result<EthClientState, Error> {
    let v1 = verify_update_inner(cs, trusted, u1, now_secs, false)?;
    let v2 = verify_update_inner(cs, trusted, u2, now_secs, false)?;
    if v1.consensus_state.slot != v2.consensus_state.slot {
        return Err(Error::InvalidExecutionPayload("misbehaviour slots differ"));
    }
    if v1.consensus_state.beacon_header_root == v2.consensus_state.beacon_header_root
        && v1.consensus_state.state_root == v2.consensus_state.state_root
    {
        return Err(Error::ConflictingFinalizedRoot);
    }
    let mut frozen = cs.clone();
    frozen.frozen = true;
    Ok(frozen)
}
