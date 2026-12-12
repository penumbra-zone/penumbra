//! `pcli pq compute`: tokenized AI tokens (compute credits) on penumbra-2.
//!
//! Provider: `register-provider`, `add-sku`, `settle`, `exit`. Buyer: `mint`, `refund`, `open`,
//! `pay` (prints the next PayWord token to hand the provider), `close`. `market` shows the state.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use penumbra_pq_pool::compute::{
    channel_id_from_nonce, channel_nft_asset_id, credit_asset_id, credit_denom, payword_token,
    provider_id_from_nonce, provider_nft_asset_id, sku_id as derive_sku_id, chain_hash,
};
use penumbra_pq_pool::{asset_id_from_denom, blake3_hash, hex_decode_32, ExternalValueFlow, Hash32, PqNote, PqTransactionPlan, PqTxProver, PqWalletFile, SecurityProfile};
use serde::{Deserialize, Serialize};

use super::{get_status, get_witness, random_32, submit_tx};

mod gateway;

#[derive(Debug, clap::Subcommand)]
pub enum ComputeCmd {
    /// Show providers, SKUs and open channels.
    Market,
    /// Register as a compute provider (bond in UM base units; minimum 1,000 UM).
    RegisterProvider {
        #[clap(long, default_value_t = 1_000_000_000)]
        bond: u64,
    },
    /// Offer an open-source model at a fixed price.
    AddSku {
        /// Model name (hashed into the model id) or a 64-hex model id.
        #[clap(long)]
        model: String,
        /// AI tokens one credit buys.
        #[clap(long)]
        tokens_per_credit: u64,
        /// UM base units per credit.
        #[clap(long)]
        price: u64,
        /// Credits servable per epoch (outstanding credits are capped at 4 epochs of this).
        #[clap(long)]
        capacity: u64,
    },
    /// Buy credits at the SKU's fixed price.
    Mint {
        #[clap(long)]
        sku: String,
        #[clap(long)]
        credits: u64,
    },
    /// Return credits for their backing UM at the same price.
    Refund {
        #[clap(long)]
        sku: String,
        #[clap(long)]
        credits: u64,
    },
    /// Lock credits in a PayWord channel to the SKU's provider.
    Open {
        #[clap(long)]
        sku: String,
        #[clap(long)]
        credits: u64,
        /// Channel lifetime in blocks.
        #[clap(long, default_value_t = 43_200)]
        blocks: u64,
    },
    /// Print the token that pays the provider for `units` units in total (buyer side, off-chain).
    Pay {
        #[clap(long)]
        channel: String,
        #[clap(long)]
        units: u64,
    },
    /// Settle a channel with the buyer's token (provider side).
    Settle {
        #[clap(long)]
        channel: String,
        #[clap(long)]
        units: u64,
        #[clap(long)]
        token: String,
    },
    /// Take back unsettled credits (after settlement, or everything after expiry).
    Close {
        #[clap(long)]
        channel: String,
    },
    /// Leave the market (no credits may be outstanding); the bond unlocks ~7 days later.
    Exit,
    /// Claim the bond after the exit delay.
    ClaimBond,
    /// Publish a local open-source model directory to the hub registry (burns 10 UM), and upload
    /// its files to a hub if `--hub` is given.
    PublishModel {
        #[clap(long)]
        dir: PathBuf,
        #[clap(long)]
        name: String,
        /// SPDX-style license id, e.g. apache-2.0, mit, llama3.1.
        #[clap(long)]
        license: String,
        #[clap(long, default_value = "safetensors")]
        format: String,
        /// Base model id (for fine-tunes and quantizations).
        #[clap(long)]
        parent: Option<String>,
        #[clap(long)]
        hub: Option<String>,
    },
    /// Download a model from a hub and verify every file against its content-addressed manifest.
    FetchModel {
        #[clap(long)]
        model: String,
        #[clap(long)]
        hub: String,
        #[clap(long)]
        out: PathBuf,
    },
    /// List models in the hub registry with the providers serving them.
    Models,
    /// Announce this provider's endpoint (where `pd compute-provider` is reachable).
    SetEndpoint {
        #[clap(long)]
        url: String,
    },
    /// Settle every channel `pd compute-provider` holds payment tokens for.
    SettleProxy {
        /// Base URL of the provider proxy.
        #[clap(long)]
        proxy: String,
    },
    /// Local OpenAI-compatible gateway paying providers from this wallet: `model` may be a hub
    /// model name or id; picks the cheapest provider, mints credits and opens channels as needed.
    Gateway {
        #[clap(long, default_value = "127.0.0.1:8787")]
        bind: std::net::SocketAddr,
        /// Credits to buy and lock per channel when a new channel is needed.
        #[clap(long, default_value_t = 200)]
        channel_credits: u64,
        /// Channel lifetime in blocks.
        #[clap(long, default_value_t = 43_200)]
        channel_blocks: u64,
        /// Local alias for a model id, NAME=MODEL_ID (repeatable). Requests name a model by id or
        /// by alias only: hub names are not unique, so they are never used for routing.
        #[clap(long)]
        alias: Vec<String>,
    },
}

