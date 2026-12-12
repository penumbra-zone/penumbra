//! `pcli pq compute gateway`: a local OpenAI-compatible endpoint that pays penumbra-2 compute
//! providers from this wallet. Point any OpenAI client at `http://127.0.0.1:8787/v1`.
//!
//! For each request: resolve `model` (a model id, or a local `--alias`; hub names are not unique and
//! never route) to provider SKUs; rank them by this gateway's own record of each provider, then by
//! price; reuse an open channel or mint credits and open one (small and short for providers it has
//! no history with); send the request with a PayWord token for all units paid so far.
//!
//! The gateway never pays for more than it can bound: every request carries `max_tokens`, and the
//! billable tokens are capped at what the bytes allow (byte-level BPE: a token is at least one byte)
//! plus template slack. A provider claiming more gets a strike in the private reputation file and
//! loses the channel. Reputation never leaves this machine.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::{get, post}, Json, Router};
use penumbra_pq_pool::compute::{chain_hash, channel_id_from_nonce, channel_nft_asset_id, credit_asset_id, credit_denom, payword_token};
use penumbra_pq_pool::{asset_id_from_denom, ExternalValueFlow, PqWalletFile, SecurityProfile};
use tokio::sync::Mutex;

use super::{parse_id, BuyerChannel, ComputeBook, Ctx, UM};

