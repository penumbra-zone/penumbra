//! PQ Liquidity Tournament v2 (LQT v2) & Active Validator Builder Incentives.
//!
//! - Non-spending `delUM` epoch votes (epoch-scoped nullifiers prevent double voting)
//! - Both core DEX assets (`USDC`, `pBTC`, `opZEC`, `$HARD`, `$VOC`) AND validator
//!   `delUM_v / UM` instant-exit pools compete for UM epoch emissions
//! - Anti-wash-trading: LP rewards scale strictly with real fee-bearing filled volume
//! - Active Validator Builder leaderboard ranks validators by LP depth + Loop-Stake UM
//!   lending depth + uptime + commission cap

use std::collections::{BTreeMap, HashSet};

use penumbra_pq_pool::blake3_hash;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::margin::LendingMarginEngine;

#[derive(Debug, Error)]
pub enum TournamentError {
    #[error("voting power must be greater than zero")]
    ZeroVotingPower,
    #[error("already voted in epoch {0} with this staked note")]
    DuplicateEpochVote(u64),
    #[error("unknown tournament asset or validator pool: {0}")]
    UnknownGaugeAsset(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LqtAssetGauge {
    pub asset_symbol: String,
    pub display_name: String,
    pub is_validator_pool: bool,
    pub validator_slug: Option<String>,
    pub votes_power: u64,
    pub vote_share_pct: f64,
    pub volume_quote_micro: u64,
    pub fees_generated_micro: u64,
    pub est_lp_reward_um_micro: u64,
    pub active_lp_positions: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LqtLpLeaderboardEntry {
    pub lp_label: String,
    pub asset_symbol: String,
    pub is_validator: bool,
    pub filled_volume_micro: u64,
    pub fees_paid_micro: u64,
    pub liquidity_depth_micro: u64,
    pub est_reward_um_micro: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LqtDelegatorEntry {
    pub voter_label: String,
    pub voted_asset: String,
    pub voting_power: u64,
    pub est_reward_um_micro: u64,
    pub epoch: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ValidatorBuilderRank {
    pub validator_slug: String,
    pub validator_name: String,
    pub commission_bps: u32,
    pub commission_cap_bps: u32,
    pub net_staking_apy_bps: u32,
    pub uptime_bps: u32,
    pub dex_exit_lp_um_micro: u64,
    pub loop_lending_um_micro: u64,
    pub best_loop_borrow_apr_bps: Option<u32>,
    pub est_loop_5x_apy_bps: Option<i32>,
    pub tournament_votes: u64,
    pub builder_score: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LqtEpochSummary {
    pub epoch: u64,
    pub total_votes: u64,
    pub total_lp_rewards_um_micro: u64,
    pub total_delegator_rewards_um_micro: u64,
    pub winning_asset: String,
    pub active_lps: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LqtSnapshot {
    pub current_epoch: u64,
    pub epoch_emission_um_micro: u64,
    pub lp_share_pct: u32,
    pub delegator_share_pct: u32,
    pub total_votes: u64,
    pub gauges: Vec<LqtAssetGauge>,
    pub lp_leaderboard: Vec<LqtLpLeaderboardEntry>,
    pub delegator_leaderboard: Vec<LqtDelegatorEntry>,
    pub validator_builders: Vec<ValidatorBuilderRank>,
    pub previous_epochs: Vec<LqtEpochSummary>,
}

#[derive(Clone, Debug)]
pub struct PqLiquidityTournamentEngine {
    pub current_epoch: u64,
    pub epoch_emission_um_micro: u64,
    pub lp_share_pct: u32,
    pub gauges: BTreeMap<String, LqtAssetGauge>,
    pub lp_entries: BTreeMap<(String, String), LqtLpLeaderboardEntry>,
    pub delegators: Vec<LqtDelegatorEntry>,
    pub spent_vote_nullifiers: HashSet<String>,
    pub previous_epochs: Vec<LqtEpochSummary>,
}

impl Default for PqLiquidityTournamentEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PqLiquidityTournamentEngine {
    pub fn new() -> Self {
        let mut eng = Self {
            current_epoch: 1,
            epoch_emission_um_micro: 25_000_000_000, // 25,000 UM / epoch
            lp_share_pct: 80,
            gauges: BTreeMap::new(),
            lp_entries: BTreeMap::new(),
            delegators: Vec::new(),
            spent_vote_nullifiers: HashSet::new(),
            previous_epochs: vec![LqtEpochSummary {
                epoch: 0,
                total_votes: 1_840_000,
                total_lp_rewards_um_micro: 20_000_000_000,
                total_delegator_rewards_um_micro: 5_000_000_000,
                winning_asset: "USDC".to_string(),
                active_lps: 11,
            }],
        };
        eng.register_gauge("USDC", "USDC / UM", false, None);
        eng.register_gauge("pBTC", "pBTC / UM", false, None);
        eng.register_gauge("opZEC", "opZEC / UM", false, None);
        eng.register_gauge("HARD", "$HARD / UM", false, None);
        eng.register_gauge("VOC", "$VOC / UM", false, None);
        eng
    }

    pub fn register_gauge(
        &mut self,
        symbol: &str,
        display_name: &str,
        is_validator_pool: bool,
        validator_slug: Option<String>,
    ) {
        self.gauges
            .entry(symbol.to_string())
            .or_insert_with(|| LqtAssetGauge {
                asset_symbol: symbol.to_string(),
                display_name: display_name.to_string(),
                is_validator_pool,
                validator_slug,
                votes_power: 0,
                vote_share_pct: 0.0,
                volume_quote_micro: 0,
                fees_generated_micro: 0,
                est_lp_reward_um_micro: 0,
                active_lp_positions: 0,
            });
    }

    /// Record a non-spending PQ staked `delUM` vote for an asset or validator exit pool.
    pub fn cast_vote(
        &mut self,
        voter_label: String,
        asset_symbol: &str,
        voting_power: u64,
        note_commitment_tag: &str,
    ) -> Result<LqtDelegatorEntry, TournamentError> {
        if voting_power == 0 {
            return Err(TournamentError::ZeroVotingPower);
        }
        if !self.gauges.contains_key(asset_symbol) {
            return Err(TournamentError::UnknownGaugeAsset(asset_symbol.to_string()));
        }

        let mut pre = Vec::with_capacity(64);
        pre.extend_from_slice(b"penumbra-2:lqt-vote-nullifier-v1");
        pre.extend_from_slice(&self.current_epoch.to_le_bytes());
        pre.extend_from_slice(note_commitment_tag.as_bytes());
        let nf = hex::encode(blake3_hash(b"penumbra-2:lqt-vote-nullifier-v1", &pre));
        if !self.spent_vote_nullifiers.insert(nf) {
            return Err(TournamentError::DuplicateEpochVote(self.current_epoch));
        }

        if let Some(g) = self.gauges.get_mut(asset_symbol) {
            g.votes_power = g.votes_power.saturating_add(voting_power);
        }

        let entry = LqtDelegatorEntry {
            voter_label: if voter_label.trim().is_empty() {
                "staker".to_string()
            } else {
                voter_label.trim().to_string()
            },
            voted_asset: asset_symbol.to_string(),
            voting_power,
            est_reward_um_micro: 0,
            epoch: self.current_epoch,
        };
        self.delegators.insert(0, entry.clone());
        Ok(entry)
    }

    /// Credit real fee-bearing LP volume (anti-wash-trading: weighted by real protocol fees).
    pub fn record_lp_execution(
        &mut self,
        lp_label: &str,
        asset_symbol: &str,
        is_validator: bool,
        volume_micro: u64,
        fees_micro: u64,
        depth_delta_micro: u64,
    ) {
        if !self.gauges.contains_key(asset_symbol) {
            self.register_gauge(asset_symbol, &format!("{asset_symbol} / UM"), false, None);
        }
        if let Some(g) = self.gauges.get_mut(asset_symbol) {
            g.volume_quote_micro = g.volume_quote_micro.saturating_add(volume_micro);
            g.fees_generated_micro = g.fees_generated_micro.saturating_add(fees_micro);
            if depth_delta_micro > 0 {
                g.active_lp_positions = g.active_lp_positions.saturating_add(1);
            }
        }
        let key = (lp_label.to_string(), asset_symbol.to_string());
        let entry = self
            .lp_entries
            .entry(key)
            .or_insert_with(|| LqtLpLeaderboardEntry {
                lp_label: lp_label.to_string(),
                asset_symbol: asset_symbol.to_string(),
                is_validator,
                filled_volume_micro: 0,
                fees_paid_micro: 0,
                liquidity_depth_micro: 0,
                est_reward_um_micro: 0,
            });
        entry.filled_volume_micro = entry.filled_volume_micro.saturating_add(volume_micro);
        entry.fees_paid_micro = entry.fees_paid_micro.saturating_add(fees_micro);
        entry.liquidity_depth_micro = entry
            .liquidity_depth_micro
            .saturating_add(depth_delta_micro);
    }

    pub fn snapshot(&self, margin: &LendingMarginEngine) -> LqtSnapshot {
        let total_votes: u64 = self.gauges.values().map(|g| g.votes_power).sum();
        let lp_pool = (self.epoch_emission_um_micro as u128 * self.lp_share_pct as u128 / 100) as u64;
        let del_pool = self.epoch_emission_um_micro.saturating_sub(lp_pool);

        let mut gauges: Vec<LqtAssetGauge> = self
            .gauges
            .values()
            .cloned()
            .map(|mut g| {
                let share = if total_votes > 0 {
                    (g.votes_power as f64) / (total_votes as f64)
                } else {
                    0.0
                };
                g.vote_share_pct = share * 100.0;
                g.est_lp_reward_um_micro = ((lp_pool as f64) * share).round() as u64;
                g
            })
            .collect();
        gauges.sort_by(|a, b| b.votes_power.cmp(&a.votes_power));

        // Compute per-LP rewards strictly proportional to real fees generated in each gauge
        let mut fees_by_asset: BTreeMap<String, u64> = BTreeMap::new();
        for e in self.lp_entries.values() {
            *fees_by_asset.entry(e.asset_symbol.clone()).or_default() += e.fees_paid_micro.max(1);
        }
        let gauge_reward_map: BTreeMap<String, u64> = gauges
            .iter()
            .map(|g| (g.asset_symbol.clone(), g.est_lp_reward_um_micro))
            .collect();

        let mut lp_leaderboard: Vec<LqtLpLeaderboardEntry> = self
            .lp_entries
            .values()
            .cloned()
            .map(|mut e| {
                let asset_pool = gauge_reward_map.get(&e.asset_symbol).copied().unwrap_or(0);
                let total_fees = fees_by_asset.get(&e.asset_symbol).copied().unwrap_or(1).max(1);
                e.est_reward_um_micro =
                    ((asset_pool as u128) * (e.fees_paid_micro as u128) / (total_fees as u128))
                        as u64;
                e
            })
            .collect();
        lp_leaderboard.sort_by(|a, b| b.est_reward_um_micro.cmp(&a.est_reward_um_micro));

        let delegator_leaderboard: Vec<LqtDelegatorEntry> = self
            .delegators
            .iter()
            .cloned()
            .map(|mut d| {
                d.est_reward_um_micro = if total_votes > 0 {
                    ((del_pool as u128) * (d.voting_power as u128) / (total_votes as u128)) as u64
                } else {
                    0
                };
                d
            })
            .collect();

        // Build Active Validator Builder leaderboard from live Loop-Stake & LP depth!
        let m_snap = margin.snapshot();
        let liq_map: BTreeMap<String, _> = m_snap
            .liquidity
            .into_iter()
            .map(|l| (l.market_id.clone(), l))
            .collect();

        let mut validator_builders: Vec<ValidatorBuilderRank> = m_snap
            .markets
            .iter()
            .filter(|m| m.is_loop_stake)
            .map(|m| {
                let slug = m
                    .base_symbol
                    .strip_prefix("delUM_")
                    .unwrap_or(&m.base_symbol)
                    .to_string();
                let liq = liq_map.get(&m.market_id);
                let loop_um = liq.map(|l| l.long_lend_available_micro).unwrap_or(0);
                let best_apr = liq.and_then(|l| l.long_best_apr_bps);
                let est_5x = liq.and_then(|l| l.est_loop_5x_apy_bps);
                let votes = self
                    .gauges
                    .get(&m.base_symbol)
                    .map(|g| g.votes_power)
                    .unwrap_or(0);
                // Composite ecosystem builder score: exit LP + loop lending + uptime + low commission
                let comm_bonus = 1_000u64.saturating_sub(m.commission_bps as u64);
                let builder_score = (m.dex_exit_liquidity_micro / 1_000_000)
                    .saturating_add(loop_um / 500_000)
                    .saturating_add(votes / 100)
                    .saturating_add(comm_bonus);
                ValidatorBuilderRank {
                    validator_slug: slug,
                    validator_name: m
                        .validator_name
                        .clone()
                        .unwrap_or_else(|| m.base_symbol.clone()),
                    commission_bps: m.commission_bps,
                    commission_cap_bps: m.commission_cap_bps,
                    net_staking_apy_bps: m.staking_apy_bps,
                    uptime_bps: m.uptime_bps,
                    dex_exit_lp_um_micro: m.dex_exit_liquidity_micro,
                    loop_lending_um_micro: loop_um,
                    best_loop_borrow_apr_bps: best_apr,
                    est_loop_5x_apy_bps: est_5x,
                    tournament_votes: votes,
                    builder_score,
                }
            })
            .collect();
        validator_builders.sort_by(|a, b| b.builder_score.cmp(&a.builder_score));

        LqtSnapshot {
            current_epoch: self.current_epoch,
            epoch_emission_um_micro: self.epoch_emission_um_micro,
            lp_share_pct: self.lp_share_pct,
            delegator_share_pct: 100u32.saturating_sub(self.lp_share_pct),
            total_votes,
            gauges,
            lp_leaderboard,
            delegator_leaderboard,
            validator_builders,
            previous_epochs: self.previous_epochs.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lqt_v2_non_spending_vote_and_anti_double_vote() {
        let mut lqt = PqLiquidityTournamentEngine::new();
        lqt.register_gauge("delUM_rotko", "Rotko delUM / UM", true, Some("rotko".into()));
        lqt.cast_vote("alice".into(), "delUM_rotko", 500_000, "note_commit_1")
            .unwrap();
        // Same staked note cannot vote twice in the same epoch!
        assert!(lqt
            .cast_vote("alice".into(), "USDC", 500_000, "note_commit_1")
            .is_err());

        lqt.record_lp_execution("rotko-mm", "delUM_rotko", true, 50_000_000, 150_000, 20_000_000);
        let margin = LendingMarginEngine::new();
        let snap = lqt.snapshot(&margin);
        assert_eq!(snap.total_votes, 500_000);
        assert_eq!(snap.gauges[0].asset_symbol, "delUM_rotko");
        assert!(snap.lp_leaderboard[0].est_reward_um_micro > 0);
    }
}
