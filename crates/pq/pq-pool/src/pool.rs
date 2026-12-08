//! `penumbra-2` coexisting shielded pool state machine:
//! - Maintains `PqStateTree` (`pq-tct`), `TachyonNullifierAccumulator`, and `BatchSwapOutputAccumulator`
//! - Enforces `PoolMigrate` turnstile caps against frozen `penumbra-1`
//! - Records `pZEC`/`pBTC` validator FROST custody withdrawal orders bound to finalized blocks

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::keys::{blake3_hash, AssetId, Hash32, Nullifier};
use crate::tree::{BatchSwapOutputAccumulator, BatchSwapOutputData, PqStateTree, TachyonNullifierAccumulator};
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
    pub pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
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
            pending_frost_withdrawals: Vec::new(),
        }
    }

    pub fn set_turnstile_cap(&mut self, asset_id: AssetId, max_supply: u64) {
        self.turnstile_caps.insert(asset_id, max_supply);
    }

    /// Verify and apply a `penumbra-2` transaction atomically.
    pub fn apply_tx(&mut self, tx: &PqTransaction) -> Result<TxVerifyMetrics, PqPoolError> {
        let metrics = verify_tx_independent(tx, &self.valid_anchors, |nf| {
            self.nullifiers.contains_active(nf)
        })?;

        // Enforce PoolMigrate turnstile caps & no duplicate penumbra-1 migrations
        for flow in &tx.body.external_flows {
            if let ExternalValueFlow::PoolMigrateIn {
                asset_id,
                amount,
                penumbra1_nullifier,
            } = flow
            {
                if self.penumbra1_spent_nfs.contains(penumbra1_nullifier) {
                    return Err(PqPoolError::NullifierAlreadySpent);
                }
                if let Some(&cap) = self.turnstile_caps.get(asset_id) {
                    let cur = self.turnstile_migrated.get(asset_id).copied().unwrap_or(0);
                    if cur.saturating_add(*amount) > cap {
                        return Err(PqPoolError::TurnstileCapExceeded);
                    }
                }
            }
        }

        // Commit nullifiers, notes, turnstile accounting, and FROST bridge withdrawals
        let effect_hash = tx.body.effect_hash();
        for &nf in &tx.body.nullifiers {
            self.nullifiers.insert(nf);
        }
        for &cm in &tx.body.output_commitments {
            self.state_tree.insert(cm);
        }
        for flow in &tx.body.external_flows {
            match flow {
                ExternalValueFlow::PoolMigrateIn {
                    asset_id,
                    amount,
                    penumbra1_nullifier,
                } => {
                    self.penumbra1_spent_nfs.insert(*penumbra1_nullifier);
                    *self.turnstile_migrated.entry(*asset_id).or_default() += *amount;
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
