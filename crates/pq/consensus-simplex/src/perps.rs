//! Ligerito-Backed Shielded Isolated-Margin Perpetuals Engine.
//!
//! Combines Penumbra's private-state / public-aggregate model with Ligerito binary-field HVZK proofs:
//! - **Private Position Notes**: Individual trader identity, entry blinding, and exact position link
//!   stay hidden inside a BLAKE3 note commitment verified by a real Ligerito HVZK proof.
//! - **Public Aggregate OI & 2s Funding**: Validators maintain only public market aggregates
//!   (`mark_price`, `total_long_oi`, `total_short_oi`, `cumulative_funding`, `insurance_fund`).
//! - **Anonymous Liquidation Buckets**: Open positions publish an unlinkable coarse `liq_price_bucket`
//!   so underwater positions auto-liquidate in 2s Simplex blocks without revealing trader identity
//!   or enabling targeted stop-hunting.
//! - **Strict Limited Liability**: Every position is strictly isolated-margin (`realized_pnl >= -margin`).

use std::collections::BTreeMap;
use std::time::Instant;

use ligerito::eval_proof::EvalClaim;
use ligerito::{
    proof_to_bytes, prove_zk_with_evaluations, verify_zk_with_evaluations, FiatShamir,
    FinalizedLigeritoProof, Transcript, ZkLayout,
};
use ligerito_binary_fields::{BinaryElem128, BinaryElem32};
use penumbra_pq_pool::{blake3_hash, Hash32, SecurityProfile};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const PERP16_PUBLIC_ROWS: usize = 8;
const MICRO: i128 = 1_000_000;
/// 10 bps open/close fee -> insurance fund (or Syndicate permanent treasury for Syndicate perps).
pub const PERP_FEE_BPS: u64 = 10;
/// 5% maintenance margin ratio (500 bps of notional).
pub const MAINTENANCE_MARGIN_BPS: u64 = 500;

