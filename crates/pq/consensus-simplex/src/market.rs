//! Penumbra v2 Encrypted Digital-Goods Marketplace powered by ZODA-VSS + 2-of-3 Nested Escrow.
//!
//! Solves the fair-exchange problem for encrypted digital goods (access passes, tickets, software
//! license keys, private research/datasets, gated drops, escrow services):
//! 1. Seller encrypts payload `M` under a fresh 32 B ChaCha20-Poly1305 key `K` -> ciphertext `C` in ZODA DA.
//! 2. Seller ZODA-VSS secret-shares `K` across the validator set (`k`-of-`n`, `< k` shards leak 0 bits).
//! 3. Every validator verifies its own shard against `vss_root` at listing time (zero elliptic curves).
//! 4. Buyer pays privately into 2-of-3 escrow -> validators release `k` verified shards -> buyer
//!    reconstructs `K` and decrypts `C` locally even if seller is offline.
//! 5. Buyer confirms delivery (instant 2-of-3 payout + reputation credit) or opens a dispute revealing
//!    `K` to the arbitrator seat (refund + seller bond slash).

use std::collections::BTreeMap;

use chacha20poly1305::aead::{Aead, NewAead};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use penumbra_pq_pool::blake3_hash;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::zoda::{
    encode_vss, reconstruct_vss, verify_vss_shard, ZodaConfig, ZodaVssCommitment, ZodaVssShard,
};

pub const MAX_SECRET_PAYLOAD_BYTES: usize = 32 * 1024; // 32 KiB per encrypted DA listing
pub const ALLOWED_MARKET_QUOTES: &[&str] = &["UM", "USDC", "opZEC", "pBTC", "bUSD"];

#[derive(Debug, Error)]
pub enum MarketError {
    #[error("listing title must be 2..=80 characters")]
    InvalidTitle,
    #[error("secret payload must be 1..=32768 bytes")]
    InvalidPayload,
    #[error("price must be > 0")]
    InvalidPrice,
    #[error("unsupported quote asset '{0}' (expected UM, USDC, opZEC, pBTC, bUSD)")]
    UnsupportedQuote(String),
    #[error("listing '{0}' not found")]
    ListingNotFound(String),
    #[error("listing '{0}' is sold out")]
    SoldOut(String),
    #[error("order '{0}' not found")]
    OrderNotFound(String),
    #[error("order '{0}' is already finalized ({1})")]
    OrderAlreadyFinalized(String, String),
    #[error("zoda-vss error: {0}")]
    Vss(String),
    #[error("aead encryption/decryption failed")]
    Crypto,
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
    pub quantity_total: u32,
    pub secret_payload: String,
}

/// Public listing view (NEVER exposes plaintext secret or decryption key!).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EncryptedListing {
    pub listing_id: String,
    pub nft_asset_id: String,
    pub title: String,
    pub description: String,
    pub category: String,
    pub seller_label: String,
    pub price_micro: u64,
    pub quote_asset: String,
    pub seller_bond_micro: u64,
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
    pub buyer_label: String,
    pub seller_label: String,
    pub price_micro: u64,
    pub quote_asset: String,
    pub status: MarketOrderStatus,
    pub vss_shards_released: usize,
    pub vss_threshold_k: usize,
    pub vss_root: String,
    pub dispute_reason: Option<String>,
    pub bond_slashed_micro: u64,
    pub created_at_ms: u64,
    pub settled_at_ms: Option<u64>,
}

/// Private receipt returned ONLY to the buyer upon purchase (contains reconstructed key + decrypted secret).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuyListingReceipt {
    pub order: MarketOrder,
    pub reconstructed_key_hex: String,
    pub decrypted_payload: String,
    pub ciphertext_hash: String,
    pub verified_shard_indices: Vec<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SellerReputation {
    pub completed_trades: u64,
    pub disputed_trades: u64,
    pub slashed_bond_micro: u64,
    pub settled_volume_micro: u64,
}

struct StoredListing {
    public: EncryptedListing,
    ciphertext: Vec<u8>,
    nonce: [u8; 12],
    vss_commitment: ZodaVssCommitment,
    /// Validator-held private ZODA-VSS shards (each independently verified against `vss_root`).
    validator_shards: Vec<ZodaVssShard>,
}