/// Local compute bookkeeping next to the PQ wallet.
#[derive(Default, Serialize, Deserialize)]
struct ComputeBook {
    provider_id: Option<String>,
    /// channel id hex -> buyer channel
    channels: BTreeMap<String, BuyerChannel>,
}

#[derive(Serialize, Deserialize, Clone)]
struct BuyerChannel {
    sku: String,
    credits: u64,
    seed: String,
    /// Units the provider reported consumed (paid with the next request).
    #[serde(default)]
    consumed: u64,
    /// The provider refused further requests (exhausted or near expiry): close it.
    #[serde(default)]
    done: bool,
}

impl ComputeBook {
    fn load(p: &Path) -> Result<Self> {
        match std::fs::read(p) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, p: &Path) -> Result<()> {
        std::fs::write(p, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
    fn provider(&self) -> Result<Hash32> {
        let h = self.provider_id.as_deref().ok_or_else(|| anyhow!("not a provider: run register-provider first"))?;
        hex_decode_32(h).map_err(|e| anyhow!("{e}"))
    }
}

#[derive(Deserialize)]
struct MarketDto {
    height: u64,
    skus: Vec<SkuDto>,
    channels: Vec<ChannelDto>,
    #[serde(default)]
    providers: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct SkuDto {
    sku_id: String,
    provider_id: String,
    price_um: u64,
}

#[derive(Deserialize)]
struct ChannelDto {
    channel_id: String,
    sku_id: String,
    credits: u64,
    settled_units: Option<u64>,
}

const FEE: u64 = 10;
const UM: &str = "upenumbra";

struct Ctx<'a> {
    client: &'a reqwest::Client,
    rpc: &'a str,
    wallet_path: &'a Path,
    profile: SecurityProfile,
}

impl Ctx<'_> {
    async fn market(&self) -> Result<MarketDto> {
        self.client.get(format!("{}/compute/market", self.rpc)).send().await?.error_for_status()?.json().await.context("parse /compute/market")
    }
    async fn sku(&self, sku: &Hash32) -> Result<SkuDto> {
        let hexid = hex::encode(sku);
        self.market().await?.skus.into_iter().find(|s| s.sku_id == hexid).ok_or_else(|| anyhow!("unknown sku {hexid}"))
    }

    /// Spend `needs` (denom -> amount, plus the fee in UM), return change, emit `outputs`, prove and
    /// submit with `flows`. Records the new notes in the wallet.
    async fn run(&self, needs: &[(&str, u64)], outputs: Vec<(String, u64, penumbra_pq_pool::AssetId)>, mut flows: Vec<ExternalValueFlow>) -> Result<u64> {
        let mut wf = PqWalletFile::load(self.wallet_path).map_err(|e| anyhow!("{e}"))?;
        let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
        let mut need: BTreeMap<String, u64> = BTreeMap::new();
        for (d, a) in needs {
            *need.entry(d.to_string()).or_default() += a;
        }
        *need.entry(UM.to_string()).or_default() += FEE;
        flows.push(ExternalValueFlow::Fee { asset_id: asset_id_from_denom(UM), amount: FEE });

        let (mut spends, mut idxs, mut notes) = (Vec::new(), Vec::new(), Vec::new());
        for (denom, amount) in &need {
            let (s, i, total) = wf.select_notes(denom, *amount).map_err(|e| anyhow!("{denom}: {e}"))?;
            spends.extend(s);
            idxs.extend(i);
            if total > *amount {
                notes.push((denom.clone(), total - amount, asset_id_from_denom(denom)));
            }
        }
        notes.extend(outputs);
        let mut out_notes = Vec::new();
        for (denom, amount, asset) in &notes {
            out_notes.push((denom.clone(), PqNote::new(*asset, *amount, wf.next_address().map_err(|e| anyhow!("{e}"))?, random_32())));
        }
        let (mut anchor, mut epoch, mut witnesses) = ([0u8; 32], 0u64, Vec::new());
        for sp in &spends {
            let (a, ep, path) = get_witness(self.client, self.rpc, sp.position).await?;
            anchor = a;
            epoch = ep;
            witnesses.push(path);
        }
        let plan = PqTransactionPlan {
            epoch,
            spends,
            outputs: out_notes.iter().map(|(_, n)| n.clone()).collect(),
            swaps: vec![],
            external_flows: flows,
        };
        let (tx, _) = PqTxProver::with_profile(self.profile).prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk).map_err(|e| anyhow!("{e}"))?;
        let res = submit_tx(self.client, self.rpc, &tx).await?;
        wf.mark_spent(&idxs);
        for (i, (denom, n)) in out_notes.into_iter().enumerate() {
            wf.record_note(&denom, n, res.first_output_pos + i as u64);
        }
        wf.save(self.wallet_path).map_err(|e| anyhow!("{e}"))?;
        Ok(res.height)
    }

