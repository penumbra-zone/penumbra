//! Sniper-Proof TokenFactory Bonding-Curve Launchpad + Shielded Creator Governance & Keyless Treasury.
//!
//! Aligns directly with `penumbrafi/feature/token-factory`:
//! - **Fair Launch**: `MintCapability` burned (`mint_cap_burned = true`) and all bonding-curve
//!   concentrated-LP `LpNft` positions burned (`lp_nfts_burned = true`) -> immutable supply & liquidity.
//! - **Sniper-Proof Uniform Batch Clearing**: All buys/sells within a 3 s JAM slot clear at **one
//!   single uniform clearing price** — block-0 bots and human buyers get the exact same fill price,
//!   with zero mempool snooping and zero sandwiching.
//! - **Shielded Agency & Governance**: Trading fees accrue into a deterministic **Keyless Community
//!   Treasury** (`vault_id = BLAKE3("penumbra2-token-treasury-v1", token_id)` — zero private key!).
//!   Holders cast nullifier-scoped private votes to execute treasury actions (`BuybackAndBurn`,
//!   `FundNestedEscrowMilestone`, `DelegateOperatorNft`) without any founder multisig rug risk.

use std::collections::{BTreeMap, HashSet};

use penumbra_pq_pool::{asset_id_from_denom, blake3_hash, Hash32};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LaunchpadError {
    #[error("invalid token launch parameters: {0}")]
    InvalidParams(String),
    #[error("token {0} not found")]
    TokenNotFound(String),
    #[error("proposal #{0} not found")]
    ProposalNotFound(u64),
    #[error("double-vote rejected: nullifier already spent on proposal #{0}")]
    DoubleVote(u64),
    #[error("insufficient curve liquidity for requested trade")]
    InsufficientLiquidity,
    #[error("insufficient keyless treasury balance: need {needed}, have {have}")]
    InsufficientTreasury { needed: u64, have: u64 },
    #[error("proposal #{0} not approved or already executed")]
    ProposalNotExecutable(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CurveType {
    Linear,
    Exponential,
}

/// One constant-price concentrated LP tranche along the bonding curve (mirrors Penumbra DEX LP positions).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CurveTranche {
    pub index: u32,
    /// Price in quote units per 1 whole token (scaled by `1e6` for deterministic integer math).
    pub price_micro_quote: u64,
    /// Remaining token supply in this tranche (whole tokens).
    pub token_reserve: u64,
    /// Accumulated quote reserve paid into this tranche (micro-quote units).
    pub quote_reserve: u64,
    /// Deterministic LpNft asset ID (burned on fair launch!).
    pub lp_nft_id: Hash32,
    /// True for immutable fair-launch bonding-curve LPs; false for organic DEX market-maker LPs!
    #[serde(default = "default_true")]
    pub is_burned_curve: bool,
    /// Owner label (`"burned-curve"` or market maker address/tag).
    #[serde(default = "default_curve_owner")]
    pub owner: String,
}

fn default_true() -> bool {
    true
}

fn default_curve_owner() -> String {
    "burned-curve".to_string()
}

/// Real on-chain activity event surfaced in the live chain tape across blocks, DEX, launchpad & escrow.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChainTapeEvent {
    pub id: u64,
    pub height: u64,
    pub timestamp_sec: u64,
    pub kind: String,
    pub symbol: String,
    pub quote_asset: String,
    pub summary: String,
    pub token_id: Option<String>,
}

/// Treasury action executable ONLY by shielded holder governance vote (zero founder private key!).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GovernanceAction {
    /// Use keyless treasury quote reserve to buy tokens off the curve and permanently burn them (`ActionBurn`).
    BuybackAndBurn { quote_amount: u64 },
    /// Fund a 2-of-3 Nested-FROST Escrow milestone (e.g. hire creator/dev/AI agent, dispute-protected by Penumbra).
    FundNestedEscrowMilestone {
        recipient_label: String,
        quote_amount: u64,
    },
    /// Delegate a scoped, revocable Operator NFT over treasury spending caps to a creator or AI agent.
    DelegateOperatorNft {
        operator_label: String,
        max_spend_per_epoch: u64,
    },
}

