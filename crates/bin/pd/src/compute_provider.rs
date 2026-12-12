//! `pd compute-provider`: a provider's paid front for an OpenAI-compatible model server.
//!
//! Each request names a penumbra-2 compute channel and carries a PayWord token for every unit
//! consumed so far (`x-compute-channel`, `x-compute-paid-units`, `x-compute-token`). The proxy
//! serves only if all earlier usage is paid (pay-after: the provider risks at most one request),
//! caps the request at the channel's remaining credits, meters `usage.total_tokens` into units
//! (`ceil(tokens / ai_tokens_per_credit)`), and keeps the deepest token for settlement
//! (`pcli pq compute settle-proxy`). Upstream token counts are the provider's report: buyers are
//! protected by the per-request cap and by switching providers, not by verification.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use penumbra_pq_pool::compute::chain_hash;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// Stop serving a channel this many blocks before it expires, so settlement still lands in time.
const EXPIRY_MARGIN_BLOCKS: u64 = 60;

#[derive(Clone, Serialize, Deserialize)]
struct ChannelState {
    sku_id: String,
    credits: u64,
    hash_root: String,
    expiry_height: u64,
    ai_tokens_per_credit: u64,
    model_id: String,
    consumed_units: u64,
    paid_units: u64,
    /// Deepest token received (pays for `paid_units`).
    token: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct ProviderBook {
    channels: BTreeMap<String, ChannelState>,
}

struct Inner {
    book: ProviderBook,
}

#[derive(Clone)]
struct Prov {
    inner: Arc<Mutex<Inner>>,
    state_path: PathBuf,
    provider_id: String,
    pq_rpc: String,
    upstream: String,
    /// model id hex -> upstream model name
    serve: BTreeMap<String, String>,
    http: reqwest::Client,
}

type Err = (StatusCode, String);

fn err(code: StatusCode, msg: impl Into<String>) -> Err {
    (code, msg.into())
}

fn header<'a>(h: &'a HeaderMap, k: &str) -> Option<&'a str> {
    h.get(k).and_then(|v| v.to_str().ok())
}

impl Prov {
    async fn rpc(&self, path: &str) -> Result<serde_json::Value, Err> {
        self.http
            .get(format!("{}{path}", self.pq_rpc))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| err(StatusCode::BAD_GATEWAY, format!("penumbra-2 rpc: {e}")))?
            .json()
            .await
            .map_err(|e| err(StatusCode::BAD_GATEWAY, format!("penumbra-2 rpc: {e}")))
    }

    /// Load a channel of ours from chain state.
    async fn fetch_channel(&self, cid: &str) -> Result<ChannelState, Err> {
        let m = self.rpc("/compute/market").await?;
        let ch = m["channels"]
            .as_array()
            .and_then(|a| a.iter().find(|c| c["channel_id"] == cid))
            .ok_or_else(|| err(StatusCode::PAYMENT_REQUIRED, "unknown or closed channel"))?;
        if !ch["settled_units"].is_null() {
            return Err(err(StatusCode::PAYMENT_REQUIRED, "channel already settled"));
        }
        let sku_id = ch["sku_id"].as_str().unwrap_or_default().to_string();
        let sku = m["skus"]
            .as_array()
            .and_then(|a| a.iter().find(|s| s["sku_id"] == sku_id.as_str()))
            .ok_or_else(|| err(StatusCode::PAYMENT_REQUIRED, "unknown sku"))?;
        if sku["provider_id"] != self.provider_id.as_str() {
            return Err(err(StatusCode::PAYMENT_REQUIRED, "channel is not with this provider"));
        }
        Ok(ChannelState {
            sku_id,
            credits: ch["credits"].as_u64().unwrap_or(0),
            hash_root: ch["hash_root"].as_str().unwrap_or_default().to_string(),
            expiry_height: ch["expiry_height"].as_u64().unwrap_or(0),
            ai_tokens_per_credit: sku["ai_tokens_per_credit"].as_u64().unwrap_or(0).max(1),
            model_id: sku["model_id"].as_str().unwrap_or_default().to_string(),
            consumed_units: 0,
            paid_units: 0,
            token: None,
        })
    }

    fn save(&self, book: &ProviderBook) -> Result<(), Err> {
        let tmp = self.state_path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(book).expect("serializable"))
            .and_then(|_| std::fs::rename(&tmp, &self.state_path))
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("save state: {e}")))
    }
}

