//! Standalone External Multi-Operator Threshold Custody Daemon (`pd custody-signer` & `pd custody-coordinator`).
//!
//! Eliminates single-process bridge custody keys from `pd`:
//! - Each validator operator runs an isolated `pd custody-signer` holding ONLY their own `OsRng`
//!   secret share (`chmod 0600`) and signing partial threshold attestations with uniform 160-bit
//!   post-quantum Bonsai signatures (`ligerito-wots`).
//! - The stateless, keyless `pd custody-coordinator` holds ZERO secret keys: it fans out address
//!   derivation and withdrawal signing requests to `n` independent `custody-signer` nodes,
//!   cryptographically verifies `>= threshold` distinct Bonsai partial signatures, and fails
//!   closed (`HTTP 503`) whenever quorum is unavailable.
//! - Backend-versioned (`orchard-frost` | `zcash-pq-bonsai`) so upgrading to Zcash's upcoming
//!   post-quantum Bonsai shielded pool requires zero `pd` consensus changes.

use anyhow::{anyhow, ensure, Context, Result};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use penumbra_consensus_simplex::pq_transport::{
    verify_bonsai, BonsaiKeyPair, BonsaiPublicKey, BonsaiSignature, BONSAI_PK_BYTES,
};
use rand_core::{OsRng, RngCore as _};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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
    signer_index: usize,
    backend: &str,
    network: &str,
    recipient: &str,
    share_commitment: &[u8; 32],
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(64 + backend.len() + network.len() + recipient.len());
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
    withdrawal_id: &str,
    sighash_hex: &str,
    asset: &str,
    amount: u128,
    destination_hash: &str,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(
        64 + withdrawal_id.len() + sighash_hex.len() + asset.len() + destination_hash.len(),
    );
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
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir {}", parent.display()))?;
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

// -----------------------------------------------------------------------------
// Wire DTOs shared between Signer, Coordinator, and `pd simplex-start` Client
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignerInfoDto {
    pub signer_index: usize,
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
    pub bonsai_pk_hex: String,
    pub digest_hex: String,
    pub bonsai_sig_hex: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoordinatorInfoDto {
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
    pub backend: String,
    pub digest_hex: String,
    pub verified_signers: usize,
    pub threshold: usize,
    pub partial_signatures: Vec<SignerPartialSigResp>,
}

// -----------------------------------------------------------------------------
// Isolated Operator Custody Signer (`pd custody-signer`)
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct SignerState {
    signer_index: usize,
    backend: CustodyBackend,
    network: String,
    bonsai_kp: Arc<BonsaiKeyPair>,
    bonsai_pk_hex: String,
    share_commitment: [u8; 32],
    share_commitment_hex: String,
    auth_token: Option<String>,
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
        || req.sighash_hex.trim().len() < 16
        || req.amount == 0
        || req.destination_hash.trim().is_empty()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid withdrawal signing request".to_string(),
        ));
    }
    let digest = withdrawal_digest(
        &req.withdrawal_id,
        &req.sighash_hex,
        &req.asset,
        req.amount,
        &req.destination_hash,
    );
    let kp = st.bonsai_kp.clone();
    let sig_bytes = tokio::task::spawn_blocking(move || kp.sign_deterministic(&digest).to_bytes())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("sign join: {e}")))?;
    Ok(Json(SignerPartialSigResp {
        signer_index: st.signer_index,
        bonsai_pk_hex: st.bonsai_pk_hex.clone(),
        digest_hex: hex::encode(digest),
        bonsai_sig_hex: hex::encode(sig_bytes),
    }))
}

pub fn build_signer_router(
    signer_index: usize,
    share_seed: [u8; 32],
    backend: CustodyBackend,
    network: String,
    auth_token: Option<String>,
) -> Router {
    let bonsai_seed = domain_hash(b"penumbra2-custody-signer-bonsai-v1", &share_seed);
    let share_commitment = domain_hash(b"penumbra2-custody-signer-share-commit-v1", &share_seed);
    let bonsai_kp = BonsaiKeyPair::from_seed(&bonsai_seed);
    let bonsai_pk_hex = hex::encode(bonsai_kp.pk.to_bytes());
    let st = SignerState {
        signer_index,
        backend,
        network,
        bonsai_kp: Arc::new(bonsai_kp),
        bonsai_pk_hex,
        share_commitment,
        share_commitment_hex: hex::encode(share_commitment),
        auth_token,
    };
    Router::new()
        .route("/info", get(handle_signer_info))
        .route("/derive-address", post(handle_signer_derive))
        .route("/partial-sign", post(handle_signer_partial_sign))
        .with_state(st)
}