    /// The provider NFT this wallet holds now: `(denom, seq)`.
    fn provider_nft(&self, pid: &Hash32) -> Result<(String, u64)> {
        let wf = PqWalletFile::load(self.wallet_path).map_err(|e| anyhow!("{e}"))?;
        let prefix = format!("computeprovider_{}_", hex::encode(pid));
        wf.notes
            .iter()
            .filter(|n| !n.spent && n.denom.starts_with(&prefix))
            .filter_map(|n| n.denom[prefix.len()..].parse::<u64>().ok().map(|s| (n.denom.clone(), s)))
            .max_by_key(|(_, s)| *s)
            .ok_or_else(|| anyhow!("this wallet does not hold the provider NFT"))
    }
}

async fn settle(cx: &Ctx<'_>, pid: &Hash32, channel: &str, units: u64, token: &str) -> Result<()> {
    let cid = parse_id(channel)?;
    let m = cx.market().await?;
    let ch = m.channels.iter().find(|c| c.channel_id == *channel).ok_or_else(|| anyhow!("unknown channel"))?;
    let s = m.skus.iter().find(|s| s.sku_id == ch.sku_id).ok_or_else(|| anyhow!("unknown sku"))?;
    if s.provider_id != hex::encode(pid) {
        bail!("channel belongs to another provider");
    }
    let (nft_in_denom, seq) = cx.provider_nft(pid)?;
    let (nft_in, nft_out) = (provider_nft_asset_id(pid, seq), provider_nft_asset_id(pid, seq + 1));
    let um = asset_id_from_denom(UM);
    let um_out = units * s.price_um;
    let h = cx
        .run(
            &[(&nft_in_denom, 1)],
            vec![(nft_denom(pid, seq + 1), 1, nft_out), (UM.to_string(), um_out, um)],
            vec![ExternalValueFlow::ComputeChannelSettle {
                channel_id: cid,
                provider_id: *pid,
                provider_nft_in: nft_in,
                provider_nft_out: nft_out,
                preimage: parse_id(token)?,
                units,
                um_asset_id: um,
                um_out,
            }],
        )
        .await?;
    println!("settled {units} units of channel {channel} for {um_out} upenumbra at height {h} (of {} locked)", ch.credits);
    Ok(())
}

fn nft_denom(pid: &Hash32, seq: u64) -> String {
    format!("computeprovider_{}_{seq}", hex::encode(pid))
}

fn parse_id(s: &str) -> Result<Hash32> {
    hex_decode_32(s).map_err(|e| anyhow!("bad id {s}: {e}"))
}