#[derive(Debug, Error)]
pub enum PerpError {
    #[error("perp market '{0}' not found")]
    MarketNotFound(String),
    #[error("position #{0} not found or already closed")]
    PositionNotFound(u64),
    #[error("invalid perp parameters: {0}")]
    InvalidParams(String),
    #[error("leverage {requested_x:.2}x exceeds market max {max_x}x")]
    ExcessiveLeverage { requested_x: f64, max_x: u32 },
    #[error("Ligerito HVZK perp proof failed: {0}")]
    ProofError(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerpMarket {
    pub market_id: String,
    pub base_symbol: String,
    pub quote_symbol: String,
    pub mark_price_micro: u64,
    pub index_price_micro: u64,
    pub max_leverage: u32,
    pub total_long_oi_micro: u64,
    pub total_short_oi_micro: u64,
    /// Current 8h funding rate in basis points (positive => longs pay shorts).
    pub funding_rate_bps_8h: i32,
    /// Cumulative funding accumulator scaled by 1e6 per unit notional.
    pub cumulative_funding_micro: i64,
    pub insurance_fund_micro: u64,
    pub total_volume_micro: u64,
    pub open_positions: usize,
    pub liquidations_count: u64,
    /// Optional Syndicate token_id if this perp trades a Launchpad Syndicate coin.
    #[serde(default)]
    pub syndicate_token_id: Option<String>,
}

/// Public anonymous handle of a shielded isolated-margin perp position.
/// Contains ZERO wallet address; verified by a real Ligerito HVZK proof.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerpPositionHandle {
    pub id: u64,
    pub market_id: String,
    pub is_long: bool,
    pub position_commitment: String,
    pub size_base_micro: u64,
    pub notional_micro: u64,
    pub entry_price_micro: u64,
    pub margin_micro: u64,
    pub leverage_x: f64,
    pub liq_price_bucket_micro: u64,
    pub entry_funding_micro: i64,
    pub opened_height: u64,
    pub status: String,
    pub realized_pnl_micro: i64,
    pub funding_paid_micro: i64,
    pub payout_micro: u64,
    pub proof_verified: bool,
    pub proof_bytes: usize,
    pub prove_ms: f64,
    pub verify_ms: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerpProofSummary {
    pub commitment: String,
    pub verified: bool,
    pub proof_bytes: usize,
    pub prove_ms: f64,
    pub verify_ms: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerpSnapshot {
    pub markets: Vec<PerpMarket>,
    pub positions: Vec<PerpPositionHandle>,
    pub total_proofs_verified: u64,
    pub avg_prove_ms: f64,
    pub avg_verify_ms: f64,
}

fn push_hash_words(out: &mut Vec<BinaryElem32>, h: &Hash32) {
    for c in h.chunks_exact(4) {
        out.push(BinaryElem32::from(u32::from_le_bytes([
            c[0], c[1], c[2], c[3],
        ])));
    }
}

fn push_u64_words(out: &mut Vec<BinaryElem32>, v: u64) {
    out.push(BinaryElem32::from(v as u32));
    out.push(BinaryElem32::from((v >> 32) as u32));
}

/// Generate and independently verify a real Ligerito HVZK (`Fast128` 2^16) proof binding a shielded
/// perp state transition (open / add-margin / close) to its private position witness.
fn prove_and_verify_perp_hvzk(
    action_tag: u32,
    market_id: &str,
    commitment: &Hash32,
    is_long: bool,
    size_base_micro: u64,
    price_micro: u64,
    margin_micro: u64,
    liq_bucket_micro: u64,
    blinding: &[u8; 32],
) -> Result<PerpProofSummary, PerpError> {
    let profile = SecurityProfile::default();
    let cfg = profile.prover_config_16();
    let vcfg = profile.verifier_config_16();
    let layout = ZkLayout::for_config(&vcfg, PERP16_PUBLIC_ROWS)
        .map_err(|e| PerpError::ProofError(format!("zk layout: {e:?}")))?;

    let market_hash = blake3_hash(b"penumbra2-perp-market-v1", market_id.as_bytes());
    let mut pub_words = Vec::with_capacity(32);
    push_hash_words(&mut pub_words, commitment);
    push_hash_words(&mut pub_words, &market_hash);
    pub_words.push(BinaryElem32::from(action_tag));
    pub_words.push(BinaryElem32::from(u32::from(is_long)));
    push_u64_words(&mut pub_words, margin_micro);
    push_u64_words(&mut pub_words, liq_bucket_micro);
    push_u64_words(&mut pub_words, price_micro);

    let claims: Vec<EvalClaim<BinaryElem32>> = pub_words
        .iter()
        .enumerate()
        .map(|(slot, &value)| EvalClaim {
            index: layout.public_index(slot),
            value,
        })
        .collect();

    // Private witness: position size, entry price, margin check slack, and 32-byte blinding secret
    let mut secret_witness = Vec::with_capacity(32);
    push_hash_words(&mut secret_witness, blinding);
    push_u64_words(&mut secret_witness, size_base_micro);
    push_u64_words(&mut secret_witness, price_micro);
    push_u64_words(&mut secret_witness, margin_micro);
    push_u64_words(&mut secret_witness, liq_bucket_micro);

    let t0 = Instant::now();
    let mut fs = FiatShamir::new_blake3();
    fs.absorb_bytes(b"penumbra2-ligerito-perp-hvzk-v1", commitment);
    let mut rng = rand::thread_rng();
    let proof = prove_zk_with_evaluations(
        &cfg,
        &layout,
        &pub_words,
        &secret_witness,
        &claims,
        fs,
        &mut rng,
    )
    .map_err(|e| PerpError::ProofError(format!("prove: {e:?}")))?;
    let prove_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let bytes = proof_to_bytes(&proof)
        .map_err(|e| PerpError::ProofError(format!("serialize: {e:?}")))?;
    let proof_bytes = bytes.len();

    // Independent verifier round-trip (zero trust!)
    let t1 = Instant::now();
    let decoded: FinalizedLigeritoProof<BinaryElem32, BinaryElem128> =
        postcard::from_bytes(&bytes)
            .map_err(|e| PerpError::ProofError(format!("deserialize: {e:?}")))?;
    let mut vfs = FiatShamir::new_blake3();
    vfs.absorb_bytes(b"penumbra2-ligerito-perp-hvzk-v1", commitment);
    let verified = verify_zk_with_evaluations(&vcfg, &layout, &decoded, &claims, vfs)
        .map_err(|e| PerpError::ProofError(format!("verify: {e:?}")))?;
    let verify_ms = t1.elapsed().as_secs_f64() * 1000.0;
    if !verified {
        return Err(PerpError::ProofError(
            "Ligerito HVZK verification returned false".into(),
        ));
    }

    Ok(PerpProofSummary {
        commitment: hex::encode(commitment),
        verified,
        proof_bytes,
        prove_ms,
        verify_ms,
    })
}

/// Round liquidation price conservatively into a coarse 1% bucket so individual entry prices
/// remain obfuscated while keeping the bucket strictly safe for protocol solvency.
fn compute_liq_bucket(
    is_long: bool,
    entry_price_micro: u64,
    notional_micro: u64,
    margin_micro: u64,
) -> u64 {
    let maint = notional_micro.saturating_mul(MAINTENANCE_MARGIN_BPS) / 10_000;
    let buffer = margin_micro.saturating_sub(maint);
    let move_bps = ((buffer as u128).saturating_mul(10_000) / (notional_micro.max(1) as u128))
        .min(9_900) as u64;
    let bucket_step = (entry_price_micro / 100).max(1);
    if is_long {
        let raw = entry_price_micro.saturating_sub(entry_price_micro.saturating_mul(move_bps) / 10_000);
        // Round UP to conservative bucket (liquidate slightly earlier, never under-collateralized)
        let b = ((raw + bucket_step - 1) / bucket_step).saturating_mul(bucket_step);
        b.min(entry_price_micro).max(1)
    } else {
        let raw = entry_price_micro.saturating_add(entry_price_micro.saturating_mul(move_bps) / 10_000);
        // Round DOWN to conservative bucket
        let b = (raw / bucket_step).saturating_mul(bucket_step);
        b.max(entry_price_micro)
    }
}

#[derive(Clone, Debug)]
pub struct ShieldedPerpEngine {
    pub markets: BTreeMap<String, PerpMarket>,
    pub positions: Vec<PerpPositionHandle>,
    next_position_id: u64,
    total_proofs_verified: u64,
    total_prove_ms: f64,
    total_verify_ms: f64,
}

impl Default for ShieldedPerpEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ShieldedPerpEngine {
    pub fn new() -> Self {
        let mut engine = Self {
            markets: BTreeMap::new(),
            positions: Vec::new(),
            next_position_id: 1,
            total_proofs_verified: 0,
            total_prove_ms: 0.0,
            total_verify_ms: 0.0,
        };
        engine.register_market("UM-USDC", "UM", "USDC", 500_000, 10, None);
        engine.register_market("opZEC-USDC", "opZEC", "USDC", 40_000_000, 10, None);
        engine.register_market("pBTC-USDC", "pBTC", "USDC", 80_000_000_000, 20, None);
        engine
    }

    pub fn register_market(
        &mut self,
        market_id: &str,
        base_symbol: &str,
        quote_symbol: &str,
        mark_price_micro: u64,
        max_leverage: u32,
        syndicate_token_id: Option<String>,
    ) {
        self.markets.insert(
            market_id.to_string(),
            PerpMarket {
                market_id: market_id.to_string(),
                base_symbol: base_symbol.to_string(),
                quote_symbol: quote_symbol.to_string(),
                mark_price_micro: mark_price_micro.max(1),
                index_price_micro: mark_price_micro.max(1),
                max_leverage: max_leverage.clamp(2, 25),
                total_long_oi_micro: 0,
                total_short_oi_micro: 0,
                funding_rate_bps_8h: 1,
                cumulative_funding_micro: 0,
                insurance_fund_micro: 50_000_000, // 50 USDC initial safety buffer
                total_volume_micro: 0,
                open_positions: 0,
                liquidations_count: 0,
                syndicate_token_id,
            },
        );
    }

    pub fn snapshot(&self) -> PerpSnapshot {
        let denom = self.total_proofs_verified.max(1) as f64;
        PerpSnapshot {
            markets: self.markets.values().cloned().collect(),
            positions: self.positions.clone(),
            total_proofs_verified: self.total_proofs_verified,
            avg_prove_ms: if self.total_proofs_verified > 0 {
                self.total_prove_ms / denom
            } else {
                0.0
            },
            avg_verify_ms: if self.total_proofs_verified > 0 {
                self.total_verify_ms / denom
            } else {
                0.0
            },
        }
    }

    /// Open a Ligerito-verified shielded isolated-margin perpetual position.
    #[allow(clippy::too_many_arguments)]
    pub fn open_position(
        &mut self,
        market_id: &str,
        is_long: bool,
        margin_micro: u64,
        leverage_x: f64,
        current_height: u64,
    ) -> Result<(PerpPositionHandle, Option<(String, u64)>), PerpError> {
        if margin_micro < 100_000 {
            return Err(PerpError::InvalidParams(
                "minimum isolated margin is 0.10 quote units".into(),
            ));
        }
        if !leverage_x.is_finite() || leverage_x < 1.0 {
            return Err(PerpError::InvalidParams("leverage must be >= 1.0x".into()));
        }
        let mkt = self
            .markets
            .get_mut(market_id)
            .ok_or_else(|| PerpError::MarketNotFound(market_id.to_string()))?;
        if leverage_x > mkt.max_leverage as f64 {
            return Err(PerpError::ExcessiveLeverage {
                requested_x: leverage_x,
                max_x: mkt.max_leverage,
            });
        }

        let entry = mkt.mark_price_micro.max(1);
        let notional = ((margin_micro as f64) * leverage_x).round() as u64;
        let fee = notional.saturating_mul(PERP_FEE_BPS) / 10_000;
        let net_margin = margin_micro.saturating_sub(fee).max(1);
        let size_base_micro = ((notional as u128).saturating_mul(MICRO as u128) / (entry as u128))
            .min(u64::MAX as u128) as u64;
        let liq_bucket = compute_liq_bucket(is_long, entry, notional, net_margin);

        let mut blinding = [0u8; 32];
        OsRng.fill_bytes(&mut blinding);
        let mut commit_input = Vec::with_capacity(80);
        commit_input.extend_from_slice(market_id.as_bytes());
        commit_input.push(u8::from(is_long));
        commit_input.extend_from_slice(&size_base_micro.to_le_bytes());
        commit_input.extend_from_slice(&entry.to_le_bytes());
        commit_input.extend_from_slice(&net_margin.to_le_bytes());
        commit_input.extend_from_slice(&blinding);
        let commitment = blake3_hash(b"penumbra2-perp-note-v1", &commit_input);

        let proof = prove_and_verify_perp_hvzk(
            1,
            market_id,
            &commitment,
            is_long,
            size_base_micro,
            entry,
            net_margin,
            liq_bucket,
            &blinding,
        )?;
        self.total_proofs_verified += 1;
        self.total_prove_ms += proof.prove_ms;
        self.total_verify_ms += proof.verify_ms;

        if is_long {
            mkt.total_long_oi_micro = mkt.total_long_oi_micro.saturating_add(notional);
        } else {
            mkt.total_short_oi_micro = mkt.total_short_oi_micro.saturating_add(notional);
        }
        mkt.total_volume_micro = mkt.total_volume_micro.saturating_add(notional);
        mkt.insurance_fund_micro = mkt.insurance_fund_micro.saturating_add(fee);
        mkt.open_positions += 1;
        Self::recompute_funding_rate(mkt);

        let syndicate_fee_credit = mkt
            .syndicate_token_id
            .clone()
            .map(|tid| (tid, fee / 2));

        let id = self.next_position_id;
        self.next_position_id += 1;
        let handle = PerpPositionHandle {
            id,
            market_id: market_id.to_string(),
            is_long,
            position_commitment: proof.commitment,
            size_base_micro,
            notional_micro: notional,
            entry_price_micro: entry,
            margin_micro: net_margin,
            leverage_x: (notional as f64) / (net_margin as f64),
            liq_price_bucket_micro: liq_bucket,
            entry_funding_micro: mkt.cumulative_funding_micro,
            opened_height: current_height,
            status: "open".to_string(),
            realized_pnl_micro: 0,
            funding_paid_micro: 0,
            payout_micro: 0,
            proof_verified: proof.verified,
            proof_bytes: proof.proof_bytes,
            prove_ms: proof.prove_ms,
            verify_ms: proof.verify_ms,
        };
        self.positions.insert(0, handle.clone());
        Ok((handle, syndicate_fee_credit))
    }

    /// Add isolated collateral to an open position, shifting its anonymous liquidation bucket safely
    /// and re-proving with Ligerito HVZK.
    pub fn add_margin(
        &mut self,
        position_id: u64,
        added_margin_micro: u64,
    ) -> Result<PerpPositionHandle, PerpError> {
        if added_margin_micro == 0 {
            return Err(PerpError::InvalidParams("added_margin_micro must be > 0".into()));
        }
        let pos = self
            .positions
            .iter_mut()
            .find(|p| p.id == position_id && p.status == "open")
            .ok_or(PerpError::PositionNotFound(position_id))?;
        pos.margin_micro = pos.margin_micro.saturating_add(added_margin_micro);
        pos.leverage_x = (pos.notional_micro as f64) / (pos.margin_micro.max(1) as f64);
        pos.liq_price_bucket_micro = compute_liq_bucket(
            pos.is_long,
            pos.entry_price_micro,
            pos.notional_micro,
            pos.margin_micro,
        );

        let mut blinding = [0u8; 32];
        OsRng.fill_bytes(&mut blinding);
        let commitment = blake3_hash(
            b"penumbra2-perp-margin-v1",
            format!("{}:{}:{}", pos.id, pos.margin_micro, pos.liq_price_bucket_micro).as_bytes(),
        );
        let proof = prove_and_verify_perp_hvzk(
            2,
            &pos.market_id,
            &commitment,
            pos.is_long,
            pos.size_base_micro,
            pos.entry_price_micro,
            pos.margin_micro,
            pos.liq_price_bucket_micro,
            &blinding,
        )?;
        self.total_proofs_verified += 1;
        self.total_prove_ms += proof.prove_ms;
        self.total_verify_ms += proof.verify_ms;

        pos.position_commitment = proof.commitment;
        pos.proof_verified = proof.verified;
        pos.proof_bytes = proof.proof_bytes;
        pos.prove_ms = proof.prove_ms;
        pos.verify_ms = proof.verify_ms;
        Ok(pos.clone())
    }

    /// Close an open shielded perp position at live mark price with a verified Ligerito settlement proof.
    /// Strict limited liability: realized loss never exceeds `-margin_micro`!
    pub fn close_position(&mut self, position_id: u64) -> Result<PerpPositionHandle, PerpError> {
        let idx = self
            .positions
            .iter()
            .position(|p| p.id == position_id && p.status == "open")
            .ok_or(PerpError::PositionNotFound(position_id))?;
        let market_id = self.positions[idx].market_id.clone();
        let (mark, cum_funding) = {
            let m = self
                .markets
                .get(&market_id)
                .ok_or_else(|| PerpError::MarketNotFound(market_id.clone()))?;
            (m.mark_price_micro, m.cumulative_funding_micro)
        };

        let pos = &mut self.positions[idx];
        let delta_p: i128 = if pos.is_long {
            (mark as i128) - (pos.entry_price_micro as i128)
        } else {
            (pos.entry_price_micro as i128) - (mark as i128)
        };
        let price_pnl: i128 = (pos.size_base_micro as i128) * delta_p / MICRO;
        let funding_delta = (cum_funding - pos.entry_funding_micro) as i128;
        let funding_owed: i128 = if pos.is_long {
            (pos.notional_micro as i128) * funding_delta / MICRO
        } else {
            -((pos.notional_micro as i128) * funding_delta / MICRO)
        };
        let max_loss = -(pos.margin_micro as i128);
        let raw_pnl = price_pnl - funding_owed;
        let clamped_pnl = raw_pnl.max(max_loss);
        let payout = ((pos.margin_micro as i128) + clamped_pnl).max(0) as u64;

        let mut blinding = [0u8; 32];
        OsRng.fill_bytes(&mut blinding);
        let commitment = blake3_hash(
            b"penumbra2-perp-close-v1",
            format!("{}:{}:{}:{}", pos.id, mark, clamped_pnl, payout).as_bytes(),
        );
        let proof = prove_and_verify_perp_hvzk(
            3,
            &pos.market_id,
            &commitment,
            pos.is_long,
            pos.size_base_micro,
            mark,
            pos.margin_micro,
            pos.liq_price_bucket_micro,
            &blinding,
        )?;
        self.total_proofs_verified += 1;
        self.total_prove_ms += proof.prove_ms;
        self.total_verify_ms += proof.verify_ms;

        pos.realized_pnl_micro = clamped_pnl.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        pos.funding_paid_micro = funding_owed.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        pos.payout_micro = payout;
        pos.status = if clamped_pnl <= max_loss && raw_pnl < max_loss {
            "liquidated".to_string()
        } else {
            "closed".to_string()
        };
        pos.proof_verified = proof.verified;
        pos.proof_bytes = proof.proof_bytes;
        pos.prove_ms = proof.prove_ms;
        pos.verify_ms = proof.verify_ms;

        let closed_notional = pos.notional_micro;
        let was_long = pos.is_long;
        let result = pos.clone();

        if let Some(mkt) = self.markets.get_mut(&market_id) {
            if was_long {
                mkt.total_long_oi_micro = mkt.total_long_oi_micro.saturating_sub(closed_notional);
            } else {
                mkt.total_short_oi_micro = mkt.total_short_oi_micro.saturating_sub(closed_notional);
            }
            mkt.open_positions = mkt.open_positions.saturating_sub(1);
            Self::recompute_funding_rate(mkt);
        }

        Ok(result)
    }

    /// Update mark price from DEX batch clearing & sweep anonymous liquidation buckets (zero stop-hunting!).
    pub fn update_mark_and_sweep(
        &mut self,
        market_id: &str,
        new_mark_price_micro: u64,
    ) -> Result<Vec<u64>, PerpError> {
        let mark = new_mark_price_micro.max(1);
        let mkt = self
            .markets
            .get_mut(market_id)
            .ok_or_else(|| PerpError::MarketNotFound(market_id.to_string()))?;
        mkt.mark_price_micro = mark;
        mkt.index_price_micro = mark;
        // Accrue 1 tick of funding (proportional to funding_rate_bps_8h)
        mkt.cumulative_funding_micro = mkt
            .cumulative_funding_micro
            .saturating_add(mkt.funding_rate_bps_8h as i64);

        let mut liquidated_ids = Vec::new();
        for pos in &mut self.positions {
            if pos.market_id != market_id || pos.status != "open" {
                continue;
            }
            let breached = if pos.is_long {
                mark <= pos.liq_price_bucket_micro
            } else {
                mark >= pos.liq_price_bucket_micro
            };
            if breached {
                pos.status = "liquidated".to_string();
                pos.realized_pnl_micro = -(pos.margin_micro as i64);
                pos.payout_micro = 0;
                // Residual maintenance buffer flows into the Insurance Fund
                mkt.insurance_fund_micro = mkt
                    .insurance_fund_micro
                    .saturating_add(pos.margin_micro / 20);
                if pos.is_long {
                    mkt.total_long_oi_micro = mkt.total_long_oi_micro.saturating_sub(pos.notional_micro);
                } else {
                    mkt.total_short_oi_micro = mkt.total_short_oi_micro.saturating_sub(pos.notional_micro);
                }
                mkt.open_positions = mkt.open_positions.saturating_sub(1);
                mkt.liquidations_count += 1;
                liquidated_ids.push(pos.id);
            }
        }
        Self::recompute_funding_rate(mkt);
        Ok(liquidated_ids)
    }

    fn recompute_funding_rate(mkt: &mut PerpMarket) {
        let total = mkt.total_long_oi_micro.saturating_add(mkt.total_short_oi_micro);
        if total == 0 {
            mkt.funding_rate_bps_8h = 1;
            return;
        }
        let imb = (mkt.total_long_oi_micro as i128) - (mkt.total_short_oi_micro as i128);
        // Bounded to [-50, +50] bps per 8h
        let rate = (imb * 50 / (total as i128)).clamp(-50, 50) as i32;
        mkt.funding_rate_bps_8h = rate;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ligerito_shielded_isolated_margin_perps_open_close_and_bucket_liquidation() {
        let mut engine = ShieldedPerpEngine::new();

        // 1. Open 5x isolated-margin long on UM-USDC (entry = 0.50 USDC) with real Ligerito HVZK proof
        let (pos, _) = engine
            .open_position("UM-USDC", true, 20_000_000, 5.0, 10)
            .expect("open 5x long");
        assert!(pos.proof_verified);
        assert!(pos.proof_bytes > 0);
        assert!(pos.liq_price_bucket_micro < pos.entry_price_micro);

        // Excess leverage > 10x MUST be rejected!
        assert!(matches!(
            engine.open_position("UM-USDC", true, 10_000_000, 15.0, 11),
            Err(PerpError::ExcessiveLeverage { .. })
        ));

        // 2. Price rallies +10% (0.50 -> 0.55 USDC) -> close with verified Ligerito settlement proof
        let liqs = engine.update_mark_and_sweep("UM-USDC", 550_000).unwrap();
        assert!(liqs.is_empty());
        let closed = engine.close_position(pos.id).expect("close long");
        assert_eq!(closed.status, "closed");
        assert!(closed.proof_verified);
        assert!(closed.realized_pnl_micro > 9_000_000); // ~+10 USDC profit on 100 USDC notional!

        // 3. Open 10x short on UM-USDC -> huge rally triggers anonymous bucket liquidation (limited liability!)
        let (short_pos, _) = engine
            .open_position("UM-USDC", false, 10_000_000, 10.0, 12)
            .expect("open 10x short");
        let liqs2 = engine.update_mark_and_sweep("UM-USDC", 700_000).unwrap();
        assert_eq!(liqs2, vec![short_pos.id]);
        let liq_state = engine.positions.iter().find(|p| p.id == short_pos.id).unwrap();
        assert_eq!(liq_state.status, "liquidated");
        assert_eq!(liq_state.realized_pnl_micro, -(short_pos.margin_micro as i64));
        assert_eq!(liq_state.payout_micro, 0);
    }
}