/// Unknown providers get channels of at most this many credits ...
const PROBATION_CREDITS: u64 = 10;
/// ... lasting at most this many blocks, until this many good requests.
const PROBATION_BLOCKS: u64 = 3_600;
const PROBATION_REQUESTS: u64 = 5;
/// Default and upper bound for `max_tokens` when the client sends none.
const DEFAULT_MAX_TOKENS: u64 = 1_024;
/// Prompt tokens allowed beyond the message bytes: chat template and default system prompt.
const PROMPT_SLACK_TOKENS: u64 = 256;
const PER_MESSAGE_SLACK_TOKENS: u64 = 16;

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProviderRecord {
    pub ok: u64,
    /// Reported more usage than the bytes allow, or demanded payment we do not owe.
    pub strikes: u64,
    /// Refused or failed requests.
    pub failures: u64,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Reputation {
    pub providers: std::collections::BTreeMap<String, ProviderRecord>,
}

impl Reputation {
    fn load(p: &std::path::Path) -> Self {
        std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    fn save(&self, p: &std::path::Path) {
        let _ = std::fs::write(p, serde_json::to_vec_pretty(self).expect("serializable"));
    }
}

pub struct Gw {
    pub aliases: std::collections::BTreeMap<String, String>,
    pub rep_path: PathBuf,
    pub client: reqwest::Client,
    pub rpc: String,
    pub wallet_path: PathBuf,
    pub book_path: PathBuf,
    pub profile: SecurityProfile,
    pub channel_credits: u64,
    pub channel_blocks: u64,
}

struct Shared {
    gw: Gw,
    /// requests are handled one at a time: channel accounting and wallet writes are sequential
    lock: Mutex<()>,
}

#[derive(Clone)]
struct Sku {
    sku_id: String,
    provider_id: String,
    endpoint: String,
    price_um: u64,
    tokens_per_credit: u64,
    available: u64,
}

impl Gw {
    fn cx(&self) -> Ctx<'_> {
        Ctx { client: &self.client, rpc: &self.rpc, wallet_path: &self.wallet_path, profile: self.profile }
    }

    /// Provider SKUs for `model` (model id or local alias), best first.
    async fn candidates(&self, model: &str) -> Result<Vec<Sku>> {
        let id = match self.aliases.get(model) {
            Some(id) => id.clone(),
            None if model.len() == 64 && hex::decode(model).is_ok() => model.to_ascii_lowercase(),
            None => bail!("model {model:?} is not a model id or a local --alias (hub names are not unique, so they never route)"),
        };
        let v: serde_json::Value = self.client.get(format!("{}/compute/models", self.rpc)).send().await?.error_for_status()?.json().await?;
        let m = v["models"]
            .as_array()
            .and_then(|a| a.iter().find(|m| m["model_id"] == id.as_str()))
            .ok_or_else(|| anyhow!("model {id} is not in the hub registry"))?;
        let mut out: Vec<Sku> = m["skus"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| {
                Some(Sku {
                    sku_id: s["sku_id"].as_str()?.to_string(),
                    provider_id: s["provider_id"].as_str()?.to_string(),
                    endpoint: s["endpoint"].as_str()?.trim_end_matches('/').to_string(),
                    price_um: s["price_um"].as_u64()?,
                    tokens_per_credit: s["ai_tokens_per_credit"].as_u64()?.max(1),
                    available: s["available_credits"].as_u64().unwrap_or(0),
                })
            })
            .collect();
        // providers with strikes go last; then fewer failures; then price per AI token
        // (price_um / tokens_per_credit, compared by cross-multiplying)
        let rep = Reputation::load(&self.rep_path);
        let rec = |s: &Sku| rep.providers.get(&s.provider_id).cloned().unwrap_or_default();
        out.sort_by(|a, b| {
            let (ra, rb) = (rec(a), rec(b));
            (ra.strikes > 0, ra.failures.saturating_sub(ra.ok))
                .cmp(&(rb.strikes > 0, rb.failures.saturating_sub(rb.ok)))
                .then((a.price_um as u128 * b.tokens_per_credit as u128).cmp(&(b.price_um as u128 * a.tokens_per_credit as u128)))
        });
        if out.is_empty() {
            bail!("no provider with an endpoint serves {model}");
        }
        Ok(out)
    }

    fn credits_held(&self, sku_id: &str) -> Result<u64> {
        let wf = PqWalletFile::load(&self.wallet_path).map_err(|e| anyhow!("{e}"))?;
        let denom = credit_denom(&parse_id(sku_id)?);
        Ok(wf.notes.iter().filter(|n| !n.spent && n.denom == denom).map(|n| n.note.amount).sum())
    }

    /// An open channel (id) to one of `cands`, opening one (and minting credits) if needed.
    async fn channel_for(&self, cands: &[Sku], book: &mut ComputeBook) -> Result<(String, Sku)> {
        // reuse an open channel, but never one with a struck provider while a clean one exists
        // (`cands` is ranked: struck providers last)
        let rep = Reputation::load(&self.rep_path);
        let struck = |s: &Sku| rep.providers.get(&s.provider_id).map_or(false, |r| r.strikes > 0);
        let clean_exists = cands.iter().any(|s| !struck(s));
        for s in cands {
            if clean_exists && struck(s) {
                continue;
            }
            if let Some((id, _)) = book.channels.iter().find(|(_, c)| c.sku == s.sku_id && !c.done && c.consumed < c.credits) {
                return Ok((id.clone(), s.clone()));
            }
        }
        let size_for = |s: &Sku| {
            let trusted = rep.providers.get(&s.provider_id).map_or(false, |r| r.ok >= PROBATION_REQUESTS && r.strikes == 0);
            if trusted { (self.channel_credits, self.channel_blocks) } else { (self.channel_credits.min(PROBATION_CREDITS), self.channel_blocks.min(PROBATION_BLOCKS)) }
        };
        let n = size_for(&cands[0]).0;
        let held_by: Vec<u64> = cands.iter().map(|s| self.credits_held(&s.sku_id).unwrap_or(0)).collect();
        let (i, s) = cands
            .iter()
            .enumerate()
            .find(|(i, s)| held_by[*i] >= n || s.available >= n - held_by[*i])
            .ok_or_else(|| anyhow!("no provider has capacity for {n} more credits"))?;
        let (n, blocks) = size_for(s);
        let cx = self.cx();
        let sid = parse_id(&s.sku_id)?;
        let um = asset_id_from_denom(UM);
        let credit = credit_asset_id(&sid);
        let denom = credit_denom(&sid);
        if held_by[i] < n {
            let need = n - held_by[i];
            let um_paid = need.checked_mul(s.price_um).ok_or_else(|| anyhow!("amount overflows"))?;
            cx.run(&[(UM, um_paid)], vec![(denom.clone(), need, credit)], vec![ExternalValueFlow::ComputeCreditMint { sku_id: sid, um_asset_id: um, credit_asset_id: credit, credits: need, um_paid }]).await?;
            tracing::info!(sku = %s.sku_id, need, um_paid, "minted credits");
        }
        let height = super::get_status(&self.client, &self.rpc).await?.height;
        let cid = channel_id_from_nonce(&super::random_32());
        let seed = super::random_32();
        let nft = channel_nft_asset_id(&cid);
        cx.run(
            &[(&denom, n)],
            vec![(format!("computechannel_{}", hex::encode(cid)), 1, nft)],
            vec![ExternalValueFlow::ComputeChannelOpen {
                channel_id: cid,
                sku_id: sid,
                credit_asset_id: credit,
                credits: n,
                hash_root: chain_hash(&seed, n),
                expiry_height: height + blocks,
                channel_nft_id: nft,
            }],
        )
        .await?;
        let id = hex::encode(cid);
        book.channels.insert(id.clone(), BuyerChannel { sku: s.sku_id.clone(), credits: n, seed: hex::encode(seed), consumed: 0, done: false });
        book.save(&self.book_path)?;
        tracing::info!(channel = %id, sku = %s.sku_id, credits = n, "opened channel");
        Ok((id, s.clone()))
    }

    async fn chat(&self, mut body: serde_json::Value) -> Result<(StatusCode, serde_json::Value)> {
        let model = body["model"].as_str().ok_or_else(|| anyhow!("request has no model"))?.to_string();
        let max_tokens = body["max_tokens"].as_u64().unwrap_or(DEFAULT_MAX_TOKENS).clamp(1, DEFAULT_MAX_TOKENS * 32);
        body["max_tokens"] = max_tokens.into();
        let msgs = body["messages"].as_array().cloned().unwrap_or_default();
        let prompt_bytes: u64 = msgs.iter().map(|m| m["content"].as_str().map_or(0, |c| c.len() as u64)).sum();
        let prompt_bound = prompt_bytes + PROMPT_SLACK_TOKENS + PER_MESSAGE_SLACK_TOKENS * msgs.len() as u64;
        let cands = self.candidates(&model).await?;
        for _attempt in 0..2 {
            let mut book = ComputeBook::load(&self.book_path)?;
            let (cid, sku) = self.channel_for(&cands, &mut book).await?;
            let ch = book.channels.get(&cid).cloned().expect("just found");
            let mut req = self.client.post(format!("{}/v1/chat/completions", sku.endpoint)).json(&body).header("x-compute-channel", &cid).header("x-compute-paid-units", ch.consumed.to_string());
            if ch.consumed > 0 {
                req = req.header("x-compute-token", hex::encode(payword_token(&parse_id(&ch.seed)?, ch.credits, ch.consumed)));
            }
            let mut rep = Reputation::load(&self.rep_path);
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    rep.providers.entry(sku.provider_id.clone()).or_default().failures += 1;
                    rep.save(&self.rep_path);
                    return Err(e.into());
                }
            };
            let status = resp.status();
            let request_units = resp.headers().get("x-compute-request-units").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
            let text = resp.text().await?;
            if status == reqwest::StatusCode::PAYMENT_REQUIRED {
                // exhausted, expiring, settled, or it wants payment we decided not to make
                tracing::warn!(channel = %cid, reason = %text, "provider refused channel");
                let r = rep.providers.entry(sku.provider_id.clone()).or_default();
                if text.contains("pay for") {
                    r.strikes += 1; // demands units beyond what we verified
                } else {
                    r.failures += 1;
                }
                rep.save(&self.rep_path);
                if let Some(c) = book.channels.get_mut(&cid) {
                    c.done = true;
                }
                book.save(&self.book_path)?;
                continue;
            }
            let mut v: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "error": text }));
            if !status.is_success() {
                rep.providers.entry(sku.provider_id.clone()).or_default().failures += 1;
                rep.save(&self.rep_path);
                return Ok((StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY), v));
            }
            // bound what we owe: a token is at least one byte (byte-level BPE)
            let completion_bytes: u64 = v["choices"]
                .as_array()
                .map(|cs| cs.iter().map(|c| c["message"]["content"].as_str().map_or(0, |t| t.len() as u64)).sum())
                .unwrap_or(0);
            let bound_tokens = prompt_bound + (completion_bytes + 8).min(max_tokens);
            let bound_units = bound_tokens.div_ceil(sku.tokens_per_credit);
            let claimed = request_units.unwrap_or(bound_units);
            let units = claimed.min(bound_units);
            let r = rep.providers.entry(sku.provider_id.clone()).or_default();
            if claimed > bound_units {
                r.strikes += 1;
                tracing::warn!(provider = %sku.provider_id, claimed, bound_units, "provider over-reported usage");
            } else {
                r.ok += 1;
            }
            rep.save(&self.rep_path);
            let mut final_pay = None;
            if let Some(b) = book.channels.get_mut(&cid) {
                b.consumed = (b.consumed + units).min(b.credits);
                if b.consumed == b.credits {
                    // no later request will carry this payment: pay the last units now
                    b.done = true;
                    final_pay = Some((b.consumed, payword_token(&parse_id(&b.seed)?, b.credits, b.consumed)));
                }
            }
            book.save(&self.book_path)?;
            if let Some((units, token)) = final_pay {
                let r = self
                    .client
                    .post(format!("{}/v1/compute/pay", sku.endpoint))
                    .header("x-compute-channel", &cid)
                    .header("x-compute-paid-units", units.to_string())
                    .header("x-compute-token", hex::encode(token))
                    .send()
                    .await;
                if let Err(e) = r.and_then(|r| r.error_for_status()) {
                    tracing::warn!(channel = %cid, error = %e, "final payment not delivered");
                }
            }
            v["penumbra_gateway"] = serde_json::json!({ "provider": sku.provider_id, "paid_units": units, "claimed_units": claimed, "bound_units": bound_units });
            return Ok((StatusCode::OK, v));
        }
        bail!("providers refused two channels in a row")
    }
}

