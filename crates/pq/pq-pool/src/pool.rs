//! `penumbra-2` coexisting shielded pool state machine:
//! - Maintains `PqStateTree` (`pq-tct`), `TachyonNullifierAccumulator`, and `BatchSwapOutputAccumulator`
//! - Enforces `PoolMigrate` turnstile caps against frozen `penumbra-1`
//! - Records `pZEC`/`pBTC` validator FROST custody withdrawal orders bound to finalized blocks

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::keys::{blake3_hash, AssetId, Hash32, Nullifier};
use crate::tree::{
    BatchSwapOutputAccumulator, BatchSwapOutputData, PqStateTree, TachyonNullifierAccumulator,
    MAX_TREE_LEAVES,
};
use crate::tx::{verify_tx_independent, ExternalValueFlow, PqPoolError, PqTransaction, TxVerifyMetrics};

/// Finalized withdrawal instruction queued for the validator set's `pd custody-signer` FROST session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFrostWithdrawal {
    pub chain_tag: String,
    pub asset_id: AssetId,
    pub amount: u64,
    pub destination_addr_hash: Hash32,
    pub tx_effect_hash: Hash32,
}

/// Outbound IBC v2 EVM packet committed into QMDB (`ibcv2/packets/{evm_chain_id}/{sequence}`)
/// for trustless BLAKE3 MMR inclusion verification on Ethereum / Base / Arbitrum / BNB Chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIbcV2Packet {
    pub sequence: u64,
    pub evm_chain_id: u64,
    pub token_contract: [u8; 20],
    pub asset_id: AssetId,
    pub amount: u64,
    pub recipient_evm_addr: [u8; 20],
    pub tx_effect_hash: Hash32,
}

impl PendingIbcV2Packet {
    pub fn qmdb_key(&self) -> Vec<u8> {
        format!("ibcv2/packets/{}/{}", self.evm_chain_id, self.sequence).into_bytes()
    }
}

/// Live `penumbra-2` post-quantum shielded pool state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqShieldedPool {
    pub state_tree: PqStateTree,
    pub nullifiers: TachyonNullifierAccumulator,
    pub swap_outputs: BatchSwapOutputAccumulator,
    pub valid_anchors: HashSet<Hash32>,
    /// Publicly audited per-asset `penumbra-1 -> penumbra-2` turnstile caps (prevents silent
    /// `penumbra-1` discrete-log inflation from overflowing into `penumbra-2`).
    pub turnstile_caps: BTreeMap<AssetId, u64>,
    pub turnstile_migrated: BTreeMap<AssetId, u64>,
    pub penumbra1_spent_nfs: HashSet<Hash32>,
    /// Replay-protection set for inbound FROST custody deposits `(chain_tag, source_txid)`.
    #[serde(default)]
    pub frost_received_deposits: HashSet<(String, Hash32)>,
    pub pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
    /// Replay-protection set for inbound IBC v2 EVM deposits `(evm_chain_id, packet_seq)`.
    pub ibcv2_received_packets: HashSet<(u64, u64)>,
    /// Outbound IBC v2 EVM withdrawal packets (committed into QMDB for MMR inclusion proofs).
    pub pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
    pub next_ibcv2_sequence: u64,
}

impl Default for PqShieldedPool {
    fn default() -> Self {
        Self::new()
    }
}

impl PqShieldedPool {
    pub fn new() -> Self {
        let state_tree = PqStateTree::new();
        let mut valid_anchors = HashSet::new();
        valid_anchors.insert(state_tree.root());
        Self {
            state_tree,
            nullifiers: TachyonNullifierAccumulator::new(),
            swap_outputs: BatchSwapOutputAccumulator::new(),
            valid_anchors,
            turnstile_caps: BTreeMap::new(),
            turnstile_migrated: BTreeMap::new(),
            penumbra1_spent_nfs: HashSet::new(),
            frost_received_deposits: HashSet::new(),
            pending_frost_withdrawals: Vec::new(),
            ibcv2_received_packets: HashSet::new(),
            pending_ibcv2_packets: Vec::new(),
            next_ibcv2_sequence: 0,
        }
    }

    pub fn set_turnstile_cap(&mut self, asset_id: AssetId, max_supply: u64) {
        self.turnstile_caps.insert(asset_id, max_supply);
    }