/// Shielded token governance proposal over a coin's keyless treasury.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenProposal {
    pub id: u64,
    pub title: String,
    pub description: String,
    pub action: GovernanceAction,
    pub votes_for: u64,
    pub votes_against: u64,
    pub quorum_required: u64,
    pub executed: bool,
    pub execution_note: Option<String>,
    #[serde(skip)]
    pub spent_vote_nullifiers: HashSet<Hash32>,
}

/// One queued trade inside the current 3 s JAM slot (cleared together at ONE uniform price!).
#[derive(Clone, Debug)]
pub struct BatchOrder {
    pub trader: String,
    pub is_buy: bool,
    /// For buys: quote micro-units in. For sells: whole tokens in.
    pub amount_in: u64,
}

/// One OHLCV candlestick bucket for interactive TradingView / lightweight-charts rendering.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenCandle {
    /// Unix timestamp in seconds (monotonic, compatible with `lightweight-charts` `UTCTimestamp`).
    pub time: u64,
    pub open_micro: u64,
    pub high_micro: u64,
    pub low_micro: u64,
    pub close_micro: u64,
    pub volume_quote: u64,
}

/// Uniform-price fill receipt proving every participant in the slot got the exact same price (sniper-proof!).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchFillReceipt {
    pub trader: String,
    pub is_buy: bool,
    pub amount_in: u64,
    pub amount_out: u64,
    pub fee_to_treasury: u64,
    pub uniform_clearing_price_micro: u64,
    pub slot_height: u64,
    pub timestamp_sec: u64,
}

/// Launched TokenFactory coin with immutable bonding-curve liquidity, keyless treasury, and shielded governance.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaunchedToken {
    pub token_id: String,
    pub asset_id: String,
    pub name: String,
    pub symbol: String,
    pub quote_asset: String,
    pub curve: CurveType,
    pub total_supply: u64,
    pub circulating_supply: u64,
    pub burned_supply: u64,
    pub start_price_micro: u64,
    pub end_price_micro: u64,
    pub fee_bps: u16,
    /// Provably burned `MintCapability` (fixed supply, zero inflation rug!).
    pub mint_cap_burned: bool,
    /// Provably burned bonding-curve `LpNft`s (immutable liquidity, zero LP rug!).
    pub lp_nfts_burned: bool,
    /// Deterministic Keyless Community Treasury ID (zero private key!).
    pub treasury_vault_id: String,
    /// Accumulated quote fees in the keyless treasury (micro-quote units).
    pub treasury_quote_balance: u64,
    /// Delegated operator/AI-agent label (only granted via holder governance!).
    pub active_operator_nft: Option<String>,
    /// Current spot price along the bonding curve (micro-quote per token).
    pub spot_price_micro: u64,
    /// Fully diluted market cap in micro-quote (`total_supply * spot_price_micro`).
    pub market_cap_micro: u64,
    /// Price change percentage since launch (`(spot - start) / start * 100`).
    pub change_pct: f64,
    /// Bonding curve completion progress (`0.0` .. `100.0`).
    pub progress_pct: f64,
    /// Total volume traded in quote micro-units.
    pub volume_quote: u64,
    pub tranches: Vec<CurveTranche>,
    pub candles: Vec<TokenCandle>,
    pub proposals: Vec<TokenProposal>,
    pub recent_fills: Vec<BatchFillReceipt>,
    pub created_at_ms: u64,
}

/// Parameters to fair-launch a new sniper-proof bonding-curve token.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenLaunchParams {
    pub name: String,
    pub symbol: String,
    pub quote_asset: String,
    pub total_supply: u64,
    pub start_price_micro: u64,
    pub end_price_micro: u64,
    pub curve: CurveType,
    pub num_positions: u32,
    pub fee_bps: u16,
}

/// In-memory TokenFactory Launchpad & Shielded Governance state machine.
#[derive(Clone, Debug, Default)]
pub struct TokenLaunchpad {
    pub tokens: BTreeMap<String, LaunchedToken>,
    next_proposal_id: u64,
}

impl TokenLaunchpad {
    pub fn new() -> Self {
        Self {
            tokens: BTreeMap::new(),
            next_proposal_id: 1,
        }
    }

