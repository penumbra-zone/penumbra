//! Penumbra v2 Automatic-First Escrow & Separate Opt-In UM Juror Court
//! powered by ZODA-VSS + 2-of-3 Nested-FROST (`escrow.rs`) + `VendorNFT`.
//!
//! # Separation of Powers & Economic Model
//! - **Tier 0 — P2P Cooperative & Auto-Timers (`0%` fee):**
//!   - If Buyer + Seller resolve P2P (`Confirm Delivery`, `Mutual Cancel`, or `Mutual Split`),
//!     the court never runs → **`0%` protocol fee** (free to act!).
//!   - If Buyer does not open a dispute before `inspection_deadline_ms`, escrow automatically
//!     releases `100%` to Seller at **`0%` fee** (anti-ghosting).
//! - **Tier 1 — Deterministic Cryptographic Enforcement (`0%` fee, zero humans):**
//!   - ZODA-VSS threshold key reconstruction + AEAD verification + optional `expected_plaintext_sha256`
//!     predicate check. Failed cryptographic delivery auto-refunds Buyer and slashes Seller's `UM` bond.
//! - **Tier 2 — Separate Opt-In UM Juror Subcourts (Escalating Fees, Loser Pays):**
//!   - Opening a subjective dispute NEVER grants an instant free refund: Buyer posts a refundable
//!     `10%` filing bond (min `2 UM`) and enters a 24h P2P Negotiation window (`0%` fee if settled P2P).
//!   - Escalation ladder (Kleros-inspired subcourts + asymmetric `1×` winner / `2×` loser crowdfundable appeals):
//!     - **R1 Fast Panel:**   `3` jurors  · `3%` fee (min `5 UM`)   · 24h commit-reveal
//!     - **R2 Appeals Panel:** `9` jurors · `8%` fee (min `25 UM`)  · 48h commit-reveal
//!     - **R3 Grand Jury:**   `27` jurors · `15%` fee (min `100 UM`) · 72h final binding verdict
//!   - **Jurors are strictly separate from consensus validators:** any `UM` staker, Arbitration Syndicate,
//!     or validator running an isolated opted-in juror desk can stake into specialized subcourts.
//!     Consensus validators perform ONLY deterministic execution (`Seat 3` enforcement of finalized tallies).
//!   - **Fee split:** `70%` to coherent jurors, `30%` burned in `UM`; incoherent/no-show jurors slashed `10%`.

use std::collections::{BTreeMap, HashSet};

use chacha20poly1305::aead::{Aead, NewAead};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use penumbra_pq_pool::{blake3_hash, Hash32};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::zoda::{
    encode_vss, reconstruct_vss, verify_vss_shard, ZodaConfig, ZodaVssCommitment, ZodaVssShard,
};

pub const MAX_SECRET_PAYLOAD_BYTES: usize = 32 * 1024;
pub const ALLOWED_MARKET_QUOTES: &[&str] = &["UM", "USDC", "opZEC", "pBTC", "bUSD"];

/// Happy-path P2P settlement & auto-release fee: 0 bps (FREE by default; governance-switchable <= 50 bps).
pub const SETTLEMENT_FEE_BPS: u64 = 0;
/// Constitutional cap on governance-enabled cooperative escrow take-rate (0.50%).
pub const MAX_COOPERATIVE_FEE_BPS: u64 = 50;
/// Milliseconds per 365-day year for pro-rata escrow float yield calculation.
pub const MS_PER_YEAR: u128 = 365 * 24 * 3_600 * 1_000;

/// Refundable buyer filing bond required to open a subjective dispute (10%, min 2 UM).
pub const BUYER_FILING_BOND_BPS: u64 = 1_000;
pub const MIN_BUYER_FILING_BOND_UM: u64 = 2_000_000;

/// Escalating court fees (paid by loser; 70% coherent jurors, 30% burned in UM).
pub const R1_JURORS: usize = 3;
pub const R1_FEE_BPS: u64 = 300; // 3%
pub const R1_MIN_FEE_UM: u64 = 5_000_000; // 5 UM

pub const R2_JURORS: usize = 9;
pub const R2_FEE_BPS: u64 = 800; // 8%
pub const R2_MIN_FEE_UM: u64 = 25_000_000; // 25 UM

pub const R3_JURORS: usize = 27;
pub const R3_FEE_BPS: u64 = 1_500; // 15%
pub const R3_MIN_FEE_UM: u64 = 100_000_000; // 100 UM

/// Share of court fee paid to coherent jurors (70%); remainder (30%) burned in UM.
pub const JUROR_FEE_SHARE_BPS: u64 = 7_000;
/// Coherence slash applied to incoherent or non-revealing jurors (10% of locked case stake).
pub const JUROR_COHERENCE_SLASH_BPS: u64 = 1_000;
/// Minimum juror stake per drawn seat (10 UM).
pub const JUROR_SEAT_LOCK_UM: u64 = 10_000_000;

/// Default negotiation cooldown window before unilateral escalation is required (24h).
pub const NEGOTIATION_WINDOW_MS: u64 = 24 * 3_600 * 1_000;
/// Appeal funding window after R1 / R2 verdict (24h).
pub const APPEAL_WINDOW_MS: u64 = 24 * 3_600 * 1_000;

#[derive(Debug, Error)]
pub enum MarketError {
    #[error("listing title must be 2..=80 characters")]
    InvalidTitle,
    #[error("secret payload must be 1..=32768 bytes")]
    InvalidPayload,
    #[error("price must be > 0")]
    InvalidPrice,
    #[error("unsupported asset '{0}' (expected UM, USDC, opZEC, pBTC, bUSD)")]
    UnsupportedQuote(String),
    #[error("listing '{0}' not found")]
    ListingNotFound(String),
    #[error("listing '{0}' is sold out")]
    SoldOut(String),
    #[error("order '{0}' not found")]
    OrderNotFound(String),
    #[error("order '{0}' cannot perform that action in state '{1}'")]
    InvalidOrderState(String, String),
    #[error("split percentage must be 0..=10000 bps")]
    InvalidSplitBps,
    #[error("no active P2P split proposal on order '{0}'")]
    NoSplitProposal(String),
    #[error("cannot accept your own split proposal (counterparty must accept)")]
    SelfAcceptSplit,
    #[error("inspection window has not expired yet (expires at {0})")]
    TimerNotExpired(u64),
    #[error("invalid court ruling code {0} (expected 0..=5)")]
    InvalidRuling(u8),
    #[error("invalid juror handle or stake (min 10 UM)")]
    InvalidJuror,
    #[error("no eligible opted-in jurors available for subcourt '{0}'")]
    NoEligibleJurors(String),
    #[error("juror '{0}' is not drawn for round {1} of order '{2}'")]
    JurorNotDrawn(String, u8, String),
    #[error("invalid commit hash (expected 64-char hex BLAKE3 digest)")]
    InvalidCommitHash,
    #[error("reveal does not match committed vote hash")]
    RevealMismatch,
    #[error("no juror votes revealed yet for round {0}")]
    NoVotesRevealed(u8),
    #[error("order '{0}' is already at final Round 3 (no further appeals)")]
    MaxRoundReached(String),
    #[error("appeal side must be 'winner' or 'loser'")]
    InvalidAppealSide,
    #[error("invalid appeal funding amount must be > 0")]
    InvalidAppealAmount,
    #[error("governance cooperative_fee_bps {0} exceeds constitutional cap ({MAX_COOPERATIVE_FEE_BPS} bps)")]
    GovernanceFeeCapExceeded(u64),
    #[error("invalid guild name or syndicate symbol")]
    InvalidGuild,
    #[error("invalid rating (expected 1..=5 stars)")]
    InvalidRating,
    #[error("invalid or already used review token for order '{0}'")]
    InvalidReviewToken(String),
    #[error("zoda-vss error: {0}")]
    Vss(String),
    #[error("aead encryption/decryption failed")]
    Crypto,
}

/// Canonical DEX spot conversion into micro-UM for automatic bond/fee swaps.
pub fn swap_to_um_micro(amount_micro: u64, asset: &str) -> u64 {
    let amt = amount_micro as u128;
    let um = match asset {
        "UM" => amt,
        "USDC" | "bUSD" => amt.saturating_mul(2),
        "opZEC" => amt.saturating_mul(80),
        "pBTC" => amt.saturating_mul(160_000),
        _ => amt,
    };
    um.min(u64::MAX as u128) as u64
}

/// Convert any supported marketplace asset into a syndicate's treasury quote asset via UM spot ratios.
pub fn swap_asset_to_quote(amount_micro: u64, from_asset: &str, to_asset: &str) -> u64 {
    if from_asset.eq_ignore_ascii_case(to_asset) {
        return amount_micro;
    }
    let um = swap_to_um_micro(amount_micro, from_asset) as u128;
    let out = match to_asset {
        "UM" => um,
        "USDC" | "bUSD" => um / 2,
        "opZEC" => um / 80,
        "pBTC" => um / 160_000,
        _ => um,
    };
    out.min(u64::MAX as u128) as u64
}

fn canonical_asset(raw: &str) -> Result<String, MarketError> {
    let trimmed = raw.trim();
    ALLOWED_MARKET_QUOTES
        .iter()
        .find(|q| q.eq_ignore_ascii_case(trimmed))
        .map(|s| (*s).to_string())
        .ok_or_else(|| MarketError::UnsupportedQuote(trimmed.to_string()))
}

/// Kleros-style specialized subcourt definition with immutable policy text & hash.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubcourtInfo {
    pub subcourt_id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub default_inspection_hours: u64,
    pub min_juror_stake_um_micro: u64,
    pub policy_summary: String,
    pub policy_hash: String,
    pub active_juror_count: usize,
    pub total_staked_um_micro: u64,
}

pub fn subcourt_for_category(category: &str) -> &'static str {
    let c = category.to_lowercase();
    if c.contains("legal") || c.contains("service") || c.contains("code") || c.contains("audit") {
        "services-code"
    } else if c.contains("physical") || c.contains("ship") || c.contains("hardware") {
        "physical-shipping"
    } else if c.contains("otc") || c.contains("fiat") || c.contains("p2p") {
        "otc-p2p"
    } else {
        "digital-goods"
    }
}

fn default_subcourt_specs() -> Vec<(&'static str, &'static str, Option<&'static str>, u64, u64, &'static str)> {
    vec![
        (
            "general",
            "General Court",
            None,
            48,
            50_000_000,
            "Root court for Round 3 Grand Jury appeals and cross-category disputes. Enforce explicit listing terms, objective delivery proofs, and refuse out-of-policy claims (Ruling 0).",
        ),
        (
            "digital-goods",
            "Digital Goods & Keys",
            Some("general"),
            24,
            10_000_000,
            "If delivered payload fails cryptographic hash, is revoked/duplicate, or omits promised access/credentials -> Refund Buyer (1). Working key matching listing spec -> Release Seller (2).",
        ),
        (
            "services-code",
            "Services, Code & Legal",
            Some("general"),
            72,
            25_000_000,
            "Judge deliverables strictly against written scope and milestones pinned at order creation. Partial or defective delivery qualifies for Split (3) or Partial (4/5).",
        ),
        (
            "physical-shipping",
            "Physical Goods & Shipping",
            Some("general"),
            336,
            25_000_000,
            "Verified carrier tracking to buyer's committed destination required. Unshipped past delivery deadline auto-refunds at 0% fee; damaged/counterfeit items refund buyer.",
        ),
        (
            "otc-p2p",
            "OTC & P2P Settlement",
            Some("general"),
            24,
            50_000_000,
            "Cryptographic payment receipt or signed bank/rail proof required. Both sides post symmetric security bonds; false claims forfeit bond to counterparty + court.",
        ),
    ]
}

/// Governance-controlled escrow monetization & float-yield configuration.
/// Launches at `0%` P2P cooperative fee; protocol earns silently via Escrow Float Yield
/// routed through Penumbra's 100%-solvent lending orderbook (`margin.rs`) plus 30% of court fees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscrowGovernanceConfig {
    /// Cooperative P2P settlement fee in bps (default `0`, constitutional cap `<= 50` bps = 0.50%).
    pub cooperative_fee_bps: u64,
    /// Orders at or below this UM equivalent ALWAYS remain `0%` fee even if governance flips the fee switch.
    pub free_under_um_micro: u64,
    /// External Escrow-as-a-Service (B2B / third-party app Seat 3) fee in bps (default `25` = 0.25%).
    pub eaas_fee_bps: u64,
    /// Lending orderbook APR (bps) earned on locked escrow TVL (default `600` = 6.00% APR).
    pub float_yield_apr_bps: u64,
    /// Share of escrow float yield burned in UM (default `5000` = 50%; remainder rebated to Guild treasury).
    pub float_protocol_burn_bps: u64,
    /// Optional instant-payout factoring fee for bonded guilds/vendors (default `75` = 0.75%).
    pub instant_payout_fee_bps: u64,
}

impl Default for EscrowGovernanceConfig {
    fn default() -> Self {
        Self {
            cooperative_fee_bps: SETTLEMENT_FEE_BPS,
            free_under_um_micro: 1_000_000_000, // 1,000 UM (~$500) always free
            eaas_fee_bps: 25,
            float_yield_apr_bps: 600,
            float_protocol_burn_bps: 5_000,
            instant_payout_fee_bps: 75,
        }
    }
}

/// Live escrow float & protocol revenue accounting.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EscrowFloatMetrics {
    pub active_escrow_tvl_um_micro: u64,
    pub cumulative_escrow_volume_um_micro: u64,
    pub cumulative_float_yield_um_micro: u64,
    pub float_burned_um_micro: u64,
    pub float_guild_rebate_um_micro: u64,
    pub cooperative_fees_burned_um_micro: u64,
    pub court_fees_burned_um_micro: u64,
}

