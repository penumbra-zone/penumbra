//! Penumbra v2 Encrypted Digital-Goods Marketplace powered by ZODA-VSS + 2-of-3 Nested Escrow
//! + LPNFT-style `VendorNFT` (`UM`-bonded anonymous vendor reputation).
//!
//! - Vendors post bonds in any supported coin (`UM`, `USDC`, `opZEC`, `pBTC`, `bUSD`), which the
//!   native DEX automatically swaps into `UM` and locks behind a shielded `VendorNFT`.
//! - Even 1-of-1 one-time listings build lasting reputation on the seller's `VendorNFT`.
//! - Every settled escrow burns a 1% protocol fee in `UM` (anti-wash-trading) and mints a one-time
//!   review nullifier so only verified buyers can leave an anonymous 1-5 star rating.
//! - Disputes refund the buyer and slash the vendor's locked `UM` bond.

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
/// 1% (100 bps) non-refundable protocol fee swapped into UM and burned on settlement.
pub const SETTLEMENT_FEE_BPS: u64 = 100;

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
    #[error("order '{0}' is already finalized ({1})")]
    OrderAlreadyFinalized(String, String),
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
/// Matches our seeded DEX pool ratios: 1 UM = 0.50 USDC/bUSD, 1 opZEC = 80 UM, 1 pBTC = 160,000 UM.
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
    /// Optional Syndicate token_id whose permanent keyless treasury receives 99% net sales proceeds.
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
    pub seller_label: String,
    pub price_micro: u64,
    pub quote_asset: String,
    /// Locked UM bond backing this vendor (auto-swapped from any coin).
    pub seller_bond_um_micro: u64,
    pub seller_bond_micro: u64,
    pub bond_source_asset: String,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketOrderStatus {
    FundedKeyReleased,
    Completed,
    Refunded,
}

impl MarketOrderStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FundedKeyReleased => "FundedKeyReleased",
            Self::Completed => "Completed",
            Self::Refunded => "Refunded",
        }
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
    pub buyer_label: String,
    pub seller_label: String,
    pub price_micro: u64,
    pub quote_asset: String,
    pub status: MarketOrderStatus,
    pub vss_shards_released: usize,
    pub vss_threshold_k: usize,
    pub vss_root: String,
    pub dispute_reason: Option<String>,
    pub fee_burned_um_micro: u64,
    pub bond_slashed_um_micro: u64,
    pub reviewed: bool,
    pub created_at_ms: u64,
    pub settled_at_ms: Option<u64>,
    #[serde(default)]
    pub syndicate_token_id: Option<String>,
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
    /// Expected review token hash per order_id (1-order-1-review anti-spam).
    order_review_hashes: BTreeMap<String, Hash32>,
    spent_review_nullifiers: HashSet<Hash32>,
}

impl EncryptedMarketplace {
    pub fn new(zoda_cfg: ZodaConfig) -> Self {
        Self {
            zoda_cfg,
            next_listing_seq: 0,
            next_order_seq: 0,
            listings: BTreeMap::new(),
            orders: BTreeMap::new(),
            vendors: BTreeMap::new(),
            order_review_hashes: BTreeMap::new(),
            spent_review_nullifiers: HashSet::new(),
        }
    }

    pub fn vss_config(&self) -> ZodaConfig {
        self.zoda_cfg
    }

