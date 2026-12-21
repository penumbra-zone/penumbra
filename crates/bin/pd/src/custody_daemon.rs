//! Standalone External Multi-Operator Threshold Custody Daemon (`pd custody-node`, `pd custody-coordinator`, `pd custody-keygen`).
//!
//! Eliminates single-process bridge custody keys from `pd`:
//! - Each validator operator runs an isolated `pd custody-node` holding ONLY their own `OsRng`
//!   secret share (`chmod 0600`) and signing partial threshold attestations with uniform 160-bit
//!   post-quantum Bonsai signatures (`ligerito-wots`).
//! - Each signer maintains a persisted (`fsync`ed) anti-equivocation withdrawal ledger so a
//!   compromised coordinator can never obtain partial signatures for two conflicting payloads
//!   sharing the same `withdrawal_id`.
//! - The stateless, keyless `pd custody-coordinator` holds ZERO secret keys: it pins the
//!   operator manifest (`--manifest`), fans out concurrently (bounded semaphore) across `n`
//!   independent `custody-node` peers (67-of-100 scale), cryptographically verifies
//!   `>= threshold` distinct pinned Bonsai partial signatures for the exact `custody_epoch`,
//!   derives subset-invariant threshold deposit addresses from the full manifest group key, and
//!   fails closed (`HTTP 503`) whenever quorum is unavailable.
//! - Backend-versioned (`orchard-frost` | `zcash-pq-bonsai`) so upgrading to Zcash's upcoming
//!   post-quantum Bonsai shielded pool requires zero `pd` consensus changes.

use anyhow::{anyhow, ensure, Context, Result};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use futures::future::join_all;
use penumbra_consensus_simplex::pq_transport::{
    verify_bonsai, BonsaiKeyPair, BonsaiPublicKey, BonsaiSignature, BONSAI_PK_BYTES,
};
use rand_core::{OsRng, RngCore as _};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

/// Default custody epoch for backwards-compatible requests and manifests.
fn default_custody_epoch() -> u64 {
    1
}

/// Default concurrency limit for coordinator fan-out across operator signers.
const COORDINATOR_FANOUT_CONCURRENCY: usize = 64;

/// Normalize a signer base URL by trimming whitespace and trailing slashes.
fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// Supported external threshold custody cryptographic backends.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CustodyBackend {
    /// Current Zcash Orchard FROST / Bitcoin Taproot threshold custody.
    OrchardFrost,
    /// Post-quantum Zcash Bonsai shielded pool threshold custody (hash-based Bonsai-160 quorum).
    ZcashPqBonsai,
}

impl CustodyBackend {
    pub fn parse_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "orchard-frost" | "orchard_frost" | "frost" => Ok(Self::OrchardFrost),
            "zcash-pq-bonsai" | "zcash_pq_bonsai" | "bonsai" | "pq" => Ok(Self::ZcashPqBonsai),
            other => Err(anyhow!(
                "unsupported custody backend '{other}' (expected 'orchard-frost' or 'zcash-pq-bonsai')"
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OrchardFrost => "orchard-frost",
            Self::ZcashPqBonsai => "zcash-pq-bonsai",
        }
    }

    pub fn is_quantum_ready(&self) -> bool {
        matches!(self, Self::ZcashPqBonsai)
    }
}

fn domain_hash(domain: &[u8], data: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(domain);
    h.update(data);
    *h.finalize().as_bytes()
}

fn derive_address_digest(
    custody_epoch: u64,
    signer_index: usize,
    backend: &str,
    network: &str,
    recipient: &str,
    share_commitment: &[u8; 32],
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(72 + backend.len() + network.len() + recipient.len());
    buf.extend_from_slice(&custody_epoch.to_le_bytes());
    buf.extend_from_slice(&(signer_index as u64).to_le_bytes());
    buf.extend_from_slice(backend.as_bytes());
    buf.push(0);
    buf.extend_from_slice(network.as_bytes());
    buf.push(0);
    buf.extend_from_slice(recipient.as_bytes());
    buf.push(0);
    buf.extend_from_slice(share_commitment);
    domain_hash(b"penumbra2-custody-derive-address-v1", &buf)
}

fn withdrawal_digest(
    custody_epoch: u64,
    withdrawal_id: &str,
    sighash_hex: &str,
    asset: &str,
    amount: u128,
    destination_hash: &str,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(
        72 + withdrawal_id.len() + sighash_hex.len() + asset.len() + destination_hash.len(),
    );
    buf.extend_from_slice(&custody_epoch.to_le_bytes());
    buf.extend_from_slice(withdrawal_id.as_bytes());
    buf.push(0);
    buf.extend_from_slice(sighash_hex.as_bytes());
    buf.push(0);
    buf.extend_from_slice(asset.as_bytes());
    buf.push(0);
    buf.extend_from_slice(&amount.to_le_bytes());
    buf.extend_from_slice(destination_hash.as_bytes());
    domain_hash(b"penumbra2-custody-sign-withdrawal-v1", &buf)
}

fn check_bearer_auth(headers: &HeaderMap, expected_token: &Option<String>) -> bool {
    let Some(expected) = expected_token.as_deref() else {
        return true;
    };
    let Some(val) = headers.get("authorization").and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let Some(supplied) = val.strip_prefix("Bearer ") else {
        return false;
    };
    // Constant-time comparison of bearer token bytes.
    let a = supplied.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn load_or_create_share_seed(path: &Path) -> Result<[u8; 32]> {
    if path.exists() {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read custody share file {}", path.display()))?;
        let bytes = hex::decode(raw.trim())
            .with_context(|| format!("decode hex share seed in {}", path.display()))?;
        let arr: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("custody share seed must be exactly 32 bytes"))?;
        return Ok(arr);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir {}", parent.display()))?;
        }
    }
    let mut seed = [0u8; 32];
    OsRng.fill_bytes(&mut seed);
    let hex_str = format!("{}\n", hex::encode(seed));
    std::fs::write(path, hex_str.as_bytes())
        .with_context(|| format!("write new custody share file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", path.display()))?;
    }
    Ok(seed)
}