async fn chat(State(p): State<Prov>, headers: HeaderMap, Json(mut body): Json<serde_json::Value>) -> Result<Response, Err> {
    let cid = header(&headers, "x-compute-channel").ok_or_else(|| err(StatusCode::PAYMENT_REQUIRED, "x-compute-channel missing"))?.to_ascii_lowercase();
    let paid: u64 = header(&headers, "x-compute-paid-units").unwrap_or("0").parse().map_err(|_| err(StatusCode::BAD_REQUEST, "bad x-compute-paid-units"))?;
    let token = header(&headers, "x-compute-token").map(str::to_ascii_lowercase);

    // one request at a time: channel accounting is sequential
    let mut g = p.inner.lock().await;
    let ch = match g.book.channels.get(&cid) {
        Some(c) => c.clone(),
        None => p.fetch_channel(&cid).await?,
    };
    let height = p.rpc("/status").await?["height"].as_u64().unwrap_or(0);
    if height + EXPIRY_MARGIN_BLOCKS >= ch.expiry_height {
        return Err(err(StatusCode::PAYMENT_REQUIRED, "channel is about to expire"));
    }
    let upstream_model = p.serve.get(&ch.model_id).cloned().ok_or_else(|| err(StatusCode::NOT_FOUND, "this provider does not serve the channel's model"))?;

    // payment: everything consumed so far must be paid, by a token at that depth
    if paid < ch.consumed_units {
        return Err(err(StatusCode::PAYMENT_REQUIRED, format!("pay for {} consumed units first", ch.consumed_units)));
    }
    let mut ch = ch;
    if paid > ch.paid_units {
        let t = token.ok_or_else(|| err(StatusCode::PAYMENT_REQUIRED, "x-compute-token missing"))?;
        let tb: [u8; 32] = hex::decode(&t).ok().and_then(|b| b.try_into().ok()).ok_or_else(|| err(StatusCode::BAD_REQUEST, "bad token"))?;
        if paid > ch.credits || hex::encode(chain_hash(&tb, paid)) != ch.hash_root {
            return Err(err(StatusCode::PAYMENT_REQUIRED, "token does not pay for these units"));
        }
        ch.paid_units = paid;
        ch.token = Some(t);
    }
    let remaining = ch.credits - ch.consumed_units;
    if remaining == 0 {
        return Err(err(StatusCode::PAYMENT_REQUIRED, "channel exhausted"));
    }

    // cap the request at what the channel can still pay for
    let cap_tokens = remaining.saturating_mul(ch.ai_tokens_per_credit);
    let asked = body["max_tokens"].as_u64().unwrap_or(cap_tokens);
    body["max_tokens"] = asked.min(cap_tokens).into();
    body["model"] = upstream_model.into();
    body["stream"] = false.into();

    let resp = p
        .http
        .post(format!("{}/chat/completions", p.upstream))
        .json(&body)
        .send()
        .await
        .map_err(|e| err(StatusCode::BAD_GATEWAY, format!("upstream: {e}")))?;
    let status = resp.status();
    let mut out: serde_json::Value = resp.json().await.map_err(|e| err(StatusCode::BAD_GATEWAY, format!("upstream: {e}")))?;
    if !status.is_success() {
        g.book.channels.insert(cid, ch);
        return Ok((StatusCode::BAD_GATEWAY, Json(out)).into_response());
    }
    let tokens = out["usage"]["total_tokens"].as_u64().unwrap_or(0);
    let units = tokens.div_ceil(ch.ai_tokens_per_credit).clamp(1, remaining);
    ch.consumed_units += units;
    out["penumbra_compute"] = serde_json::json!({
        "channel": cid,
        "request_units": units,
        "consumed_units": ch.consumed_units,
        "credits": ch.credits,
    });
    let consumed = ch.consumed_units;
    g.book.channels.insert(cid, ch);
    p.save(&g.book)?;
    Ok((
        [("x-compute-consumed-units", consumed.to_string()), ("x-compute-request-units", units.to_string())],
        Json(out),
    )
        .into_response())
}