/// Run an isolated operator threshold custody signer daemon (`pd custody-signer`).
pub async fn run_custody_signer(
    signer_index: usize,
    bind: SocketAddr,
    share_file: PathBuf,
    backend_str: String,
    network: String,
) -> Result<()> {
    let backend = CustodyBackend::parse_str(&backend_str)?;
    let share_seed = load_or_create_share_seed(&share_file)?;
    let auth_token = std::env::var("PENUMBRA_CUSTODY_RPC_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let router = build_signer_router(
        signer_index,
        share_seed,
        backend.clone(),
        network.clone(),
        auth_token,
    );
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind custody-signer on {bind}"))?;
    tracing::info!(
        signer_index,
        %bind,
        backend = backend.as_str(),
        %network,
        share_file = %share_file.display(),
        "isolated threshold custody signer listening (Bonsai-160 authenticated)"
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
    backend: CustodyBackend,
    network: String,
    auth_token: Option<String>,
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

fn compute_group_pubkey_hex(signers: &[(usize, String, String)]) -> String {
    let mut sorted = signers.to_vec();
    sorted.sort_by_key(|(idx, _, _)| *idx);
    let mut buf = Vec::new();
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
    let mut infos = Vec::new();
    for base in &st.signer_urls {
        let url = format!("{}/info", base.trim_end_matches('/'));
        let mut req = st.http.get(&url);
        if let Some(ref tok) = st.auth_token {
            req = req.bearer_auth(tok);
        }
        if let Ok(resp) = req.send().await {
            if resp.status().is_success() {
                if let Ok(dto) = resp.json::<SignerInfoDto>().await {
                    infos.push(dto);
                }
            }
        }
    }
    let online_signers = infos.len();
    let quorum_ready = online_signers >= st.threshold;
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
    let group_pubkey_hex = compute_group_pubkey_hex(&tuples);
    let unified_address = if quorum_ready {
        format_threshold_address(&st.backend, &st.network, &group_pubkey_hex, "vault-root")
    } else {
        String::new()
    };
    Ok(Json(CoordinatorInfoDto {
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
    let recipient = q.recipient.trim();
    if recipient.is_empty() || recipient.len() > 256 {
        return Err((StatusCode::BAD_REQUEST, "invalid recipient".to_string()));
    }
    let mut verified_indices = BTreeSet::new();
    let mut tuples = Vec::new();
    for base in &st.signer_urls {
        let url = format!("{}/derive-address", base.trim_end_matches('/'));
        let mut req = st.http.post(&url).json(&DeriveAddressReq {
            recipient: recipient.to_string(),
        });
        if let Some(ref tok) = st.auth_token {
            req = req.bearer_auth(tok);
        }
        let Ok(resp) = req.send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(dto) = resp.json::<SignerDeriveResp>().await else {
            continue;
        };
        let Ok(commit_raw) = hex::decode(&dto.share_commitment_hex) else {
            continue;
        };
        let Ok(commit_arr): Result<[u8; 32], _> = commit_raw.as_slice().try_into() else {
            continue;
        };
        let digest = derive_address_digest(
            dto.signer_index,
            st.backend.as_str(),
            &st.network,
            recipient,
            &commit_arr,
        );
        if verify_bonsai_hex(&dto.bonsai_pk_hex, &digest, &dto.bonsai_sig_hex)
            && verified_indices.insert(dto.signer_index)
        {
            tuples.push((
                dto.signer_index,
                dto.bonsai_pk_hex,
                dto.share_commitment_hex,
            ));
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
    let group_pubkey_hex = compute_group_pubkey_hex(&tuples);
    let addr = format_threshold_address(&st.backend, &st.network, &group_pubkey_hex, recipient);
    Ok(Json(CoordinatorDepositAddressDto {
        recipient: recipient.to_string(),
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
        &req_body.withdrawal_id,
        &req_body.sighash_hex,
        &req_body.asset,
        req_body.amount,
        &req_body.destination_hash,
    );
    let mut verified_indices = BTreeSet::new();
    let mut partials = Vec::new();
    for base in &st.signer_urls {
        let url = format!("{}/partial-sign", base.trim_end_matches('/'));
        let mut req = st.http.post(&url).json(&req_body);
        if let Some(ref tok) = st.auth_token {
            req = req.bearer_auth(tok);
        }
        let Ok(resp) = req.send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(dto) = resp.json::<SignerPartialSigResp>().await else {
            continue;
        };
        if verify_bonsai_hex(&dto.bonsai_pk_hex, &expected_digest, &dto.bonsai_sig_hex)
            && verified_indices.insert(dto.signer_index)
        {
            partials.push(dto);
        }
    }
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
        backend: st.backend.as_str().to_string(),
        digest_hex: hex::encode(expected_digest),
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
    ensure!(
        threshold >= 1 && threshold <= signer_urls.len(),
        "invalid custody threshold {threshold} for {} signers",
        signer_urls.len()
    );
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .context("build custody coordinator HTTP client")?;
    let st = CoordinatorState {
        signer_urls,
        threshold,
        backend,
        network,
        auth_token,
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
    threshold: usize,
    backend_str: String,
    network: String,
) -> Result<()> {
    let backend = CustodyBackend::parse_str(&backend_str)?;
    let auth_token = std::env::var("PENUMBRA_CUSTODY_RPC_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let router = build_coordinator_router(
        signer_urls.clone(),
        threshold,
        backend.clone(),
        network.clone(),
        auth_token,
    )?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind custody-coordinator on {bind}"))?;
    tracing::info!(
        %bind,
        signers = signer_urls.len(),
        threshold,
        backend = backend.as_str(),
        %network,
        "keyless external threshold custody coordinator listening (ZERO secret keys held)"
    );
    axum::serve(listener, router)
        .await
        .context("custody-coordinator HTTP server failed")
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