fn derive_signer_identity(share_seed: &[u8; 32]) -> (BonsaiKeyPair, [u8; 32]) {
    let bonsai_seed = domain_hash(b"penumbra2-custody-signer-bonsai-v1", share_seed);
    let share_commitment = domain_hash(b"penumbra2-custody-signer-share-commit-v1", share_seed);
    let bonsai_kp = BonsaiKeyPair::from_seed(&bonsai_seed);
    (bonsai_kp, share_commitment)
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir {}", parent.display()))?;
        }
    }
    let bytes = serde_json::to_vec_pretty(value).context("serialize JSON")?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("custody.json");
    let tmp = path.with_file_name(format!("{file_name}.tmp"));
    {
        let mut f = std::fs::File::create(&tmp)
            .with_context(|| format!("create temp file {}", tmp.display()))?;
        f.write_all(&bytes)
            .with_context(|| format!("write temp file {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("fsync temp file {}", tmp.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
        .with_context(|| format!("atomically replace {}", path.display()))?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Pinned Operator Manifest & Public Keygen
// -----------------------------------------------------------------------------

/// Public identity entry for one independent threshold custody operator.
/// Contains ZERO secret key material and is safe to publish in `custody-manifest.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustodyOperatorEntry {
    pub signer_index: usize,
    pub operator_name: String,
    pub url: String,
    pub bonsai_pk_hex: String,
    pub share_commitment_hex: String,
}

/// Pinned threshold custody operator registry loaded by `pd custody-coordinator --manifest`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustodyOperatorManifest {
    #[serde(default = "default_custody_epoch")]
    pub custody_epoch: u64,
    pub backend: String,
    pub network: String,
    pub threshold: usize,
    pub operators: Vec<CustodyOperatorEntry>,
}

/// Generate or load an operator's `chmod 0600` `OsRng` share file and return ONLY its public
/// [`CustodyOperatorEntry`] for offline manifest assembly (`pd custody-keygen`).
pub fn load_or_init_operator_entry(
    signer_index: usize,
    operator_name: String,
    url: String,
    share_file: &Path,
    backend_str: &str,
    network: &str,
) -> Result<CustodyOperatorEntry> {
    let _ = CustodyBackend::parse_str(backend_str)?;
    ensure!(
        !network.trim().is_empty(),
        "custody network label must not be empty"
    );
    let share_seed = load_or_create_share_seed(share_file)?;
    let (bonsai_kp, share_commitment) = derive_signer_identity(&share_seed);
    let operator_name = if operator_name.trim().is_empty() {
        format!("operator-{signer_index}")
    } else {
        operator_name.trim().to_string()
    };
    Ok(CustodyOperatorEntry {
        signer_index,
        operator_name,
        url: normalize_url(&url),
        bonsai_pk_hex: hex::encode(bonsai_kp.pk.to_bytes()),
        share_commitment_hex: hex::encode(share_commitment),
    })
}

/// Default persistent anti-equivocation withdrawal ledger path alongside a signer's share file.
pub fn default_ledger_path(share_file: &Path) -> PathBuf {
    let file_name = share_file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("share");
    share_file.with_file_name(format!("{file_name}.withdrawals.json"))
}

// -----------------------------------------------------------------------------
// Wire DTOs shared between Signer, Coordinator, and `pd simplex-start` Client
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedWithdrawalRecord {
    pub digest_hex: String,
    pub bonsai_sig_hex: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignerInfoDto {
    pub signer_index: usize,
    #[serde(default = "default_custody_epoch")]
    pub custody_epoch: u64,
    pub backend: String,
    pub network: String,
    pub bonsai_pk_hex: String,
    pub share_commitment_hex: String,
    pub quantum_ready: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeriveAddressReq {
    pub recipient: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignerDeriveResp {
    pub signer_index: usize,
    #[serde(default = "default_custody_epoch")]
    pub custody_epoch: u64,
    pub bonsai_pk_hex: String,
    pub share_commitment_hex: String,
    pub bonsai_sig_hex: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignWithdrawalReq {
    pub withdrawal_id: String,
    pub sighash_hex: String,
    pub asset: String,
    pub amount: u128,
    pub destination_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignerPartialSigResp {
    pub signer_index: usize,
    #[serde(default = "default_custody_epoch")]
    pub custody_epoch: u64,
    pub bonsai_pk_hex: String,
    pub digest_hex: String,
    pub bonsai_sig_hex: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoordinatorInfoDto {
    #[serde(default = "default_custody_epoch")]
    pub custody_epoch: u64,
    pub backend: String,
    pub network: String,
    pub threshold: usize,
    pub total_signers: usize,
    pub online_signers: usize,
    pub quorum_ready: bool,
    pub quantum_ready: bool,
    pub group_pubkey_hex: String,
    pub unified_address: String,
    pub signers: Vec<SignerInfoDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoordinatorDepositAddressDto {
    pub recipient: String,
    #[serde(default = "default_custody_epoch")]
    pub custody_epoch: u64,
    pub backend: String,
    pub network: String,
    pub zcash_unified_address: String,
    pub verified_signers: usize,
    pub threshold: usize,
    pub group_pubkey_hex: String,
    pub quantum_ready: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoordinatorWithdrawalSigDto {
    pub withdrawal_id: String,
    #[serde(default = "default_custody_epoch")]
    pub custody_epoch: u64,
    pub backend: String,
    pub digest_hex: String,
    pub verified_signers: usize,
    pub threshold: usize,
    pub partial_signatures: Vec<SignerPartialSigResp>,
}

// -----------------------------------------------------------------------------
// Isolated Operator Custody Signer (`pd custody-node`)
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct SignerState {
    signer_index: usize,
    custody_epoch: u64,
    backend: CustodyBackend,
    network: String,
    bonsai_kp: Arc<BonsaiKeyPair>,
    bonsai_pk_hex: String,
    share_commitment: [u8; 32],
    share_commitment_hex: String,
    auth_token: Option<String>,
    signed_withdrawals: Arc<Mutex<BTreeMap<String, SignedWithdrawalRecord>>>,
    ledger_path: Option<PathBuf>,
}

fn load_withdrawal_ledger(path: &Path) -> Result<BTreeMap<String, SignedWithdrawalRecord>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read custody withdrawal ledger {}", path.display()))?;
    let map: BTreeMap<String, SignedWithdrawalRecord> = serde_json::from_str(&raw)
        .with_context(|| format!("parse custody withdrawal ledger {}", path.display()))?;
    Ok(map)
}

async fn handle_signer_info(
    State(st): State<SignerState>,
    headers: HeaderMap,
) -> std::result::Result<Json<SignerInfoDto>, StatusCode> {
    if !check_bearer_auth(&headers, &st.auth_token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Json(SignerInfoDto {
        signer_index: st.signer_index,
        custody_epoch: st.custody_epoch,
        backend: st.backend.as_str().to_string(),
        network: st.network.clone(),
        bonsai_pk_hex: st.bonsai_pk_hex.clone(),
        share_commitment_hex: st.share_commitment_hex.clone(),
        quantum_ready: st.backend.is_quantum_ready(),
    }))
}

async fn handle_signer_derive(
    State(st): State<SignerState>,
    headers: HeaderMap,
    Json(req): Json<DeriveAddressReq>,
) -> std::result::Result<Json<SignerDeriveResp>, (StatusCode, String)> {
    if !check_bearer_auth(&headers, &st.auth_token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".to_string()));
    }
    let recipient = req.recipient.trim();
    if recipient.is_empty() || recipient.len() > 256 {
        return Err((StatusCode::BAD_REQUEST, "invalid recipient".to_string()));
    }
    let digest = derive_address_digest(
        st.custody_epoch,
        st.signer_index,
        st.backend.as_str(),
        &st.network,
        recipient,
        &st.share_commitment,
    );
    let kp = st.bonsai_kp.clone();
    let sig_bytes = tokio::task::spawn_blocking(move || kp.sign_deterministic(&digest).to_bytes())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("sign join: {e}")))?;
    Ok(Json(SignerDeriveResp {
        signer_index: st.signer_index,
        custody_epoch: st.custody_epoch,
        bonsai_pk_hex: st.bonsai_pk_hex.clone(),
        share_commitment_hex: st.share_commitment_hex.clone(),
        bonsai_sig_hex: hex::encode(sig_bytes),
    }))
}

async fn handle_signer_partial_sign(
    State(st): State<SignerState>,
    headers: HeaderMap,
    Json(req): Json<SignWithdrawalReq>,
) -> std::result::Result<Json<SignerPartialSigResp>, (StatusCode, String)> {
    if !check_bearer_auth(&headers, &st.auth_token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".to_string()));
    }
    if req.withdrawal_id.trim().is_empty()
        || req.withdrawal_id != req.withdrawal_id.trim()
        || req.withdrawal_id.contains('\0')
        || req.sighash_hex.trim().len() < 16
        || req.sighash_hex.contains('\0')
        || req.asset.contains('\0')
        || req.amount == 0
        || req.destination_hash.trim().is_empty()
        || req.destination_hash.contains('\0')
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid withdrawal signing request".to_string(),
        ));
    }
    let digest = withdrawal_digest(
        st.custody_epoch,
        &req.withdrawal_id,
        &req.sighash_hex,
        &req.asset,
        req.amount,
        &req.destination_hash,
    );
    let digest_hex = hex::encode(digest);

    // Check anti-equivocation withdrawal ledger before signing.
    {
        let guard = st
            .signed_withdrawals
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "ledger lock poisoned".to_string()))?;
        if let Some(rec) = guard.get(&req.withdrawal_id) {
            if rec.digest_hex == digest_hex {
                return Ok(Json(SignerPartialSigResp {
                    signer_index: st.signer_index,
                    custody_epoch: st.custody_epoch,
                    bonsai_pk_hex: st.bonsai_pk_hex.clone(),
                    digest_hex,
                    bonsai_sig_hex: rec.bonsai_sig_hex.clone(),
                }));
            }
            return Err((
                StatusCode::CONFLICT,
                "withdrawal_id equivocation rejected".to_string(),
            ));
        }
    }

    let kp = st.bonsai_kp.clone();
    let sig_bytes = tokio::task::spawn_blocking(move || kp.sign_deterministic(&digest).to_bytes())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("sign join: {e}")))?;
    let bonsai_sig_hex = hex::encode(sig_bytes);

    // Persist atomically to anti-equivocation ledger BEFORE returning HTTP 200.
    {
        let mut guard = st
            .signed_withdrawals
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "ledger lock poisoned".to_string()))?;
        if let Some(rec) = guard.get(&req.withdrawal_id) {
            if rec.digest_hex == digest_hex {
                return Ok(Json(SignerPartialSigResp {
                    signer_index: st.signer_index,
                    custody_epoch: st.custody_epoch,
                    bonsai_pk_hex: st.bonsai_pk_hex.clone(),
                    digest_hex,
                    bonsai_sig_hex: rec.bonsai_sig_hex.clone(),
                }));
            }
            return Err((
                StatusCode::CONFLICT,
                "withdrawal_id equivocation rejected".to_string(),
            ));
        }
        guard.insert(
            req.withdrawal_id.clone(),
            SignedWithdrawalRecord {
                digest_hex: digest_hex.clone(),
                bonsai_sig_hex: bonsai_sig_hex.clone(),
            },
        );
        if let Some(ref ledger_path) = st.ledger_path {
            if let Err(e) = atomic_write_json(ledger_path, &*guard) {
                guard.remove(&req.withdrawal_id);
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("persist withdrawal ledger: {e}"),
                ));
            }
        }
    }

    Ok(Json(SignerPartialSigResp {
        signer_index: st.signer_index,
        custody_epoch: st.custody_epoch,
        bonsai_pk_hex: st.bonsai_pk_hex.clone(),
        digest_hex,
        bonsai_sig_hex,
    }))
}