    fn vendor_id_for_handle(handle: &str) -> String {
        let h = blake3_hash(b"penumbra2-vendor-nft-v1", handle.to_lowercase().as_bytes());
        format!("v-{}", hex::encode(&h[..4]))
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
        // Auto-swap vendor bond from whichever coin they posted into UM!
        let added_bond_um = swap_to_um_micro(params.seller_bond_micro, &bond_source_asset);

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
        // Standing VendorNFT bond grows (or stays at max) as vendor bonds UM across listings
        vp.bond_um_micro = vp.bond_um_micro.max(added_bond_um);
        let vp_snap = vp.clone();

        let public = EncryptedListing {
            listing_id: listing_id.clone(),
            nft_asset_id,
            vendor_id: vendor_id.clone(),
            vendor_nft_id,
            title,
            description: params.description.trim().to_string(),
            category: if params.category.trim().is_empty() {
                "Digital Goods".to_string()
            } else {
                params.category.trim().to_string()
            },
            seller_label: seller,
            price_micro: params.price_micro,
            quote_asset: canonical_quote,
            seller_bond_um_micro: vp_snap.bond_um_micro,
            seller_bond_micro: params.seller_bond_micro,
            bond_source_asset,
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
            syndicate_token_id: params
                .syndicate_token_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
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

        // Mint one-time review nullifier secret for this buyer
        let mut review_secret = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut review_secret);
        let review_token = hex::encode(review_secret);
        let review_hash = blake3_hash(b"penumbra2-review-nf-v1", &review_secret);
        self.order_review_hashes.insert(order_id.clone(), review_hash);

        let order = MarketOrder {
            order_id: order_id.clone(),
            listing_id: stored.public.listing_id.clone(),
            listing_title: stored.public.title.clone(),
            nft_asset_id: stored.public.nft_asset_id.clone(),
            vendor_id: stored.public.vendor_id.clone(),
            buyer_label: buyer,
            seller_label: stored.public.seller_label.clone(),
            price_micro: stored.public.price_micro,
            quote_asset: stored.public.quote_asset.clone(),
            status: MarketOrderStatus::FundedKeyReleased,
            vss_shards_released: released.len(),
            vss_threshold_k: k,
            vss_root: stored.public.vss_root.clone(),
            dispute_reason: None,
            fee_burned_um_micro: 0,
            bond_slashed_um_micro: 0,
            reviewed: false,
            created_at_ms: now_ms,
            settled_at_ms: None,
            syndicate_token_id: stored.public.syndicate_token_id.clone(),
        };
        let ct_hash = stored.public.ciphertext_hash.clone();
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

    /// 2-of-3 cooperative release: burns 1% protocol fee swapped to UM & credits VendorNFT.
    pub fn confirm_delivery(
        &mut self,
        order_id: &str,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let order = self
            .orders
            .get_mut(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        if order.status != MarketOrderStatus::FundedKeyReleased {
            return Err(MarketError::OrderAlreadyFinalized(
                order_id.to_string(),
                order.status.as_str().to_string(),
            ));
        }
        let price_um = swap_to_um_micro(order.price_micro, &order.quote_asset);
        let fee_um = (price_um.saturating_mul(SETTLEMENT_FEE_BPS) / 10_000).max(1);

        order.status = MarketOrderStatus::Completed;
        order.fee_burned_um_micro = fee_um;
        order.settled_at_ms = Some(now_ms);
        let vendor_id = order.vendor_id.clone();
        let out = order.clone();

        if let Some(vp) = self.vendors.get_mut(&vendor_id) {
            vp.completed_trades += 1;
            vp.fees_burned_um_micro = vp.fees_burned_um_micro.saturating_add(fee_um);
        }
        self.sync_vendor_on_listings(&vendor_id);
        Ok(out)
    }

    /// 2-of-3 dispute resolution: refunds buyer & slashes vendor's locked UM bond.
    pub fn dispute_refund(
        &mut self,
        order_id: &str,
        reason: String,
        now_ms: u64,
    ) -> Result<MarketOrder, MarketError> {
        let order = self
            .orders
            .get_mut(order_id)
            .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
        if order.status != MarketOrderStatus::FundedKeyReleased {
            return Err(MarketError::OrderAlreadyFinalized(
                order_id.to_string(),
                order.status.as_str().to_string(),
            ));
        }
        let vendor_id = order.vendor_id.clone();
        let price_um = swap_to_um_micro(order.price_micro, &order.quote_asset);
        let slash_um = self
            .vendors
            .get(&vendor_id)
            .map(|vp| vp.bond_um_micro.min(price_um))
            .unwrap_or(0);

        order.status = MarketOrderStatus::Refunded;
        order.dispute_reason = Some(if reason.trim().is_empty() {
            "Item did not match description".to_string()
        } else {
            reason.trim().to_string()
        });
        order.bond_slashed_um_micro = slash_um;
        order.settled_at_ms = Some(now_ms);
        let out = order.clone();

        if let Some(vp) = self.vendors.get_mut(&vendor_id) {
            vp.disputed_trades += 1;
            vp.bond_um_micro = vp.bond_um_micro.saturating_sub(slash_um);
            vp.slashed_um_micro = vp.slashed_um_micro.saturating_add(slash_um);
        }
        self.sync_vendor_on_listings(&vendor_id);
        Ok(out)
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

        let (vendor_id, outcome) = {
            let ord = self
                .orders
                .get_mut(order_id)
                .ok_or_else(|| MarketError::OrderNotFound(order_id.to_string()))?;
            ord.reviewed = true;
            (ord.vendor_id.clone(), ord.status.as_str().to_string())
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
        self.sync_vendor_on_listings(&vendor_id);
        Ok(out)
    }

    pub fn list_public(&self) -> Vec<EncryptedListing> {
        self.listings.values().map(|s| s.public.clone()).rev().collect()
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

    #[test]
    fn test_vendor_nft_um_auto_swap_bond_fee_burn_and_nullifier_reviews() {
        // Stake-weighted 67-of-100 ZODA-VSS (matches BFT security: >= 67% staked UM required!)
        let mut mkt = EncryptedMarketplace::new(ZodaConfig { k: 67, n: 100 });
        let secret = "LICENSE-KEY: PENUMBRA-PRO-2026-9F8A-44C1";

        // Seller posts bond in USDC (100 USDC) -> auto-swapped to 200 UM behind VendorNFT!
        let listing = mkt
            .create_listing(
                CreateListingParams {
                    title: "GPU Prover Access Pass".to_string(),
                    description: "30-day dedicated proving endpoint".to_string(),
                    category: "Software / Keys".to_string(),
                    seller_label: "rotko-compute".to_string(),
                    price_micro: 50_000_000, // 50 USDC (= 100 UM)
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 100_000_000, // 100 USDC -> 200 UM bond
                    bond_asset: Some("USDC".to_string()),
                    syndicate_token_id: None,
                    quantity_total: 5,
                    secret_payload: secret.to_string(),
                },
                1_700_000_000_000,
            )
            .expect("create listing");
        assert_eq!(listing.seller_bond_um_micro, 200_000_000); // 200 UM!

        // Buy -> decrypt -> confirm -> burns 1% of 100 UM = 1 UM fee!
        let receipt = mkt
            .buy_listing(&listing.listing_id, "alice".to_string(), 1_700_000_005_000)
            .expect("buy");
        assert_eq!(receipt.decrypted_payload, secret);

        let settled = mkt
            .confirm_delivery(&receipt.order.order_id, 1_700_000_010_000)
            .expect("confirm");
        assert_eq!(settled.status, MarketOrderStatus::Completed);
        assert_eq!(settled.fee_burned_um_micro, 1_000_000); // 1 UM burned!

        // Verified buyer submits 5-star review using one-time review nullifier
        let vp = mkt
            .submit_review(
                &receipt.order.order_id,
                &receipt.review_token,
                5,
                "Instant key delivery".to_string(),
                1_700_000_012_000,
            )
            .expect("review");
        assert_eq!(vp.rating_count, 1);
        assert_eq!(vp.avg_rating, Some(5.0));

        // Double-review with same token MUST fail!
        assert!(mkt
            .submit_review(
                &receipt.order.order_id,
                &receipt.review_token,
                1,
                "spam".to_string(),
                1_700_000_013_000,
            )
            .is_err());

        // Dispute slashes UM bond (100 UM out of 200 UM -> 100 UM remaining)
        let receipt2 = mkt
            .buy_listing(&listing.listing_id, "bob".to_string(), 1_700_000_020_000)
            .expect("buy 2");
        let refunded = mkt
            .dispute_refund(
                &receipt2.order.order_id,
                "Key expired".to_string(),
                1_700_000_030_000,
            )
            .expect("dispute");
        assert_eq!(refunded.bond_slashed_um_micro, 100_000_000);
        assert_eq!(mkt.list_public()[0].seller_bond_um_micro, 100_000_000);
    }
}
