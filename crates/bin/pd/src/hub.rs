//! `pd hub-serve`: content-addressed store for open-source model files.
//!
//! - `PUT /manifests/:model_id`: canonical manifest bytes; stored only if they hash to `model_id`
//!   (and, with `--pq-rpc`, only if the model is published on penumbra-2).
//! - `PUT /blobs/:blake3`: file bytes; accepted only if some stored manifest lists that hash, the
//!   size matches, and the streamed BLAKE3 matches. Nothing else can be stored.
//! - `GET /manifests/:model_id`, `GET /blobs/:blake3`, `GET /models`.
//!
//! Downloads are verified against the manifest by the client, so any mirror is as good as any other.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{Path as UrlPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use futures::StreamExt;
use penumbra_pq_pool::hub::ModelManifest;
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;

#[derive(Clone)]
struct Hub {
    root: PathBuf,
    pq_rpc: Option<String>,
    /// blake3 hex -> expected size, from every stored manifest
    wanted: Arc<RwLock<HashMap<String, u64>>>,
    http: reqwest::Client,
}

type Err = (StatusCode, String);

fn bad(code: StatusCode, msg: impl Into<String>) -> Err {
    (code, msg.into())
}

fn hex32(s: &str) -> Result<String, Err> {
    match hex::decode(s) {
        Ok(b) if b.len() == 32 => Ok(s.to_ascii_lowercase()),
        _ => Err(bad(StatusCode::BAD_REQUEST, "expected 64 hex chars")),
    }
}

impl Hub {
    fn manifest_path(&self, id: &str) -> PathBuf {
        self.root.join("manifests").join(format!("{id}.json"))
    }
    fn blob_path(&self, h: &str) -> PathBuf {
        self.root.join("blobs").join(&h[..2]).join(h)
    }
    async fn index(&self, m: &ModelManifest) {
        let mut w = self.wanted.write().await;
        for f in &m.files {
            w.insert(f.blake3.clone(), f.size);
        }
    }
    async fn published_on_chain(&self, id: &str) -> Result<bool, Err> {
        let Some(rpc) = &self.pq_rpc else { return Ok(true) };
        let v: serde_json::Value = self
            .http
            .get(format!("{rpc}/compute/models"))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| bad(StatusCode::BAD_GATEWAY, format!("penumbra-2 rpc: {e}")))?
            .json()
            .await
            .map_err(|e| bad(StatusCode::BAD_GATEWAY, format!("penumbra-2 rpc: {e}")))?;
        Ok(v["models"].as_array().map_or(false, |a| a.iter().any(|m| m["model_id"] == id)))
    }
}

async fn put_manifest(State(h): State<Hub>, UrlPath(id): UrlPath<String>, body: Bytes) -> Result<StatusCode, Err> {
    let id = hex32(&id)?;
    if body.len() > 4 << 20 {
        return Err(bad(StatusCode::PAYLOAD_TOO_LARGE, "manifest over 4 MiB"));
    }
    let m = ModelManifest::from_canonical_bytes(&body).map_err(|e| bad(StatusCode::BAD_REQUEST, e))?;
    if hex::encode(m.model_id()) != id {
        return Err(bad(StatusCode::BAD_REQUEST, "manifest does not hash to this model id"));
    }
    if !h.published_on_chain(&id).await? {
        return Err(bad(StatusCode::FORBIDDEN, "model is not published on penumbra-2"));
    }
    let p = h.manifest_path(&id);
    tokio::fs::write(&p, &body).await.map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    h.index(&m).await;
    Ok(StatusCode::CREATED)
}