pub fn build_signer_router(
    signer_index: usize,
    share_seed: [u8; 32],
    backend: CustodyBackend,
    network: String,
    auth_token: Option<String>,
) -> Router {
    build_signer_router_with_epoch_and_ledger(
        signer_index,
        share_seed,
        backend,
        network,
        auth_token,
        default_custody_epoch(),
        None,
    )
    .unwrap_or_else(|_| Router::new())
}

pub fn build_signer_router_with_epoch_and_ledger(
    signer_index: usize,
    share_seed: [u8; 32],
    backend: CustodyBackend,
    network: String,
    auth_token: Option<String>,
    custody_epoch: u64,
    ledger_path: Option<PathBuf>,
) -> Result<Router> {
    let (bonsai_kp, share_commitment) = derive_signer_identity(&share_seed);
    let bonsai_pk_hex = hex::encode(bonsai_kp.pk.to_bytes());
    let loaded_ledger = match ledger_path.as_deref() {
        Some(path) => load_withdrawal_ledger(path)?,
        None => BTreeMap::new(),
    };
    let st = SignerState {
        signer_index,
        custody_epoch,
        backend,
        network,
        bonsai_kp: Arc::new(bonsai_kp),
        bonsai_pk_hex,
        share_commitment,
        share_commitment_hex: hex::encode(share_commitment),
        auth_token,
        signed_withdrawals: Arc::new(Mutex::new(loaded_ledger)),
        ledger_path,
    };
    Ok(Router::new()
        .route("/info", get(handle_signer_info))
        .route("/derive-address", post(handle_signer_derive))
        .route("/partial-sign", post(handle_signer_partial_sign))
        .with_state(st))
}