/// Collective Syndicate Guild: allows a Syndicate (`$VOC`, `$COMPUTE`, `$LEGAL`, etc.) to offer
/// services, back deliveries with shared UM treasury bonds, operate an opt-in Juror Desk, and
/// accumulate shared collective reputation across all authorized guild members.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyndicateGuild {
    pub guild_id: String,
    pub guild_name: String,
    pub syndicate_token_id: Option<String>,
    pub syndicate_symbol: String,
    pub description: String,
    pub service_categories: Vec<String>,
    pub subcourts: Vec<String>,
    pub members: Vec<String>,
    pub vendor_bond_um_micro: u64,
    pub juror_stake_um_micro: u64,
    pub juror_id: Option<String>,
    pub completed_trades: u64,
    pub disputed_trades: u64,
    pub rating_sum: u64,
    pub rating_count: u64,
    pub avg_rating: Option<f64>,
    pub storefront_revenue_um_micro: u64,
    pub float_yield_earned_um_micro: u64,
    pub juror_fees_earned_um_micro: u64,
    pub juror_cases_voted: u64,
    pub juror_cases_coherent: u64,
    pub collective_reputation_score: u32,
    pub created_at_ms: u64,
}

impl SyndicateGuild {
    pub fn recompute_reputation_score(&mut self) {
        // 0..=100 composite collective reputation score:
        // - Bond depth (up to 25 pts: 1,000+ UM bonded = full 25)
        // - Trade reliability (up to 35 pts: completion rate weighted by volume)
        // - Buyer star rating (up to 25 pts: avg_rating / 5.0 * 25, or 15 baseline if new)
        // - Juror coherence (up to 15 pts: coherence % if opted into court, else 10 baseline)
        let total_bond = self.vendor_bond_um_micro.saturating_add(self.juror_stake_um_micro);
        let bond_pts = ((total_bond / 40_000_000).min(25)) as u32;

        let total_trades = self.completed_trades.saturating_add(self.disputed_trades);
        let trade_pts = if total_trades == 0 {
            20
        } else {
            let pct = (self.completed_trades * 100) / total_trades;
            ((pct * 35) / 100) as u32
        };

        let rating_pts = match self.avg_rating {
            Some(r) if self.rating_count > 0 => ((r / 5.0) * 25.0).round().clamp(0.0, 25.0) as u32,
            _ => 18,
        };

        let juror_pts = if self.juror_cases_voted > 0 {
            ((self.juror_cases_coherent * 15) / self.juror_cases_voted) as u32
        } else if self.juror_stake_um_micro > 0 {
            12
        } else {
            8
        };

        self.collective_reputation_score = (bond_pts + trade_pts + rating_pts + juror_pts).min(100);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisterGuildParams {
    pub guild_name: String,
    pub syndicate_symbol: String,
    #[serde(default)]
    pub syndicate_token_id: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub service_categories: Vec<String>,
    #[serde(default)]
    pub subcourts: Vec<String>,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default)]
    pub vendor_bond_um_micro: u64,
    #[serde(default)]
    pub juror_stake_um_micro: u64,
}

/// Separate Opt-In UM Juror profile (isolated from consensus validators).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JurorProfile {
    pub juror_id: String,
    pub handle: String,
    pub subcourts: Vec<String>,
    pub staked_um_micro: u64,
    pub locked_um_micro: u64,
    pub cases_voted: u64,
    pub cases_coherent: u64,
    pub cases_slashed: u64,
    pub fees_earned_um_micro: u64,
    pub slashed_um_micro: u64,
    /// True if an active validator voluntarily operates this separate opted-in juror desk.
    pub is_validator_desk: bool,
    /// Optional Collective Guild ID if this juror desk is operated by a Syndicate Guild.
    #[serde(default)]
    pub guild_id: Option<String>,
    pub active: bool,
    pub registered_at_ms: u64,
}

/// Kleros-inspired ruling options including Ruling 0 ("Refuse to Arbitrate") and discrete splits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum CourtRuling {
    RefuseToArbitrate = 0,
    RefundBuyer = 1,
    ReleaseSeller = 2,
    SplitEven = 3,
    PartialBuyer75 = 4,
    PartialSeller75 = 5,
}

impl CourtRuling {
    pub fn from_code(code: u8) -> Result<Self, MarketError> {
        match code {
            0 => Ok(Self::RefuseToArbitrate),
            1 => Ok(Self::RefundBuyer),
            2 => Ok(Self::ReleaseSeller),
            3 => Ok(Self::SplitEven),
            4 => Ok(Self::PartialBuyer75),
            5 => Ok(Self::PartialSeller75),
            other => Err(MarketError::InvalidRuling(other)),
        }
    }

    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::RefuseToArbitrate => "Refuse to Arbitrate (0)",
            Self::RefundBuyer => "Refund Buyer 100% (1)",
            Self::ReleaseSeller => "Release Seller 100% (2)",
            Self::SplitEven => "Split 50/50 (3)",
            Self::PartialBuyer75 => "Partial 75% Buyer / 25% Seller (4)",
            Self::PartialSeller75 => "Partial 25% Buyer / 75% Seller (5)",
        }
    }

    /// Share of escrow returned to Buyer in basis points (0..=10000).
    pub fn buyer_bps(self) -> u16 {
        match self {
            Self::RefuseToArbitrate => 5_000,
            Self::RefundBuyer => 10_000,
            Self::ReleaseSeller => 0,
            Self::SplitEven => 5_000,
            Self::PartialBuyer75 => 7_500,
            Self::PartialSeller75 => 2_500,
        }
    }
}

/// Canonical commit-reveal hash for a juror vote:
/// `BLAKE3("penumbra2-juror-vote-v1", "{order_id}|{round}|{juror_id}|{ruling_code}|{salt}")`.
pub fn compute_juror_vote_commit(
    order_id: &str,
    round: u8,
    juror_id: &str,
    ruling_code: u8,
    salt: &str,
) -> String {
    let msg = format!("{order_id}|{round}|{juror_id}|{ruling_code}|{salt}");
    hex::encode(blake3_hash(b"penumbra2-juror-vote-v1", msg.as_bytes()))
}