    /// Verify and apply a `penumbra-2` transaction atomically.
    pub fn apply_tx(&mut self, tx: &PqTransaction) -> Result<TxVerifyMetrics, PqPoolError> {
        // Enforce Tachyon active-epoch binding so spends from pruned epochs can NEVER replay!
        if tx.body.epoch != self.nullifiers.current_epoch {
            return Err(PqPoolError::InvalidEpoch {
                expected: self.nullifiers.current_epoch,
                got: tx.body.epoch,
            });
        }
        // Guard state commitment tree capacity before mutating anything.
        if self
            .state_tree
            .len()
            .saturating_add(tx.body.output_commitments.len() as u64)
            > MAX_TREE_LEAVES
        {
            return Err(PqPoolError::TreeFull);
        }

        let metrics = verify_tx_independent(tx, &self.valid_anchors, |nf| {
            self.nullifiers.contains_active(nf)
        })?;

        // Atomic pre-commit validation across ALL flows (blocks cross-tx AND within-tx replay/cap bypass!)
        let mut seen_p1_nfs: HashSet<Hash32> = HashSet::new();
        let mut seen_frost_deposits: HashSet<(String, Hash32)> = HashSet::new();
        let mut seen_ibcv2_packets: HashSet<(u64, u64)> = HashSet::new();
        let mut batch_migrated: BTreeMap<AssetId, u128> = BTreeMap::new();

        for flow in &tx.body.external_flows {
            match flow {
                ExternalValueFlow::PoolMigrateIn {
                    asset_id,
                    amount,
                    penumbra1_nullifier,
                } => {
                    if self.penumbra1_spent_nfs.contains(penumbra1_nullifier)
                        || !seen_p1_nfs.insert(*penumbra1_nullifier)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let acc = batch_migrated.entry(*asset_id).or_default();
                    *acc = acc.saturating_add(*amount as u128);
                    if let Some(&cap) = self.turnstile_caps.get(asset_id) {
                        let cur = self.turnstile_migrated.get(asset_id).copied().unwrap_or(0) as u128;
                        if cur.saturating_add(*acc) > cap as u128 {
                            return Err(PqPoolError::TurnstileCapExceeded);
                        }
                    }
                }
                ExternalValueFlow::FrostBridgeMint {
                    chain_tag,
                    source_txid,
                    ..
                } => {
                    let key = (chain_tag.clone(), *source_txid);
                    if self.frost_received_deposits.contains(&key)
                        || !seen_frost_deposits.insert(key)
                    {
                        return Err(PqPoolError::DuplicateBridgeDeposit);
                    }
                }
                ExternalValueFlow::IbcV2EvmMint {
                    evm_chain_id,
                    packet_seq,
                    ..
                } => {
                    let key = (*evm_chain_id, *packet_seq);
                    if self.ibcv2_received_packets.contains(&key)
                        || !seen_ibcv2_packets.insert(key)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                _ => {}
            }
        }

        // Commit nullifiers, notes, turnstile accounting, and FROST/IBC bridge records
        let effect_hash = tx.body.effect_hash();
        for &nf in &tx.body.nullifiers {
            self.nullifiers.insert(nf);
        }
        for &cm in &tx.body.output_commitments {
            let _ = self.state_tree.try_insert(cm);
        }
        for flow in &tx.body.external_flows {
            match flow {
                ExternalValueFlow::PoolMigrateIn {
                    asset_id,
                    amount,
                    penumbra1_nullifier,
                } => {
                    self.penumbra1_spent_nfs.insert(*penumbra1_nullifier);
                    let entry = self.turnstile_migrated.entry(*asset_id).or_default();
                    *entry = entry.saturating_add(*amount);
                }
                ExternalValueFlow::FrostBridgeMint {
                    chain_tag,
                    source_txid,
                    ..
                } => {
                    self.frost_received_deposits
                        .insert((chain_tag.clone(), *source_txid));
                }
                ExternalValueFlow::FrostBridgeBurn {
                    chain_tag,
                    asset_id,
                    amount,
                    destination_addr_hash,
                } => {
                    self.pending_frost_withdrawals.push(PendingFrostWithdrawal {
                        chain_tag: chain_tag.clone(),
                        asset_id: *asset_id,
                        amount: *amount,
                        destination_addr_hash: *destination_addr_hash,
                        tx_effect_hash: effect_hash,
                    });
                }
                ExternalValueFlow::IbcV2EvmMint {
                    evm_chain_id,
                    packet_seq,
                    ..
                } => {
                    self.ibcv2_received_packets.insert((*evm_chain_id, *packet_seq));
                }
                ExternalValueFlow::IbcV2EvmBurn {
                    evm_chain_id,
                    token_contract,
                    asset_id,
                    amount,
                    recipient_evm_addr,
                } => {
                    let sequence = self.next_ibcv2_sequence;
                    self.next_ibcv2_sequence = self.next_ibcv2_sequence.saturating_add(1);
                    self.pending_ibcv2_packets.push(PendingIbcV2Packet {
                        sequence,
                        evm_chain_id: *evm_chain_id,
                        token_contract: *token_contract,
                        asset_id: *asset_id,
                        amount: *amount,
                        recipient_evm_addr: *recipient_evm_addr,
                        tx_effect_hash: effect_hash,
                    });
                }
                _ => {}
            }
        }
        self.valid_anchors.insert(self.state_tree.root());
        Ok(metrics)
    }

    pub fn record_batch_swap_output(&mut self, bsod: &BatchSwapOutputData) -> u64 {
        self.swap_outputs.record(bsod)
    }

    /// Tachyon epoch transition: seal and prune active nullifiers into a 32-byte accumulator root.
    pub fn advance_epoch(&mut self) -> (u64, Hash32, u64, Vec<Nullifier>) {
        self.nullifiers.seal_and_prune_epoch()
    }

    /// Compute the 32-byte combined state root of `penumbra-2` (for Simplex consensus headers).
    pub fn state_root(&self) -> Hash32 {
        let mut buf = Vec::with_capacity(104);
        buf.extend_from_slice(&self.state_tree.root());
        buf.extend_from_slice(&self.nullifiers.historical_accumulator_root);
        buf.extend_from_slice(&self.swap_outputs.root());
        buf.extend_from_slice(&self.nullifiers.current_epoch.to_le_bytes());
        blake3_hash(b"penumbra2-pool-state-root", &buf)
    }
}
