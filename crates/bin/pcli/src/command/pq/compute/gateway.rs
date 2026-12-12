//! `pcli pq compute gateway`: a local OpenAI-compatible endpoint that pays penumbra-2 compute
//! providers from this wallet. Point any OpenAI client at `http://127.0.0.1:8787/v1`.
//!
//! For each request: resolve `model` (hub name or id) to the cheapest provider SKU with an
//! endpoint; reuse an open channel to it or mint credits and open one; send the request with a
//! PayWord token for all units consumed so far; record the units the provider reports.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::{get, post}, Json, Router};
use penumbra_pq_pool::compute::{chain_hash, channel_id_from_nonce, channel_nft_asset_id, credit_asset_id, credit_denom, payword_token};
use penumbra_pq_pool::{asset_id_from_denom, ExternalValueFlow, PqWalletFile, SecurityProfile};
use tokio::sync::Mutex;

use super::{parse_id, BuyerChannel, ComputeBook, Ctx, UM};

pub struct Gw {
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
    endpoint: String,
    price_um: u64,
    tokens_per_credit: u64,
    available: u64,
}

impl Gw {
    fn cx(&self) -> Ctx<'_> {
        Ctx { client: &self.client, rpc: &self.rpc, wallet_path: &self.wallet_path, profile: self.profile }
    }

    /// Provider SKUs for `model` (hub name or id), cheapest per AI token first.
    async fn candidates(&self, model: &str) -> Result<Vec<Sku>> {
        let v: serde_json::Value = self.client.get(format!("{}/compute/models", self.rpc)).send().await?.error_for_status()?.json().await?;
        let m = v["models"]
            .as_array()
            .and_then(|a| a.iter().find(|m| m["model_id"] == model || m["name"] == model))
            .ok_or_else(|| anyhow!("model {model} is not in the hub registry"))?;
        let mut out: Vec<Sku> = m["skus"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| {
                Some(Sku {
                    sku_id: s["sku_id"].as_str()?.to_string(),
                    endpoint: s["endpoint"].as_str()?.trim_end_matches('/').to_string(),
                    price_um: s["price_um"].as_u64()?,
                    tokens_per_credit: s["ai_tokens_per_credit"].as_u64()?.max(1),
                    available: s["available_credits"].as_u64().unwrap_or(0),
                })
            })
            .collect();
        // price per AI token = price_um / tokens_per_credit; compare by cross-multiplying
        out.sort_by(|a, b| (a.price_um as u128 * b.tokens_per_credit as u128).cmp(&(b.price_um as u128 * a.tokens_per_credit as u128)));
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
        for s in cands {
            if let Some((id, _)) = book.channels.iter().find(|(_, c)| c.sku == s.sku_id && !c.done && c.consumed < c.credits) {
                return Ok((id.clone(), s.clone()));
            }
        }
        let n = self.channel_credits;
        let held_by: Vec<u64> = cands.iter().map(|s| self.credits_held(&s.sku_id).unwrap_or(0)).collect();
        let (i, s) = cands
            .iter()
            .enumerate()
            .find(|(i, s)| held_by[*i] >= n || s.available >= n - held_by[*i])
            .ok_or_else(|| anyhow!("no provider has capacity for {n} more credits"))?;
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
                expiry_height: height + self.channel_blocks,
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

    async fn chat(&self, body: serde_json::Value) -> Result<(StatusCode, serde_json::Value)> {
        let model = body["model"].as_str().ok_or_else(|| anyhow!("request has no model"))?.to_string();
        let cands = self.candidates(&model).await?;
        for _attempt in 0..2 {
            let mut book = ComputeBook::load(&self.book_path)?;
            let (cid, sku) = self.channel_for(&cands, &mut book).await?;
            let ch = book.channels.get(&cid).cloned().expect("just found");
            let mut req = self.client.post(format!("{}/v1/chat/completions", sku.endpoint)).json(&body).header("x-compute-channel", &cid).header("x-compute-paid-units", ch.consumed.to_string());
            if ch.consumed > 0 {
                req = req.header("x-compute-token", hex::encode(payword_token(&parse_id(&ch.seed)?, ch.credits, ch.consumed)));
            }
            let resp = req.send().await?;
            let status = resp.status();
            let consumed = resp.headers().get("x-compute-consumed-units").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
            let text = resp.text().await?;
            if status == reqwest::StatusCode::PAYMENT_REQUIRED {
                // exhausted, expiring or settled: retire the channel and try a fresh one
                tracing::warn!(channel = %cid, reason = %text, "provider refused channel");
                if let Some(c) = book.channels.get_mut(&cid) {
                    c.done = true;
                }
                book.save(&self.book_path)?;
                continue;
            }
            if let (true, Some(c)) = (status.is_success(), consumed) {
                let mut final_pay = None;
                if let Some(b) = book.channels.get_mut(&cid) {
                    // the provider can only report within the channel; never pay more than it holds
                    b.consumed = c.min(b.credits).max(b.consumed);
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
            }
            let v = serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "error": text }));
            return Ok((StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY), v));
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
        .map(|m| serde_json::json!({ "id": m["name"], "object": "model", "model_id": m["model_id"] }))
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
