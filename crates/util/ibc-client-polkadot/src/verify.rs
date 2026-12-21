//! Polkadot Relay Chain (BEEFY + MMR) + Asset Hub Parachain light client state machine.

use serde::{Deserialize, Serialize};

use crate::beefy::{verify_beefy_commitment, BeefyAuthoritySet, SignedBeefyCommitment};
use crate::error::Error;
use crate::mmr::{
    verify_mmr_leaf, verify_parachain_head, MmrInclusionProof, MmrLeaf, ParachainHeadProof,
};
use crate::trie::{verify_trie_membership, verify_trie_non_membership};
use crate::Hash;

/// Trusted Polkadot BEEFY + Asset Hub parachain light client state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolkadotClientState {
    pub chain_id: String,
    pub para_id: u32,
    pub latest_relay_block: u32,
    pub current_authority_set: BeefyAuthoritySet,
    pub next_authority_set: Option<BeefyAuthoritySet>,
    pub frozen: bool,
}

/// Trusted Polkadot finalized MMR consensus state at `relay_block`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolkadotConsensusState {
    pub relay_block: u32,
    pub mmr_root: Hash,
    pub parachain_heads_root: Hash,
}

/// Full BEEFY finality update bundling signed commitment, MMR leaf, and MMR proof.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeefyUpdate {
    pub signed_commitment: SignedBeefyCommitment,
    pub mmr_leaf: MmrLeaf,
    pub mmr_proof: MmrInclusionProof,
}

/// Verified BEEFY update ready to commit via [`apply_update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedBeefyUpdate {
    pub consensus_state: PolkadotConsensusState,
    pub used_set_id: u64,
    pub next_authority_set: BeefyAuthoritySet,
    pub verified_votes: usize,
}

/// Verify a BEEFY update against `cs` (enforcing block advance, authority set rotation,
/// `> 2/3` secp256k1 quorum, and MMR leaf inclusion).
pub fn verify_beefy_update(
    cs: &PolkadotClientState,
    update: &BeefyUpdate,
) -> Result<VerifiedBeefyUpdate, Error> {
    verify_update_inner(cs, update, true)
}

fn verify_update_inner(
    cs: &PolkadotClientState,
    update: &BeefyUpdate,
    require_advance: bool,
) -> Result<VerifiedBeefyUpdate, Error> {
    if cs.frozen {
        return Err(Error::ClientFrozen);
    }
    let block_num = update.signed_commitment.commitment.block_number;
    if require_advance && block_num <= cs.latest_relay_block {
        return Err(Error::BlockNotAdvancing);
    }
    let set_id = update.signed_commitment.commitment.validator_set_id;
    let active_set = if set_id == cs.current_authority_set.id {
        &cs.current_authority_set
    } else if let Some(ref next) = cs.next_authority_set {
        if set_id == next.id {
            next
        } else {
            return Err(Error::InvalidAuthoritySet);
        }
    } else {
        return Err(Error::InvalidAuthoritySet);
    };

    let (mmr_root, verified_votes) =
        verify_beefy_commitment(&update.signed_commitment, active_set)?;
    verify_mmr_leaf(&mmr_root, &update.mmr_leaf, &update.mmr_proof)?;
    let next_set = &update.mmr_leaf.beefy_next_authority_set;
    if next_set.id != active_set.id.saturating_add(1) || next_set.len == 0 {
        return Err(Error::InvalidAuthoritySet);
    }

    Ok(VerifiedBeefyUpdate {
        consensus_state: PolkadotConsensusState {
            relay_block: block_num,
            mmr_root,
            parachain_heads_root: update.mmr_leaf.parachain_heads_root,
        },
        used_set_id: set_id,
        next_authority_set: update.mmr_leaf.beefy_next_authority_set.clone(),
        verified_votes,
    })
}

/// Apply a verified BEEFY update, rotating `current_authority_set` when advancing to the next set.
pub fn apply_update(
    cs: &PolkadotClientState,
    verified: &VerifiedBeefyUpdate,
) -> (PolkadotClientState, PolkadotConsensusState) {
    let mut next_cs = cs.clone();
    if verified.used_set_id != cs.current_authority_set.id {
        if let Some(rotated) = next_cs.next_authority_set.take() {
            next_cs.current_authority_set = rotated;
        }
    }
    if verified.next_authority_set.id == next_cs.current_authority_set.id.saturating_add(1)
        && verified.next_authority_set.len > 0
    {
        next_cs.next_authority_set = Some(verified.next_authority_set.clone());
    }
    next_cs.latest_relay_block = verified.consensus_state.relay_block;
    (next_cs, verified.consensus_state.clone())
}

/// Freeze the client if two valid BEEFY updates commit to different MMR roots at the same relay block.
pub fn verify_misbehaviour(
    cs: &PolkadotClientState,
    u1: &BeefyUpdate,
    u2: &BeefyUpdate,
) -> Result<PolkadotClientState, Error> {
    let v1 = verify_update_inner(cs, u1, false)?;
    let v2 = verify_update_inner(cs, u2, false)?;
    if v1.consensus_state.relay_block != v2.consensus_state.relay_block
        || v1.consensus_state.mmr_root == v2.consensus_state.mmr_root
    {
        return Err(Error::ConflictingCommitment);
    }
    let mut frozen = cs.clone();
    frozen.frozen = true;
    Ok(frozen)
}

/// Full 2-hop Asset Hub membership check:
/// `BEEFY parachain_heads_root -> Asset Hub header -> Blake2-256 Radix-16 state trie (V0/V1)`.
pub fn verify_parachain_membership(
    cs: &PolkadotClientState,
    cons: &PolkadotConsensusState,
    para_proof: &ParachainHeadProof,
    trie_key: &[u8],
    expected_value: &[u8],
    trie_proof: &[Vec<u8>],
) -> Result<(), Error> {
    if cs.frozen {
        return Err(Error::ClientFrozen);
    }
    let header = verify_parachain_head(&cons.parachain_heads_root, cs.para_id, para_proof)?;
    verify_trie_membership(&header.state_root, trie_key, expected_value, trie_proof)
}

/// Full 2-hop Asset Hub non-membership check against `cons.parachain_heads_root`.
pub fn verify_parachain_non_membership(
    cs: &PolkadotClientState,
    cons: &PolkadotConsensusState,
    para_proof: &ParachainHeadProof,
    trie_key: &[u8],
    trie_proof: &[Vec<u8>],
) -> Result<(), Error> {
    if cs.frozen {
        return Err(Error::ClientFrozen);
    }
    let header = verify_parachain_head(&cons.parachain_heads_root, cs.para_id, para_proof)?;
    verify_trie_non_membership(&header.state_root, trie_key, trie_proof)
}