async fn chat(State(s): State<Arc<Shared>>, Json(body): Json<serde_json::Value>) -> impl IntoResponse {
    let _g = s.lock.lock().await;
    match s.gw.chat(body).await {
        Ok((code, v)) => (code, Json(v)),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({ "error": { "message": format!("{e:#}") } }))),
    }
}

async fn models(State(s): State<Arc<Shared>>) -> impl IntoResponse {
    let v: serde_json::Value = match s.gw.client.get(format!("{}/compute/models", s.gw.rpc)).send().await {
        Ok(r) => r.json().await.unwrap_or_default(),
        Err(_) => serde_json::Value::Null,
    };
    let data: Vec<_> = v["models"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m["skus"].as_array().map_or(false, |a| !a.is_empty()))
        .map(|m| serde_json::json!({ "id": m["model_id"], "object": "model", "name": m["name"] }))
        .collect();
    Json(serde_json::json!({ "object": "list", "data": data }))
}

pub async fn serve(gw: Gw, bind: SocketAddr) -> Result<()> {
    println!("penumbra-2 compute gateway on http://{bind}/v1 (OpenAI-compatible)");
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(models))
        .with_state(Arc::new(Shared { gw, lock: Mutex::new(()) }));
    axum::serve(tokio::net::TcpListener::bind(bind).await?, app).await?;
    Ok(())
}