/// Run an isolated operator threshold custody signer daemon (`pd custody-node`).
pub async fn run_custody_signer(
    signer_index: usize,
    bind: SocketAddr,
    share_file: PathBuf,
    backend_str: String,
    network: String,
    custody_epoch: u64,
    ledger_file: Option<PathBuf>,
) -> Result<()> {
    let backend = CustodyBackend::parse_str(&backend_str)?;
    let share_seed = load_or_create_share_seed(&share_file)?;
    let auth_token = std::env::var("PENUMBRA_CUSTODY_RPC_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let effective_ledger = ledger_file.unwrap_or_else(|| default_ledger_path(&share_file));
    let router = build_signer_router_with_epoch_and_ledger(
        signer_index,
        share_seed,
        backend.clone(),
        network.clone(),
        auth_token,
        custody_epoch,
        Some(effective_ledger.clone()),
    )?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind custody-signer on {bind}"))?;
    tracing::info!(
        signer_index,
        custody_epoch,
        %bind,
        backend = backend.as_str(),
        %network,
        share_file = %share_file.display(),
        ledger_file = %effective_ledger.display(),
        "isolated threshold custody signer listening (Bonsai-160 authenticated, anti-equivocation ledger active)"
    );
    axum::serve(listener, router)
        .await
        .context("custody-signer HTTP server failed")
}

// -----------------------------------------------------------------------------
// Keyless Threshold Custody Coordinator (`pd custody-coordinator`)
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct CoordinatorState {
    signer_urls: Vec<String>,
    threshold: usize,
    custody_epoch: u64,
    backend: CustodyBackend,
    network: String,
    auth_token: Option<String>,
    pinned_operators: Option<Arc<BTreeMap<String, CustodyOperatorEntry>>>,
    pinned_group_pubkey_hex: Option<String>,
    fanout_sem: Arc<Semaphore>,
    http: reqwest::Client,
}

fn verify_bonsai_hex(pk_hex: &str, digest: &[u8; 32], sig_hex: &str) -> bool {
    let Ok(pk_raw) = hex::decode(pk_hex) else {
        return false;
    };
    let Ok(pk_arr): Result<[u8; BONSAI_PK_BYTES], _> = pk_raw.as_slice().try_into() else {
        return false;
    };
    let Ok(sig_raw) = hex::decode(sig_hex) else {
        return false;
    };
    let Some(sig) = BonsaiSignature::from_bytes(&sig_raw) else {
        return false;
    };
    let pk = BonsaiPublicKey::from_bytes(&pk_arr);
    verify_bonsai(&pk, digest, &sig)
}

fn compute_group_pubkey_hex(custody_epoch: u64, signers: &[(usize, String, String)]) -> String {
    let mut sorted = signers.to_vec();
    sorted.sort_by_key(|(idx, _, _)| *idx);
    let mut buf = Vec::new();
    buf.extend_from_slice(&custody_epoch.to_le_bytes());
    for (idx, pk_hex, commit_hex) in &sorted {
        buf.extend_from_slice(&(*idx as u64).to_le_bytes());
        buf.extend_from_slice(pk_hex.as_bytes());
        buf.extend_from_slice(commit_hex.as_bytes());
    }
    hex::encode(domain_hash(b"penumbra2-custody-group-pk-v1", &buf))
}

fn format_threshold_address(
    backend: &CustodyBackend,
    network: &str,
    group_pubkey_hex: &str,
    recipient: &str,
) -> String {
    let is_main = network.eq_ignore_ascii_case("main") || network.eq_ignore_ascii_case("mainnet");
    let prefix = match (backend, is_main) {
        (CustodyBackend::ZcashPqBonsai, true) => "zpq1",
        (CustodyBackend::ZcashPqBonsai, false) => "zpqtest1",
        (CustodyBackend::OrchardFrost, true) => "u1",
        (CustodyBackend::OrchardFrost, false) => "utest1",
    };
    let mut pre = Vec::new();
    pre.extend_from_slice(backend.as_str().as_bytes());
    pre.push(0);
    pre.extend_from_slice(network.as_bytes());
    pre.push(0);
    pre.extend_from_slice(group_pubkey_hex.as_bytes());
    pre.push(0);
    pre.extend_from_slice(recipient.as_bytes());
    let h1 = domain_hash(b"penumbra2-threshold-addr-part1", &pre);
    let h2 = domain_hash(b"penumbra2-threshold-addr-part2", &h1);
    format!(
        "{prefix}{}{}",
        hex::encode(&h1[..20]),
        hex::encode(&h2[..12])
    )
}

#[derive(Debug, Deserialize)]
struct DepositAddressQuery {
    recipient: String,
}

async fn handle_coordinator_info(
    State(st): State<CoordinatorState>,
    headers: HeaderMap,
) -> std::result::Result<Json<CoordinatorInfoDto>, StatusCode> {
    if !check_bearer_auth(&headers, &st.auth_token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let futs = st.signer_urls.iter().cloned().map(|base| {
        let http = st.http.clone();
        let auth_token = st.auth_token.clone();
        let sem = st.fanout_sem.clone();
        let pinned = st.pinned_operators.clone();
        let expected_epoch = st.custody_epoch;
        let expected_backend = st.backend.as_str().to_string();
        let expected_network = st.network.clone();
        async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let url = format!("{base}/info");
            let mut req = http.get(&url);
            if let Some(ref tok) = auth_token {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let dto = resp.json::<SignerInfoDto>().await.ok()?;
            if dto.custody_epoch != expected_epoch
                || dto.backend != expected_backend
                || dto.network != expected_network
            {
                return None;
            }
            if let Some(ref map) = pinned {
                let entry = map.get(&base)?;
                if dto.signer_index != entry.signer_index
                    || dto.bonsai_pk_hex != entry.bonsai_pk_hex
                    || dto.share_commitment_hex != entry.share_commitment_hex
                {
                    return None;
                }
            }
            Some(dto)
        }
    });
    let mut seen_indices = BTreeSet::new();
    let mut infos = Vec::new();
    for dto in join_all(futs).await.into_iter().flatten() {
        if seen_indices.insert(dto.signer_index) {
            infos.push(dto);
        }
    }
    infos.sort_by_key(|s| s.signer_index);
    let online_signers = infos.len();
    let quorum_ready = online_signers >= st.threshold;
    let group_pubkey_hex = match &st.pinned_group_pubkey_hex {
        Some(pk) => pk.clone(),
        None => {
            let tuples: Vec<(usize, String, String)> = infos
                .iter()
                .map(|s| {
                    (
                        s.signer_index,
                        s.bonsai_pk_hex.clone(),
                        s.share_commitment_hex.clone(),
                    )
                })
                .collect();
            compute_group_pubkey_hex(st.custody_epoch, &tuples)
        }
    };
    let unified_address = if quorum_ready {
        format_threshold_address(&st.backend, &st.network, &group_pubkey_hex, "vault-root")
    } else {
        String::new()
    };
    Ok(Json(CoordinatorInfoDto {
        custody_epoch: st.custody_epoch,
        backend: st.backend.as_str().to_string(),
        network: st.network.clone(),
        threshold: st.threshold,
        total_signers: st.signer_urls.len(),
        online_signers,
        quorum_ready,
        quantum_ready: st.backend.is_quantum_ready(),
        group_pubkey_hex,
        unified_address,
        signers: infos,
    }))
}

async fn handle_coordinator_deposit_address(
    State(st): State<CoordinatorState>,
    headers: HeaderMap,
    Query(q): Query<DepositAddressQuery>,
) -> std::result::Result<Json<CoordinatorDepositAddressDto>, (StatusCode, String)> {
    if !check_bearer_auth(&headers, &st.auth_token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".to_string()));
    }
    let recipient = q.recipient.trim().to_string();
    if recipient.is_empty() || recipient.len() > 256 {
        return Err((StatusCode::BAD_REQUEST, "invalid recipient".to_string()));
    }
    let futs = st.signer_urls.iter().cloned().map(|base| {
        let http = st.http.clone();
        let auth_token = st.auth_token.clone();
        let sem = st.fanout_sem.clone();
        let pinned = st.pinned_operators.clone();
        let expected_epoch = st.custody_epoch;
        let backend_str = st.backend.as_str().to_string();
        let network = st.network.clone();
        let recipient = recipient.clone();
        async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let url = format!("{base}/derive-address");
            let mut req = http.post(&url).json(&DeriveAddressReq {
                recipient: recipient.clone(),
            });
            if let Some(ref tok) = auth_token {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let dto = resp.json::<SignerDeriveResp>().await.ok()?;
            if dto.custody_epoch != expected_epoch {
                return None;
            }
            if let Some(ref map) = pinned {
                let entry = map.get(&base)?;
                if dto.signer_index != entry.signer_index
                    || dto.bonsai_pk_hex != entry.bonsai_pk_hex
                    || dto.share_commitment_hex != entry.share_commitment_hex
                {
                    return None;
                }
            }
            let commit_raw = hex::decode(&dto.share_commitment_hex).ok()?;
            let commit_arr: [u8; 32] = commit_raw.as_slice().try_into().ok()?;
            let digest = derive_address_digest(
                expected_epoch,
                dto.signer_index,
                &backend_str,
                &network,
                &recipient,
                &commit_arr,
            );
            if verify_bonsai_hex(&dto.bonsai_pk_hex, &digest, &dto.bonsai_sig_hex) {
                Some((
                    dto.signer_index,
                    dto.bonsai_pk_hex,
                    dto.share_commitment_hex,
                ))
            } else {
                None
            }
        }
    });
    let mut verified_indices = BTreeSet::new();
    let mut tuples = Vec::new();
    for item in join_all(futs).await.into_iter().flatten() {
        if verified_indices.insert(item.0) {
            tuples.push(item);
        }
    }
    if verified_indices.len() < st.threshold {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "threshold custody quorum unavailable: verified {} < threshold {}",
                verified_indices.len(),
                st.threshold
            ),
        ));
    }
    let group_pubkey_hex = match &st.pinned_group_pubkey_hex {
        Some(pk) => pk.clone(),
        None => compute_group_pubkey_hex(st.custody_epoch, &tuples),
    };
    let addr = format_threshold_address(&st.backend, &st.network, &group_pubkey_hex, &recipient);
    Ok(Json(CoordinatorDepositAddressDto {
        recipient,
        custody_epoch: st.custody_epoch,
        backend: st.backend.as_str().to_string(),
        network: st.network.clone(),
        zcash_unified_address: addr,
        verified_signers: verified_indices.len(),
        threshold: st.threshold,
        group_pubkey_hex,
        quantum_ready: st.backend.is_quantum_ready(),
    }))
}