    /// 1-click Fair Launch: creates the token, commits 100% of supply across `num_positions`
    /// concentrated-LP curve tranches, burns `MintCapability` + all `LpNft`s, and initializes
    /// its deterministic Keyless Community Treasury.
    pub fn launch_token(
        &mut self,
        params: TokenLaunchParams,
        now_ms: u64,
    ) -> Result<LaunchedToken, LaunchpadError> {
        let sym = params.symbol.trim().to_uppercase();
        let name = params.name.trim().to_string();
        if sym.is_empty() || sym.len() > 16 || name.is_empty() {
            return Err(LaunchpadError::InvalidParams(
                "name and symbol (1-16 chars) required".into(),
            ));
        }
        if params.total_supply < 100 {
            return Err(LaunchpadError::InvalidParams("total_supply must be >= 100".into()));
        }
        if params.start_price_micro == 0 || params.end_price_micro < params.start_price_micro {
            return Err(LaunchpadError::InvalidParams(
                "end_price must be >= start_price > 0".into(),
            ));
        }
        if params.fee_bps > 1_000 {
            return Err(LaunchpadError::InvalidParams("fee_bps must be <= 1000 (10%)".into()));
        }
        let num_pos = params.num_positions.clamp(4, 64);

        let token_id_bytes = blake3_hash(
            b"penumbra2-token-factory-id-v1",
            format!("{sym}:{name}:{now_ms}:{}", self.tokens.len()).as_bytes(),
        );
        let token_id = hex::encode(token_id_bytes);
        let asset_id = hex::encode(asset_id_from_denom(&format!("tf/{token_id}/{sym}")));
        let treasury_vault_id = hex::encode(blake3_hash(
            b"penumbra2-token-treasury-v1",
            &token_id_bytes,
        ));

        let per_tranche = params.total_supply / (num_pos as u64);
        let mut remainder = params.total_supply % (num_pos as u64);
        let mut tranches = Vec::with_capacity(num_pos as usize);

        for idx in 0..num_pos {
            let t = if num_pos <= 1 {
                0.0
            } else {
                (idx as f64) / ((num_pos - 1) as f64)
            };
            let price = match params.curve {
                CurveType::Linear => {
                    let span = (params.end_price_micro - params.start_price_micro) as f64;
                    (params.start_price_micro as f64 + span * t).round() as u64
                }
                CurveType::Exponential => {
                    let ratio = (params.end_price_micro as f64) / (params.start_price_micro as f64);
                    ((params.start_price_micro as f64) * ratio.powf(t)).round() as u64
                }
            }
            .max(1);
            let extra = if remainder > 0 {
                remainder -= 1;
                1
            } else {
                0
            };
            let lp_nft_id = blake3_hash(
                b"penumbra2-burned-lpnft-v1",
                format!("{token_id}:{idx}:{price}").as_bytes(),
            );
            tranches.push(CurveTranche {
                index: idx,
                price_micro_quote: price,
                token_reserve: per_tranche + extra,
                quote_reserve: 0,
                lp_nft_id,
                is_burned_curve: true,
                owner: "burned-curve".to_string(),
            });
        }

        let start_sec = (now_ms / 1000).max(1_700_000_000);
        let initial_candle = TokenCandle {
            time: start_sec,
            open_micro: params.start_price_micro,
            high_micro: params.start_price_micro,
            low_micro: params.start_price_micro,
            close_micro: params.start_price_micro,
            volume_quote: 0,
        };
        let token = LaunchedToken {
            token_id: token_id.clone(),
            asset_id,
            name,
            symbol: sym,
            quote_asset: params.quote_asset,
            curve: params.curve,
            total_supply: params.total_supply,
            circulating_supply: 0,
            burned_supply: 0,
            start_price_micro: params.start_price_micro,
            end_price_micro: params.end_price_micro,
            fee_bps: params.fee_bps,
            mint_cap_burned: true,
            lp_nfts_burned: true,
            treasury_vault_id,
            treasury_quote_balance: 0,
            active_operator_nft: None,
            spot_price_micro: params.start_price_micro,
            market_cap_micro: params.total_supply.saturating_mul(params.start_price_micro),
            change_pct: 0.0,
            progress_pct: 0.0,
            volume_quote: 0,
            tranches,
            candles: vec![initial_candle],
            proposals: Vec::new(),
            recent_fills: Vec::new(),
            created_at_ms: now_ms,
        };
        self.tokens.insert(token_id, token.clone());
        Ok(token)
    }

