//! 2-hop trustless Arbitrum One L1-settled rollup verification on top of finalized
//! Ethereum L1 state roots:
//! `Ethereum L1 finalized state_root -> RollupCore confirmed L2 block hash -> L2 RLP header -> Arbitrum Vault MPT`.

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::membership::{check_word, mapping_slot, verify_slot, Expect};
use crate::rlp;
use crate::types::{EthClientState, EthConsensusState, MembershipProof};
use crate::{keccak256, Address, Hash};

/// Pinned contract addresses and mapping base slots for Arbitrum One L1 -> L2 verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbitrumBridgeConfig {
    pub l1_rollup_contract: Address,
    pub l1_confirmed_l2_hash_slot: Hash,
    pub l2_vault_contract: Address,
    pub l2_commitments_slot: Hash,
}

/// 2-hop proof linking an Arbitrum L2 vault storage slot to a finalized Ethereum L1 state root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbitrumStateProof {
    pub l1_assertion_key: Hash,
    pub l1_rollup_proof: MembershipProof,
    pub l2_header_rlp: Vec<u8>,
    pub l2_vault_proof: MembershipProof,
}

/// Verified Arbitrum L2 execution block header fields extracted from canonical RLP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArbitrumL2Header {
    pub block_hash: Hash,
    pub state_root: Hash,
    pub block_number: u64,
    pub timestamp: u64,
}

/// Compute `block_hash = keccak256(rlp_bytes)` and strictly decode the Arbitrum L2 header.
pub fn decode_l2_header(rlp_bytes: &[u8]) -> Result<ArbitrumL2Header, Error> {
    let block_hash = keccak256(rlp_bytes);
    let elems = rlp::decode_list(rlp_bytes)?;
    if elems.len() < 15 {
        return Err(Error::InvalidExecutionPayload("L2 header has fewer than 15 RLP fields"));
    }
    let state_root = elems[3].fixed::<32>()?;
    let block_number = elems[8].u64()?;
    let timestamp = elems[11].u64()?;
    Ok(ArbitrumL2Header {
        block_hash,
        state_root,
        block_number,
        timestamp,
    })
}

fn verify_l2_anchor_on_l1(
    l1_cs: &EthClientState,
    l1_cons: &EthConsensusState,
    arb_cfg: &ArbitrumBridgeConfig,
    proof: &ArbitrumStateProof,
) -> Result<ArbitrumL2Header, Error> {
    if l1_cs.frozen {
        return Err(Error::ClientFrozen);
    }
    let l2_header = decode_l2_header(&proof.l2_header_rlp)?;
    let l1_slot = mapping_slot(&proof.l1_assertion_key, &arb_cfg.l1_confirmed_l2_hash_slot);
    let confirmed_hash = verify_slot(
        &l1_cons.state_root,
        &arb_cfg.l1_rollup_contract,
        &l1_slot,
        &proof.l1_rollup_proof,
    )?;
    if confirmed_hash != l2_header.block_hash {
        return Err(Error::HeaderHashMismatch);
    }
    Ok(l2_header)
}

/// Verify membership of `keccak256(value)` at `path` inside Arbitrum L2's vault contract,
/// anchored to Ethereum L1's finalized `l1_cons.state_root`.
pub fn verify_arbitrum_membership(
    l1_cs: &EthClientState,
    l1_cons: &EthConsensusState,
    arb_cfg: &ArbitrumBridgeConfig,
    proof: &ArbitrumStateProof,
    path: &[u8],
    value: &[u8],
) -> Result<ArbitrumL2Header, Error> {
    let l2_header = verify_l2_anchor_on_l1(l1_cs, l1_cons, arb_cfg, proof)?;
    let l2_slot = mapping_slot(&keccak256(path), &arb_cfg.l2_commitments_slot);
    let word = verify_slot(
        &l2_header.state_root,
        &arb_cfg.l2_vault_contract,
        &l2_slot,
        &proof.l2_vault_proof,
    )?;
    check_word(&word, &Expect::KeccakOf(value))?;
    Ok(l2_header)
}

/// Verify non-membership (zero word) at `path` inside Arbitrum L2's vault contract,
/// anchored to Ethereum L1's finalized `l1_cons.state_root`.
pub fn verify_arbitrum_non_membership(
    l1_cs: &EthClientState,
    l1_cons: &EthConsensusState,
    arb_cfg: &ArbitrumBridgeConfig,
    proof: &ArbitrumStateProof,
    path: &[u8],
) -> Result<ArbitrumL2Header, Error> {
    let l2_header = verify_l2_anchor_on_l1(l1_cs, l1_cons, arb_cfg, proof)?;
    let l2_slot = mapping_slot(&keccak256(path), &arb_cfg.l2_commitments_slot);
    let word = verify_slot(
        &l2_header.state_root,
        &arb_cfg.l2_vault_contract,
        &l2_slot,
        &proof.l2_vault_proof,
    )?;
    check_word(&word, &Expect::Absent)?;
    Ok(l2_header)
}