async fn put_blob(State(h): State<Hub>, UrlPath(hash): UrlPath<String>, body: Body) -> Result<StatusCode, Err> {
    let hash = hex32(&hash)?;
    let size = *h
        .wanted
        .read()
        .await
        .get(&hash)
        .ok_or_else(|| bad(StatusCode::FORBIDDEN, "no stored manifest lists this file"))?;
    let dest = h.blob_path(&hash);
    if tokio::fs::metadata(&dest).await.is_ok() {
        return Ok(StatusCode::OK);
    }
    let dir = dest.parent().expect("blob dir");
    tokio::fs::create_dir_all(dir).await.map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let tmp = dir.join(format!("{hash}.part-{}", rand_core::RngCore::next_u64(&mut rand_core::OsRng)));
    let mut f = tokio::fs::File::create(&tmp).await.map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut hasher = blake3::Hasher::new();
    let mut n = 0u64;
    let mut stream = body.into_data_stream();
    let res: Result<(), Err> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| bad(StatusCode::BAD_REQUEST, e.to_string()))?;
            n += chunk.len() as u64;
            if n > size {
                return Err(bad(StatusCode::BAD_REQUEST, "file larger than the manifest says"));
            }
            hasher.update(&chunk);
            f.write_all(&chunk).await.map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        f.sync_all().await.map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if n != size || hasher.finalize().to_hex().as_str() != hash {
            return Err(bad(StatusCode::BAD_REQUEST, "content does not match its hash"));
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    tokio::fs::rename(&tmp, &dest).await.map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(StatusCode::CREATED)
}

async fn get_file(path: PathBuf, content_type: &'static str) -> Result<Response, Err> {
    let f = tokio::fs::File::open(&path).await.map_err(|_| bad(StatusCode::NOT_FOUND, "not here"))?;
    let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    let body = Body::from_stream(tokio_util::io::ReaderStream::with_capacity(f, 1 << 20));
    Ok(([("content-type", content_type), ("content-length", &len.to_string())], body).into_response())
}

async fn get_manifest(State(h): State<Hub>, UrlPath(id): UrlPath<String>) -> Result<Response, Err> {
    get_file(h.manifest_path(&hex32(&id)?), "application/json").await
}

async fn get_blob(State(h): State<Hub>, UrlPath(hash): UrlPath<String>) -> Result<Response, Err> {
    get_file(h.blob_path(&hex32(&hash)?), "application/octet-stream").await
}

async fn list_models(State(h): State<Hub>) -> Result<Json<serde_json::Value>, Err> {
    let mut out = Vec::new();
    let mut rd = tokio::fs::read_dir(h.root.join("manifests")).await.map_err(|e| bad(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else { continue };
        let Ok(bytes) = tokio::fs::read(e.path()).await else { continue };
        let Ok(m) = ModelManifest::from_canonical_bytes(&bytes) else { continue };
        let mut present = 0u64;
        for f in &m.files {
            if tokio::fs::metadata(h.blob_path(&f.blake3)).await.is_ok() {
                present += 1;
            }
        }
        out.push(serde_json::json!({
            "model_id": id,
            "files": m.files.len(),
            "files_present": present,
            "total_bytes": m.total_bytes(),
        }));
    }
    Ok(Json(serde_json::json!({ "models": out })))
}

async fn load_index(root: &Path) -> Result<HashMap<String, u64>> {
    let mut wanted = HashMap::new();
    let mut rd = tokio::fs::read_dir(root.join("manifests")).await?;
    while let Some(e) = rd.next_entry().await? {
        if let Ok(m) = ModelManifest::from_canonical_bytes(&tokio::fs::read(e.path()).await?) {
            for f in m.files {
                wanted.insert(f.blake3, f.size);
            }
        }
    }
    Ok(wanted)
}

pub async fn serve(store: PathBuf, bind: SocketAddr, pq_rpc: Option<String>) -> Result<()> {
    tokio::fs::create_dir_all(store.join("manifests")).await.context("create store")?;
    tokio::fs::create_dir_all(store.join("blobs")).await.context("create store")?;
    let wanted = load_index(&store).await?;
    tracing::info!(store = %store.display(), %bind, files = wanted.len(), pq_rpc = ?pq_rpc, "model hub serving");
    let hub = Hub { root: store, pq_rpc, wanted: Arc::new(RwLock::new(wanted)), http: reqwest::Client::new() };
    let app = Router::new()
        .route("/models", get(list_models))
        .route("/manifests/:id", get(get_manifest).put(put_manifest))
        .route("/blobs/:hash", get(get_blob).put(put_blob))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(hub);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