pub async fn exec(cmd: &ComputeCmd, client: &reqwest::Client, rpc: &str, wallet_path: &Path, profile: SecurityProfile) -> Result<()> {
    let book_path: PathBuf = wallet_path.with_file_name("pq-compute.json");
    let mut book = ComputeBook::load(&book_path)?;
    let cx = Ctx { client, rpc, wallet_path, profile };
    let um = asset_id_from_denom(UM);
    match cmd {
        ComputeCmd::Market => {
            let v: serde_json::Value = client.get(format!("{rpc}/compute/market")).send().await?.error_for_status()?.json().await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        ComputeCmd::RegisterProvider { bond } => {
            if book.provider_id.is_some() {
                bail!("this wallet already registered a provider");
            }
            let pid = provider_id_from_nonce(&random_32());
            let nft = provider_nft_asset_id(&pid, 0);
            let h = cx
                .run(&[(UM, *bond)], vec![(nft_denom(&pid, 0), 1, nft)], vec![ExternalValueFlow::ComputeProviderRegister { provider_id: pid, um_asset_id: um, bond_um: *bond, provider_nft_id: nft }])
                .await?;
            book.provider_id = Some(hex::encode(pid));
            book.save(&book_path)?;
            println!("provider {} registered at height {h}", hex::encode(pid));
        }
        ComputeCmd::AddSku { model, tokens_per_credit, price, capacity } => {
            let pid = book.provider()?;
            let (nft_in_denom, seq) = cx.provider_nft(&pid)?;
            let model_id = hex_decode_32(model).unwrap_or_else(|_| blake3_hash(b"penumbra2-model-id", model.as_bytes()));
            let sid = derive_sku_id(&pid, &random_32());
            let (nft_in, nft_out) = (provider_nft_asset_id(&pid, seq), provider_nft_asset_id(&pid, seq + 1));
            let h = cx
                .run(
                    &[(&nft_in_denom, 1)],
                    vec![(nft_denom(&pid, seq + 1), 1, nft_out)],
                    vec![ExternalValueFlow::ComputeSkuRegister {
                        provider_id: pid,
                        provider_nft_in: nft_in,
                        provider_nft_out: nft_out,
                        sku_id: sid,
                        model_id,
                        credit_asset_id: credit_asset_id(&sid),
                        ai_tokens_per_credit: *tokens_per_credit,
                        price_um: *price,
                        capacity_per_epoch: *capacity,
                    }],
                )
                .await?;
            println!("sku {} ({}) for model {} at height {h}", hex::encode(sid), credit_denom(&sid), hex::encode(model_id));
        }
        ComputeCmd::Mint { sku, credits } => {
            let sid = parse_id(sku)?;
            let s = cx.sku(&sid).await?;
            let um_paid = credits.checked_mul(s.price_um).ok_or_else(|| anyhow!("amount overflows"))?;
            let credit = credit_asset_id(&sid);
            let h = cx
                .run(&[(UM, um_paid)], vec![(credit_denom(&sid), *credits, credit)], vec![ExternalValueFlow::ComputeCreditMint { sku_id: sid, um_asset_id: um, credit_asset_id: credit, credits: *credits, um_paid }])
                .await?;
            println!("minted {credits} {} for {um_paid} upenumbra at height {h}", credit_denom(&sid));
        }
        ComputeCmd::Refund { sku, credits } => {
            let sid = parse_id(sku)?;
            let s = cx.sku(&sid).await?;
            let um_out = credits.checked_mul(s.price_um).ok_or_else(|| anyhow!("amount overflows"))?;
            let credit = credit_asset_id(&sid);
            let denom = credit_denom(&sid);
            let h = cx
                .run(&[(&denom, *credits)], vec![(UM.to_string(), um_out, um)], vec![ExternalValueFlow::ComputeCreditRefund { sku_id: sid, credit_asset_id: credit, um_asset_id: um, credits: *credits, um_out }])
                .await?;
            println!("refunded {credits} {denom} for {um_out} upenumbra at height {h}");
        }
        ComputeCmd::Open { sku, credits, blocks } => {
            let sid = parse_id(sku)?;
            cx.sku(&sid).await?;
            let height = get_status(client, rpc).await?.height;
            let cid = channel_id_from_nonce(&random_32());
            let seed = random_32();
            let nft = channel_nft_asset_id(&cid);
            let denom = credit_denom(&sid);
            let expiry = height + blocks;
            let h = cx
                .run(
                    &[(&denom, *credits)],
                    vec![(format!("computechannel_{}", hex::encode(cid)), 1, nft)],
                    vec![ExternalValueFlow::ComputeChannelOpen {
                        channel_id: cid,
                        sku_id: sid,
                        credit_asset_id: credit_asset_id(&sid),
                        credits: *credits,
                        hash_root: chain_hash(&seed, *credits),
                        expiry_height: expiry,
                        channel_nft_id: nft,
                    }],
                )
                .await?;
            book.channels.insert(hex::encode(cid), BuyerChannel { sku: sku.clone(), credits: *credits, seed: hex::encode(seed), consumed: 0, done: false });
            book.save(&book_path)?;
            println!("channel {} open at height {h}: {credits} credits, expires at {expiry}", hex::encode(cid));
        }
        ComputeCmd::Pay { channel, units } => {
            let c = book.channels.get(channel).ok_or_else(|| anyhow!("no such channel in this wallet"))?;
            if *units > c.credits {
                bail!("channel has {} credits", c.credits);
            }
            let seed = parse_id(&c.seed)?;
            println!("{}", hex::encode(payword_token(&seed, c.credits, *units)));
        }
        ComputeCmd::Settle { channel, units, token } => {
            settle(&cx, &book.provider()?, channel, *units, token).await?;
        }
        ComputeCmd::Close { channel } => {
            let cid = parse_id(channel)?;
            let m = cx.market().await?;
            let ch = m.channels.iter().find(|c| c.channel_id == *channel).ok_or_else(|| anyhow!("unknown or closed channel"))?;
            let back = ch.credits - ch.settled_units.unwrap_or(0);
            let sid = parse_id(&ch.sku_id)?;
            let nft_denom = format!("computechannel_{channel}");
            let mut outs = Vec::new();
            if back > 0 {
                outs.push((credit_denom(&sid), back, credit_asset_id(&sid)));
            }
            let h = cx
                .run(&[(&nft_denom, 1)], outs, vec![ExternalValueFlow::ComputeChannelClose { channel_id: cid, channel_nft_id: channel_nft_asset_id(&cid), credit_asset_id: credit_asset_id(&sid), credits_back: back }])
                .await?;
            book.channels.remove(channel);
            book.save(&book_path)?;
            println!("closed channel {channel} at height {h} (market height {}): {back} credits back", m.height);
        }
        ComputeCmd::Models => {
            let v: serde_json::Value = client.get(format!("{rpc}/compute/models")).send().await?.error_for_status()?.json().await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        ComputeCmd::PublishModel { dir, name, license, format, parent, hub } => {
            let m = penumbra_pq_pool::hub::manifest_of_dir(dir).with_context(|| format!("hash {}", dir.display()))?;
            let model_id = m.model_id();
            let parent_model_id = match parent {
                Some(p) => parse_id(p)?,
                None => [0u8; 32],
            };
            let fee = penumbra_pq_pool::compute::MODEL_PUBLISH_FEE_UM;
            let h = cx
                .run(
                    &[(UM, fee)],
                    vec![],
                    vec![ExternalValueFlow::ComputeModelPublish {
                        model_id,
                        name: name.clone(),
                        license: license.clone(),
                        format: format.clone(),
                        total_bytes: m.total_bytes(),
                        parent_model_id,
                        um_asset_id: um,
                        fee_um: fee,
                    }],
                )
                .await?;
            println!("model {} ({name}, {} files, {} bytes) published at height {h}", hex::encode(model_id), m.files.len(), m.total_bytes());
            if let Some(hub) = hub {
                let id = hex::encode(model_id);
                client.put(format!("{hub}/manifests/{id}")).body(m.canonical_bytes()).send().await?.error_for_status().context("upload manifest")?;
                for f in &m.files {
                    let file = tokio::fs::File::open(dir.join(&f.path)).await?;
                    let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::with_capacity(file, 1 << 20));
                    client.put(format!("{hub}/blobs/{}", f.blake3)).body(body).send().await?.error_for_status().with_context(|| format!("upload {}", f.path))?;
                    println!("  uploaded {} ({} bytes)", f.path, f.size);
                }
            }
        }
        ComputeCmd::FetchModel { model, hub, out } => {
            let id = parse_id(model)?;
            let bytes = client.get(format!("{hub}/manifests/{model}")).send().await?.error_for_status()?.bytes().await?;
            let m = penumbra_pq_pool::hub::ModelManifest::from_canonical_bytes(&bytes).map_err(|e| anyhow!(e))?;
            if m.model_id() != id {
                bail!("hub served a manifest for a different model");
            }
            for f in &m.files {
                let dest = out.join(&f.path);
                if let Some(d) = dest.parent() {
                    tokio::fs::create_dir_all(d).await?;
                }
                if penumbra_pq_pool::hub::hash_file(&dest).map_or(false, |(h, s)| h == f.blake3 && s == f.size) {
                    continue; // already have it
                }
                let mut resp = client.get(format!("{hub}/blobs/{}", f.blake3)).send().await?.error_for_status()?;
                let tmp = dest.with_extension("part");
                let mut file = tokio::fs::File::create(&tmp).await?;
                let mut hasher = blake3::Hasher::new();
                let mut n = 0u64;
                while let Some(chunk) = resp.chunk().await? {
                    n += chunk.len() as u64;
                    if n > f.size {
                        bail!("{} is larger than the manifest says", f.path);
                    }
                    hasher.update(&chunk);
                    tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
                }
                if n != f.size || hasher.finalize().to_hex().as_str() != f.blake3 {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    bail!("{} does not match the manifest", f.path);
                }
                tokio::fs::rename(&tmp, &dest).await?;
                println!("  {} ok ({} bytes)", f.path, f.size);
            }
            println!("model {model} verified in {}", out.display());
        }
        ComputeCmd::SetEndpoint { url } => {
            let pid = book.provider()?;
            let (nft_in_denom, seq) = cx.provider_nft(&pid)?;
            let (nft_in, nft_out) = (provider_nft_asset_id(&pid, seq), provider_nft_asset_id(&pid, seq + 1));
            let h = cx
                .run(&[(&nft_in_denom, 1)], vec![(nft_denom(&pid, seq + 1), 1, nft_out)], vec![ExternalValueFlow::ComputeProviderEndpoint { provider_id: pid, provider_nft_in: nft_in, provider_nft_out: nft_out, endpoint: url.clone() }])
                .await?;
            println!("endpoint {url} announced at height {h}");
        }
        ComputeCmd::SettleProxy { proxy } => {
            let pid = book.provider()?;
            let v: serde_json::Value = client.get(format!("{proxy}/provider/channels")).send().await?.error_for_status()?.json().await?;
            let on_chain = cx.market().await?;
            for c in v["channels"].as_array().cloned().unwrap_or_default() {
                let (Some(id), Some(units), Some(token)) = (c["channel_id"].as_str(), c["paid_units"].as_u64(), c["token"].as_str()) else { continue };
                let open = on_chain.channels.iter().any(|x| x.channel_id == id && x.settled_units.is_none());
                if units == 0 || !open {
                    continue;
                }
                if let Err(e) = settle(&cx, &pid, id, units, token).await {
                    println!("channel {id}: {e:#}");
                }
            }
        }
        ComputeCmd::Gateway { bind, channel_credits, channel_blocks, alias } => {
            let mut aliases = std::collections::BTreeMap::new();
            for a in alias {
                let (n, id) = a.split_once('=').ok_or_else(|| anyhow!("--alias expects NAME=MODEL_ID"))?;
                parse_id(id)?;
                aliases.insert(n.to_string(), id.to_ascii_lowercase());
            }
            gateway::serve(gateway::Gw {
                aliases,
                rep_path: wallet_path.with_file_name("pq-gateway-reputation.json"),
                client: client.clone(),
                rpc: rpc.to_string(),
                wallet_path: wallet_path.to_path_buf(),
                book_path: book_path.clone(),
                profile,
                channel_credits: *channel_credits,
                channel_blocks: *channel_blocks,
            }, *bind)
            .await?;
        }
        ComputeCmd::Exit => {
            let pid = book.provider()?;
            let (nft_in_denom, seq) = cx.provider_nft(&pid)?;
            let ticket = penumbra_pq_pool::compute::provider_exit_ticket_asset_id(&pid);
            let h = cx
                .run(&[(&nft_in_denom, 1)], vec![(format!("computeproviderexit_{}", hex::encode(pid)), 1, ticket)], vec![ExternalValueFlow::ComputeProviderExit { provider_id: pid, provider_nft_in: provider_nft_asset_id(&pid, seq), exit_ticket_id: ticket }])
                .await?;
            println!("provider exited at height {h}; bond claimable from height {}", h + penumbra_pq_pool::compute::PROVIDER_EXIT_DELAY_BLOCKS);
        }
        ComputeCmd::ClaimBond => {
            let pid = book.provider()?;
            let m = cx.market().await?;
            let bond = m
                .providers
                .iter()
                .find(|p| p["provider_id"] == hex::encode(pid))
                .and_then(|p| p["bond_um"].as_u64())
                .ok_or_else(|| anyhow!("provider not found"))?;
            let ticket = penumbra_pq_pool::compute::provider_exit_ticket_asset_id(&pid);
            let ticket_denom = format!("computeproviderexit_{}", hex::encode(pid));
            let h = cx
                .run(&[(&ticket_denom, 1)], vec![(UM.to_string(), bond, um)], vec![ExternalValueFlow::ComputeProviderClaimBond { provider_id: pid, exit_ticket_id: ticket, um_asset_id: um, bond_um: bond }])
                .await?;
            println!("bond {bond} upenumbra claimed at height {h}");
        }
    }
    Ok(())
}