    /// Execute a **sniper-proof uniform-price slot batch** of buys (or sells) against a token's
    /// bonding curve. EVERY buyer in the same slot receives the **exact same uniform clearing price**!
    pub fn execute_uniform_slot_batch(
        &mut self,
        token_id: &str,
        orders: &[BatchOrder],
        slot_height: u64,
    ) -> Result<Vec<BatchFillReceipt>, LaunchpadError> {
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1_700_000_000);
        self.execute_uniform_slot_batch_at(token_id, orders, slot_height, now_sec)
    }

    /// Execute a uniform-price slot batch at an explicit candle timestamp (seconds).
    pub fn execute_uniform_slot_batch_at(
        &mut self,
        token_id: &str,
        orders: &[BatchOrder],
        slot_height: u64,
        timestamp_sec: u64,
    ) -> Result<Vec<BatchFillReceipt>, LaunchpadError> {
        let token = self
            .tokens
            .get_mut(token_id)
            .ok_or_else(|| LaunchpadError::TokenNotFound(token_id.to_string()))?;

        let prev_spot = token.spot_price_micro;
        let mut slot_volume_quote: u64 = 0;
        let mut slot_high = prev_spot;
        let mut slot_low = prev_spot;
        let mut receipts = Vec::with_capacity(orders.len());

        // 1. Aggregate all buys in the slot -> sweep tranches once -> split output pro-rata (ZERO sniper edge!)
        let buys: Vec<&BatchOrder> = orders.iter().filter(|o| o.is_buy && o.amount_in > 0).collect();
        let sells: Vec<&BatchOrder> = orders
            .iter()
            .filter(|o| !o.is_buy && o.amount_in > 0)
            .collect();
        if buys.is_empty() && sells.is_empty() {
            return Err(LaunchpadError::InvalidParams(
                "at least one non-zero buy or sell order required".into(),
            ));
        }
        if !buys.is_empty() {
            let mut net_per_buyer = Vec::with_capacity(buys.len());
            let mut total_net_quote: u128 = 0;
            let mut fees = Vec::with_capacity(buys.len());
            for b in &buys {
                let fee = ((b.amount_in as u128) * (token.fee_bps as u128) / 10_000) as u64;
                let net = b.amount_in.saturating_sub(fee);
                total_net_quote += net as u128;
                net_per_buyer.push(net);
                fees.push(fee);
            }

            let mut remaining_quote = total_net_quote;
            let mut total_tokens_out: u128 = 0;
            let mut last_swept_idx: Option<usize> = None;
            for (idx, tr) in token.tranches.iter_mut().enumerate() {
                if remaining_quote == 0 || tr.token_reserve == 0 {
                    continue;
                }
                let max_affordable = remaining_quote / (tr.price_micro_quote as u128);
                if max_affordable == 0 {
                    break;
                }
                let take = max_affordable.min(tr.token_reserve as u128) as u64;
                let cost = (take as u128) * (tr.price_micro_quote as u128);
                let cost_u64 = cost.min(u64::MAX as u128) as u64;
                tr.token_reserve -= take;
                tr.quote_reserve = tr.quote_reserve.saturating_add(cost_u64);
                remaining_quote -= cost;
                total_tokens_out += take as u128;
                last_swept_idx = Some(idx);
                slot_high = slot_high.max(tr.price_micro_quote);
                slot_low = slot_low.min(tr.price_micro_quote);
            }
            if total_tokens_out == 0 {
                return Err(LaunchpadError::InsufficientLiquidity);
            }
            let spent_net_quote = total_net_quote - remaining_quote;
            let uniform_price = (spent_net_quote / total_tokens_out).max(1) as u64;
            slot_high = slot_high.max(uniform_price);
            slot_low = slot_low.min(uniform_price);

            // Distribute pro-rata preserving exact equal-buyer symmetry; return any integer-division
            // remainder (< buys.len()) to the last swept tranche so circulating_supply == Σ fills!
            let allocations: Vec<u64> = net_per_buyer
                .iter()
                .map(|&net| ((net as u128) * total_tokens_out / total_net_quote) as u64)
                .collect();
            let allocated_sum: u128 = allocations.iter().map(|&a| a as u128).sum();
            let dust = total_tokens_out.saturating_sub(allocated_sum) as u64;
            if dust > 0 {
                if let Some(li) = last_swept_idx {
                    let tr = &mut token.tranches[li];
                    tr.token_reserve = tr.token_reserve.saturating_add(dust);
                    let refund = (dust as u128)
                        .saturating_mul(tr.price_micro_quote as u128)
                        .min(u64::MAX as u128) as u64;
                    tr.quote_reserve = tr.quote_reserve.saturating_sub(refund);
                }
            }

            let curve_exhausted = token.tranches.iter().all(|t| t.token_reserve == 0);
            for (((b, &buyer_tokens), &net), &raw_fee) in buys
                .iter()
                .zip(allocations.iter())
                .zip(net_per_buyer.iter())
                .zip(fees.iter())
            {
                // Only scale fee down when the curve actually ran out of liquidity (partial fill)!
                let filled_ratio_fee = if curve_exhausted && spent_net_quote < total_net_quote {
                    ((raw_fee as u128) * spent_net_quote / total_net_quote) as u64
                } else {
                    raw_fee
                };
                let filled_quote = if curve_exhausted && spent_net_quote < total_net_quote {
                    ((net as u128) * spent_net_quote / total_net_quote) as u64 + filled_ratio_fee
                } else {
                    b.amount_in
                };
                token.treasury_quote_balance =
                    token.treasury_quote_balance.saturating_add(filled_ratio_fee);
                token.volume_quote = token.volume_quote.saturating_add(filled_quote);
                slot_volume_quote = slot_volume_quote.saturating_add(filled_quote);
                let rec = BatchFillReceipt {
                    trader: b.trader.clone(),
                    is_buy: true,
                    amount_in: b.amount_in,
                    amount_out: buyer_tokens,
                    fee_to_treasury: filled_ratio_fee,
                    uniform_clearing_price_micro: uniform_price,
                    slot_height,
                    timestamp_sec,
                };
                token.recent_fills.insert(0, rec.clone());
                receipts.push(rec);
            }
            token.circulating_supply = token
                .circulating_supply
                .saturating_add(allocated_sum as u64);
        }

        // 2. Aggregate all sells in the slot -> sweep descending filled tranches -> pro-rata quote payout!
        if !sells.is_empty() {
            if token.circulating_supply == 0 {
                return Err(LaunchpadError::InsufficientLiquidity);
            }
            let total_tokens_in: u128 = sells.iter().map(|s| s.amount_in as u128).sum();
            let capped_sell_tokens = total_tokens_in.min(token.circulating_supply as u128);
            let mut rem_tokens = capped_sell_tokens;
            let mut total_gross_quote: u128 = 0;

            for tr in token.tranches.iter_mut().rev() {
                if rem_tokens == 0 || tr.quote_reserve == 0 {
                    continue;
                }
                let max_refundable_tokens = (tr.quote_reserve as u128) / (tr.price_micro_quote as u128);
                if max_refundable_tokens == 0 {
                    continue;
                }
                let give_back = rem_tokens.min(max_refundable_tokens) as u64;
                let payout = (give_back as u128) * (tr.price_micro_quote as u128);
                let payout_u64 = payout.min(u64::MAX as u128) as u64;
                tr.token_reserve = tr.token_reserve.saturating_add(give_back);
                tr.quote_reserve = tr.quote_reserve.saturating_sub(payout_u64);
                rem_tokens -= give_back as u128;
                total_gross_quote += payout;
                slot_high = slot_high.max(tr.price_micro_quote);
                slot_low = slot_low.min(tr.price_micro_quote);
            }
            let sold_tokens = capped_sell_tokens - rem_tokens;
            if sold_tokens == 0 {
                return Err(LaunchpadError::InsufficientLiquidity);
            }
            let uniform_price = (total_gross_quote / sold_tokens).max(1) as u64;
            slot_high = slot_high.max(uniform_price);
            slot_low = slot_low.min(uniform_price);
            for s in &sells {
                let gross = ((s.amount_in as u128) * total_gross_quote / total_tokens_in) as u64;
                let fee = ((gross as u128) * (token.fee_bps as u128) / 10_000) as u64;
                let net_out = gross.saturating_sub(fee);
                token.treasury_quote_balance = token.treasury_quote_balance.saturating_add(fee);
                token.volume_quote = token.volume_quote.saturating_add(gross);
                slot_volume_quote = slot_volume_quote.saturating_add(gross);
                let rec = BatchFillReceipt {
                    trader: s.trader.clone(),
                    is_buy: false,
                    amount_in: s.amount_in,
                    amount_out: net_out,
                    fee_to_treasury: fee,
                    uniform_clearing_price_micro: uniform_price,
                    slot_height,
                    timestamp_sec,
                };
                token.recent_fills.insert(0, rec.clone());
                receipts.push(rec);
            }
            token.circulating_supply = token.circulating_supply.saturating_sub(sold_tokens as u64);
        }

        // Update spot price, market cap, % change, progress, and OHLCV candle!
        token.spot_price_micro = token
            .tranches
            .iter()
            .find(|t| t.token_reserve > 0)
            .map(|t| t.price_micro_quote)
            .unwrap_or(token.end_price_micro);
        token.market_cap_micro = token.total_supply.saturating_mul(token.spot_price_micro);
        token.change_pct = if token.start_price_micro > 0 {
            ((token.spot_price_micro as f64 - token.start_price_micro as f64)
                / (token.start_price_micro as f64))
                * 100.0
        } else {
            0.0
        };
        token.progress_pct = if token.total_supply > 0 {
            ((token.circulating_supply.saturating_add(token.burned_supply) as f64
                / token.total_supply as f64)
                * 100.0)
                .clamp(0.0, 100.0)
        } else {
            0.0
        };

        let close_p = token.spot_price_micro;
        slot_high = slot_high.max(close_p);
        slot_low = slot_low.min(close_p);
        // Ensure strictly monotonic candle timestamps for lightweight-charts!
        let last_time = token.candles.last().map(|c| c.time).unwrap_or(0);
        if let Some(last) = token.candles.last_mut().filter(|c| timestamp_sec <= c.time + 2) {
            last.high_micro = last.high_micro.max(slot_high);
            last.low_micro = last.low_micro.min(slot_low);
            last.close_micro = close_p;
            last.volume_quote = last.volume_quote.saturating_add(slot_volume_quote);
        } else {
            let candle_time = timestamp_sec.max(last_time + 3);
            token.candles.push(TokenCandle {
                time: candle_time,
                open_micro: prev_spot,
                high_micro: slot_high,
                low_micro: slot_low,
                close_micro: close_p,
                volume_quote: slot_volume_quote,
            });
            if token.candles.len() > 240 {
                token.candles.remove(0);
            }
        }
        token.recent_fills.truncate(30);
        Ok(receipts)
    }

    /// Add an organic concentrated DEX Market-Maker LP position directly onto a launched token's
    /// unified orderbook (sorted by price alongside the burned bonding-curve LPs!).
    ///
    /// Anyone can market-make on Penumbra from block 0 — providing tighter bids (quote_reserve)
    /// and/or tighter asks (token_reserve) that execute in the exact same 3 s batch auction!
    #[allow(clippy::too_many_arguments)]
    pub fn add_market_maker_lp(
        &mut self,
        token_id: &str,
        owner: String,
        price_micro_quote: u64,
        token_reserve: u64,
        quote_reserve: u64,
    ) -> Result<CurveTranche, LaunchpadError> {
        if price_micro_quote == 0 || (token_reserve == 0 && quote_reserve == 0) {
            return Err(LaunchpadError::InvalidParams(
                "price > 0 and at least one of token_reserve or quote_reserve > 0 required".into(),
            ));
        }
        let token = self
            .tokens
            .get_mut(token_id)
            .ok_or_else(|| LaunchpadError::TokenNotFound(token_id.to_string()))?;
        let next_idx = token
            .tranches
            .iter()
            .map(|t| t.index)
            .max()
            .unwrap_or(0)
            + 1;
        let lp_nft_id = blake3_hash(
            b"penumbra2-mm-lpnft-v1",
            format!("{token_id}:{owner}:{next_idx}:{price_micro_quote}").as_bytes(),
        );
        let pos = CurveTranche {
            index: next_idx,
            price_micro_quote,
            token_reserve,
            quote_reserve,
            lp_nft_id,
            is_burned_curve: false,
            owner,
        };
        token.tranches.push(pos.clone());
        // Keep unified DEX orderbook sorted by ascending price so batch swaps always sweep best price first!
        token.tranches.sort_by_key(|t| (t.price_micro_quote, t.index));
        token.spot_price_micro = token
            .tranches
            .iter()
            .find(|t| t.token_reserve > 0)
            .map(|t| t.price_micro_quote)
            .unwrap_or(token.end_price_micro);
        token.market_cap_micro = token.total_supply.saturating_mul(token.spot_price_micro);
        Ok(pos)
    }

    /// Submit a shielded governance proposal over a launched token's Keyless Community Treasury.
    pub fn create_proposal(
        &mut self,
        token_id: &str,
        title: String,
        description: String,
        action: GovernanceAction,
    ) -> Result<TokenProposal, LaunchpadError> {
        let token = self
            .tokens
            .get_mut(token_id)
            .ok_or_else(|| LaunchpadError::TokenNotFound(token_id.to_string()))?;
        let id = self.next_proposal_id;
        self.next_proposal_id += 1;
        // Require >= 20% of circulating supply (or >= 100 voting tokens on fresh launches)
        let quorum = (token.circulating_supply / 5).max(100);
        let prop = TokenProposal {
            id,
            title,
            description,
            action,
            votes_for: 0,
            votes_against: 0,
            quorum_required: quorum,
            executed: false,
            execution_note: None,
            spent_vote_nullifiers: HashSet::new(),
        };
        token.proposals.push(prop.clone());
        Ok(prop)
    }

    /// Cast a nullifier-scoped private holder vote (prevents double-voting without revealing voter identity!).
    pub fn cast_shielded_vote(
        &mut self,
        token_id: &str,
        proposal_id: u64,
        vote_nullifier: Hash32,
        voting_power: u64,
        support: bool,
    ) -> Result<TokenProposal, LaunchpadError> {
        if voting_power == 0 {
            return Err(LaunchpadError::InvalidParams(
                "voting_power must be > 0".into(),
            ));
        }
        let token = self
            .tokens
            .get_mut(token_id)
            .ok_or_else(|| LaunchpadError::TokenNotFound(token_id.to_string()))?;
        let prop = token
            .proposals
            .iter_mut()
            .find(|p| p.id == proposal_id)
            .ok_or(LaunchpadError::ProposalNotFound(proposal_id))?;
        if prop.executed {
            return Err(LaunchpadError::ProposalNotExecutable(proposal_id));
        }
        if !prop.spent_vote_nullifiers.insert(vote_nullifier) {
            return Err(LaunchpadError::DoubleVote(proposal_id));
        }
        if support {
            prop.votes_for = prop.votes_for.saturating_add(voting_power);
        } else {
            prop.votes_against = prop.votes_against.saturating_add(voting_power);
        }
        Ok(prop.clone())
    }

    /// Execute a passed shielded governance proposal directly from the token's keyless treasury!
    pub fn execute_proposal(
        &mut self,
        token_id: &str,
        proposal_id: u64,
    ) -> Result<TokenProposal, LaunchpadError> {
        let token = self
            .tokens
            .get_mut(token_id)
            .ok_or_else(|| LaunchpadError::TokenNotFound(token_id.to_string()))?;
        let idx = token
            .proposals
            .iter()
            .position(|p| p.id == proposal_id)
            .ok_or(LaunchpadError::ProposalNotFound(proposal_id))?;
        let (executed, votes_for, votes_against, quorum, action) = {
            let p = &token.proposals[idx];
            (
                p.executed,
                p.votes_for,
                p.votes_against,
                p.quorum_required,
                p.action.clone(),
            )
        };
        if executed || votes_for < quorum || votes_for <= votes_against {
            return Err(LaunchpadError::ProposalNotExecutable(proposal_id));
        }

        let note = match action {
            GovernanceAction::BuybackAndBurn { quote_amount } => {
                if token.treasury_quote_balance < quote_amount {
                    return Err(LaunchpadError::InsufficientTreasury {
                        needed: quote_amount,
                        have: token.treasury_quote_balance,
                    });
                }
                token.treasury_quote_balance -= quote_amount;
                let max_burnable = token.total_supply.saturating_sub(token.burned_supply);
                let burned = (quote_amount / token.spot_price_micro.max(1))
                    .max(1)
                    .min(max_burnable);
                token.burned_supply = token.burned_supply.saturating_add(burned);
                if token.total_supply > 0 {
                    token.progress_pct = ((token
                        .circulating_supply
                        .saturating_add(token.burned_supply)
                        as f64
                        / token.total_supply as f64)
                        * 100.0)
                        .clamp(0.0, 100.0);
                }
                format!(
                    "ActionBurn executed: bought back & permanently burned {burned} {} using {quote_amount} micro-{} from keyless treasury",
                    token.symbol, token.quote_asset
                )
            }
            GovernanceAction::FundNestedEscrowMilestone {
                recipient_label,
                quote_amount,
            } => {
                if token.treasury_quote_balance < quote_amount {
                    return Err(LaunchpadError::InsufficientTreasury {
                        needed: quote_amount,
                        have: token.treasury_quote_balance,
                    });
                }
                token.treasury_quote_balance -= quote_amount;
                format!(
                    "Funded 2-of-3 Nested Escrow milestone for '{recipient_label}' with {quote_amount} micro-{} (Seat 3 = Penumbra validators)",
                    token.quote_asset
                )
            }
            GovernanceAction::DelegateOperatorNft {
                operator_label,
                max_spend_per_epoch,
            } => {
                token.active_operator_nft = Some(format!(
                    "{operator_label} (cap {max_spend_per_epoch}/epoch)"
                ));
                format!(
                    "Minted revocable Treasury Operator NFT to '{operator_label}' capped at {max_spend_per_epoch} micro-{}/epoch",
                    token.quote_asset
                )
            }
        };

        let prop = &mut token.proposals[idx];
        prop.executed = true;
        prop.execution_note = Some(note);
        Ok(prop.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sniper_proof_uniform_batch_launchpad_and_shielded_agency() {
        let mut lp = TokenLaunchpad::new();
        let tok = lp
            .launch_token(
                TokenLaunchParams {
                    name: "ZK Poker DAO".into(),
                    symbol: "ZPOKER".into(),
                    quote_asset: "pZEC".into(),
                    total_supply: 1_000_000,
                    start_price_micro: 100,   // 0.0001 pZEC
                    end_price_micro: 1_000,   // 0.001 pZEC
                    curve: CurveType::Exponential,
                    num_positions: 20,
                    fee_bps: 100, // 1% into keyless community treasury
                },
                1_700_000_000_000,
            )
            .unwrap();
        assert!(tok.mint_cap_burned);
        assert!(tok.lp_nfts_burned);
        assert_eq!(tok.tranches.len(), 20);

        // Slot 1: Sniper bot submits FIRST, human Alice submits SECOND in the same 3s JAM slot!
        // Because of uniform batch clearing, BOTH get the EXACT SAME clearing price per token!
        let fills = lp
            .execute_uniform_slot_batch(
                &tok.token_id,
                &[
                    BatchOrder {
                        trader: "mev_sniper_bot".into(),
                        is_buy: true,
                        amount_in: 10_000_000,
                    },
                    BatchOrder {
                        trader: "human_alice".into(),
                        is_buy: true,
                        amount_in: 10_000_000,
                    },
                ],
                1,
            )
            .unwrap();
        assert_eq!(fills.len(), 2);
        assert_eq!(
            fills[0].uniform_clearing_price_micro,
            fills[1].uniform_clearing_price_micro
        );
        assert_eq!(fills[0].amount_out, fills[1].amount_out);

        // 1% fee from both buys (200,000 micro-pZEC) automatically flowed into the keyless treasury!
        let t_state = &lp.tokens[&tok.token_id];
        assert_eq!(t_state.treasury_quote_balance, 200_000);

        // Shielded holder governance: propose BuybackAndBurn using 100,000 micro-pZEC from keyless treasury
        let prop = lp
            .create_proposal(
                &tok.token_id,
                "Buyback & Burn #1".into(),
                "Burn ZPOKER from protocol trading fees".into(),
                GovernanceAction::BuybackAndBurn {
                    quote_amount: 100_000,
                },
            )
            .unwrap();
        let nf1 = blake3_hash(b"vote-nf", b"alice-prop-1");
        lp.cast_shielded_vote(&tok.token_id, prop.id, nf1, 50_000, true)
            .unwrap();
        // Double-voting with same nullifier MUST be rejected!
        assert!(matches!(
            lp.cast_shielded_vote(&tok.token_id, prop.id, nf1, 50_000, true),
            Err(LaunchpadError::DoubleVote(_))
        ));
        let exec = lp.execute_proposal(&tok.token_id, prop.id).unwrap();
        assert!(exec.executed);
        assert!(lp.tokens[&tok.token_id].burned_supply > 0);
        assert_eq!(lp.tokens[&tok.token_id].treasury_quote_balance, 100_000);
    }
}