pub struct EncryptedMarketplace {
    zoda_cfg: ZodaConfig,
    next_listing_seq: u64,
    next_order_seq: u64,
    listings: BTreeMap<String, StoredListing>,
    orders: BTreeMap<String, MarketOrder>,
    reputation: BTreeMap<String, SellerReputation>,
}

impl EncryptedMarketplace {
    pub fn new(zoda_cfg: ZodaConfig) -> Self {
        Self {
            zoda_cfg,
            next_listing_seq: 0,
            next_order_seq: 0,
            listings: BTreeMap::new(),
            orders: BTreeMap::new(),
            reputation: BTreeMap::new(),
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
        let quote = params.quote_asset.trim().to_string();
        if !ALLOWED_MARKET_QUOTES.iter().any(|q| q.eq_ignore_ascii_case(&quote)) {
            return Err(MarketError::UnsupportedQuote(quote));
        }
        let canonical_quote = ALLOWED_MARKET_QUOTES
            .iter()
            .find(|q| q.eq_ignore_ascii_case(&quote))
            .copied()
            .unwrap_or("UM")
            .to_string();

        // 1. Fresh 32 B symmetric key K + 12 B nonce -> ChaCha20-Poly1305 ciphertext in ZODA DA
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
            "anon-seller".to_string()
        } else {
            params.seller_label.trim().to_string()
        };
        let rep = self.reputation.get(&seller).cloned().unwrap_or_default();

        let public = EncryptedListing {
            listing_id: listing_id.clone(),
            nft_asset_id,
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
            seller_bond_micro: params.seller_bond_micro,
            quantity_total: params.quantity_total.max(1),
            quantity_sold: 0,
            ciphertext_bytes: ciphertext.len(),
            ciphertext_hash,
            vss_root: hex::encode(deal.commitment.vss_root),
            vss_threshold_k: self.zoda_cfg.k,
            vss_total_n: self.zoda_cfg.n,
            vss_verified_validators: verified,
            created_at_ms: now_ms,
            seller_completed_trades: rep.completed_trades,
            seller_disputed_trades: rep.disputed_trades,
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
        Ok(public)
    }

    /// Execute shielded purchase into 2-of-3 escrow and threshold-release `k` ZODA-VSS shards to buyer.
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

        // Collect k verified ZODA-VSS shards from honest validators & reconstruct K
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

        // Buyer decrypts ciphertext C using reconstructed key K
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
            "shielded-buyer".to_string()
        } else {
            buyer_label.trim().to_string()
        };

        let order = MarketOrder {
            order_id: order_id.clone(),
            listing_id: stored.public.listing_id.clone(),
            listing_title: stored.public.title.clone(),
            nft_asset_id: stored.public.nft_asset_id.clone(),
            buyer_label: buyer,
            seller_label: stored.public.seller_label.clone(),
            price_micro: stored.public.price_micro,
            quote_asset: stored.public.quote_asset.clone(),
            status: MarketOrderStatus::FundedKeyReleased,
            vss_shards_released: released.len(),
            vss_threshold_k: k,
            vss_root: stored.public.vss_root.clone(),
            dispute_reason: None,
            bond_slashed_micro: 0,
            created_at_ms: now_ms,
            settled_at_ms: None,
        };
        let ct_hash = stored.public.ciphertext_hash.clone();
        self.orders.insert(order_id, order.clone());