/// Payment without a request: the buyer pays for everything consumed (e.g. after the channel's
/// last request, which no later request will pay for).
async fn pay(State(p): State<Prov>, headers: HeaderMap) -> Result<Json<serde_json::Value>, Err> {
    let cid = header(&headers, "x-compute-channel").ok_or_else(|| err(StatusCode::BAD_REQUEST, "x-compute-channel missing"))?.to_ascii_lowercase();
    let paid: u64 = header(&headers, "x-compute-paid-units").unwrap_or("0").parse().map_err(|_| err(StatusCode::BAD_REQUEST, "bad x-compute-paid-units"))?;
    let token = header(&headers, "x-compute-token").ok_or_else(|| err(StatusCode::BAD_REQUEST, "x-compute-token missing"))?.to_ascii_lowercase();
    let mut g = p.inner.lock().await;
    let ch = g.book.channels.get_mut(&cid).ok_or_else(|| err(StatusCode::NOT_FOUND, "unknown channel"))?;
    let tb: [u8; 32] = hex::decode(&token).ok().and_then(|b| b.try_into().ok()).ok_or_else(|| err(StatusCode::BAD_REQUEST, "bad token"))?;
    if paid > ch.credits || hex::encode(chain_hash(&tb, paid)) != ch.hash_root {
        return Err(err(StatusCode::BAD_REQUEST, "token does not pay for these units"));
    }
    if paid > ch.paid_units {
        ch.paid_units = paid;
        ch.token = Some(token);
    }
    let v = serde_json::json!({ "channel": cid, "paid_units": ch.paid_units, "consumed_units": ch.consumed_units });
    p.save(&g.book)?;
    Ok(Json(v))
}

async fn channels(State(p): State<Prov>) -> Json<serde_json::Value> {
    let g = p.inner.lock().await;
    let list: Vec<_> = g
        .book
        .channels
        .iter()
        .map(|(id, c)| serde_json::json!({
            "channel_id": id,
            "consumed_units": c.consumed_units,
            "paid_units": c.paid_units,
            "token": c.token,
            "expiry_height": c.expiry_height,
        }))
        .collect();
    Json(serde_json::json!({ "provider_id": p.provider_id, "channels": list }))
}

async fn models(State(p): State<Prov>) -> Json<serde_json::Value> {
    let data: Vec<_> = p.serve.keys().map(|id| serde_json::json!({ "id": id, "object": "model" })).collect();
    Json(serde_json::json!({ "object": "list", "data": data }))
}

pub async fn run(bind: SocketAddr, upstream: String, pq_rpc: String, provider_id: String, serve: Vec<String>, state: PathBuf) -> Result<()> {
    let mut map = BTreeMap::new();
    for s in serve {
        let (id, name) = s.split_once('=').ok_or_else(|| anyhow!("--serve expects MODEL_ID=UPSTREAM_MODEL"))?;
        map.insert(id.to_ascii_lowercase(), name.to_string());
    }
    let book: ProviderBook = match std::fs::read(&state) {
        Ok(b) => serde_json::from_slice(&b).context("parse provider state")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProviderBook::default(),
        Err(e) => return Err(e.into()),
    };
    tracing::info!(%bind, %upstream, models = map.len(), channels = book.channels.len(), "compute provider serving");
    let p = Prov {
        inner: Arc::new(Mutex::new(Inner { book })),
        state_path: state,
        provider_id: provider_id.to_ascii_lowercase(),
        pq_rpc,
        upstream: upstream.trim_end_matches('/').to_string(),
        serve: map,
        http: reqwest::Client::new(),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(models))
        .route("/provider/channels", get(channels))
        .route("/v1/compute/pay", post(pay))
        .with_state(p);
    axum::serve(tokio::net::TcpListener::bind(bind).await?, app).await?;
    Ok(())
}