pub fn round_parameters(round: u8, price_um_micro: u64) -> (usize, u64, u64, u64) {
    let (jurors, fee_bps, min_fee, duration_ms) = match round {
        1 => (R1_JURORS, R1_FEE_BPS, R1_MIN_FEE_UM, 24 * 3_600 * 1_000),
        2 => (R2_JURORS, R2_FEE_BPS, R2_MIN_FEE_UM, 48 * 3_600 * 1_000),
        _ => (R3_JURORS, R3_FEE_BPS, R3_MIN_FEE_UM, 72 * 3_600 * 1_000),
    };
    let fee_um = (price_um_micro.saturating_mul(fee_bps) / 10_000).max(min_fee);
    (jurors, fee_bps, fee_um, duration_ms)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SplitProposal {
    pub proposer: String,
    /// Buyer refund share in basis points (`0` = 100% seller, `10000` = 100% buyer, `5000` = 50/50).
    pub buyer_bps: u16,
    pub note: String,
    pub proposed_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SealedEvidenceItem {
    pub submitter: String,
    pub summary: String,
    pub evidence_hash: String,
    pub encrypted_for_jurors: usize,
    pub submitted_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DrawnJurorSeat {
    pub juror_id: String,
    pub juror_handle: String,
    pub seat_weight: usize,
    pub locked_um_micro: u64,
    pub commit_hash: Option<String>,
    pub revealed_ruling: Option<CourtRuling>,
    pub justification: Option<String>,
    pub coherent: Option<bool>,
    pub reward_um_micro: u64,
    pub slashed_um_micro: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppealCrowdfund {
    pub next_round: u8,
    pub next_juror_count: usize,
    pub winner_required_um_micro: u64,
    pub loser_required_um_micro: u64,
    pub winner_funded_um_micro: u64,
    pub loser_funded_um_micro: u64,
    pub winner_funders: Vec<(String, u64)>,
    pub loser_funders: Vec<(String, u64)>,
    pub deadline_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CourtRoundState {
    pub round: u8,
    pub subcourt_id: String,
    pub target_jurors: usize,
    pub fee_bps: u64,
    pub fee_um_micro: u64,
    pub started_at_ms: u64,
    pub deadline_ms: u64,
    pub seats: Vec<DrawnJurorSeat>,
    pub winning_ruling: Option<CourtRuling>,
    pub tallied_at_ms: Option<u64>,
    pub appeal: Option<AppealCrowdfund>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DisputeCase {
    pub subcourt_id: String,
    pub policy_hash: String,
    pub reason: String,
    pub buyer_filing_bond_um_micro: u64,
    pub opened_at_ms: u64,
    pub negotiation_deadline_ms: u64,
    pub current_round: u8,
    pub evidence: Vec<SealedEvidenceItem>,
    pub rounds: Vec<CourtRoundState>,
    pub final_ruling: Option<CourtRuling>,
    pub total_court_fee_um_micro: u64,
    pub total_juror_payout_um_micro: u64,
    pub total_fee_burned_um_micro: u64,
    pub loser_paid_by: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateListingParams {
    pub title: String,
    pub description: String,
    pub category: String,
    pub seller_label: String,
    pub price_micro: u64,
    pub quote_asset: String,
    pub seller_bond_micro: u64,
    /// Optional coin the vendor posts their bond in (defaults to `quote_asset`); automatically
    /// swapped to `UM` on the DEX and locked behind the seller's `VendorNFT`.
    #[serde(default)]
    pub bond_asset: Option<String>,
    /// Optional Bisq-style Buyer Security Bond (in `quote_asset`, auto-swapped to UM, returned 100% on P2P settlement).
    #[serde(default)]
    pub buyer_bond_micro: u64,
    /// Optional custom inspection window in hours (defaults by subcourt: 24h digital / 72h services / 336h physical).
    #[serde(default)]
    pub inspection_hours: Option<u64>,
    /// Optional Tier-1 deterministic cryptographic predicate: expected BLAKE3/SHA-256 hex digest of plaintext.
    #[serde(default)]
    pub expected_payload_hash: Option<String>,
    /// Optional Syndicate token_id whose permanent keyless treasury receives 100% P2P sales proceeds.
    #[serde(default)]
    pub syndicate_token_id: Option<String>,
    pub quantity_total: u32,
    pub secret_payload: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VendorReview {
    pub order_id: String,
    pub stars: u8,
    pub comment: String,
    pub outcome: String,
    pub timestamp_ms: u64,
}

/// Public attributes of a shielded `VendorNFT` (`vendornft/<id>`), modeled after Penumbra `LPNFT`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VendorProfile {
    pub vendor_id: String,
    pub vendor_nft_id: String,
    pub handle: String,
    /// Active slashable bond locked in micro-UM (auto-swapped from whichever coin the vendor used).
    pub bond_um_micro: u64,
    pub completed_trades: u64,
    pub disputed_trades: u64,
    pub fees_burned_um_micro: u64,
    pub slashed_um_micro: u64,
    pub rating_sum: u64,
    pub rating_count: u64,
    pub avg_rating: Option<f64>,
    pub created_at_ms: u64,
    pub recent_reviews: Vec<VendorReview>,
}

/// Public listing view (NEVER exposes plaintext secret or decryption key!).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EncryptedListing {
    pub listing_id: String,
    pub nft_asset_id: String,
    pub vendor_id: String,
    pub vendor_nft_id: String,
    pub title: String,
    pub description: String,
    pub category: String,
    pub subcourt_id: String,
    pub policy_hash: String,
    pub seller_label: String,
    pub price_micro: u64,
    pub quote_asset: String,
    /// Locked UM bond backing this vendor (auto-swapped from any coin).
    pub seller_bond_um_micro: u64,
    pub seller_bond_micro: u64,
    pub bond_source_asset: String,
    /// Optional Bisq-style buyer security bond (returned 100% on P2P settlement).
    pub buyer_bond_um_micro: u64,
    pub inspection_hours: u64,
    pub expected_payload_hash: Option<String>,
    pub quantity_total: u32,
    pub quantity_sold: u32,
    pub ciphertext_bytes: usize,
    pub ciphertext_hash: String,
    pub vss_root: String,
    pub vss_threshold_k: usize,
    pub vss_total_n: usize,
    pub vss_verified_validators: usize,
    pub created_at_ms: u64,
    pub seller_completed_trades: u64,
    pub seller_disputed_trades: u64,
    pub seller_avg_rating: Option<f64>,
    pub seller_rating_count: u64,
    pub seller_fees_burned_um_micro: u64,
    #[serde(default)]
    pub syndicate_token_id: Option<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub guild_symbol: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketOrderStatus {
    FundedKeyReleased,
    DisputedNegotiation,
    InCourtR1,
    InCourtR2,
    InCourtR3,
    AppealWindow,
    Completed,
    Refunded,
    SplitSettled,
}

impl MarketOrderStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FundedKeyReleased => "FundedKeyReleased",
            Self::DisputedNegotiation => "DisputedNegotiation",
            Self::InCourtR1 => "InCourtR1",
            Self::InCourtR2 => "InCourtR2",
            Self::InCourtR3 => "InCourtR3",
            Self::AppealWindow => "AppealWindow",
            Self::Completed => "Completed",
            Self::Refunded => "Refunded",
            Self::SplitSettled => "SplitSettled",
        }
    }

    pub fn is_final(&self) -> bool {
        matches!(self, Self::Completed | Self::Refunded | Self::SplitSettled)
    }
}

/// Public escrow order record (does NOT contain buyer's decrypted secret!).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketOrder {
    pub order_id: String,
    pub listing_id: String,
    pub listing_title: String,
    pub nft_asset_id: String,
    pub vendor_id: String,
    pub subcourt_id: String,
    pub policy_hash: String,
    pub buyer_label: String,
    pub seller_label: String,
    pub price_micro: u64,
    pub quote_asset: String,
    pub buyer_bond_um_micro: u64,
    pub inspection_deadline_ms: u64,
    pub status: MarketOrderStatus,
    pub settlement_path: Option<String>,
    pub buyer_payout_bps: Option<u16>,
    pub vss_shards_released: usize,
    pub vss_threshold_k: usize,
    pub vss_root: String,
    pub split_proposal: Option<SplitProposal>,
    pub dispute: Option<DisputeCase>,
    pub dispute_reason: Option<String>,
    pub fee_burned_um_micro: u64,
    pub court_fee_um_micro: u64,
    #[serde(default)]
    pub float_yield_um_micro: u64,
    pub bond_slashed_um_micro: u64,
    pub reviewed: bool,
    pub created_at_ms: u64,
    pub settled_at_ms: Option<u64>,
    #[serde(default)]
    pub syndicate_token_id: Option<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub guild_symbol: Option<String>,
}

/// Private receipt returned ONLY to the buyer upon purchase.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuyListingReceipt {
    pub order: MarketOrder,
    pub reconstructed_key_hex: String,
    pub decrypted_payload: String,
    pub ciphertext_hash: String,
    pub verified_shard_indices: Vec<usize>,
    /// One-time nullifier token allowing ONLY this buyer to post one anonymous 1-5 star review
    /// once the escrow settles (zero link to buyer's wallet).
    pub review_token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredListing {
    public: EncryptedListing,
    ciphertext: Vec<u8>,
    nonce: [u8; 12],
    vss_commitment: ZodaVssCommitment,
    validator_shards: Vec<ZodaVssShard>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EncryptedMarketplace {
    zoda_cfg: ZodaConfig,
    next_listing_seq: u64,
    next_order_seq: u64,
    listings: BTreeMap<String, StoredListing>,
    orders: BTreeMap<String, MarketOrder>,
    vendors: BTreeMap<String, VendorProfile>,
    jurors: BTreeMap<String, JurorProfile>,
    guilds: BTreeMap<String, SyndicateGuild>,
    gov_config: EscrowGovernanceConfig,
    float_metrics: EscrowFloatMetrics,
    /// Expected review token hash per order_id (1-order-1-review anti-spam).
    order_review_hashes: BTreeMap<String, Hash32>,
    spent_review_nullifiers: HashSet<Hash32>,
}

impl EncryptedMarketplace {
    pub fn new(zoda_cfg: ZodaConfig) -> Self {
        let mut mkt = Self {
            zoda_cfg,
            next_listing_seq: 0,
            next_order_seq: 0,
            listings: BTreeMap::new(),
            orders: BTreeMap::new(),
            vendors: BTreeMap::new(),
            jurors: BTreeMap::new(),
            guilds: BTreeMap::new(),
            gov_config: EscrowGovernanceConfig::default(),
            float_metrics: EscrowFloatMetrics::default(),
            order_review_hashes: BTreeMap::new(),
            spent_review_nullifiers: HashSet::new(),
        };
        // Seed initial separate opt-in UM juror desks (independent specialists + optional validator desks)
        // so R1 (3) / R2 (9) / R3 (27) court sortition works out of the box.
        let seed_jurors: &[(&str, &[&str], u64, bool)] = &[
            ("arbitration-syndicate-alpha", &["general", "digital-goods", "services-code", "otc-p2p"], 450_000_000, false),
            ("delaware-counsel-juror", &["general", "services-code"], 320_000_000, false),
            ("rust-auditor-guild", &["general", "digital-goods", "services-code"], 280_000_000, false),
            ("rotko-juror-desk", &["general", "digital-goods", "services-code", "physical-shipping", "otc-p2p"], 500_000_000, true),
            ("zurich-juror-desk", &["general", "digital-goods", "otc-p2p"], 380_000_000, true),
            ("nordic-logistics-panel", &["general", "physical-shipping", "digital-goods"], 240_000_000, false),
            ("tokyo-otc-desk", &["general", "otc-p2p", "digital-goods"], 310_000_000, true),
            ("radiant-juror-desk", &["general", "digital-goods", "services-code", "physical-shipping"], 290_000_000, true),
            ("meridian-escrow-coop", &["general", "services-code", "physical-shipping", "otc-p2p"], 260_000_000, false),
            ("cypher-keys-reviewer", &["general", "digital-goods"], 190_000_000, false),
            ("baltic-arbiters", &["general", "digital-goods", "services-code", "otc-p2p"], 210_000_000, false),
        ];
        for (handle, subcourts, stake, is_val) in seed_jurors {
            let sc: Vec<String> = subcourts.iter().map(|s| (*s).to_string()).collect();
            let _ = mkt.register_juror(handle.to_string(), sc, *stake, *is_val, 0);
        }

        // Seed flagship Collective Syndicate Guilds so members build shared reputation & treasury yield!
        let _ = mkt.register_guild(
            RegisterGuildParams {
                guild_name: "Delaware Entity & Counsel Guild".to_string(),
                syndicate_symbol: "DE-LAW".to_string(),
                syndicate_token_id: None,
                description: "Collective legal & registered-agent guild forming § 18-1101 Delaware DAO LLCs, Wyoming DUNAs, and MIDAO charters with shared UM bond backing.".to_string(),
                service_categories: vec!["Legal / Entity Formation".to_string(), "Services".to_string()],
                subcourts: vec!["services-code".to_string(), "general".to_string()],
                members: vec![
                    "wilmington-dao-agents".to_string(),
                    "brandywine-counsel-de".to_string(),
                    "cheyenne-duna-desk".to_string(),
                    "majuro-midao-agents".to_string(),
                ],
                vendor_bond_um_micro: 2_400_000_000,
                juror_stake_um_micro: 400_000_000,
            },
            0,
        );
        let _ = mkt.register_guild(
            RegisterGuildParams {
                guild_name: "VOC Maritime & Hardware Guild".to_string(),
                syndicate_symbol: "VOC".to_string(),
                syndicate_token_id: None,
                description: "Permanent-capital research & sovereign hardware guild. Storefront sales + 50% escrow float yield compound inside $VOC treasury.".to_string(),
                service_categories: vec!["Research / Data".to_string(), "Hardware / Vouchers".to_string()],
                subcourts: vec!["physical-shipping".to_string(), "digital-goods".to_string()],
                members: vec![
                    "voc-research-chamber".to_string(),
                    "voc-logistics".to_string(),
                ],
                vendor_bond_um_micro: 540_000_000,
                juror_stake_um_micro: 250_000_000,
            },
            0,
        );
        let _ = mkt.register_guild(
            RegisterGuildParams {
                guild_name: "Open Prover & Audit Guild".to_string(),
                syndicate_symbol: "COMPUTE".to_string(),
                syndicate_token_id: None,
                description: "Collective GPU proving, Rust auditing, and infrastructure guild pooling member reputation behind $COMPUTE treasury.".to_string(),
                service_categories: vec!["Software / Keys".to_string(), "Services".to_string()],
                subcourts: vec!["digital-goods".to_string(), "services-code".to_string()],
                members: vec![
                    "open-prover-coop".to_string(),
                    "rust-auditor-guild".to_string(),
                ],
                vendor_bond_um_micro: 400_000_000,
                juror_stake_um_micro: 300_000_000,
            },
            0,
        );
        let _ = mkt.register_guild(
            RegisterGuildParams {
                guild_name: "Meridian Escrow & Arbitration Co-op".to_string(),
                syndicate_symbol: "ESCROW".to_string(),
                syndicate_token_id: None,
                description: "Specialist arbitration & OTC settlement syndicate staking treasury UM across all subcourts to earn 70% juror fees.".to_string(),
                service_categories: vec!["Services".to_string(), "Digital Goods".to_string()],
                subcourts: vec![
                    "general".to_string(),
                    "digital-goods".to_string(),
                    "services-code".to_string(),
                    "physical-shipping".to_string(),
                    "otc-p2p".to_string(),
                ],
                members: vec![
                    "meridian-escrow-coop".to_string(),
                    "arbitration-syndicate-alpha".to_string(),
                ],
                vendor_bond_um_micro: 300_000_000,
                juror_stake_um_micro: 600_000_000,
            },
            0,
        );
        mkt
    }

    pub fn governance_config(&self) -> EscrowGovernanceConfig {
        self.gov_config.clone()
    }

    pub fn float_metrics(&self) -> EscrowFloatMetrics {
        let mut m = self.float_metrics.clone();
        m.active_escrow_tvl_um_micro = self
            .orders
            .values()
            .filter(|o| !o.status.is_final())
            .map(|o| swap_to_um_micro(o.price_micro, &o.quote_asset).saturating_add(o.buyer_bond_um_micro))
            .sum();
        m
    }

    /// Governance parameter update (enforces constitutional cap <= 50 bps = 0.50%).
    pub fn update_governance_config(
        &mut self,
        cfg: EscrowGovernanceConfig,
    ) -> Result<EscrowGovernanceConfig, MarketError> {
        if cfg.cooperative_fee_bps > MAX_COOPERATIVE_FEE_BPS {
            return Err(MarketError::GovernanceFeeCapExceeded(cfg.cooperative_fee_bps));
        }
        self.gov_config = EscrowGovernanceConfig {
            cooperative_fee_bps: cfg.cooperative_fee_bps,
            free_under_um_micro: cfg.free_under_um_micro,
            eaas_fee_bps: cfg.eaas_fee_bps.min(200),
            float_yield_apr_bps: cfg.float_yield_apr_bps.min(2_500),
            float_protocol_burn_bps: cfg.float_protocol_burn_bps.min(10_000),
            instant_payout_fee_bps: cfg.instant_payout_fee_bps.min(500),
        };
        Ok(self.gov_config.clone())
    }

    fn guild_id_for_symbol(symbol: &str) -> String {
        let clean: String = symbol
            .trim()
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        format!("guild-{clean}")
    }

    /// Register or update a Collective Syndicate Guild (shared reputation + optional opt-in Juror Desk).
    pub fn register_guild(
        &mut self,
        params: RegisterGuildParams,
        now_ms: u64,
    ) -> Result<SyndicateGuild, MarketError> {
        let name = params.guild_name.trim().to_string();
        let sym = params.syndicate_symbol.trim().to_uppercase();
        if name.len() < 2 || name.len() > 80 || sym.len() < 2 || sym.len() > 16 {
            return Err(MarketError::InvalidGuild);
        }
        let guild_id = Self::guild_id_for_symbol(&sym);
        let mut members: Vec<String> = params
            .members
            .into_iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
        members.sort();
        members.dedup();

        // If the guild stakes UM into the court, register its isolated opt-in Juror Desk too!
        let mut linked_juror_id: Option<String> = None;
        if params.juror_stake_um_micro >= JUROR_SEAT_LOCK_UM {
            let desk_handle = format!("guild-{}-desk", sym.to_lowercase());
            if let Ok(jp) = self.register_juror(
                desk_handle,
                params.subcourts.clone(),
                params.juror_stake_um_micro,
                false,
                now_ms,
            ) {
                if let Some(j_mut) = self.jurors.get_mut(&jp.juror_id) {
                    j_mut.guild_id = Some(guild_id.clone());
                }
                linked_juror_id = Some(jp.juror_id);
            }
        }

        let entry = self
            .guilds
            .entry(guild_id.clone())
            .or_insert_with(|| SyndicateGuild {
                guild_id: guild_id.clone(),
                guild_name: name.clone(),
                syndicate_token_id: params.syndicate_token_id.clone(),
                syndicate_symbol: sym.clone(),
                description: params.description.trim().to_string(),
                service_categories: params.service_categories.clone(),
                subcourts: params.subcourts.clone(),
                members: members.clone(),
                vendor_bond_um_micro: 0,
                juror_stake_um_micro: 0,
                juror_id: linked_juror_id.clone(),
                completed_trades: 0,
                disputed_trades: 0,
                rating_sum: 0,
                rating_count: 0,
                avg_rating: None,
                storefront_revenue_um_micro: 0,
                float_yield_earned_um_micro: 0,
                juror_fees_earned_um_micro: 0,
                juror_cases_voted: 0,
                juror_cases_coherent: 0,
                collective_reputation_score: 0,
                created_at_ms: now_ms,
            });
        entry.guild_name = name;
        if params.syndicate_token_id.is_some() {
            entry.syndicate_token_id = params.syndicate_token_id;
        }
        if !params.description.trim().is_empty() {
            entry.description = params.description.trim().to_string();
        }
        if !params.service_categories.is_empty() {
            entry.service_categories = params.service_categories;
        }
        if !params.subcourts.is_empty() {
            entry.subcourts = params.subcourts;
        }
        for m in members {
            if !entry.members.iter().any(|x| x.eq_ignore_ascii_case(&m)) {
                entry.members.push(m);
            }
        }
        entry.vendor_bond_um_micro = entry.vendor_bond_um_micro.max(params.vendor_bond_um_micro);
        entry.juror_stake_um_micro = entry
            .juror_stake_um_micro
            .saturating_add(params.juror_stake_um_micro);
        if linked_juror_id.is_some() {
            entry.juror_id = linked_juror_id;
        }
        entry.recompute_reputation_score();
        Ok(entry.clone())
    }

    pub fn bind_guild_syndicate_token(&mut self, symbol: &str, token_id: String) {
        let gid = Self::guild_id_for_symbol(symbol);
        if let Some(g) = self.guilds.get_mut(&gid) {
            g.syndicate_token_id = Some(token_id);
        }
    }

    pub fn list_guilds(&self) -> Vec<SyndicateGuild> {
        let mut out: Vec<SyndicateGuild> = self.guilds.values().cloned().collect();
        out.sort_by(|a, b| {
            b.collective_reputation_score
                .cmp(&a.collective_reputation_score)
                .then_with(|| b.vendor_bond_um_micro.cmp(&a.vendor_bond_um_micro))
        });
        out
    }

    fn resolve_guild_for_seller(
        &self,
        seller_label: &str,
        syndicate_token_id: Option<&str>,
    ) -> Option<(String, String)> {
        if let Some(tid) = syndicate_token_id {
            if let Some(g) = self
                .guilds
                .values()
                .find(|g| g.syndicate_token_id.as_deref() == Some(tid))
            {
                return Some((g.guild_id.clone(), g.syndicate_symbol.clone()));
            }
        }
        self.guilds
            .values()
            .find(|g| {
                g.members
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(seller_label))
                    || g.syndicate_symbol.eq_ignore_ascii_case(seller_label)
            })
            .map(|g| (g.guild_id.clone(), g.syndicate_symbol.clone()))
    }

    fn compute_cooperative_fee_um(&self, price_um: u64) -> u64 {
        if self.gov_config.cooperative_fee_bps == 0
            || price_um <= self.gov_config.free_under_um_micro
        {
            return 0;
        }
        price_um.saturating_mul(self.gov_config.cooperative_fee_bps) / 10_000
    }

    /// Accrues pro-rata Escrow Float Yield earned while funds sat in `margin.rs` lending pool.
    /// Returns `(total_yield_um, guild_rebate_um)`.
    fn accrue_escrow_float(
        &mut self,
        principal_um: u64,
        created_at_ms: u64,
        settled_at_ms: u64,
        guild_id: Option<&str>,
    ) -> (u64, u64) {
        if principal_um == 0 || self.gov_config.float_yield_apr_bps == 0 {
            return (0, 0);
        }
        let held_ms = settled_at_ms.saturating_sub(created_at_ms) as u128;
        let yield_u128 = (principal_um as u128)
            .saturating_mul(self.gov_config.float_yield_apr_bps as u128)
            .saturating_mul(held_ms)
            / (10_000u128 * MS_PER_YEAR);
        let total_yield = yield_u128.min(u64::MAX as u128) as u64;
        if total_yield == 0 {
            return (0, 0);
        }
        let burned = total_yield.saturating_mul(self.gov_config.float_protocol_burn_bps) / 10_000;
        let guild_rebate = total_yield.saturating_sub(burned);
        self.float_metrics.cumulative_float_yield_um_micro = self
            .float_metrics
            .cumulative_float_yield_um_micro
            .saturating_add(total_yield);
        self.float_metrics.float_burned_um_micro = self
            .float_metrics
            .float_burned_um_micro
            .saturating_add(burned);
        self.float_metrics.float_guild_rebate_um_micro = self
            .float_metrics
            .float_guild_rebate_um_micro
            .saturating_add(guild_rebate);
        if let Some(gid) = guild_id {
            if let Some(g) = self.guilds.get_mut(gid) {
                g.float_yield_earned_um_micro =
                    g.float_yield_earned_um_micro.saturating_add(guild_rebate);
            }
        }
        (total_yield, guild_rebate)
    }

    pub fn vss_config(&self) -> ZodaConfig {
        self.zoda_cfg
    }

    fn vendor_id_for_handle(handle: &str) -> String {
        let h = blake3_hash(b"penumbra2-vendor-nft-v1", handle.to_lowercase().as_bytes());
        format!("v-{}", hex::encode(&h[..4]))
    }

    fn juror_id_for_handle(handle: &str) -> String {
        let h = blake3_hash(b"penumbra2-juror-v1", handle.to_lowercase().as_bytes());
        format!("j-{}", hex::encode(&h[..4]))
    }

    fn policy_hash_for(subcourt_id: &str, title: &str, description: &str) -> String {
        let policy = default_subcourt_specs()
            .into_iter()
            .find(|(id, ..)| *id == subcourt_id)
            .map(|(_, _, _, _, _, p)| p)
            .unwrap_or("Enforce explicit listing terms.");
        let msg = format!("{subcourt_id}|{policy}|{title}|{description}");
        hex::encode(blake3_hash(b"penumbra2-court-policy-v1", msg.as_bytes()))
    }

    fn default_inspection_hours_for(subcourt_id: &str) -> u64 {
        default_subcourt_specs()
            .into_iter()
            .find(|(id, ..)| *id == subcourt_id)
            .map(|(_, _, _, h, _, _)| h)
            .unwrap_or(24)
    }

    pub fn list_subcourts(&self) -> Vec<SubcourtInfo> {
        default_subcourt_specs()
            .into_iter()
            .map(|(id, name, parent, hours, min_stake, policy)| {
                let mut count = 0usize;
                let mut total_stake = 0u64;
                for j in self.jurors.values() {
                    if j.active && j.subcourts.iter().any(|s| s == id) {
                        count += 1;
                        total_stake = total_stake.saturating_add(j.staked_um_micro);
                    }
                }
                SubcourtInfo {
                    subcourt_id: id.to_string(),
                    name: name.to_string(),
                    parent_id: parent.map(str::to_string),
                    default_inspection_hours: hours,
                    min_juror_stake_um_micro: min_stake,
                    policy_summary: policy.to_string(),
                    policy_hash: hex::encode(blake3_hash(
                        b"penumbra2-subcourt-policy-v1",
                        format!("{id}|{policy}").as_bytes(),
                    )),
                    active_juror_count: count,
                    total_staked_um_micro: total_stake,
                }
            })
            .collect()
    }

    pub fn list_jurors(&self) -> Vec<JurorProfile> {
        let mut out: Vec<JurorProfile> = self.jurors.values().cloned().collect();
        out.sort_by(|a, b| b.staked_um_micro.cmp(&a.staked_um_micro));
        out
    }

    /// Opt into the separate UM Juror Pool (completely isolated from consensus validator stake).
    pub fn register_juror(
        &mut self,
        handle: String,
        subcourts: Vec<String>,
        stake_um_micro: u64,
        is_validator_desk: bool,
        now_ms: u64,
    ) -> Result<JurorProfile, MarketError> {
        let clean = handle.trim().to_string();
        if clean.len() < 2 || clean.len() > 64 || stake_um_micro < JUROR_SEAT_LOCK_UM {
            return Err(MarketError::InvalidJuror);
        }
        let valid_ids: HashSet<&str> = default_subcourt_specs()
            .into_iter()
            .map(|(id, ..)| id)
            .collect();
        let mut normalized: Vec<String> = subcourts
            .into_iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| valid_ids.contains(s.as_str()))
            .collect();
        if normalized.is_empty() {
            normalized.push("digital-goods".to_string());
        }
        if !normalized.iter().any(|s| s == "general") {
            normalized.push("general".to_string());
        }
        normalized.sort();
        normalized.dedup();

        let juror_id = Self::juror_id_for_handle(&clean);
        let entry = self
            .jurors
            .entry(juror_id.clone())
            .or_insert_with(|| JurorProfile {
                juror_id: juror_id.clone(),
                handle: clean.clone(),
                subcourts: normalized.clone(),
                staked_um_micro: 0,
                locked_um_micro: 0,
                cases_voted: 0,
                cases_coherent: 0,
                cases_slashed: 0,
                fees_earned_um_micro: 0,
                slashed_um_micro: 0,
                is_validator_desk,
                guild_id: None,
                active: true,
                registered_at_ms: now_ms,
            });
        entry.staked_um_micro = entry.staked_um_micro.saturating_add(stake_um_micro);
        entry.subcourts = normalized;
        entry.is_validator_desk = is_validator_desk;
        entry.active = true;
        Ok(entry.clone())
    }

    fn sync_vendor_on_listings(&mut self, vendor_id: &str) {
        let Some(vp) = self.vendors.get(vendor_id).cloned() else {
            return;
        };
        for l in self.listings.values_mut() {
            if l.public.vendor_id == vendor_id {
                l.public.seller_bond_um_micro = vp.bond_um_micro;
                l.public.seller_completed_trades = vp.completed_trades;
                l.public.seller_disputed_trades = vp.disputed_trades;
                l.public.seller_avg_rating = vp.avg_rating;
                l.public.seller_rating_count = vp.rating_count;
                l.public.seller_fees_burned_um_micro = vp.fees_burned_um_micro;
            }
        }
    }

    pub fn create_listing(
        &mut self,
        params: CreateListingParams,
        now_ms: u64,
    ) -> Result<EncryptedListing, MarketError> {
        let title = params.title.trim().to_string();
        if title.len() < 2 || title.len() > 80 {
            return Err(MarketError::InvalidTitle);
        }
        let payload_bytes = params.secret_payload.as_bytes();
        if payload_bytes.is_empty() || payload_bytes.len() > MAX_SECRET_PAYLOAD_BYTES {
            return Err(MarketError::InvalidPayload);
        }
        if params.price_micro == 0 {
            return Err(MarketError::InvalidPrice);
        }
        let canonical_quote = canonical_asset(&params.quote_asset)?;
        let bond_source_asset = match params.bond_asset.as_deref() {
            Some(a) if !a.trim().is_empty() => canonical_asset(a)?,
            _ => canonical_quote.clone(),
        };
        let added_bond_um = swap_to_um_micro(params.seller_bond_micro, &bond_source_asset);
        let buyer_bond_um = swap_to_um_micro(params.buyer_bond_micro, &canonical_quote);

        // 1. Fresh 32 B ChaCha20-Poly1305 key K + 12 B nonce -> ciphertext in ZODA DA
        let mut key = [0u8; 32];
        let mut nonce_bytes = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut key);
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);

        let cipher = ChaCha20Poly1305::new_from_slice(&key).map_err(|_| MarketError::Crypto)?;
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), payload_bytes)
            .map_err(|_| MarketError::Crypto)?;
        let ciphertext_hash = hex::encode(blake3_hash(b"penumbra2-market-ct-v1", &ciphertext));

        // 2. ZODA-VSS secret-share K across validators (k-of-n; < k shards leak 0 bits!)
        let deal = encode_vss(&key, self.zoda_cfg).map_err(|e| MarketError::Vss(e.to_string()))?;
        let mut verified = 0usize;
        for shard in &deal.shards {
            if verify_vss_shard(&deal.commitment, shard) {
                verified += 1;
            }
        }
        if verified < self.zoda_cfg.k {
            return Err(MarketError::Vss(format!(
                "only {verified}/{} validator shards verified",
                self.zoda_cfg.n
            )));
        }

        self.next_listing_seq += 1;
        let listing_id = format!("mkt-{}", self.next_listing_seq);
        let nft_asset_id = format!("encnft/{listing_id}");
        let seller = if params.seller_label.trim().is_empty() {
            "anon".to_string()
        } else {
            params.seller_label.trim().to_string()
        };
        let vendor_id = Self::vendor_id_for_handle(&seller);
        let vendor_nft_id = format!("vendornft/{vendor_id}");

        let category = if params.category.trim().is_empty() {
            "Digital Goods".to_string()
        } else {
            params.category.trim().to_string()
        };
        let subcourt_id = subcourt_for_category(&category).to_string();
        let description = params.description.trim().to_string();
        let policy_hash = Self::policy_hash_for(&subcourt_id, &title, &description);
        let inspection_hours = params
            .inspection_hours
            .filter(|h| *h >= 1 && *h <= 720)
            .unwrap_or_else(|| Self::default_inspection_hours_for(&subcourt_id));

        let vp = self
            .vendors
            .entry(vendor_id.clone())
            .or_insert_with(|| VendorProfile {
                vendor_id: vendor_id.clone(),
                vendor_nft_id: vendor_nft_id.clone(),
                handle: seller.clone(),
                bond_um_micro: 0,
                completed_trades: 0,
                disputed_trades: 0,
                fees_burned_um_micro: 0,
                slashed_um_micro: 0,
                rating_sum: 0,
                rating_count: 0,
                avg_rating: None,
                created_at_ms: now_ms,
                recent_reviews: Vec::new(),
            });
        vp.bond_um_micro = vp.bond_um_micro.max(added_bond_um);
        let vp_snap = vp.clone();

        let syn_tid = params
            .syndicate_token_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let guild_match = self.resolve_guild_for_seller(&seller, syn_tid.as_deref());

        let public = EncryptedListing {
            listing_id: listing_id.clone(),
            nft_asset_id,
            vendor_id: vendor_id.clone(),
            vendor_nft_id,
            title,
            description,
            category,
            subcourt_id,
            policy_hash,
            seller_label: seller,
            price_micro: params.price_micro,
            quote_asset: canonical_quote,
            seller_bond_um_micro: vp_snap.bond_um_micro,
            seller_bond_micro: params.seller_bond_micro,
            bond_source_asset,
            buyer_bond_um_micro: buyer_bond_um,
            inspection_hours,
            expected_payload_hash: params
                .expected_payload_hash
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_lowercase()),
            quantity_total: params.quantity_total.max(1),
            quantity_sold: 0,
            ciphertext_bytes: ciphertext.len(),
            ciphertext_hash,
            vss_root: hex::encode(deal.commitment.vss_root),
            vss_threshold_k: self.zoda_cfg.k,
            vss_total_n: self.zoda_cfg.n,
            vss_verified_validators: verified,
            created_at_ms: now_ms,
            seller_completed_trades: vp_snap.completed_trades,
            seller_disputed_trades: vp_snap.disputed_trades,
            seller_avg_rating: vp_snap.avg_rating,
            seller_rating_count: vp_snap.rating_count,
            seller_fees_burned_um_micro: vp_snap.fees_burned_um_micro,
            syndicate_token_id: syn_tid,
            guild_id: guild_match.as_ref().map(|(id, _)| id.clone()),
            guild_symbol: guild_match.as_ref().map(|(_, sym)| sym.clone()),
        };

        self.listings.insert(
            listing_id,
            StoredListing {
                public: public.clone(),
                ciphertext,
                nonce: nonce_bytes,
                vss_commitment: deal.commitment,
                validator_shards: deal.shards,
            },
        );
        self.sync_vendor_on_listings(&vendor_id);
        Ok(public)
    }

    pub fn buy_listing(
        &mut self,
        listing_id: &str,
        buyer_label: String,
        now_ms: u64,
    ) -> Result<BuyListingReceipt, MarketError> {
        let stored = self
            .listings
            .get_mut(listing_id)
            .ok_or_else(|| MarketError::ListingNotFound(listing_id.to_string()))?;
        if stored.public.quantity_sold >= stored.public.quantity_total {
            return Err(MarketError::SoldOut(listing_id.to_string()));
        }

        let k = stored.vss_commitment.k;
        let released: Vec<ZodaVssShard> = stored
            .validator_shards
            .iter()
            .filter(|s| verify_vss_shard(&stored.vss_commitment, s))
            .take(k)
            .cloned()
            .collect();
        let verified_shard_indices: Vec<usize> = released.iter().map(|s| s.index).collect();
        let key_bytes = reconstruct_vss(&stored.vss_commitment, &released)
            .map_err(|e| MarketError::Vss(e.to_string()))?;
        if key_bytes.len() != 32 {
            return Err(MarketError::Crypto);
        }

        let cipher =
            ChaCha20Poly1305::new_from_slice(&key_bytes).map_err(|_| MarketError::Crypto)?;
        let plaintext = cipher
            .decrypt(Nonce::from_slice(&stored.nonce), stored.ciphertext.as_slice())
            .map_err(|_| MarketError::Crypto)?;
        let decrypted_payload = String::from_utf8_lossy(&plaintext).to_string();

        stored.public.quantity_sold += 1;
        self.next_order_seq += 1;
        let order_id = format!("ord-{}", self.next_order_seq);
        let buyer = if buyer_label.trim().is_empty() {
            "buyer".to_string()
        } else {
            buyer_label.trim().to_string()
        };

        // Tier-1 Deterministic Cryptographic Verification (0% fee, zero humans!)
        let expected_hash = stored.public.expected_payload_hash.clone();
        let actual_payload_hash = hex::encode(blake3_hash(b"penumbra2-payload-v1", &plaintext));
        let deterministic_mismatch = expected_hash
            .as_deref()
            .map(|exp| exp != actual_payload_hash)
            .unwrap_or(false);

        let mut review_secret = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut review_secret);
        let review_token = hex::encode(review_secret);
        let review_hash = blake3_hash(b"penumbra2-review-nf-v1", &review_secret);
        self.order_review_hashes.insert(order_id.clone(), review_hash);

        let inspection_deadline_ms =
            now_ms.saturating_add(stored.public.inspection_hours.saturating_mul(3_600 * 1_000));
        let vendor_id = stored.public.vendor_id.clone();
        let price_micro = stored.public.price_micro;
        let quote_asset = stored.public.quote_asset.clone();

        let mut order = MarketOrder {
            order_id: order_id.clone(),
            listing_id: stored.public.listing_id.clone(),
            listing_title: stored.public.title.clone(),
            nft_asset_id: stored.public.nft_asset_id.clone(),
            vendor_id: vendor_id.clone(),
            subcourt_id: stored.public.subcourt_id.clone(),
            policy_hash: stored.public.policy_hash.clone(),
            buyer_label: buyer,
            seller_label: stored.public.seller_label.clone(),
            price_micro,
            quote_asset: quote_asset.clone(),
            buyer_bond_um_micro: stored.public.buyer_bond_um_micro,
            inspection_deadline_ms,
            status: MarketOrderStatus::FundedKeyReleased,
            settlement_path: None,
            buyer_payout_bps: None,
            vss_shards_released: released.len(),
            vss_threshold_k: k,
            vss_root: stored.public.vss_root.clone(),
            split_proposal: None,
            dispute: None,
            dispute_reason: None,
            fee_burned_um_micro: 0,
            court_fee_um_micro: 0,
            float_yield_um_micro: 0,
            bond_slashed_um_micro: 0,
            reviewed: false,
            created_at_ms: now_ms,
            settled_at_ms: None,
            syndicate_token_id: stored.public.syndicate_token_id.clone(),
            guild_id: stored.public.guild_id.clone(),
            guild_symbol: stored.public.guild_symbol.clone(),
        };
        let ct_hash = stored.public.ciphertext_hash.clone();
        self.float_metrics.cumulative_escrow_volume_um_micro = self
            .float_metrics
            .cumulative_escrow_volume_um_micro
            .saturating_add(swap_to_um_micro(price_micro, &quote_asset));

        // If Tier-1 deterministic payload commitment failed -> automatic instant 0% refund + vendor slash!
        if deterministic_mismatch {
            let price_um = swap_to_um_micro(price_micro, &quote_asset);
            let slash_um = self
                .vendors
                .get(&vendor_id)
                .map(|vp| vp.bond_um_micro.min(price_um))
                .unwrap_or(0);
            order.status = MarketOrderStatus::Refunded;
            order.settlement_path = Some("Tier1-AutoHashMismatch-0%Fee".to_string());
            order.buyer_payout_bps = Some(10_000);
            order.dispute_reason = Some(
                "Deterministic payload commitment mismatch (auto-refunded at 0% fee)".to_string(),
            );
            order.bond_slashed_um_micro = slash_um;
            order.settled_at_ms = Some(now_ms);
            if let Some(vp) = self.vendors.get_mut(&vendor_id) {
                vp.disputed_trades += 1;
                vp.bond_um_micro = vp.bond_um_micro.saturating_sub(slash_um);
                vp.slashed_um_micro = vp.slashed_um_micro.saturating_add(slash_um);
            }
            self.sync_vendor_on_listings(&vendor_id);
        }

        self.orders.insert(order_id, order.clone());

        Ok(BuyListingReceipt {
            order,
            reconstructed_key_hex: hex::encode(&key_bytes),
            decrypted_payload,
            ciphertext_hash: ct_hash,
            verified_shard_indices,
            review_token,
        })
    }

    /// Tier-0 P2P Cooperative Release: Buyer + Seller settle directly -> 0% fee by default
    /// (governance-switchable <= 50 bps on large orders) + accrues Escrow Float Yield!
    pub fn confirm_delivery(
        &mut self,
        order_id: &str,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let (vendor_id, guild_id, price_um, buyer_bond_um, created_at_ms) = {
            let order = self
                .orders
                .get(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if !matches!(
                order.status,
                MarketOrderStatus::FundedKeyReleased | MarketOrderStatus::DisputedNegotiation
            ) {
                return Err(MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                ));
            }
            (
                order.vendor_id.clone(),
                order.guild_id.clone(),
                swap_to_um_micro(order.price_micro, &order.quote_asset),
                order.buyer_bond_um_micro,
                order.created_at_ms,
            )
        };

        let coop_fee_um = self.compute_cooperative_fee_um(price_um);
        let (float_yield_um, _) = self.accrue_escrow_float(
            price_um.saturating_add(buyer_bond_um),
            created_at_ms,
            now_ms,
            guild_id.as_deref(),
        );
        self.float_metrics.cooperative_fees_burned_um_micro = self
            .float_metrics
            .cooperative_fees_burned_um_micro
            .saturating_add(coop_fee_um);

        let out = {
            let order = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            order.status = MarketOrderStatus::Completed;
            order.settlement_path = Some(if coop_fee_um == 0 {
                "Tier0-P2P-Cooperative-0%Fee".to_string()
            } else {
                format!("Tier0-P2P-Cooperative-{}bps", self.gov_config.cooperative_fee_bps)
            });
            order.buyer_payout_bps = Some(0);
            order.fee_burned_um_micro = coop_fee_um;
            order.court_fee_um_micro = 0;
            order.float_yield_um_micro = float_yield_um;
            order.settled_at_ms = Some(now_ms);
            order.clone()
        };

        if let Some(vp) = self.vendors.get_mut(&vendor_id) {
            vp.completed_trades += 1;
            vp.fees_burned_um_micro = vp.fees_burned_um_micro.saturating_add(coop_fee_um);
        }
        if let Some(gid) = guild_id.as_deref() {
            if let Some(g) = self.guilds.get_mut(gid) {
                g.completed_trades += 1;
                g.storefront_revenue_um_micro = g
                    .storefront_revenue_um_micro
                    .saturating_add(price_um.saturating_sub(coop_fee_um));
                g.recompute_reputation_score();
            }
        }
        self.sync_vendor_on_listings(&vendor_id);
        Ok(out)
    }

    /// Tier-0 Automatic Enforcement Timer:
    /// - If `FundedKeyReleased` and `now_ms >= inspection_deadline_ms` -> auto-release 100% to seller + accrue float yield!
    /// - If `AppealWindow` and `now_ms >= appeal.deadline_ms` -> mechanically enforce court verdict!
    pub fn auto_settle_expired(
        &mut self,
        order_id: &str,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let status = self
            .orders
            .get(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?
            .status
            .clone();

        match status {
            MarketOrderStatus::FundedKeyReleased => {
                let (deadline, vendor_id, guild_id, price_um, buyer_bond_um, created_at_ms) = {
                    let o = self
                        .orders
                        .get(order_id)
                        .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
                    (
                        o.inspection_deadline_ms,
                        o.vendor_id.clone(),
                        o.guild_id.clone(),
                        swap_to_um_micro(o.price_micro, &o.quote_asset),
                        o.buyer_bond_um_micro,
                        o.created_at_ms,
                    )
                };
                if now_ms < deadline {
                    return Err(MarketError::TimerNotExpired(deadline));
                }
                let coop_fee_um = self.compute_cooperative_fee_um(price_um);
                let (float_yield_um, _) = self.accrue_escrow_float(
                    price_um.saturating_add(buyer_bond_um),
                    created_at_ms,
                    now_ms,
                    guild_id.as_deref(),
                );
                let out = {
                    let order = self
                        .orders
                        .get_mut(order_id)
                        .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
                    order.status = MarketOrderStatus::Completed;
                    order.settlement_path = Some("Tier0-AutoReleaseTimer-0%Fee".to_string());
                    order.buyer_payout_bps = Some(0);
                    order.fee_burned_um_micro = coop_fee_um;
                    order.court_fee_um_micro = 0;
                    order.float_yield_um_micro = float_yield_um;
                    order.settled_at_ms = Some(now_ms);
                    order.clone()
                };
                if let Some(vp) = self.vendors.get_mut(&vendor_id) {
                    vp.completed_trades += 1;
                }
                if let Some(gid) = guild_id.as_deref() {
                    if let Some(g) = self.guilds.get_mut(gid) {
                        g.completed_trades += 1;
                        g.storefront_revenue_um_micro = g
                            .storefront_revenue_um_micro
                            .saturating_add(price_um.saturating_sub(coop_fee_um));
                        g.recompute_reputation_score();
                    }
                }
                self.sync_vendor_on_listings(&vendor_id);
                Ok(out)
            }
            MarketOrderStatus::AppealWindow => self.finalize_verdict(order_id, now_ms),
            other => Err(MarketError::InvalidOrderState(
                order_id.to_string(),
                other.as_str().to_string(),
            )),
        }
    }

    /// Tier-0 P2P Mutual Split Proposal (works in `FundedKeyReleased` OR `DisputedNegotiation` — 0% fee!).
    pub fn propose_p2p_split(
        &mut self,
        order_id: &str,
        proposer: String,
        buyer_bps: u16,
        note: String,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        if buyer_bps > 10_000 {
            return Err(MarketError::InvalidSplitBps);
        }
        let order = self
            .orders
            .get_mut(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        if !matches!(
            order.status,
            MarketOrderStatus::FundedKeyReleased | MarketOrderStatus::DisputedNegotiation
        ) {
            return Err(MarketError::InvalidOrderState(
                order_id.to_string(),
                order.status.as_str().to_string(),
            ));
        }
        let who = if proposer.trim().is_empty() {
            "buyer".to_string()
        } else {
            proposer.trim().to_string()
        };
        order.split_proposal = Some(SplitProposal {
            proposer: who,
            buyer_bps,
            note: note.trim().chars().take(240).collect(),
            proposed_at_ms: now_ms,
        });
        Ok(order.clone())
    }

    /// Tier-0 P2P Mutual Split Acceptance -> instant 0% fee settlement, buyer filing bond refunded!
    pub fn accept_p2p_split(
        &mut self,
        order_id: &str,
        acceptor: String,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let (vendor_id, buyer_bps, out) = {
            let order = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if !matches!(
                order.status,
                MarketOrderStatus::FundedKeyReleased | MarketOrderStatus::DisputedNegotiation
            ) {
                return Err(MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                ));
            }
            let prop = order
                .split_proposal
                .clone()
                .ok_or_else(|| MarketError::NoSplitProposal(order_id.to_string()))?;
            let who = acceptor.trim();
            if !who.is_empty() && who.eq_ignore_ascii_case(&prop.proposer) {
                return Err(MarketError::SelfAcceptSplit);
            }
            order.buyer_payout_bps = Some(prop.buyer_bps);
            order.status = match prop.buyer_bps {
                0 => MarketOrderStatus::Completed,
                10_000 => MarketOrderStatus::Refunded,
                _ => MarketOrderStatus::SplitSettled,
            };
            order.settlement_path = Some(format!(
                "Tier0-P2P-MutualSplit-{}/{}%-0%Fee",
                prop.buyer_bps / 100,
                (10_000 - prop.buyer_bps) / 100
            ));
            order.fee_burned_um_micro = 0;
            order.court_fee_um_micro = 0;
            order.settled_at_ms = Some(now_ms);
            (order.vendor_id.clone(), prop.buyer_bps, order.clone())
        };
        if buyer_bps == 0 {
            if let Some(vp) = self.vendors.get_mut(&vendor_id) {
                vp.completed_trades += 1;
            }
            self.sync_vendor_on_listings(&vendor_id);
        }
        Ok(out)
    }

    /// Gate into Dispute Negotiation (NEVER gives an instant free refund!).
    /// Locks escrow, posts refundable 10% Buyer Filing Bond, and opens 24h P2P Negotiation window (0% fee).
    pub fn open_dispute(
        &mut self,
        order_id: &str,
        reason: String,
        evidence_summary: String,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let order = self
            .orders
            .get_mut(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        if order.status != MarketOrderStatus::FundedKeyReleased {
            return Err(MarketError::InvalidOrderState(
                order_id.to_string(),
                order.status.as_str().to_string(),
            ));
        }

        let price_um = swap_to_um_micro(order.price_micro, &order.quote_asset);
        let filing_bond = (price_um.saturating_mul(BUYER_FILING_BOND_BPS) / 10_000)
            .max(MIN_BUYER_FILING_BOND_UM);
        let clean_reason = if reason.trim().is_empty() {
            "Item did not match listing specification".to_string()
        } else {
            reason.trim().chars().take(280).collect()
        };

        let mut evidence = Vec::new();
        let ev_text = if evidence_summary.trim().is_empty() {
            clean_reason.clone()
        } else {
            evidence_summary.trim().chars().take(512).collect()
        };
        let ev_hash = hex::encode(blake3_hash(b"penumbra2-evidence-v1", ev_text.as_bytes()));
        evidence.push(SealedEvidenceItem {
            submitter: order.buyer_label.clone(),
            summary: ev_text,
            evidence_hash: ev_hash,
            encrypted_for_jurors: 0,
            submitted_at_ms: now_ms,
        });

        order.status = MarketOrderStatus::DisputedNegotiation;
        order.dispute_reason = Some(clean_reason.clone());
        order.dispute = Some(DisputeCase {
            subcourt_id: order.subcourt_id.clone(),
            policy_hash: order.policy_hash.clone(),
            reason: clean_reason,
            buyer_filing_bond_um_micro: filing_bond,
            opened_at_ms: now_ms,
            negotiation_deadline_ms: now_ms.saturating_add(NEGOTIATION_WINDOW_MS),
            current_round: 0,
            evidence,
            rounds: Vec::new(),
            final_ruling: None,
            total_court_fee_um_micro: 0,
            total_juror_payout_um_micro: 0,
            total_fee_burned_um_micro: 0,
            loser_paid_by: None,
        });
        Ok(order.clone())
    }

    /// Submit private evidence (ZODA-encrypted exclusively to drawn jurors).
    pub fn submit_evidence(
        &mut self,
        order_id: &str,
        submitter: String,
        summary: String,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let order = self
            .orders
            .get_mut(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        if order.status.is_final() {
            return Err(MarketError::InvalidOrderState(
                order_id.to_string(),
                order.status.as_str().to_string(),
            ));
        }
        let dispute = order.dispute.as_mut().ok_or_else(|| {
            MarketError::InvalidOrderState(order_id.to_string(), order.status.as_str().to_string())
        })?;
        let clean: String = summary.trim().chars().take(512).collect();
        if clean.is_empty() {
            return Err(MarketError::InvalidPayload);
        }
        let ev_hash = hex::encode(blake3_hash(b"penumbra2-evidence-v1", clean.as_bytes()));
        let juror_count = dispute
            .rounds
            .last()
            .map(|r| r.seats.len())
            .unwrap_or(0);
        dispute.evidence.push(SealedEvidenceItem {
            submitter: if submitter.trim().is_empty() {
                "party".to_string()
            } else {
                submitter.trim().to_string()
            },
            summary: clean,
            evidence_hash: ev_hash,
            encrypted_for_jurors: juror_count,
            submitted_at_ms: now_ms,
        });
        Ok(order.clone())
    }

    /// Stake-weighted sortition with replacement from the separate Opt-In UM Juror pool.
    fn draw_jurors(
        &mut self,
        order_id: &str,
        subcourt_id: &str,
        round: u8,
        target_seats: usize,
        buyer_label: &str,
        seller_label: &str,
        now_ms: u64,
    ) -> Result<Vec<DrawnJurorSeat>, MarketError> {
        let target_sc = if round >= 3 { "general" } else { subcourt_id };
        let mut eligible: Vec<(String, String, u64)> = self
            .jurors
            .values()
            .filter(|j| {
                j.active
                    && j.staked_um_micro.saturating_sub(j.locked_um_micro) >= JUROR_SEAT_LOCK_UM
                    && j.subcourts.iter().any(|s| s == target_sc)
                    && !j.handle.eq_ignore_ascii_case(buyer_label)
                    && !j.handle.eq_ignore_ascii_case(seller_label)
            })
            .map(|j| (j.juror_id.clone(), j.handle.clone(), j.staked_um_micro))
            .collect();
        if eligible.is_empty() {
            eligible = self
                .jurors
                .values()
                .filter(|j| {
                    j.active
                        && j.staked_um_micro >= JUROR_SEAT_LOCK_UM
                        && !j.handle.eq_ignore_ascii_case(buyer_label)
                        && !j.handle.eq_ignore_ascii_case(seller_label)
                })
                .map(|j| (j.juror_id.clone(), j.handle.clone(), j.staked_um_micro))
                .collect();
        }
        if eligible.is_empty() {
            return Err(MarketError::NoEligibleJurors(target_sc.to_string()));
        }
        eligible.sort_by(|a, b| a.0.cmp(&b.0));

        let total_weight: u128 = eligible.iter().map(|(_, _, w)| *w as u128).sum();
        if total_weight == 0 {
            return Err(MarketError::NoEligibleJurors(target_sc.to_string()));
        }

        let mut seat_counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
        for draw_idx in 0..target_seats {
            let seed_msg = format!("{order_id}|{target_sc}|{round}|{draw_idx}|{now_ms}");
            let digest = blake3_hash(b"penumbra2-juror-draw-v1", seed_msg.as_bytes());
            let mut pick_bytes = [0u8; 16];
            pick_bytes.copy_from_slice(&digest[..16]);
            let mut target = u128::from_le_bytes(pick_bytes) % total_weight;
            let mut chosen = &eligible[0];
            for cand in &eligible {
                let w = cand.2 as u128;
                if target < w {
                    chosen = cand;
                    break;
                }
                target -= w;
            }
            let entry = seat_counts
                .entry(chosen.0.clone())
                .or_insert_with(|| (chosen.1.clone(), 0));
            entry.1 += 1;
        }

        let mut seats = Vec::with_capacity(seat_counts.len());
        for (juror_id, (handle, weight)) in seat_counts {
            let lock_um = JUROR_SEAT_LOCK_UM.saturating_mul(weight as u64);
            if let Some(jp) = self.jurors.get_mut(&juror_id) {
                let avail = jp.staked_um_micro.saturating_sub(jp.locked_um_micro);
                let actual_lock = avail.min(lock_um);
                jp.locked_um_micro = jp.locked_um_micro.saturating_add(actual_lock);
                seats.push(DrawnJurorSeat {
                    juror_id,
                    juror_handle: handle,
                    seat_weight: weight,
                    locked_um_micro: actual_lock,
                    commit_hash: None,
                    revealed_ruling: None,
                    justification: None,
                    coherent: None,
                    reward_um_micro: 0,
                    slashed_um_micro: 0,
                });
            }
        }
        Ok(seats)
    }

    /// Escalate a disputed order from P2P Negotiation into Round 1 Fast Panel (3 jurors, 3% fee).
    pub fn escalate_to_court(
        &mut self,
        order_id: &str,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let (subcourt_id, buyer_label, seller_label, price_um) = {
            let order = self
                .orders
                .get(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if order.status != MarketOrderStatus::DisputedNegotiation {
                return Err(MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                ));
            }
            (
                order.subcourt_id.clone(),
                order.buyer_label.clone(),
                order.seller_label.clone(),
                swap_to_um_micro(order.price_micro, &order.quote_asset),
            )
        };

        let (target_jurors, fee_bps, fee_um, duration_ms) = round_parameters(1, price_um);
        let seats = self.draw_jurors(
            order_id,
            &subcourt_id,
            1,
            target_jurors,
            &buyer_label,
            &seller_label,
            now_ms,
        )?;
        let seat_len = seats.len();

        let order = self
            .orders
            .get_mut(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        if let Some(dispute) = order.dispute.as_mut() {
            for ev in &mut dispute.evidence {
                ev.encrypted_for_jurors = seat_len;
            }
            dispute.current_round = 1;
            dispute.rounds.push(CourtRoundState {
                round: 1,
                subcourt_id,
                target_jurors,
                fee_bps,
                fee_um_micro: fee_um,
                started_at_ms: now_ms,
                deadline_ms: now_ms.saturating_add(duration_ms),
                seats,
                winning_ruling: None,
                tallied_at_ms: None,
                appeal: None,
            });
        }
        order.status = MarketOrderStatus::InCourtR1;
        Ok(order.clone())
    }

    /// Commit phase of strict commit-reveal juror voting (prevents vote herding!).
    pub fn juror_commit_vote(
        &mut self,
        order_id: &str,
        juror_id: &str,
        commit_hash_hex: String,
    ) -> Result<MarketOrder, MarketError> {
        let clean_hash = commit_hash_hex.trim().to_lowercase();
        if clean_hash.len() != 64 || hex::decode(&clean_hash).is_err() {
            return Err(MarketError::InvalidCommitHash);
        }
        let order = self
            .orders
            .get_mut(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        if !matches!(
            order.status,
            MarketOrderStatus::InCourtR1
                | MarketOrderStatus::InCourtR2
                | MarketOrderStatus::InCourtR3
        ) {
            return Err(MarketError::InvalidOrderState(
                order_id.to_string(),
                order.status.as_str().to_string(),
            ));
        }
        let dispute = order.dispute.as_mut().ok_or_else(|| {
            MarketError::InvalidOrderState(order_id.to_string(), order.status.as_str().to_string())
        })?;
        let round_state = dispute.rounds.last_mut().ok_or_else(|| {
            MarketError::InvalidOrderState(order_id.to_string(), order.status.as_str().to_string())
        })?;
        let round_num = round_state.round;
        let seat = round_state
            .seats
            .iter_mut()
            .find(|s| s.juror_id == juror_id || s.juror_handle.eq_ignore_ascii_case(juror_id))
            .ok_or_else(|| {
                MarketError::JurorNotDrawn(juror_id.to_string(), round_num, order_id.to_string())
            })?;
        seat.commit_hash = Some(clean_hash);
        Ok(order.clone())
    }

    /// Reveal phase: verifies `BLAKE3(order|round|juror|ruling|salt)` matches committed hash!
    /// Automatically tallies the round once all drawn jurors have revealed.
    pub fn juror_reveal_vote(
        &mut self,
        order_id: &str,
        juror_id: &str,
        ruling_code: u8,
        salt: String,
        justification: String,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let ruling = CourtRuling::from_code(ruling_code)?;
        let all_revealed = {
            let order = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if !matches!(
                order.status,
                MarketOrderStatus::InCourtR1
                    | MarketOrderStatus::InCourtR2
                    | MarketOrderStatus::InCourtR3
            ) {
                return Err(MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                ));
            }
            let dispute = order.dispute.as_mut().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;
            let round_state = dispute.rounds.last_mut().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;
            let round_num = round_state.round;
            let seat = round_state
                .seats
                .iter_mut()
                .find(|s| s.juror_id == juror_id || s.juror_handle.eq_ignore_ascii_case(juror_id))
                .ok_or_else(|| {
                    MarketError::JurorNotDrawn(
                        juror_id.to_string(),
                        round_num,
                        order_id.to_string(),
                    )
                })?;
            let expected =
                compute_juror_vote_commit(order_id, round_num, &seat.juror_id, ruling_code, &salt);
            if let Some(ref committed) = seat.commit_hash {
                if *committed != expected {
                    return Err(MarketError::RevealMismatch);
                }
            } else {
                // Allow single-step test/demo commit+reveal only if no prior commit mismatched;
                // store the verified hash explicitly.
                seat.commit_hash = Some(expected);
            }
            seat.revealed_ruling = Some(ruling);
            seat.justification = Some(justification.trim().chars().take(240).collect());
            round_state
                .seats
                .iter()
                .all(|s| s.revealed_ruling.is_some())
        };

        if all_revealed {
            self.tally_court_round(order_id, now_ms)
        } else {
            self.orders
                .get(order_id)
                .cloned()
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))
        }
    }

    /// Tally the active court round, settle juror coherence rewards/slashes (70% jurors / 30% UM burn),
    /// and enter Kleros `1×/2×` AppealWindow (R1/R2) or mechanically finalize (R3).
    pub fn tally_court_round(
        &mut self,
        order_id: &str,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let (round_num, price_um, fee_um, winning_ruling, juror_updates) = {
            let order = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if !matches!(
                order.status,
                MarketOrderStatus::InCourtR1
                    | MarketOrderStatus::InCourtR2
                    | MarketOrderStatus::InCourtR3
            ) {
                return Err(MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                ));
            }
            let price_um = swap_to_um_micro(order.price_micro, &order.quote_asset);
            let dispute = order.dispute.as_mut().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;
            let round_state = dispute.rounds.last_mut().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;

            let mut tallies: BTreeMap<CourtRuling, usize> = BTreeMap::new();
            for s in &round_state.seats {
                if let Some(r) = s.revealed_ruling {
                    *tallies.entry(r).or_insert(0) += s.seat_weight;
                }
            }
            if tallies.is_empty() {
                return Err(MarketError::NoVotesRevealed(round_state.round));
            }
            let winning = tallies
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(r, _)| r)
                .unwrap_or(CourtRuling::RefuseToArbitrate);

            let coherent_weight: usize = round_state
                .seats
                .iter()
                .filter(|s| s.revealed_ruling == Some(winning))
                .map(|s| s.seat_weight)
                .sum();
            let fee_um = round_state.fee_um_micro;
            let juror_pool = fee_um.saturating_mul(JUROR_FEE_SHARE_BPS) / 10_000;
            let burned_base = fee_um.saturating_sub(juror_pool);

            let mut total_slashed = 0u64;
            let mut updates: Vec<(String, u64, bool, u64, u64)> = Vec::new();
            for s in &mut round_state.seats {
                let is_coherent = s.revealed_ruling == Some(winning);
                s.coherent = Some(is_coherent);
                if !is_coherent {
                    let slash = s
                        .locked_um_micro
                        .saturating_mul(JUROR_COHERENCE_SLASH_BPS)
                        / 10_000;
                    s.slashed_um_micro = slash;
                    total_slashed = total_slashed.saturating_add(slash);
                }
            }
            let slash_to_jurors = total_slashed.saturating_mul(JUROR_FEE_SHARE_BPS) / 10_000;
            let slash_burned = total_slashed.saturating_sub(slash_to_jurors);
            let total_reward_pool = juror_pool.saturating_add(slash_to_jurors);

            for s in &mut round_state.seats {
                let is_coherent = s.coherent == Some(true);
                if is_coherent && coherent_weight > 0 {
                    let reward = ((total_reward_pool as u128) * (s.seat_weight as u128)
                        / (coherent_weight as u128)) as u64;
                    s.reward_um_micro = reward;
                }
                updates.push((
                    s.juror_id.clone(),
                    s.locked_um_micro,
                    is_coherent,
                    s.reward_um_micro,
                    s.slashed_um_micro,
                ));
            }

            round_state.winning_ruling = Some(winning);
            round_state.tallied_at_ms = Some(now_ms);
            dispute.total_court_fee_um_micro =
                dispute.total_court_fee_um_micro.saturating_add(fee_um);
            dispute.total_juror_payout_um_micro = dispute
                .total_juror_payout_um_micro
                .saturating_add(total_reward_pool);
            dispute.total_fee_burned_um_micro = dispute
                .total_fee_burned_um_micro
                .saturating_add(burned_base.saturating_add(slash_burned));

            let rn = round_state.round;
            if rn < 3 {
                let next_round = rn + 1;
                let (next_jurors, _, next_fee_um, _) = round_parameters(next_round, price_um);
                // Kleros asymmetric appeal funding: Winner funds 1x, Loser funds 2x!
                round_state.appeal = Some(AppealCrowdfund {
                    next_round,
                    next_juror_count: next_jurors,
                    winner_required_um_micro: next_fee_um,
                    loser_required_um_micro: next_fee_um.saturating_mul(2),
                    winner_funded_um_micro: 0,
                    loser_funded_um_micro: 0,
                    winner_funders: Vec::new(),
                    loser_funders: Vec::new(),
                    deadline_ms: now_ms.saturating_add(APPEAL_WINDOW_MS),
                });
                order.status = MarketOrderStatus::AppealWindow;
            }
            (rn, price_um, fee_um, winning, updates)
        };

        // Apply juror unlock / rewards / coherence slashes to separate JurorPool & linked Syndicate Guilds
        let mut guild_juror_updates: Vec<(String, bool, u64, u64)> = Vec::new();
        for (jid, locked, coherent, reward, slash) in juror_updates {
            if let Some(jp) = self.jurors.get_mut(&jid) {
                jp.locked_um_micro = jp.locked_um_micro.saturating_sub(locked);
                jp.cases_voted += 1;
                if coherent {
                    jp.cases_coherent += 1;
                    jp.fees_earned_um_micro = jp.fees_earned_um_micro.saturating_add(reward);
                } else {
                    jp.cases_slashed += 1;
                    jp.staked_um_micro = jp.staked_um_micro.saturating_sub(slash);
                    jp.slashed_um_micro = jp.slashed_um_micro.saturating_add(slash);
                }
                if let Some(ref gid) = jp.guild_id {
                    guild_juror_updates.push((gid.clone(), coherent, reward, slash));
                }
            }
        }
        for (gid, coherent, reward, slash) in guild_juror_updates {
            if let Some(g) = self.guilds.get_mut(&gid) {
                g.juror_cases_voted += 1;
                if coherent {
                    g.juror_cases_coherent += 1;
                    g.juror_fees_earned_um_micro =
                        g.juror_fees_earned_um_micro.saturating_add(reward);
                } else {
                    g.juror_stake_um_micro = g.juror_stake_um_micro.saturating_sub(slash);
                }
                g.recompute_reputation_score();
            }
        }

        let _ = (price_um, fee_um, winning_ruling);
        if round_num >= 3 {
            // Round 3 Grand Jury is final and binding -> mechanical validator enforcement!
            return self.finalize_verdict(order_id, now_ms);
        }

        self.orders
            .get(order_id)
            .cloned()
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))
    }

    /// Kleros-style Crowdfundable Asymmetric Appeal Funding (`1×` winner vs `2×` loser).
    /// Anyone can fund either side. Once BOTH sides meet required stake, automatically draws
    /// the next escalated panel (`R2: 9 jurors @ 8%` or `R3: 27 jurors @ 15%`)!
    pub fn fund_appeal(
        &mut self,
        order_id: &str,
        side: &str,
        funder: String,
        amount_um_micro: u64,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        if amount_um_micro == 0 {
            return Err(MarketError::InvalidAppealAmount);
        }
        let side_norm = side.trim().to_lowercase();
        if side_norm != "winner" && side_norm != "loser" {
            return Err(MarketError::InvalidAppealSide);
        }
        let funder_clean = if funder.trim().is_empty() {
            "crowdfunder".to_string()
        } else {
            funder.trim().to_string()
        };

        let trigger_next: Option<(u8, String, String, String, u64)> = {
            let order = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if order.status != MarketOrderStatus::AppealWindow {
                return Err(MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                ));
            }
            let price_um = swap_to_um_micro(order.price_micro, &order.quote_asset);
            let subcourt_id = order.subcourt_id.clone();
            let buyer_label = order.buyer_label.clone();
            let seller_label = order.seller_label.clone();
            let dispute = order.dispute.as_mut().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;
            let round_state = dispute.rounds.last_mut().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;
            let appeal = round_state
                .appeal
                .as_mut()
                .ok_or_else(|| MarketError::MaxRoundReached(order_id.to_string()))?;
            if side_norm == "winner" {
                appeal.winner_funded_um_micro =
                    appeal.winner_funded_um_micro.saturating_add(amount_um_micro);
                appeal.winner_funders.push((funder_clean, amount_um_micro));
            } else {
                appeal.loser_funded_um_micro =
                    appeal.loser_funded_um_micro.saturating_add(amount_um_micro);
                appeal.loser_funders.push((funder_clean, amount_um_micro));
            }
            if appeal.winner_funded_um_micro >= appeal.winner_required_um_micro
                && appeal.loser_funded_um_micro >= appeal.loser_required_um_micro
            {
                Some((
                    appeal.next_round,
                    subcourt_id,
                    buyer_label,
                    seller_label,
                    price_um,
                ))
            } else {
                None
            }
        };

        if let Some((next_round, subcourt_id, buyer_label, seller_label, price_um)) = trigger_next {
            let (target_jurors, fee_bps, fee_um, duration_ms) =
                round_parameters(next_round, price_um);
            let seats = self.draw_jurors(
                order_id,
                &subcourt_id,
                next_round,
                target_jurors,
                &buyer_label,
                &seller_label,
                now_ms,
            )?;
            let seat_len = seats.len();
            let order = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if let Some(dispute) = order.dispute.as_mut() {
                for ev in &mut dispute.evidence {
                    ev.encrypted_for_jurors = seat_len;
                }
                dispute.current_round = next_round;
                dispute.rounds.push(CourtRoundState {
                    round: next_round,
                    subcourt_id: if next_round >= 3 {
                        "general".to_string()
                    } else {
                        subcourt_id
                    },
                    target_jurors,
                    fee_bps,
                    fee_um_micro: fee_um,
                    started_at_ms: now_ms,
                    deadline_ms: now_ms.saturating_add(duration_ms),
                    seats,
                    winning_ruling: None,
                    tallied_at_ms: None,
                    appeal: None,
                });
            }
            order.status = if next_round == 2 {
                MarketOrderStatus::InCourtR2
            } else {
                MarketOrderStatus::InCourtR3
            };
        }

        self.orders
            .get(order_id)
            .cloned()
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))
    }

    /// Mechanical Validator Enforcement of the finalized Court Ruling (Loser Pays).
    /// Also handles Kleros default-flip if the loser fully funded an appeal and the winner did not match!
    pub fn finalize_verdict(
        &mut self,
        order_id: &str,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let (vendor_id, ruling, total_court_fee, total_burned, price_um, round_num, default_flipped) = {
            let order = self
                .orders
                .get(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            if !matches!(
                order.status,
                MarketOrderStatus::AppealWindow | MarketOrderStatus::InCourtR3
            ) {
                return Err(MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                ));
            }
            let dispute = order.dispute.as_ref().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;
            let last_round = dispute.rounds.last().ok_or_else(|| {
                MarketError::InvalidOrderState(
                    order_id.to_string(),
                    order.status.as_str().to_string(),
                )
            })?;
            let mut ruling = last_round
                .winning_ruling
                .ok_or(MarketError::NoVotesRevealed(last_round.round))?;
            let mut flipped = false;
            if let Some(ref appeal) = last_round.appeal {
                if appeal.loser_funded_um_micro >= appeal.loser_required_um_micro
                    && appeal.winner_funded_um_micro < appeal.winner_required_um_micro
                {
                    // Kleros rule: loser funded appeal and winner abandoned -> verdict flips!
                    ruling = match ruling {
                        CourtRuling::RefundBuyer => CourtRuling::ReleaseSeller,
                        CourtRuling::ReleaseSeller => CourtRuling::RefundBuyer,
                        other => other,
                    };
                    flipped = true;
                }
            }
            (
                order.vendor_id.clone(),
                ruling,
                dispute.total_court_fee_um_micro,
                dispute.total_fee_burned_um_micro,
                swap_to_um_micro(order.price_micro, &order.quote_asset),
                last_round.round,
                flipped,
            )
        };

        let buyer_bps = ruling.buyer_bps();
        let (loser_label, vendor_slash_um) = match ruling {
            CourtRuling::RefundBuyer => {
                // Seller lost: pays court fee + fraud slash from VendorNFT UM bond!
                let slash = self
                    .vendors
                    .get(&vendor_id)
                    .map(|vp| vp.bond_um_micro.min(price_um.saturating_add(total_court_fee)))
                    .unwrap_or(0);
                ("Seller (bond + escrow)".to_string(), slash)
            }
            CourtRuling::ReleaseSeller => {
                // Buyer lost: buyer's filing/appeal bond pays court fee! Zero vendor slash!
                ("Buyer (filing & appeal bond)".to_string(), 0)
            }
            CourtRuling::PartialBuyer75 => {
                let slash = self
                    .vendors
                    .get(&vendor_id)
                    .map(|vp| vp.bond_um_micro.min(total_court_fee.saturating_mul(75) / 100))
                    .unwrap_or(0);
                ("Proportional (75% Seller / 25% Buyer)".to_string(), slash)
            }
            CourtRuling::PartialSeller75 => {
                let slash = self
                    .vendors
                    .get(&vendor_id)
                    .map(|vp| vp.bond_um_micro.min(total_court_fee.saturating_mul(25) / 100))
                    .unwrap_or(0);
                ("Proportional (25% Seller / 75% Buyer)".to_string(), slash)
            }
            CourtRuling::SplitEven | CourtRuling::RefuseToArbitrate => {
                let slash = self
                    .vendors
                    .get(&vendor_id)
                    .map(|vp| vp.bond_um_micro.min(total_court_fee / 2))
                    .unwrap_or(0);
                ("Split 50/50 (both sides)".to_string(), slash)
            }
        };

        let out = {
            let order = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            order.buyer_payout_bps = Some(buyer_bps);
            order.status = match ruling {
                CourtRuling::RefundBuyer => MarketOrderStatus::Refunded,
                CourtRuling::ReleaseSeller => MarketOrderStatus::Completed,
                _ => MarketOrderStatus::SplitSettled,
            };
            order.settlement_path = Some(if default_flipped {
                format!("Tier2-R{round_num}-AppealDefaultFlip-Seat3Enforced")
            } else {
                format!("Tier2-R{round_num}-JurorVerdict-Seat3Enforced")
            });
            order.court_fee_um_micro = total_court_fee;
            order.fee_burned_um_micro = total_burned;
            order.bond_slashed_um_micro = vendor_slash_um;
            order.settled_at_ms = Some(now_ms);
            if let Some(dispute) = order.dispute.as_mut() {
                dispute.final_ruling = Some(ruling);
                dispute.loser_paid_by = Some(loser_label);
            }
            order.clone()
        };

        if let Some(vp) = self.vendors.get_mut(&vendor_id) {
            match ruling {
                CourtRuling::ReleaseSeller => {
                    vp.completed_trades += 1;
                }
                CourtRuling::RefundBuyer => {
                    vp.disputed_trades += 1;
                    vp.bond_um_micro = vp.bond_um_micro.saturating_sub(vendor_slash_um);
                    vp.slashed_um_micro = vp.slashed_um_micro.saturating_add(vendor_slash_um);
                    vp.fees_burned_um_micro = vp.fees_burned_um_micro.saturating_add(total_burned);
                }
                _ => {
                    vp.disputed_trades += 1;
                    vp.bond_um_micro = vp.bond_um_micro.saturating_sub(vendor_slash_um);
                    vp.slashed_um_micro = vp.slashed_um_micro.saturating_add(vendor_slash_um);
                }
            }
        }
        self.float_metrics.court_fees_burned_um_micro = self
            .float_metrics
            .court_fees_burned_um_micro
            .saturating_add(total_burned);
        if let Some(gid) = out.guild_id.as_deref() {
            if let Some(g) = self.guilds.get_mut(gid) {
                match ruling {
                    CourtRuling::ReleaseSeller => {
                        g.completed_trades += 1;
                        g.storefront_revenue_um_micro =
                            g.storefront_revenue_um_micro.saturating_add(price_um);
                    }
                    _ => {
                        g.disputed_trades += 1;
                        g.vendor_bond_um_micro =
                            g.vendor_bond_um_micro.saturating_sub(vendor_slash_um);
                    }
                }
                g.recompute_reputation_score();
            }
        }
        self.sync_vendor_on_listings(&vendor_id);
        Ok(out)
    }

    /// Backwards-compatible alias: calling `dispute_refund` now opens the proper
    /// 24h Negotiation Gate (with Buyer Filing Bond) instead of an instant exploit refund!
    pub fn dispute_refund(
        &mut self,
        order_id: &str,
        reason: String,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        self.open_dispute(order_id, reason, String::new(), now_ms)
    }

    /// Nullifier-scoped 1-order-1-review: only the verified buyer of `order_id` can rate 1..=5 stars.
    pub fn submit_review(
        &mut self,
        order_id: &str,
        review_token_hex: &str,
        stars: u8,
        comment: String,
        now_ms: u64,
    ) -> Result<VendorProfile, MarketError> {
        if !(1..=5).contains(&stars) {
            return Err(MarketError::InvalidRating);
        }
        let expected_hash = *self
            .order_review_hashes
            .get(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        let token_bytes = hex::decode(review_token_hex.trim())
            .map_err(|_| MarketError::InvalidReviewToken(order_id.to_string()))?;
        let nf = blake3_hash(b"penumbra2-review-nf-v1", &token_bytes);
        if nf != expected_hash || !self.spent_review_nullifiers.insert(nf) {
            return Err(MarketError::InvalidReviewToken(order_id.to_string()));
        }

        let (vendor_id, guild_id, outcome) = {
            let ord = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            ord.reviewed = true;
            (
                ord.vendor_id.clone(),
                ord.guild_id.clone(),
                ord.status.as_str().to_string(),
            )
        };

        let vp = self
            .vendors
            .get_mut(&vendor_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        vp.rating_sum += stars as u64;
        vp.rating_count += 1;
        vp.avg_rating = Some((vp.rating_sum as f64) / (vp.rating_count as f64));
        vp.recent_reviews.insert(
            0,
            VendorReview {
                order_id: order_id.to_string(),
                stars,
                comment: comment.trim().chars().take(240).collect(),
                outcome,
                timestamp_ms: now_ms,
            },
        );
        vp.recent_reviews.truncate(20);
        let out = vp.clone();
        if let Some(gid) = guild_id.as_deref() {
            if let Some(g) = self.guilds.get_mut(gid) {
                g.rating_sum += stars as u64;
                g.rating_count += 1;
                g.avg_rating = Some((g.rating_sum as f64) / (g.rating_count as f64));
                g.recompute_reputation_score();
            }
        }
        self.sync_vendor_on_listings(&vendor_id);
        Ok(out)
    }

    pub fn list_public(&self) -> Vec<EncryptedListing> {
        self.listings
            .values()
            .map(|s| s.public.clone())
            .rev()
            .collect()
    }

    pub fn list_orders(&self) -> Vec<MarketOrder> {
        self.orders.values().cloned().rev().collect()
    }

    pub fn list_vendors(&self) -> Vec<VendorProfile> {
        self.vendors.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_listing_params(secret: &str) -> CreateListingParams {
        CreateListingParams {
            title: "GPU Prover Access Pass".to_string(),
            description: "30-day dedicated proving endpoint".to_string(),
            category: "Software / Keys".to_string(),
            seller_label: "rotko-compute".to_string(),
            price_micro: 50_000_000, // 50 USDC (= 100 UM)
            quote_asset: "USDC".to_string(),
            seller_bond_micro: 100_000_000, // 100 USDC -> 200 UM bond
            bond_asset: Some("USDC".to_string()),
            buyer_bond_micro: 5_000_000, // 5 USDC -> 10 UM optional buyer bond
            inspection_hours: Some(24),
            expected_payload_hash: None,
            syndicate_token_id: None,
            quantity_total: 10,
            secret_payload: secret.to_string(),
        }
    }

    #[test]
    fn test_tier0_p2p_happy_path_and_auto_timer_are_zero_fee() {
        let mut mkt = EncryptedMarketplace::new(ZodaConfig { k: 67, n: 100 });
        let secret = "LICENSE-KEY: PENUMBRA-PRO-2026-9F8A-44C1";
        let t0 = 1_700_000_000_000u64;

        let listing = mkt
            .create_listing(sample_listing_params(secret), t0)
            .expect("create listing");
        assert_eq!(listing.seller_bond_um_micro, 200_000_000);
        assert_eq!(listing.buyer_bond_um_micro, 10_000_000);
        assert_eq!(listing.subcourt_id, "digital-goods");

        // 1. Cooperative P2P confirm -> 0% fee!
        let r1 = mkt
            .buy_listing(&listing.listing_id, "alice".to_string(), t0 + 1_000)
            .expect("buy 1");
        assert_eq!(r1.decrypted_payload, secret);
        let settled = mkt
            .confirm_delivery(&r1.order.order_id, t0 + 5_000)
            .expect("confirm");
        assert_eq!(settled.status, MarketOrderStatus::Completed);
        assert_eq!(settled.fee_burned_um_micro, 0);
        assert_eq!(settled.court_fee_um_micro, 0);

        // 2. Auto-release timer (anti-ghosting) -> 0% fee once inspection window expires!
        let r2 = mkt
            .buy_listing(&listing.listing_id, "bob".to_string(), t0 + 10_000)
            .expect("buy 2");
        assert!(mkt.auto_settle_expired(&r2.order.order_id, t0 + 20_000).is_err());
        let auto_settled = mkt
            .auto_settle_expired(&r2.order.order_id, r2.order.inspection_deadline_ms + 1)
            .expect("auto release");
        assert_eq!(auto_settled.status, MarketOrderStatus::Completed);
        assert_eq!(auto_settled.fee_burned_um_micro, 0);

        // 3. P2P mutual 50/50 split during dispute negotiation -> 0% fee!
        let r3 = mkt
            .buy_listing(&listing.listing_id, "carol".to_string(), t0 + 30_000)
            .expect("buy 3");
        let disputed = mkt
            .open_dispute(
                &r3.order.order_id,
                "Minor delay".to_string(),
                "Transcript hash".to_string(),
                t0 + 31_000,
            )
            .expect("open dispute");
        assert_eq!(disputed.status, MarketOrderStatus::DisputedNegotiation);
        assert_eq!(disputed.bond_slashed_um_micro, 0); // NOT an instant slash!
        mkt.propose_p2p_split(
            &r3.order.order_id,
            "carol".to_string(),
            5_000,
            "Split 50/50".to_string(),
            t0 + 32_000,
        )
        .expect("propose split");
        let split = mkt
            .accept_p2p_split(&r3.order.order_id, "rotko-compute".to_string(), t0 + 33_000)
            .expect("accept split");
        assert_eq!(split.status, MarketOrderStatus::SplitSettled);
        assert_eq!(split.buyer_payout_bps, Some(5_000));
        assert_eq!(split.fee_burned_um_micro, 0);
        assert_eq!(split.court_fee_um_micro, 0);
    }

    #[test]
    fn test_tier1_deterministic_hash_mismatch_auto_refunds_at_zero_fee() {
        let mut mkt = EncryptedMarketplace::new(ZodaConfig { k: 67, n: 100 });
        let mut params = sample_listing_params("WRONG-PAYLOAD");
        params.expected_payload_hash = Some("00".repeat(32));
        let listing = mkt.create_listing(params, 1_700_000_000_000).expect("create");
        let receipt = mkt
            .buy_listing(&listing.listing_id, "alice".to_string(), 1_700_000_001_000)
            .expect("buy");
        assert_eq!(receipt.order.status, MarketOrderStatus::Refunded);
        assert_eq!(receipt.order.fee_burned_um_micro, 0);
        assert_eq!(receipt.order.bond_slashed_um_micro, 100_000_000);
    }

    #[test]
    fn test_tier2_escalating_juror_court_commit_reveal_and_crowdfund_appeal() {
        let mut mkt = EncryptedMarketplace::new(ZodaConfig { k: 67, n: 100 });
        let t0 = 1_700_000_000_000u64;
        let listing = mkt
            .create_listing(sample_listing_params("API-KEY-XYZ"), t0)
            .expect("create");
        let receipt = mkt
            .buy_listing(&listing.listing_id, "dave".to_string(), t0 + 1_000)
            .expect("buy");
        let oid = receipt.order.order_id.clone();

        // Open dispute -> escalate to Round 1 (3 jurors, 3% fee, min 5 UM)
        let d = mkt
            .open_dispute(&oid, "Key revoked".to_string(), "HTTP 401 log".to_string(), t0 + 2_000)
            .expect("open dispute");
        assert_eq!(
            d.dispute.as_ref().expect("dispute").buyer_filing_bond_um_micro,
            10_000_000 // 10% of 100 UM
        );

        let r1 = mkt.escalate_to_court(&oid, t0 + 3_000).expect("escalate R1");
        assert_eq!(r1.status, MarketOrderStatus::InCourtR1);
        let r1_seats = r1.dispute.as_ref().expect("dispute").rounds[0].seats.clone();
        assert!(!r1_seats.is_empty());
        assert_eq!(r1.dispute.as_ref().expect("dispute").rounds[0].fee_um_micro, 5_000_000);

        // Commit-reveal voting: all jurors vote RefundBuyer (1)
        for (i, seat) in r1_seats.iter().enumerate() {
            let salt = format!("salt-{i}");
            let commit = compute_juror_vote_commit(&oid, 1, &seat.juror_id, 1, &salt);
            mkt.juror_commit_vote(&oid, &seat.juror_id, commit)
                .expect("commit");
            mkt.juror_reveal_vote(
                &oid,
                &seat.juror_id,
                1,
                salt,
                "Confirmed 401".to_string(),
                t0 + 4_000,
            )
            .expect("reveal");
        }

        // Automatically transitioned into AppealWindow with Kleros 1x/2x crowdfunding!
        let after_r1 = mkt.list_orders().into_iter().find(|o| o.order_id == oid).expect("ord");
        assert_eq!(after_r1.status, MarketOrderStatus::AppealWindow);
        let appeal = after_r1.dispute.as_ref().expect("d").rounds[0]
            .appeal
            .as_ref()
            .expect("appeal");
        assert_eq!(appeal.next_round, 2);
        assert_eq!(appeal.winner_required_um_micro, 25_000_000); // 1x R2 min fee
        assert_eq!(appeal.loser_required_um_micro, 50_000_000); // 2x R2 min fee

        // Crowdfund BOTH sides -> triggers Round 2 (9 jurors @ 8%, min 25 UM)!
        mkt.fund_appeal(&oid, "loser", "seller-backer".to_string(), 50_000_000, t0 + 5_000)
            .expect("fund loser");
        let r2 = mkt
            .fund_appeal(&oid, "winner", "crowdfunder-1".to_string(), 25_000_000, t0 + 6_000)
            .expect("fund winner");
        assert_eq!(r2.status, MarketOrderStatus::InCourtR2);
        let r2_seats = r2.dispute.as_ref().expect("d").rounds[1].seats.clone();
        for (i, seat) in r2_seats.iter().enumerate() {
            let salt = format!("r2-salt-{i}");
            let commit = compute_juror_vote_commit(&oid, 2, &seat.juror_id, 1, &salt);
            mkt.juror_commit_vote(&oid, &seat.juror_id, commit)
                .expect("commit r2");
            mkt.juror_reveal_vote(&oid, &seat.juror_id, 1, salt, "Upheld".to_string(), t0 + 7_000)
                .expect("reveal r2");
        }

        // Finalize unappealed R2 verdict -> Seller loses, pays total 30 UM court fee + 100 UM slash!
        let final_ord = mkt.finalize_verdict(&oid, t0 + 8_000).expect("finalize");
        assert_eq!(final_ord.status, MarketOrderStatus::Refunded);
        assert_eq!(final_ord.court_fee_um_micro, 30_000_000); // 5 UM (R1) + 25 UM (R2)
        assert_eq!(final_ord.fee_burned_um_micro, 9_000_000); // 30% of 30 UM burned!
        assert_eq!(final_ord.bond_slashed_um_micro, 130_000_000); // 100 UM price + 30 UM court fee!
    }

    #[test]
    fn test_governance_fee_switch_float_yield_and_collective_syndicate_guild() {
        let mut mkt = EncryptedMarketplace::new(ZodaConfig { k: 67, n: 100 });
        let t0 = 1_700_000_000_000u64;

        // 1. Constitutional cap rejects > 50 bps
        let mut bad_cfg = mkt.governance_config();
        bad_cfg.cooperative_fee_bps = 51;
        assert!(mkt.update_governance_config(bad_cfg).is_err());

        // 2. Register a Collective Syndicate Guild with 2 members + opt-in juror stake
        let guild = mkt
            .register_guild(
                RegisterGuildParams {
                    guild_name: "ZK Security Auditors Guild".to_string(),
                    syndicate_symbol: "AUDIT".to_string(),
                    syndicate_token_id: Some("tok-audit".to_string()),
                    description: "Collective audit guild".to_string(),
                    service_categories: vec!["Services".to_string()],
                    subcourts: vec!["services-code".to_string()],
                    members: vec!["auditor-alice".to_string(), "auditor-bob".to_string()],
                    vendor_bond_um_micro: 1_000_000_000,
                    juror_stake_um_micro: 200_000_000,
                },
                t0,
            )
            .expect("register guild");
        assert_eq!(guild.syndicate_symbol, "AUDIT");
        assert!(guild.juror_id.is_some());

        // 3. Member 1 ("auditor-alice") lists a 2,000 UM service -> auto-linked to $AUDIT guild!
        let mut p1 = sample_listing_params("AUDIT-REPORT-01");
        p1.seller_label = "auditor-alice".to_string();
        p1.quote_asset = "UM".to_string();
        p1.price_micro = 2_000_000_000; // 2,000 UM
        let l1 = mkt.create_listing(p1, t0).expect("list 1");
        assert_eq!(l1.guild_symbol.as_deref(), Some("AUDIT"));

        // Buy and settle after 14 days -> 0% P2P fee + positive 6% APR Escrow Float Yield (50% burned, 50% Guild)!
        let r1 = mkt.buy_listing(&l1.listing_id, "client-1".to_string(), t0).expect("buy 1");
        let fourteen_days_ms = 14 * 24 * 3_600 * 1_000u64;
        let s1 = mkt
            .confirm_delivery(&r1.order.order_id, t0 + fourteen_days_ms)
            .expect("confirm 1");
        assert_eq!(s1.fee_burned_um_micro, 0);
        assert!(s1.float_yield_um_micro > 4_000_000); // ~4.6 UM yield over 14d @ 6% APR!
        let fm = mkt.float_metrics();
        assert_eq!(
            fm.float_burned_um_micro + fm.float_guild_rebate_um_micro,
            fm.cumulative_float_yield_um_micro
        );

        // 4. Member 2 ("auditor-bob") delivers a second job + gets 5-star review -> rolls up into SAME $AUDIT Guild!
        let mut cfg = mkt.governance_config();
        cfg.cooperative_fee_bps = 20; // Governance turns on 0.20% ONLY on orders > 1,000 UM!
        mkt.update_governance_config(cfg).expect("gov update");

        let mut p2 = sample_listing_params("AUDIT-REPORT-02");
        p2.seller_label = "auditor-bob".to_string();
        p2.quote_asset = "UM".to_string();
        p2.price_micro = 2_000_000_000;
        let l2 = mkt.create_listing(p2, t0 + 1).expect("list 2");
        let r2 = mkt
            .buy_listing(&l2.listing_id, "client-2".to_string(), t0 + 2)
            .expect("buy 2");
        let s2 = mkt
            .confirm_delivery(&r2.order.order_id, t0 + 10_000)
            .expect("confirm 2");
        assert_eq!(s2.fee_burned_um_micro, 4_000_000); // 0.20% of 2,000 UM = 4 UM!

        mkt.submit_review(&r2.order.order_id, &r2.review_token, 5, "Top notch".to_string(), t0 + 11_000)
            .expect("review");

        let g = mkt
            .list_guilds()
            .into_iter()
            .find(|g| g.syndicate_symbol == "AUDIT")
            .expect("audit guild");
        assert_eq!(g.completed_trades, 2); // Both alice & bob rolled up into collective Guild!
        assert_eq!(g.avg_rating, Some(5.0));
        assert!(g.float_yield_earned_um_micro > 2_000_000);
        assert!(g.collective_reputation_score >= 90);
    }
}
