//! Compute credits: tokenized AI tokens on penumbra-2.
//!
//! A provider registers by bonding UM and receives a provider NFT. Holding that NFT is the
//! provider's authority: every provider action spends the current NFT (`seq`) and mints the next
//! one (`seq + 1`), so the transaction's ordinary spend authorization proves ownership.
//!
//! Each SKU is (provider, open-source model, price). Its credit asset `compute_<sku>` is fungible:
//! one credit buys `ai_tokens_per_credit` tokens of that model from that provider.
//!
//! - **Fully backed, no speculation.** Credits mint on demand at the SKU's fixed UM price; the UM
//!   stays in the pool. Any holder can refund credits for the same UM at any time, so the market
//!   price is pinned to the mint price from both sides. Repricing = a new SKU (a new asset).
//! - **Printed at the pace they can be consumed.** Outstanding credits of a SKU never exceed
//!   `capacity_per_epoch * BACKLOG_EPOCHS`; consumption burns credits and frees room to mint.
//! - **Consumption via hash-chain (PayWord) channels.** The buyer locks credits behind
//!   `root = H^n(seed)` and reveals `H^(n-k)(seed)` off-chain after each served unit. The provider
//!   settles once with the deepest preimage and is paid `k * price` from the backing; the buyer
//!   closes the channel for the rest (or for everything if the provider did not settle before
//!   expiry). Each side risks at most one unit. Hash-only: post-quantum, no signatures.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::keys::{asset_id_from_denom, blake3_hash};
use crate::{AssetId, Hash32};

/// Outstanding credits of a SKU are capped at this many epochs of its declared capacity.
pub const BACKLOG_EPOCHS: u64 = 4;
/// Minimum provider bond (1,000 UM in base units).
pub const MIN_PROVIDER_BOND_UM: u64 = 1_000 * 1_000_000;
/// Blocks a provider's bond stays locked after exit (~7 days at 2 s slots).
pub const PROVIDER_EXIT_DELAY_BLOCKS: u64 = 302_400;
/// UM burned to publish a model (10 UM).
pub const MODEL_PUBLISH_FEE_UM: u64 = 10 * 1_000_000;
/// Longest hash chain (credits) a channel may lock; bounds settlement verification work.
pub const MAX_CHANNEL_CREDITS: u64 = 100_000;

const CHAIN_DOMAIN: &[u8] = b"penumbra2-compute-payword-v1";

pub fn provider_id_from_nonce(nonce: &[u8; 32]) -> Hash32 {
    blake3_hash(b"penumbra2-compute-provider-id", nonce)
}

/// Asset id of a provider's authority NFT at sequence `seq`.
pub fn provider_nft_asset_id(provider_id: &Hash32, seq: u64) -> AssetId {
    asset_id_from_denom(&format!("computeprovider_{}_{seq}", hex::encode(provider_id)))
}

/// Asset id of the ticket that claims an exited provider's bond.
pub fn provider_exit_ticket_asset_id(provider_id: &Hash32) -> AssetId {
    asset_id_from_denom(&format!("computeproviderexit_{}", hex::encode(provider_id)))
}

pub fn sku_id(provider_id: &Hash32, nonce: &[u8; 32]) -> Hash32 {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(provider_id);
    buf.extend_from_slice(nonce);
    blake3_hash(b"penumbra2-compute-sku-id", &buf)
}

/// Raw denom of a SKU's credit asset.
pub fn credit_denom(sku_id: &Hash32) -> String {
    format!("compute_{}", hex::encode(sku_id))
}

pub fn credit_asset_id(sku_id: &Hash32) -> AssetId {
    asset_id_from_denom(&credit_denom(sku_id))
}

pub fn channel_id_from_nonce(nonce: &[u8; 32]) -> Hash32 {
    blake3_hash(b"penumbra2-compute-channel-id", nonce)
}

pub fn channel_nft_asset_id(channel_id: &Hash32) -> AssetId {
    asset_id_from_denom(&format!("computechannel_{}", hex::encode(channel_id)))
}

/// One PayWord step.
pub fn chain_step(x: &Hash32) -> Hash32 {
    blake3_hash(CHAIN_DOMAIN, x)
}

/// `H^n(x)`.
pub fn chain_hash(x: &Hash32, n: u64) -> Hash32 {
    let mut h = *x;
    for _ in 0..n {
        h = chain_step(&h);
    }
    h
}