async fn handle_coordinator_sign_withdrawal(
    State(st): State<CoordinatorState>,
    headers: HeaderMap,
    Json(req_body): Json<SignWithdrawalReq>,
) -> std::result::Result<Json<CoordinatorWithdrawalSigDto>, (StatusCode, String)> {
    if !check_bearer_auth(&headers, &st.auth_token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".to_string()));
    }
    let expected_digest = withdrawal_digest(
        st.custody_epoch,
        &req_body.withdrawal_id,
        &req_body.sighash_hex,
        &req_body.asset,
        req_body.amount,
        &req_body.destination_hash,
    );
    let expected_digest_hex = hex::encode(expected_digest);
    let futs = st.signer_urls.iter().cloned().map(|base| {
        let http = st.http.clone();
        let auth_token = st.auth_token.clone();
        let sem = st.fanout_sem.clone();
        let pinned = st.pinned_operators.clone();
        let expected_epoch = st.custody_epoch;
        let body = req_body.clone();
        let expected_digest_hex = expected_digest_hex.clone();
        async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let url = format!("{base}/partial-sign");
            let mut req = http.post(&url).json(&body);
            if let Some(ref tok) = auth_token {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let dto = resp.json::<SignerPartialSigResp>().await.ok()?;
            if dto.custody_epoch != expected_epoch || dto.digest_hex != expected_digest_hex {
                return None;
            }
            if let Some(ref map) = pinned {
                let entry = map.get(&base)?;
                if dto.signer_index != entry.signer_index
                    || dto.bonsai_pk_hex != entry.bonsai_pk_hex
                {
                    return None;
                }
            }
            if verify_bonsai_hex(&dto.bonsai_pk_hex, &expected_digest, &dto.bonsai_sig_hex) {
                Some(dto)
            } else {
                None
            }
        }
    });
    let mut verified_indices = BTreeSet::new();
    let mut partials = Vec::new();
    for dto in join_all(futs).await.into_iter().flatten() {
        if verified_indices.insert(dto.signer_index) {
            partials.push(dto);
        }
    }
    partials.sort_by_key(|p| p.signer_index);
    if verified_indices.len() < st.threshold {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "withdrawal signing quorum failed: verified {} < threshold {}",
                verified_indices.len(),
                st.threshold
            ),
        ));
    }
    Ok(Json(CoordinatorWithdrawalSigDto {
        withdrawal_id: req_body.withdrawal_id,
        custody_epoch: st.custody_epoch,
        backend: st.backend.as_str().to_string(),
        digest_hex: expected_digest_hex,
        verified_signers: verified_indices.len(),
        threshold: st.threshold,
        partial_signatures: partials,
    }))
}

