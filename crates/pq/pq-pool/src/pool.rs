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

/// Live private governance tally for a proposal in `penumbra-2`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovTally {
    pub yes: u128,
    pub no: u128,
    pub abstain: u128,
}

/// Active Dutch auction record in `penumbra-2`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DutchAuctionRecord {
    pub auction_id: Hash32,
    pub input_asset: AssetId,
    pub output_asset: AssetId,
    pub input_amount: u64,
    pub min_output: u64,
    pub max_output: u64,
    pub start_height: u64,
    pub end_height: u64,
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
    /// Replay-protection set for claimed DEX swap commitments.
    #[serde(default)]
    pub claimed_swaps: HashSet<Hash32>,
    /// Closed & withdrawn DEX LP position IDs (prevents double close/withdraw).
    #[serde(default)]
    pub closed_positions: HashSet<Hash32>,
    #[serde(default)]
    pub withdrawn_positions: HashSet<Hash32>,
    /// Proposal-scoped nullifiers & tallies for private zero-knowledge governance voting.
    #[serde(default)]
    pub used_vote_nullifiers: HashSet<Hash32>,
    #[serde(default)]
    pub gov_tallies: BTreeMap<u64, GovTally>,
    /// Net delegated voting power tracked per validator.
    #[serde(default)]
    pub delegated_by_validator: BTreeMap<Hash32, u128>,
    /// Active & withdrawn Dutch auctions.
    #[serde(default)]
    pub active_auctions: BTreeMap<Hash32, DutchAuctionRecord>,
    #[serde(default)]
    pub withdrawn_auctions: HashSet<Hash32>,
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
            claimed_swaps: HashSet::new(),
            closed_positions: HashSet::new(),
            withdrawn_positions: HashSet::new(),
            used_vote_nullifiers: HashSet::new(),
            gov_tallies: BTreeMap::new(),
            delegated_by_validator: BTreeMap::new(),
            active_auctions: BTreeMap::new(),
            withdrawn_auctions: HashSet::new(),
        }
    }

    pub fn set_turnstile_cap(&mut self, asset_id: AssetId, max_supply: u64) {
        self.turnstile_caps.insert(asset_id, max_supply);
    }

    /// Deserialize `PqShieldedPool` from postcard bytes, falling back seamlessly to the pre-classical-actions
    /// v1 snapshot layout so live testnet notes are never lost across upgrades.
    pub fn from_postcard_compat(bytes: &[u8]) -> Option<Self> {
        if let Ok(v2) = postcard::from_bytes::<Self>(bytes) {
            return Some(v2);
        }
        #[derive(Deserialize)]
        struct PqShieldedPoolV1 {
            state_tree: PqStateTree,
            nullifiers: TachyonNullifierAccumulator,
            swap_outputs: BatchSwapOutputAccumulator,
            valid_anchors: HashSet<Hash32>,
            turnstile_caps: BTreeMap<AssetId, u64>,
            turnstile_migrated: BTreeMap<AssetId, u64>,
            penumbra1_spent_nfs: HashSet<Hash32>,
            frost_received_deposits: HashSet<(String, Hash32)>,
            pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
            ibcv2_received_packets: HashSet<(u64, u64)>,
            pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
            next_ibcv2_sequence: u64,
        }
        postcard::from_bytes::<PqShieldedPoolV1>(bytes)
            .ok()
            .map(|v1| Self {
                state_tree: v1.state_tree,
                nullifiers: v1.nullifiers,
                swap_outputs: v1.swap_outputs,
                valid_anchors: v1.valid_anchors,
                turnstile_caps: v1.turnstile_caps,
                turnstile_migrated: v1.turnstile_migrated,
                penumbra1_spent_nfs: v1.penumbra1_spent_nfs,
                frost_received_deposits: v1.frost_received_deposits,
                pending_frost_withdrawals: v1.pending_frost_withdrawals,
                ibcv2_received_packets: v1.ibcv2_received_packets,
                pending_ibcv2_packets: v1.pending_ibcv2_packets,
                next_ibcv2_sequence: v1.next_ibcv2_sequence,
                claimed_swaps: HashSet::new(),
                closed_positions: HashSet::new(),
                withdrawn_positions: HashSet::new(),
                used_vote_nullifiers: HashSet::new(),
                gov_tallies: BTreeMap::new(),
                delegated_by_validator: BTreeMap::new(),
                active_auctions: BTreeMap::new(),
                withdrawn_auctions: HashSet::new(),
            })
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
        let mut seen_claimed_swaps: HashSet<Hash32> = HashSet::new();
        let mut seen_closed_pos: HashSet<Hash32> = HashSet::new();
        let mut seen_withdrawn_pos: HashSet<Hash32> = HashSet::new();
        let mut seen_vote_nfs: HashSet<Hash32> = HashSet::new();
        let mut seen_withdrawn_auctions: HashSet<Hash32> = HashSet::new();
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
                ExternalValueFlow::DexSwapClaim { swap_commitment, .. } => {
                    if self.claimed_swaps.contains(swap_commitment)
                        || !seen_claimed_swaps.insert(*swap_commitment)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::DexPositionClose { position_id, .. } => {
                    if self.closed_positions.contains(position_id)
                        || !seen_closed_pos.insert(*position_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::DexPositionWithdraw { position_id, .. } => {
                    if self.withdrawn_positions.contains(position_id)
                        || !seen_withdrawn_pos.insert(*position_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::GovernanceDelegatorVote { vote_nullifier, .. } => {
                    if self.used_vote_nullifiers.contains(vote_nullifier)
                        || !seen_vote_nfs.insert(*vote_nullifier)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::DutchAuctionWithdraw { auction_id, .. } => {
                    if self.withdrawn_auctions.contains(auction_id)
                        || !seen_withdrawn_auctions.insert(*auction_id)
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
                ExternalValueFlow::DexSwapClaim { swap_commitment, .. } => {
                    self.claimed_swaps.insert(*swap_commitment);
                }
                ExternalValueFlow::DexPositionClose { position_id, .. } => {
                    self.closed_positions.insert(*position_id);
                }
                ExternalValueFlow::DexPositionWithdraw { position_id, .. } => {
                    self.withdrawn_positions.insert(*position_id);
                }
                ExternalValueFlow::StakeDelegate {
                    validator_id,
                    delegation_amount,
                    ..
                } => {
                    let entry = self
                        .delegated_by_validator
                        .entry(*validator_id)
                        .or_default();
                    *entry = entry.saturating_add(*delegation_amount as u128);
                }
                ExternalValueFlow::StakeUndelegate {
                    validator_id,
                    delegation_amount,
                    ..
                } => {
                    let entry = self
                        .delegated_by_validator
                        .entry(*validator_id)
                        .or_default();
                    *entry = entry.saturating_sub(*delegation_amount as u128);
                }
                ExternalValueFlow::GovernanceDelegatorVote {
                    proposal_id,
                    vote_choice,
                    voting_power,
                    vote_nullifier,
                    ..
                } => {
                    self.used_vote_nullifiers.insert(*vote_nullifier);
                    let tally = self.gov_tallies.entry(*proposal_id).or_default();
                    match *vote_choice {
                        0 => tally.abstain = tally.abstain.saturating_add(*voting_power as u128),
                        1 => tally.yes = tally.yes.saturating_add(*voting_power as u128),
                        2 => tally.no = tally.no.saturating_add(*voting_power as u128),
                        _ => {}
                    }
                }
                ExternalValueFlow::DutchAuctionSchedule {
                    auction_id,
                    input_asset,
                    output_asset,
                    input_amount,
                    min_output,
                    max_output,
                    start_height,
                    end_height,
                    ..
                } => {
                    self.active_auctions.insert(
                        *auction_id,
                        DutchAuctionRecord {
                            auction_id: *auction_id,
                            input_asset: *input_asset,
                            output_asset: *output_asset,
                            input_amount: *input_amount,
                            min_output: *min_output,
                            max_output: *max_output,
                            start_height: *start_height,
                            end_height: *end_height,
                        },
                    );
                }
                ExternalValueFlow::DutchAuctionWithdraw { auction_id, .. } => {
                    self.active_auctions.remove(auction_id);
                    self.withdrawn_auctions.insert(*auction_id);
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