/// The buyer's chain for a channel of `credits` units: `chain[i] = H^i(seed)`, root = `chain[credits]`.
/// Paying for `k` units reveals `chain[credits - k]`.
pub fn payword_token(seed: &Hash32, credits: u64, units_paid: u64) -> Hash32 {
    chain_hash(seed, credits - units_paid)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeProvider {
    pub provider_id: Hash32,
    /// Sequence of the provider NFT currently outstanding.
    pub nft_seq: u64,
    pub bond_um: u64,
    pub skus: Vec<Hash32>,
    pub exited: bool,
    /// Where the provider serves requests (OpenAI-compatible, with PayWord headers).
    pub endpoint: Option<String>,
    // ---- objective track record, for clients to weigh as they see fit ----
    pub registered_height: u64,
    /// Units and UM paid to this provider through settled channels.
    pub settled_units: u64,
    pub settled_um: u128,
    pub channels_settled: u64,
    /// Channels that expired without the provider settling them (buyer took everything back).
    pub channels_expired: u64,
    pub exit_height: Option<u64>,
    pub bond_claimed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeSku {
    pub sku_id: Hash32,
    pub provider_id: Hash32,
    /// Content hash of the open-source model (weights manifest) this SKU serves.
    pub model_id: Hash32,
    pub ai_tokens_per_credit: u64,
    /// UM base units per credit.
    pub price_um: u64,
    pub capacity_per_epoch: u64,
    /// Credits in circulation, including credits locked in open channels.
    pub outstanding: u64,
    /// UM held as backing: always `outstanding * price_um`.
    pub backing_um: u128,
}

impl ComputeSku {
    pub fn mint_cap(&self) -> u64 {
        self.capacity_per_epoch.saturating_mul(BACKLOG_EPOCHS)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeChannel {
    pub channel_id: Hash32,
    pub sku_id: Hash32,
    pub credits: u64,
    pub hash_root: Hash32,
    pub expiry_height: u64,
    /// Units the provider settled (`None` until settlement).
    pub settled_units: Option<u64>,
}

/// A model in the hub registry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRecord {
    pub model_id: Hash32,
    pub name: String,
    pub license: String,
    pub format: String,
    pub total_bytes: u64,
    pub parent_model_id: Option<Hash32>,
    pub published_height: u64,
}

fn text_ok(s: &str, max: usize, extra: &str) -> bool {
    !s.is_empty() && s.len() <= max && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// The compute market's consensus state. Kept next to (not inside) the pool's persisted layout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeMarket {
    /// Current block height, set by the block driver before applying a block's transactions.
    pub height: u64,
    pub providers: BTreeMap<Hash32, ComputeProvider>,
    pub skus: BTreeMap<Hash32, ComputeSku>,
    pub channels: BTreeMap<Hash32, ComputeChannel>,
    pub closed_channels: BTreeSet<Hash32>,
    /// Hub registry of open-source models, by model id.
    pub models: BTreeMap<Hash32, ModelRecord>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ComputeError {
    #[error("compute: {0}")]
    Invalid(&'static str),
}

fn bad(msg: &'static str) -> ComputeError {
    ComputeError::Invalid(msg)
}

/// UM amount for `credits` at `price_um`, refusing overflow past u64 (note amounts are u64).
impl ComputeMarket {
    /// Commitment to the whole market (BTree-ordered, so deterministic). `None` while empty, so
    /// chains without compute activity keep their existing pool state root.
    pub fn commitment(&self) -> Option<Hash32> {
        if self.providers.is_empty() && self.channels.is_empty() && self.closed_channels.is_empty() && self.models.is_empty() {
            return None;
        }
        let mut m = self.clone();
        m.height = 0; // the block height is not market state
        Some(blake3_hash(b"penumbra2-compute-market-v1", &postcard::to_allocvec(&m).expect("serializable")))
    }
}

pub fn credits_value_um(credits: u64, price_um: u64) -> Option<u64> {
    credits.checked_mul(price_um)
}

impl ComputeMarket {
    fn provider_authority(&self, provider_id: &Hash32, nft_in: &AssetId, nft_out: &AssetId) -> Result<&ComputeProvider, ComputeError> {
        let p = self.providers.get(provider_id).ok_or(bad("unknown provider"))?;
        if p.exited {
            return Err(bad("provider exited"));
        }
        if *nft_in != provider_nft_asset_id(provider_id, p.nft_seq)
            || *nft_out != provider_nft_asset_id(provider_id, p.nft_seq + 1)
        {
            return Err(bad("provider NFT is not the current one"));
        }
        Ok(p)
    }

    /// Check one compute flow against state (plus earlier flows of the same block, already applied
    /// to `self` by the caller's scratch copy). Does not mutate.
    pub fn check(&self, flow: &crate::ExternalValueFlow, um: &AssetId) -> Result<(), ComputeError> {
        use crate::ExternalValueFlow as F;
        match flow {
            F::ComputeProviderRegister { provider_id, um_asset_id, bond_um, provider_nft_id } => {
                if um_asset_id != um {
                    return Err(bad("bond must be UM"));
                }
                if self.providers.contains_key(provider_id) {
                    return Err(bad("provider id already registered"));
                }
                if *bond_um < MIN_PROVIDER_BOND_UM {
                    return Err(bad("bond below minimum"));
                }
                if *provider_nft_id != provider_nft_asset_id(provider_id, 0) {
                    return Err(bad("provider NFT id mismatch"));
                }
            }
            F::ComputeSkuRegister {
                provider_id,
                provider_nft_in,
                provider_nft_out,
                sku_id,
                model_id,
                credit_asset_id: credit,
                ai_tokens_per_credit,
                price_um,
                capacity_per_epoch,
            } => {
                self.provider_authority(provider_id, provider_nft_in, provider_nft_out)?;
                if self.skus.contains_key(sku_id) {
                    return Err(bad("sku id already registered"));
                }
                if !self.models.contains_key(model_id) {
                    return Err(bad("model is not in the hub registry"));
                }
                if *credit != credit_asset_id(sku_id) {
                    return Err(bad("credit asset id mismatch"));
                }
                if *ai_tokens_per_credit == 0 || *price_um == 0 || *capacity_per_epoch == 0 {
                    return Err(bad("sku terms must be positive"));
                }
                // the whole backlog must be representable as one u64 UM amount
                if credits_value_um(capacity_per_epoch.saturating_mul(BACKLOG_EPOCHS), *price_um).is_none() {
                    return Err(bad("price * capacity overflows"));
                }
            }
            F::ComputeCreditMint { sku_id, um_asset_id, credit_asset_id: credit, credits, um_paid } => {
                let s = self.skus.get(sku_id).ok_or(bad("unknown sku"))?;
                if self.providers.get(&s.provider_id).map_or(true, |p| p.exited) {
                    return Err(bad("provider exited"));
                }
                if um_asset_id != um || *credit != credit_asset_id(sku_id) {
                    return Err(bad("asset mismatch"));
                }
                if *credits == 0 || credits_value_um(*credits, s.price_um) != Some(*um_paid) {
                    return Err(bad("um_paid must equal credits * price"));
                }
                if s.outstanding.checked_add(*credits).map_or(true, |o| o > s.mint_cap()) {
                    return Err(bad("sku capacity backlog full"));
                }
            }
            F::ComputeCreditRefund { sku_id, credit_asset_id: credit, um_asset_id, credits, um_out } => {
                let s = self.skus.get(sku_id).ok_or(bad("unknown sku"))?;
                if um_asset_id != um || *credit != credit_asset_id(sku_id) {
                    return Err(bad("asset mismatch"));
                }
                if *credits == 0 || credits_value_um(*credits, s.price_um) != Some(*um_out) {
                    return Err(bad("um_out must equal credits * price"));
                }
                if *credits > s.outstanding {
                    return Err(bad("refund exceeds outstanding"));
                }
            }
            F::ComputeChannelOpen { channel_id, sku_id, credit_asset_id: credit, credits, expiry_height, channel_nft_id, .. } => {
                if !self.skus.contains_key(sku_id) || *credit != credit_asset_id(sku_id) {
                    return Err(bad("unknown sku or asset mismatch"));
                }
                if self.channels.contains_key(channel_id) || self.closed_channels.contains(channel_id) {
                    return Err(bad("channel id already used"));
                }
                if *channel_nft_id != channel_nft_asset_id(channel_id) {
                    return Err(bad("channel NFT id mismatch"));
                }
                if *credits == 0 || *credits > MAX_CHANNEL_CREDITS {
                    return Err(bad("channel credits out of range"));
                }
                if *expiry_height <= self.height {
                    return Err(bad("channel expiry in the past"));
                }
            }
            F::ComputeChannelSettle {
                channel_id,
                provider_id,
                provider_nft_in,
                provider_nft_out,
                preimage,
                units,
                um_asset_id,
                um_out,
            } => {
                self.provider_authority(provider_id, provider_nft_in, provider_nft_out)?;
                let c = self.channels.get(channel_id).ok_or(bad("unknown channel"))?;
                let s = self.skus.get(&c.sku_id).ok_or(bad("unknown sku"))?;
                if s.provider_id != *provider_id {
                    return Err(bad("channel belongs to another provider"));
                }
                if c.settled_units.is_some() {
                    return Err(bad("channel already settled"));
                }
                if self.height > c.expiry_height {
                    return Err(bad("channel expired"));
                }
                if *units == 0 || *units > c.credits {
                    return Err(bad("units out of range"));
                }
                if chain_hash(preimage, *units) != c.hash_root {
                    return Err(bad("preimage does not pay for these units"));
                }
                if um_asset_id != um || credits_value_um(*units, s.price_um) != Some(*um_out) {
                    return Err(bad("um_out must equal units * price"));
                }
            }
            F::ComputeChannelClose { channel_id, channel_nft_id, credit_asset_id: credit, credits_back } => {
                let c = self.channels.get(channel_id).ok_or(bad("unknown or closed channel"))?;
                if *channel_nft_id != channel_nft_asset_id(channel_id) || *credit != credit_asset_id(&c.sku_id) {
                    return Err(bad("asset mismatch"));
                }
                let back = match c.settled_units {
                    Some(u) => c.credits - u,
                    None if self.height > c.expiry_height => c.credits,
                    None => return Err(bad("channel open: wait for settlement or expiry")),
                };
                if *credits_back != back {
                    return Err(bad("credits_back must equal the unsettled credits"));
                }
            }
            F::ComputeProviderExit { provider_id, provider_nft_in, exit_ticket_id } => {
                let p = self.providers.get(provider_id).ok_or(bad("unknown provider"))?;
                if p.exited || *provider_nft_in != provider_nft_asset_id(provider_id, p.nft_seq) {
                    return Err(bad("provider NFT is not the current one"));
                }
                if *exit_ticket_id != provider_exit_ticket_asset_id(provider_id) {
                    return Err(bad("exit ticket id mismatch"));
                }
                if p.skus.iter().any(|s| self.skus.get(s).map_or(false, |s| s.outstanding > 0)) {
                    return Err(bad("credits still outstanding"));
                }
            }
            F::ComputeProviderClaimBond { provider_id, exit_ticket_id, um_asset_id, bond_um } => {
                let p = self.providers.get(provider_id).ok_or(bad("unknown provider"))?;
                let exit = p.exit_height.ok_or(bad("provider has not exited"))?;
                if p.bond_claimed {
                    return Err(bad("bond already claimed"));
                }
                if self.height < exit.saturating_add(PROVIDER_EXIT_DELAY_BLOCKS) {
                    return Err(bad("bond still locked: exit delay not over"));
                }
                if *exit_ticket_id != provider_exit_ticket_asset_id(provider_id) || um_asset_id != um || *bond_um != p.bond_um {
                    return Err(bad("bond claim mismatch"));
                }
            }
            F::ComputeModelPublish { model_id, name, license, format, total_bytes, parent_model_id, um_asset_id, fee_um } => {
                if self.models.contains_key(model_id) {
                    return Err(bad("model already published"));
                }
                if !text_ok(name, 96, "-_./: ()") || !text_ok(license, 32, "-.+") || !text_ok(format, 16, "-_.") {
                    return Err(bad("name, license or format malformed"));
                }
                if *total_bytes == 0 {
                    return Err(bad("model has no bytes"));
                }
                if *parent_model_id != [0u8; 32] && !self.models.contains_key(parent_model_id) {
                    return Err(bad("parent model is not registered"));
                }
                if um_asset_id != um || *fee_um < MODEL_PUBLISH_FEE_UM {
                    return Err(bad("publish fee too low"));
                }
            }
            F::ComputeProviderEndpoint { provider_id, provider_nft_in, provider_nft_out, endpoint } => {
                self.provider_authority(provider_id, provider_nft_in, provider_nft_out)?;
                let ok_scheme = endpoint.starts_with("https://") || endpoint.starts_with("http://");
                if !ok_scheme || endpoint.len() > 200 || !endpoint.chars().all(|c| c.is_ascii_graphic()) {
                    return Err(bad("endpoint must be an http(s) URL of at most 200 printable chars"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Apply one already-checked compute flow.
    pub fn apply(&mut self, flow: &crate::ExternalValueFlow) {
        use crate::ExternalValueFlow as F;
        match flow {
            F::ComputeProviderRegister { provider_id, bond_um, .. } => {
                self.providers.insert(
                    *provider_id,
                    ComputeProvider {
                        provider_id: *provider_id,
                        nft_seq: 0,
                        bond_um: *bond_um,
                        skus: Vec::new(),
                        exited: false,
                        endpoint: None,
                        registered_height: self.height,
                        settled_units: 0,
                        settled_um: 0,
                        channels_settled: 0,
                        channels_expired: 0,
                        exit_height: None,
                        bond_claimed: false,
                    },
                );
            }
            F::ComputeSkuRegister { provider_id, sku_id, model_id, ai_tokens_per_credit, price_um, capacity_per_epoch, .. } => {
                if let Some(p) = self.providers.get_mut(provider_id) {
                    p.nft_seq += 1;
                    p.skus.push(*sku_id);
                }
                self.skus.insert(
                    *sku_id,
                    ComputeSku {
                        sku_id: *sku_id,
                        provider_id: *provider_id,
                        model_id: *model_id,
                        ai_tokens_per_credit: *ai_tokens_per_credit,
                        price_um: *price_um,
                        capacity_per_epoch: *capacity_per_epoch,
                        outstanding: 0,
                        backing_um: 0,
                    },
                );
            }
            F::ComputeCreditMint { sku_id, credits, um_paid, .. } => {
                if let Some(s) = self.skus.get_mut(sku_id) {
                    s.outstanding += credits;
                    s.backing_um += *um_paid as u128;
                }
            }
            F::ComputeCreditRefund { sku_id, credits, um_out, .. } => {
                if let Some(s) = self.skus.get_mut(sku_id) {
                    s.outstanding -= credits;
                    s.backing_um -= *um_out as u128;
                }
            }
            F::ComputeChannelOpen { channel_id, sku_id, credits, hash_root, expiry_height, .. } => {
                self.channels.insert(
                    *channel_id,
                    ComputeChannel {
                        channel_id: *channel_id,
                        sku_id: *sku_id,
                        credits: *credits,
                        hash_root: *hash_root,
                        expiry_height: *expiry_height,
                        settled_units: None,
                    },
                );
            }
            F::ComputeChannelSettle { channel_id, provider_id, units, um_out, .. } => {
                if let Some(p) = self.providers.get_mut(provider_id) {
                    p.nft_seq += 1;
                    p.settled_units += units;
                    p.settled_um += *um_out as u128;
                    p.channels_settled += 1;
                }
                if let Some(c) = self.channels.get_mut(channel_id) {
                    c.settled_units = Some(*units);
                    if let Some(s) = self.skus.get_mut(&c.sku_id) {
                        s.outstanding -= units;
                        s.backing_um -= *um_out as u128;
                    }
                }
            }
            F::ComputeChannelClose { channel_id, .. } => {
                if let Some(c) = self.channels.remove(channel_id) {
                    if c.settled_units.is_none() {
                        let provider = self.skus.get(&c.sku_id).map(|s| s.provider_id);
                        if let Some(p) = provider.and_then(|id| self.providers.get_mut(&id)) {
                            p.channels_expired += 1;
                        }
                    }
                }
                self.closed_channels.insert(*channel_id);
            }
            F::ComputeProviderExit { provider_id, .. } => {
                let h = self.height;
                if let Some(p) = self.providers.get_mut(provider_id) {
                    p.exited = true;
                    p.exit_height = Some(h);
                }
            }
            F::ComputeProviderClaimBond { provider_id, .. } => {
                if let Some(p) = self.providers.get_mut(provider_id) {
                    p.bond_claimed = true;
                }
            }
            F::ComputeProviderEndpoint { provider_id, endpoint, .. } => {
                if let Some(p) = self.providers.get_mut(provider_id) {
                    p.nft_seq += 1;
                    p.endpoint = Some(endpoint.clone());
                }
            }
            F::ComputeModelPublish { model_id, name, license, format, total_bytes, parent_model_id, .. } => {
                self.models.insert(
                    *model_id,
                    ModelRecord {
                        model_id: *model_id,
                        name: name.clone(),
                        license: license.clone(),
                        format: format.clone(),
                        total_bytes: *total_bytes,
                        parent_model_id: (*parent_model_id != [0u8; 32]).then_some(*parent_model_id),
                        published_height: self.height,
                    },
                );
            }
            _ => {}
        }
    }
}

/// Public value deltas of a compute flow as `(asset, amount, inflow)` items: `inflow` values enter
/// shielded notes, the others leave them. `None` for non-compute flows.
pub fn compute_flow_items(flow: &crate::ExternalValueFlow) -> Option<Vec<(AssetId, u64, bool)>> {
    use crate::ExternalValueFlow as F;
    Some(match flow {
        F::ComputeProviderRegister { um_asset_id, bond_um, provider_nft_id, .. } => {
            vec![(*um_asset_id, *bond_um, false), (*provider_nft_id, 1, true)]
        }
        F::ComputeSkuRegister { provider_nft_in, provider_nft_out, .. } => {
            vec![(*provider_nft_in, 1, false), (*provider_nft_out, 1, true)]
        }
        F::ComputeCreditMint { um_asset_id, credit_asset_id, credits, um_paid, .. } => {
            vec![(*um_asset_id, *um_paid, false), (*credit_asset_id, *credits, true)]
        }
        F::ComputeCreditRefund { credit_asset_id, um_asset_id, credits, um_out, .. } => {
            vec![(*credit_asset_id, *credits, false), (*um_asset_id, *um_out, true)]
        }
        F::ComputeChannelOpen { credit_asset_id, credits, channel_nft_id, .. } => {
            vec![(*credit_asset_id, *credits, false), (*channel_nft_id, 1, true)]
        }
        F::ComputeChannelSettle { provider_nft_in, provider_nft_out, um_asset_id, um_out, .. } => {
            vec![(*provider_nft_in, 1, false), (*provider_nft_out, 1, true), (*um_asset_id, *um_out, true)]
        }
        F::ComputeChannelClose { channel_nft_id, credit_asset_id, credits_back, .. } => {
            let mut v = vec![(*channel_nft_id, 1, false)];
            if *credits_back > 0 {
                v.push((*credit_asset_id, *credits_back, true));
            }
            v
        }
        F::ComputeProviderExit { provider_nft_in, exit_ticket_id, .. } => {
            vec![(*provider_nft_in, 1, false), (*exit_ticket_id, 1, true)]
        }
        F::ComputeProviderClaimBond { exit_ticket_id, um_asset_id, bond_um, .. } => {
            vec![(*exit_ticket_id, 1, false), (*um_asset_id, *bond_um, true)]
        }
        F::ComputeModelPublish { um_asset_id, fee_um, .. } => vec![(*um_asset_id, *fee_um, false)],
        F::ComputeProviderEndpoint { provider_nft_in, provider_nft_out, .. } => {
            vec![(*provider_nft_in, 1, false), (*provider_nft_out, 1, true)]
        }
        _ => return None,
    })
}

/// Static (stateless) sanity of a compute flow, used by the balance check.
pub fn compute_flow_static_ok(flow: &crate::ExternalValueFlow) -> bool {
    use crate::ExternalValueFlow as F;
    match flow {
        F::ComputeSkuRegister { provider_nft_in, provider_nft_out, .. }
        | F::ComputeChannelSettle { provider_nft_in, provider_nft_out, .. }
        | F::ComputeProviderEndpoint { provider_nft_in, provider_nft_out, .. } => provider_nft_in != provider_nft_out,
        F::ComputeCreditMint { um_asset_id, credit_asset_id, .. }
        | F::ComputeCreditRefund { um_asset_id, credit_asset_id, .. } => um_asset_id != credit_asset_id,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::TxApplyPolicy;
    use crate::{ExternalValueFlow as F, PqNote, PqShieldedPool, PqSpendKey, PqTransactionPlan, PqTxProver, SpendPlan};

    struct Net {
        pool: PqShieldedPool,
        prover: PqTxProver,
        nonce: u8,
    }

    impl Net {
        fn new() -> Self {
            Self { pool: PqShieldedPool::new(), prover: PqTxProver::new(), nonce: 0 }
        }
        fn note(&mut self, asset: AssetId, amount: u64, who: &PqSpendKey) -> PqNote {
            self.nonce += 1;
            PqNote::new(asset, amount, who.address(0), [self.nonce; 32])
        }
        /// Prove and apply; returns the outputs with their tree positions.
        fn tx(&mut self, who: &PqSpendKey, spends: Vec<(PqNote, u64)>, outputs: Vec<PqNote>, flows: Vec<F>) -> Result<Vec<(PqNote, u64)>, String> {
            let first = self.pool.state_tree.len() as u64;
            let plan = PqTransactionPlan {
                epoch: 0,
                spends: spends.into_iter().map(|(note, position)| SpendPlan { note, position }).collect(),
                outputs: outputs.clone(),
                swaps: vec![],
                external_flows: flows,
            };
            let (tx, _) = self.prover.prove_tx(&plan, &self.pool.state_tree, who).map_err(|e| format!("prove: {e}"))?;
            self.pool.apply_tx_with_policy(&tx, TxApplyPolicy::mainnet()).map_err(|e| format!("apply: {e}"))?;
            Ok(outputs.into_iter().enumerate().map(|(i, n)| (n, first + i as u64)).collect())
        }
        fn fund(&mut self, who: &PqSpendKey, asset: AssetId, amount: u64) -> (PqNote, u64) {
            let n = self.note(asset, amount, who);
            self.nonce += 1;
            let nf = [self.nonce; 32];
            let first = self.pool.state_tree.len() as u64;
            let plan = PqTransactionPlan {
                epoch: 0,
                spends: vec![],
                outputs: vec![n.clone()],
                swaps: vec![],
                external_flows: vec![F::PoolMigrateIn { asset_id: asset, amount, penumbra1_nullifier: nf }],
            };
            let (tx, _) = self.prover.prove_tx(&plan, &self.pool.state_tree, who).unwrap();
            self.pool.apply_tx_with_policy(&tx, TxApplyPolicy::test_fixtures()).unwrap();
            (n, first)
        }
    }

    #[test]
    fn compute_credit_lifecycle_and_attacks() {
        let um = asset_id_from_denom("upenumbra");
        let provider = PqSpendKey::from_seed([0x51; 32]);
        let buyer = PqSpendKey::from_seed([0x52; 32]);
        let mallory = PqSpendKey::from_seed([0x53; 32]);
        let mut net = Net::new();

        // provider: register with a bond and one SKU in ONE tx (nft seq 0 -> 1)
        let bond = MIN_PROVIDER_BOND_UM;
        let funds = net.fund(&provider, um, bond + MODEL_PUBLISH_FEE_UM);
        let pid = provider_id_from_nonce(&[7; 32]);
        let sid = sku_id(&pid, &[8; 32]);
        let model = blake3_hash(b"model", b"llama-3.1-70b weights manifest");
        let price = 2_000; // UM base units per credit
        let nft0 = provider_nft_asset_id(&pid, 0);
        let nft1 = provider_nft_asset_id(&pid, 1);
        let nft_note = net.note(nft1, 1, &provider);
        let out = net
            .tx(
                &provider,
                vec![funds],
                vec![nft_note],
                vec![
                    F::ComputeModelPublish {
                        model_id: model,
                        name: "Llama-3.1-70B-Instruct".into(),
                        license: "llama3.1".into(),
                        format: "safetensors".into(),
                        total_bytes: 141_000_000_000,
                        parent_model_id: [0; 32],
                        um_asset_id: um,
                        fee_um: MODEL_PUBLISH_FEE_UM,
                    },
                    F::ComputeProviderRegister { provider_id: pid, um_asset_id: um, bond_um: bond, provider_nft_id: nft0 },
                    F::ComputeSkuRegister {
                        provider_id: pid,
                        provider_nft_in: nft0,
                        provider_nft_out: nft1,
                        sku_id: sid,
                        model_id: model,
                        credit_asset_id: credit_asset_id(&sid),
                        ai_tokens_per_credit: 1_000,
                        price_um: price,
                        capacity_per_epoch: 250,
                    },
                ],
            )
            .unwrap();
        let mut provider_nft = out[0].clone();
        let credit = credit_asset_id(&sid);

        // buyer mints 600 credits for 1.2M UM base units
        let funds = net.fund(&buyer, um, 3_000_000);
        let cr = net.note(credit, 600, &buyer);
        let change = net.note(um, 3_000_000 - 600 * price, &buyer);
        let mint = |credits: u64, um_paid: u64| F::ComputeCreditMint { sku_id: sid, um_asset_id: um, credit_asset_id: credit, credits, um_paid };
        let out = net.tx(&buyer, vec![funds], vec![cr, change], vec![mint(600, 600 * price)]).unwrap();
        let (credits_note, um_change) = (out[0].clone(), out[1].clone());
        assert_eq!(net.pool.compute.skus[&sid].outstanding, 600);
        assert_eq!(net.pool.compute.skus[&sid].backing_um, 600 * price as u128);

        // attack: underpay
        let n = net.note(credit, 10, &buyer);
        let c = net.note(um, um_change.0.amount - 10 * price + 1, &buyer);
        assert!(net.tx(&buyer, vec![um_change.clone()], vec![n, c], vec![mint(10, 10 * price - 1)]).is_err());
        // attack: mint past the capacity backlog (cap 250 * 4 = 1000; 600 out, 401 more)
        let n = net.note(credit, 401, &buyer);
        let c = net.note(um, um_change.0.amount - 401 * price, &buyer);
        let e = net.tx(&buyer, vec![um_change.clone()], vec![n, c], vec![mint(401, 401 * price)]).unwrap_err();
        assert!(e.contains("backlog"), "{e}");

        // buyer opens a 500-credit channel, keeps 100 credits
        let seed = blake3_hash(b"buyer seed", b"channel 1");
        let cid = channel_id_from_nonce(&[9; 32]);
        net.pool.compute.height = 10;
        let chan_nft = net.note(channel_nft_asset_id(&cid), 1, &buyer);
        let keep = net.note(credit, 100, &buyer);
        let out = net
            .tx(
                &buyer,
                vec![credits_note],
                vec![chan_nft, keep],
                vec![F::ComputeChannelOpen {
                    channel_id: cid,
                    sku_id: sid,
                    credit_asset_id: credit,
                    credits: 500,
                    hash_root: chain_hash(&seed, 500),
                    expiry_height: 100,
                    channel_nft_id: channel_nft_asset_id(&cid),
                }],
            )
            .unwrap();
        let (chan_note, kept) = (out[0].clone(), out[1].clone());

        // 120 units served: buyer revealed H^(500-120)(seed)
        let token = payword_token(&seed, 500, 120);
        let settle = |nft_in: AssetId, nft_out: AssetId, preimage: Hash32, units: u64| F::ComputeChannelSettle {
            channel_id: cid,
            provider_id: pid,
            provider_nft_in: nft_in,
            provider_nft_out: nft_out,
            preimage,
            units,
            um_asset_id: um,
            um_out: units * price,
        };
        let nft2 = provider_nft_asset_id(&pid, 2);
        // attack: mallory settles without the provider NFT (cannot spend it)
        let fake = net.note(nft2, 1, &mallory);
        let pay = net.note(um, 120 * price, &mallory);
        assert!(net.tx(&mallory, vec![], vec![fake, pay], vec![settle(nft1, nft2, token, 120)]).is_err());
        // attack: provider claims more units than the preimage pays for
        let n = net.note(nft2, 1, &provider);
        let pay = net.note(um, 121 * price, &provider);
        let e = net.tx(&provider, vec![provider_nft.clone()], vec![n, pay], vec![settle(nft1, nft2, token, 121)]).unwrap_err();
        assert!(e.contains("preimage"), "{e}");
        // attack: buyer closes before settlement or expiry
        let back = net.note(credit, 500, &buyer);
        let close = |back: u64| F::ComputeChannelClose { channel_id: cid, channel_nft_id: channel_nft_asset_id(&cid), credit_asset_id: credit, credits_back: back };
        assert!(net.tx(&buyer, vec![chan_note.clone()], vec![back], vec![close(500)]).is_err());

        // provider settles 120 units
        let n = net.note(nft2, 1, &provider);
        let pay = net.note(um, 120 * price, &provider);
        let out = net.tx(&provider, vec![provider_nft], vec![n, pay], vec![settle(nft1, nft2, token, 120)]).unwrap();
        provider_nft = out[0].clone();
        assert_eq!(net.pool.compute.skus[&sid].outstanding, 480);
        assert_eq!(net.pool.compute.skus[&sid].backing_um, 480 * price as u128);
        // attack: settle twice
        let nft3 = provider_nft_asset_id(&pid, 3);
        let n = net.note(nft3, 1, &provider);
        let pay = net.note(um, 120 * price, &provider);
        assert!(net.tx(&provider, vec![provider_nft.clone()], vec![n, pay], vec![settle(nft2, nft3, token, 120)]).is_err());

        // buyer closes for the 380 unsettled credits (claiming more fails)
        let greedy = net.note(credit, 381, &buyer);
        assert!(net.tx(&buyer, vec![chan_note.clone()], vec![greedy], vec![close(381)]).is_err());
        let back = net.note(credit, 380, &buyer);
        let out = net.tx(&buyer, vec![chan_note], vec![back], vec![close(380)]).unwrap();
        let back = out[0].clone();

        // track record: one channel settled for 120 units
        let p = &net.pool.compute.providers[&pid];
        assert_eq!((p.channels_settled, p.settled_units, p.settled_um, p.channels_expired), (1, 120, 120 * price as u128, 0));

        // provider cannot exit while credits are outstanding
        let ticket = provider_exit_ticket_asset_id(&pid);
        let exit = F::ComputeProviderExit { provider_id: pid, provider_nft_in: nft2, exit_ticket_id: ticket };
        let ticket_note = net.note(ticket, 1, &provider);
        assert!(net.tx(&provider, vec![provider_nft.clone()], vec![ticket_note.clone()], vec![exit.clone()]).is_err());

        // buyer refunds all 480 credits at the mint price
        let refund = |credits: u64| F::ComputeCreditRefund { sku_id: sid, credit_asset_id: credit, um_asset_id: um, credits, um_out: credits * price };
        let um_back = net.note(um, 480 * price, &buyer);
        net.tx(&buyer, vec![back, kept], vec![um_back], vec![refund(480)]).unwrap();
        assert_eq!(net.pool.compute.skus[&sid].outstanding, 0);
        assert_eq!(net.pool.compute.skus[&sid].backing_um, 0);

        // now the provider exits; the bond stays locked for the exit delay
        let out = net.tx(&provider, vec![provider_nft], vec![ticket_note], vec![exit]).unwrap();
        let ticket_note = out[0].clone();
        assert!(net.pool.compute.providers[&pid].exited);
        let claim = F::ComputeProviderClaimBond { provider_id: pid, exit_ticket_id: ticket, um_asset_id: um, bond_um: bond };
        let bond_note = net.note(um, bond, &provider);
        net.pool.compute.height += PROVIDER_EXIT_DELAY_BLOCKS - 1;
        let e = net.tx(&provider, vec![ticket_note.clone()], vec![bond_note.clone()], vec![claim.clone()]).unwrap_err();
        assert!(e.contains("exit delay"), "{e}");
        net.pool.compute.height += 1;
        net.tx(&provider, vec![ticket_note], vec![bond_note], vec![claim]).unwrap();
        assert!(net.pool.compute.providers[&pid].bond_claimed);
    }

    #[test]
    fn unsettled_channel_refunds_everything_after_expiry() {
        let mut m = ComputeMarket::default();
        let sid = [1; 32];
        let cid = [2; 32];
        m.channels.insert(cid, ComputeChannel { channel_id: cid, sku_id: sid, credits: 50, hash_root: [0; 32], expiry_height: 20, settled_units: None });
        let close = F::ComputeChannelClose { channel_id: cid, channel_nft_id: channel_nft_asset_id(&cid), credit_asset_id: credit_asset_id(&sid), credits_back: 50 };
        let um = asset_id_from_denom("upenumbra");
        m.height = 20;
        assert!(m.check(&close, &um).is_err());
        m.height = 21;
        assert!(m.check(&close, &um).is_ok());
    }
}