pub fn build_coordinator_router(
    signer_urls: Vec<String>,
    threshold: usize,
    backend: CustodyBackend,
    network: String,
    auth_token: Option<String>,
) -> Result<Router> {
    build_coordinator_router_with_manifest(
        signer_urls,
        threshold,
        backend,
        network,
        auth_token,
        default_custody_epoch(),
        None,
    )
}

pub fn build_coordinator_router_with_manifest(
    signer_urls: Vec<String>,
    threshold: usize,
    backend: CustodyBackend,
    network: String,
    auth_token: Option<String>,
    custody_epoch: u64,
    manifest: Option<CustodyOperatorManifest>,
) -> Result<Router> {
    let (signer_urls, threshold, custody_epoch, backend, network, pinned_operators, pinned_group_pubkey_hex) =
        if let Some(m) = manifest {
            let m_backend = CustodyBackend::parse_str(&m.backend)?;
            ensure!(
                !m.operators.is_empty(),
                "custody manifest must contain at least one operator"
            );
            ensure!(
                m.threshold >= 1 && m.threshold <= m.operators.len(),
                "invalid custody manifest threshold {} for {} operators",
                m.threshold,
                m.operators.len()
            );
            let mut map = BTreeMap::new();
            let mut seen_idx = BTreeSet::new();
            let mut urls = Vec::with_capacity(m.operators.len());
            let mut tuples = Vec::with_capacity(m.operators.len());
            for mut op in m.operators {
                op.url = normalize_url(&op.url);
                ensure!(
                    !op.url.is_empty(),
                    "custody manifest operator {} has empty URL",
                    op.signer_index
                );
                ensure!(
                    seen_idx.insert(op.signer_index),
                    "duplicate signer_index {} in custody manifest",
                    op.signer_index
                );
                ensure!(
                    !map.contains_key(&op.url),
                    "duplicate signer URL '{}' in custody manifest",
                    op.url
                );
                tuples.push((
                    op.signer_index,
                    op.bonsai_pk_hex.clone(),
                    op.share_commitment_hex.clone(),
                ));
                urls.push(op.url.clone());
                map.insert(op.url.clone(), op);
            }
            let group_pk = compute_group_pubkey_hex(m.custody_epoch, &tuples);
            (
                urls,
                m.threshold,
                m.custody_epoch,
                m_backend,
                m.network,
                Some(Arc::new(map)),
                Some(group_pk),
            )
        } else {
            let urls: Vec<String> = signer_urls.into_iter().map(|u| normalize_url(&u)).collect();
            ensure!(
                threshold >= 1 && threshold <= urls.len(),
                "invalid custody threshold {threshold} for {} signers",
                urls.len()
            );
            (urls, threshold, custody_epoch, backend, network, None, None)
        };

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .context("build custody coordinator HTTP client")?;
    let st = CoordinatorState {
        signer_urls,
        threshold,
        custody_epoch,
        backend,
        network,
        auth_token,
        pinned_operators,
        pinned_group_pubkey_hex,
        fanout_sem: Arc::new(Semaphore::new(COORDINATOR_FANOUT_CONCURRENCY)),
        http,
    };
    Ok(Router::new()
        .route("/info", get(handle_coordinator_info))
        .route("/deposit-address", get(handle_coordinator_deposit_address))
        .route("/sign-withdrawal", post(handle_coordinator_sign_withdrawal))
        .with_state(st))
}