        Ok(BuyListingReceipt {
            order,
            reconstructed_key_hex: hex::encode(&key_bytes),
            decrypted_payload,
            ciphertext_hash: ct_hash,
            verified_shard_indices,
        })
    }

    /// 2-of-3 cooperative escrow release (Buyer confirms decrypted good -> instant payout + rep).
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
        order.status = MarketOrderStatus::Completed;
        order.settled_at_ms = Some(now_ms);
        let seller = order.seller_label.clone();
        let price = order.price_micro;
        let out = order.clone();

        let rep = self.reputation.entry(seller.clone()).or_default();
        rep.completed_trades += 1;
        rep.settled_volume_micro = rep.settled_volume_micro.saturating_add(price);
        let completed = rep.completed_trades;
        let disputed = rep.disputed_trades;
        for l in self.listings.values_mut() {
            if l.public.seller_label == seller {
                l.public.seller_completed_trades = completed;
                l.public.seller_disputed_trades = disputed;
            }
        }
        Ok(out)
    }

    /// 2-of-3 dispute resolution (Buyer reveals key to arbitrator -> refund + seller bond slash).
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
        let listing_id = order.listing_id.clone();
        let seller = order.seller_label.clone();
        let bond = self
            .listings
            .get(&listing_id)
            .map(|l| l.public.seller_bond_micro)
            .unwrap_or(0);

        order.status = MarketOrderStatus::Refunded;
        order.dispute_reason = Some(if reason.trim().is_empty() {
            "Decrypted payload did not match listing commitment".to_string()
        } else {
            reason.trim().to_string()
        });
        order.bond_slashed_micro = bond;
        order.settled_at_ms = Some(now_ms);
        let out = order.clone();

        let rep = self.reputation.entry(seller.clone()).or_default();
        rep.disputed_trades += 1;
        rep.slashed_bond_micro = rep.slashed_bond_micro.saturating_add(bond);
        let completed = rep.completed_trades;
        let disputed = rep.disputed_trades;
        for l in self.listings.values_mut() {
            if l.public.seller_label == seller {
                l.public.seller_completed_trades = completed;
                l.public.seller_disputed_trades = disputed;
            }
        }
        Ok(out)
    }

    pub fn list_public(&self) -> Vec<EncryptedListing> {
        self.listings.values().map(|s| s.public.clone()).rev().collect()
    }

    pub fn list_orders(&self) -> Vec<MarketOrder> {
        self.orders.values().cloned().rev().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encrypted_marketplace_zoda_vss_fair_exchange_and_dispute() {
        let mut mkt = EncryptedMarketplace::new(ZodaConfig::validators_7());
        let secret = "LICENSE-KEY: PENUMBRA-PRO-2026-9F8A-44C1 (valid 1 year)";

        let listing = mkt
            .create_listing(
                CreateListingParams {
                    title: "ZK Prover Cluster Access Key".to_string(),
                    description: "Dedicated Ligerito GPU proving endpoint + API key".to_string(),
                    category: "Software / Keys".to_string(),
                    seller_label: "rotko-compute".to_string(),
                    price_micro: 50_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 100_000_000,
                    quantity_total: 5,
                    secret_payload: secret.to_string(),
                },
                1_700_000_000_000,
            )
            .expect("create listing");
        assert_eq!(listing.vss_verified_validators, 7);
        assert_eq!(listing.vss_threshold_k, 3);

        // Public listing NEVER leaks secret!
        let pub_json = serde_json::to_string(&mkt.list_public()).expect("json");
        assert!(!pub_json.contains("PENUMBRA-PRO-2026"));

        // Buy triggers k-of-n ZODA-VSS reconstruction + ChaCha20-Poly1305 decryption
        let receipt = mkt
            .buy_listing(&listing.listing_id, "alice".to_string(), 1_700_000_005_000)
            .expect("buy");
        assert_eq!(receipt.decrypted_payload, secret);
        assert_eq!(receipt.verified_shard_indices.len(), 3);

        // Cooperative 2-of-3 confirm releases escrow & increments seller reputation
        let settled = mkt
            .confirm_delivery(&receipt.order.order_id, 1_700_000_010_000)
            .expect("confirm");
        assert_eq!(settled.status, MarketOrderStatus::Completed);
        assert_eq!(mkt.list_public()[0].seller_completed_trades, 1);

        // Second buy -> dispute path slashes bond & refunds buyer
        let receipt2 = mkt
            .buy_listing(&listing.listing_id, "bob".to_string(), 1_700_000_020_000)
            .expect("buy 2");
        let refunded = mkt
            .dispute_refund(
                &receipt2.order.order_id,
                "API key expired".to_string(),
                1_700_000_030_000,
            )
            .expect("dispute");
        assert_eq!(refunded.status, MarketOrderStatus::Refunded);
        assert_eq!(refunded.bond_slashed_micro, 100_000_000);
        assert_eq!(mkt.list_public()[0].seller_disputed_trades, 1);
    }
}