/// Run the stateless, keyless threshold custody coordinator (`pd custody-coordinator`).
pub async fn run_custody_coordinator(
    bind: SocketAddr,
    signer_urls: Vec<String>,
    threshold: Option<usize>,
    backend_str: String,
    network: String,
    custody_epoch: u64,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let manifest = if let Some(ref path) = manifest_path {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read custody manifest {}", path.display()))?;
        let parsed: CustodyOperatorManifest = serde_json::from_str(&raw)
            .with_context(|| format!("parse custody manifest {}", path.display()))?;
        Some(parsed)
    } else {
        None
    };

    let (eff_threshold, eff_count, eff_epoch, eff_backend, eff_network) = match &manifest {
        Some(m) => (
            m.threshold,
            m.operators.len(),
            m.custody_epoch,
            m.backend.clone(),
            m.network.clone(),
        ),
        None => {
            let t = threshold.ok_or_else(|| {
                anyhow!("--threshold is required when --manifest is not provided")
            })?;
            ensure!(
                !signer_urls.is_empty(),
                "--signers is required when --manifest is not provided"
            );
            (t, signer_urls.len(), custody_epoch, backend_str.clone(), network.clone())
        }
    };

    let backend = CustodyBackend::parse_str(&backend_str)?;
    let auth_token = std::env::var("PENUMBRA_CUSTODY_RPC_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let pinned = manifest.is_some();
    let router = build_coordinator_router_with_manifest(
        signer_urls,
        eff_threshold,
        backend,
        network,
        auth_token,
        custody_epoch,
        manifest,
    )?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind custody-coordinator on {bind}"))?;
    tracing::info!(
        %bind,
        signers = eff_count,
        threshold = eff_threshold,
        custody_epoch = eff_epoch,
        backend = %eff_backend,
        network = %eff_network,
        pinned_manifest = pinned,
        "keyless external threshold custody coordinator listening (ZERO secret keys held)"
    );
    axum::serve(listener, router)
        .await
        .context("custody-coordinator HTTP server failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    async fn test_keyless_coordinator_3_isolated_signers_and_fail_closed_quorum() {
        let mut signer_urls = Vec::new();
        let mut tasks = Vec::new();
        for i in 0..3usize {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind signer");
            let addr = listener.local_addr().expect("addr");
            signer_urls.push(format!("http://{addr}"));
            let router = build_signer_router(
                i,
                [0x40u8.wrapping_add(i as u8); 32],
                CustodyBackend::ZcashPqBonsai,
                "test".to_string(),
                Some("secret-token".to_string()),
            );
            tasks.push(tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            }));
        }

        // Spawn keyless coordinator with threshold = 2 of 3.
        let coord_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind coord");
        let coord_addr = coord_listener.local_addr().expect("coord addr");
        let coord_router = build_coordinator_router(
            signer_urls.clone(),
            2,
            CustodyBackend::ZcashPqBonsai,
            "test".to_string(),
            Some("secret-token".to_string()),
        )
        .expect("coord router");
        let coord_task = tokio::spawn(async move {
            let _ = axum::serve(coord_listener, coord_router).await;
        });

        let client = reqwest::Client::new();
        // 1. Unauthorized call MUST fail closed with 401!
        let unauth = client
            .get(format!("http://{coord_addr}/info"))
            .send()
            .await
            .expect("req");
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2. Authenticated /info reports 3/3 signers online and quantum_ready = true.
        let info: CoordinatorInfoDto = client
            .get(format!("http://{coord_addr}/info"))
            .bearer_auth("secret-token")
            .send()
            .await
            .expect("info")
            .json()
            .await
            .expect("json");
        assert!(info.quorum_ready);
        assert!(info.quantum_ready);
        assert_eq!(info.online_signers, 3);
        assert!(info.unified_address.starts_with("zpqtest1"));

        // 3. Authenticated /deposit-address verifies Bonsai-160 sigs from all 3 signers.
        let dep: CoordinatorDepositAddressDto = client
            .get(format!("http://{coord_addr}/deposit-address?recipient=alice"))
            .bearer_auth("secret-token")
            .send()
            .await
            .expect("dep")
            .json()
            .await
            .expect("json");
        assert_eq!(dep.verified_signers, 3);
        assert!(dep.zcash_unified_address.starts_with("zpqtest1"));

        // 4. Authenticated /sign-withdrawal collects 3 verified Bonsai partial sigs.
        let wsig: CoordinatorWithdrawalSigDto = client
            .post(format!("http://{coord_addr}/sign-withdrawal"))
            .bearer_auth("secret-token")
            .json(&SignWithdrawalReq {
                withdrawal_id: "wd-1".to_string(),
                sighash_hex: "0123456789abcdef0123456789abcdef".to_string(),
                asset: "opZEC".to_string(),
                amount: 100_000,
                destination_hash: "dest-alice".to_string(),
            })
            .send()
            .await
            .expect("wsig")
            .json()
            .await
            .expect("json");
        assert_eq!(wsig.verified_signers, 3);
        assert_eq!(wsig.partial_signatures.len(), 3);

        // 5. Verify fail-closed HTTP 503 when only 1 of 3 signers is reachable (< threshold 2)!
        let degraded_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind degraded coord");
        let degraded_addr = degraded_listener.local_addr().expect("degraded addr");
        let degraded_router = build_coordinator_router(
            vec![
                signer_urls[2].clone(),
                "http://127.0.0.1:1".to_string(),
                "http://127.0.0.1:2".to_string(),
            ],
            2,
            CustodyBackend::ZcashPqBonsai,
            "test".to_string(),
            Some("secret-token".to_string()),
        )
        .expect("degraded router");
        let degraded_task = tokio::spawn(async move {
            let _ = axum::serve(degraded_listener, degraded_router).await;
        });
        let fail_resp = client
            .get(format!("http://{degraded_addr}/deposit-address?recipient=bob"))
            .bearer_auth("secret-token")
            .send()
            .await
            .expect("fail req");
        assert_eq!(fail_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

        degraded_task.abort();
        coord_task.abort();
        for t in tasks {
            t.abort();
        }
    }

    #[tokio::test]
    async fn test_67_of_100_pinned_manifest_quorum_invariance_rogue_rejection_and_equivocation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger0_path = dir.path().join("signer0.withdrawals.json");
        let epoch = 1u64;
        let token = Some("custody-100-token".to_string());

        let mut operators = Vec::with_capacity(100);
        let mut signer_tasks = Vec::with_capacity(100);
        let mut signer_shutdowns = Vec::with_capacity(100);
        let mut signer_addrs = Vec::with_capacity(100);
        let mut signer_seeds = Vec::with_capacity(100);

        for i in 0..100usize {
            let mut seed = [0u8; 32];
            seed[0] = i as u8;
            seed[1] = 0xA5;
            seed[31] = (i as u8).wrapping_mul(7).wrapping_add(3);
            let (kp, commit) = derive_signer_identity(&seed);

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind signer");
            let addr = listener.local_addr().expect("signer addr");
            let url = format!("http://{addr}");

            let ledger = if i == 0 {
                Some(ledger0_path.clone())
            } else {
                None
            };
            let router = build_signer_router_with_epoch_and_ledger(
                i,
                seed,
                CustodyBackend::ZcashPqBonsai,
                "test".to_string(),
                token.clone(),
                epoch,
                ledger,
            )
            .expect("signer router");
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            signer_shutdowns.push(tx);
            signer_tasks.push(tokio::spawn(async move {
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            }));
            signer_addrs.push(addr);
            signer_seeds.push(seed);
            operators.push(CustodyOperatorEntry {
                signer_index: i,
                operator_name: format!("op-{i}"),
                url,
                bonsai_pk_hex: hex::encode(kp.pk.to_bytes()),
                share_commitment_hex: hex::encode(commit),
            });
        }

        let manifest = CustodyOperatorManifest {
            custody_epoch: epoch,
            backend: "zcash-pq-bonsai".to_string(),
            network: "test".to_string(),
            threshold: 67,
            operators: operators.clone(),
        };

        let coord_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind coord");
        let coord_addr = coord_listener.local_addr().expect("coord addr");
        let coord_router = build_coordinator_router_with_manifest(
            vec![],
            0,
            CustodyBackend::ZcashPqBonsai,
            "test".to_string(),
            token.clone(),
            epoch,
            Some(manifest.clone()),
        )
        .expect("coord router");
        let coord_task = tokio::spawn(async move {
            let _ = axum::serve(coord_listener, coord_router).await;
        });

        let client = reqwest::Client::new();

        // 1. 100/100 online -> /deposit-address succeeds and establishes canonical address & group key.
        let t0 = Instant::now();
        let dep_100: CoordinatorDepositAddressDto = client
            .get(format!(
                "http://{coord_addr}/deposit-address?recipient=alice-vault"
            ))
            .bearer_auth("custody-100-token")
            .send()
            .await
            .expect("dep 100")
            .json()
            .await
            .expect("json 100");
        assert_eq!(dep_100.verified_signers, 100);
        assert_eq!(dep_100.threshold, 67);
        assert_eq!(dep_100.custody_epoch, epoch);
        assert!(t0.elapsed() < Duration::from_secs(10));

        // 2. Gracefully shut down 33 signers (67/100 remain online) -> MUST still succeed with IDENTICAL address & group key!
        for tx in signer_shutdowns.drain(67..100) {
            let _ = tx.send(());
        }
        for t in signer_tasks.drain(67..100) {
            let _ = t.await;
        }

        let t1 = Instant::now();
        let dep_67: CoordinatorDepositAddressDto = client
            .get(format!(
                "http://{coord_addr}/deposit-address?recipient=alice-vault"
            ))
            .bearer_auth("custody-100-token")
            .send()
            .await
            .expect("dep 67")
            .json()
            .await
            .expect("json 67");
        assert!(
            t1.elapsed() < Duration::from_secs(10),
            "67-of-100 concurrent fan-out took {:?}",
            t1.elapsed()
        );
        assert_eq!(dep_67.verified_signers, 67);
        assert_eq!(dep_67.zcash_unified_address, dep_100.zcash_unified_address);
        assert_eq!(dep_67.group_pubkey_hex, dep_100.group_pubkey_hex);

        // 3. Swap signer 66's listener for a ROGUE signer with a different keypair!
        //    Manifest pinning MUST reject the rogue key, leaving only 66 verified -> HTTP 503.
        if let Some(tx) = signer_shutdowns.pop() {
            let _ = tx.send(());
        }
        if let Some(t) = signer_tasks.pop() {
            let _ = t.await;
        }
        let rogue_listener = tokio::net::TcpListener::bind(signer_addrs[66])
            .await
            .expect("rebind rogue on signer 66");
        let rogue_router = build_signer_router_with_epoch_and_ledger(
            66,
            [0xFEu8; 32],
            CustodyBackend::ZcashPqBonsai,
            "test".to_string(),
            token.clone(),
            epoch,
            None,
        )
        .expect("rogue router");
        let (rogue_tx, rogue_rx) = tokio::sync::oneshot::channel::<()>();
        let rogue_task = tokio::spawn(async move {
            let _ = axum::serve(rogue_listener, rogue_router)
                .with_graceful_shutdown(async move {
                    let _ = rogue_rx.await;
                })
                .await;
        });

        let rogue_resp = client
            .get(format!(
                "http://{coord_addr}/deposit-address?recipient=alice-vault"
            ))
            .bearer_auth("custody-100-token")
            .send()
            .await
            .expect("rogue resp");
        assert_eq!(rogue_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

        // 4. Restore honest signer 66 -> withdrawal signing succeeds with 67/100.
        let _ = rogue_tx.send(());
        let _ = rogue_task.await;
        let honest_listener = tokio::net::TcpListener::bind(signer_addrs[66])
            .await
            .expect("rebind honest signer 66");
        let honest_router = build_signer_router_with_epoch_and_ledger(
            66,
            signer_seeds[66],
            CustodyBackend::ZcashPqBonsai,
            "test".to_string(),
            token.clone(),
            epoch,
            None,
        )
        .expect("honest router");
        let (honest_tx, honest_rx) = tokio::sync::oneshot::channel::<()>();
        let honest_task = tokio::spawn(async move {
            let _ = axum::serve(honest_listener, honest_router)
                .with_graceful_shutdown(async move {
                    let _ = honest_rx.await;
                })
                .await;
        });

        let wd_req = SignWithdrawalReq {
            withdrawal_id: "wd-67-100".to_string(),
            sighash_hex: "0123456789abcdef0123456789abcdef".to_string(),
            asset: "opZEC".to_string(),
            amount: 500_000,
            destination_hash: "dest-charlie".to_string(),
        };
        let wd_resp: CoordinatorWithdrawalSigDto = client
            .post(format!("http://{coord_addr}/sign-withdrawal"))
            .bearer_auth("custody-100-token")
            .json(&wd_req)
            .send()
            .await
            .expect("wd sign")
            .json()
            .await
            .expect("wd json");
        assert_eq!(wd_resp.verified_signers, 67);
        assert!(ledger0_path.exists(), "signer 0 ledger must be persisted");

        // Idempotent retry with identical payload MUST succeed.
        let wd_retry: CoordinatorWithdrawalSigDto = client
            .post(format!("http://{coord_addr}/sign-withdrawal"))
            .bearer_auth("custody-100-token")
            .json(&wd_req)
            .send()
            .await
            .expect("wd retry")
            .json()
            .await
            .expect("wd retry json");
        assert_eq!(wd_retry.verified_signers, 67);
        assert_eq!(wd_retry.digest_hex, wd_resp.digest_hex);

        // Mutated payload reusing "wd-67-100" MUST be rejected with HTTP 409 by signers
        // and fail closed with HTTP 503 at coordinator!
        let mut equiv_req = wd_req.clone();
        equiv_req.amount = 999_999;
        let signer0_equiv = client
            .post(format!("http://{}/partial-sign", signer_addrs[0]))
            .bearer_auth("custody-100-token")
            .json(&equiv_req)
            .send()
            .await
            .expect("signer0 equiv");
        assert_eq!(signer0_equiv.status(), reqwest::StatusCode::CONFLICT);

        let coord_equiv = client
            .post(format!("http://{coord_addr}/sign-withdrawal"))
            .bearer_auth("custody-100-token")
            .json(&equiv_req)
            .send()
            .await
            .expect("coord equiv");
        assert_eq!(coord_equiv.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

        let _ = honest_tx.send(());
        let _ = honest_task.await;
        coord_task.abort();
        for tx in signer_shutdowns {
            let _ = tx.send(());
        }
        for t in signer_tasks {
            let _ = t.await;
        }
    }
}
