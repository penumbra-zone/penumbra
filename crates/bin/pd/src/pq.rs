//! `penumbra-2` post-quantum Simplex BFT + ZODA DA devnet & validator `frostito` custody-signer
//! integrated directly into the single `pd` binary.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use penumbra_consensus_simplex::{
    reconstruct_and_verify, run_simplex_block_round, spawn_p2p_simplex_node,
    validator_bonsai_pk_from_seed, verify_bitcoin_deposit, verify_zcash_deposit, BitcoinChainSpec,
    BitcoinNestedEscrowRoom, BitcoinTaprootCommittee, CustodyChain, CustodyEpochInfo, DisputeClaim,
    DisputeVerdictCert, FrostCustodySignature, P2pConsensusHandle, P2pNodeConfig, PqPoolApp,
    SimplexValidatorNode, StakeWeightedAllocation, ValidatorIdentity, ZcashChainSpec,
    ZcashFrostCommittee, ZcashNestedEscrowRoom, ZodaConfig, ZodaEncodedBlock, ZodaShard,
    EPOCH_UPPER_DEPTH, SEAT_ALICE, SEAT_BOB,
};
use penumbra_pq_pool::{asset_id_from_denom, blake3_hash, Hash32, PqShieldedPool, PqTransaction};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};

#[derive(Debug, clap::Subcommand)]
pub enum CustodySignerCommand {
    /// Run a full t-of-n DKG + dealerless reshare drill (e.g. 5-of-7 -> 6-of-11) for pZEC & pBTC.
    Drill {
        #[clap(long, default_value_t = 5)]
        threshold: u32,
        #[clap(long, default_value_t = 7)]
        validators: u32,
        #[clap(long, default_value_t = 6)]
        reshare_threshold: u32,
        #[clap(long, default_value_t = 11)]
        reshare_validators: u32,
    },
    /// Run a stake-weighted multi-share FROST Escrow-as-a-Service drill (e.g. 67-of-100 virtual shares
    /// apportioned to validator bonded stake + epoch stake-shift reshare preserving both ZEC & BTC L1 addresses).
    StakeDrill {
        #[clap(long, default_value_t = 100)]
        total_shares: u32,
    },
    /// Run a live `zk.poker`-style 2-of-3 Nested-FROST Escrow & Dispute Layer drill (`Alice`, `Bob`,
    /// `Penumbra 67-of-100`) on BOTH Zcash Orchard (ZEC) and Bitcoin Taproot (BTC).
    EscrowDrill {
        #[clap(long, default_value_t = 100)]
        total_shares: u32,
    },
    /// Fetch a finalized `PendingFrostWithdrawal` from `pd pq-devnet` and threshold-sign it.
    SignWithdrawal {
        #[clap(long, default_value = "http://127.0.0.1:26657")]
        rpc: String,
        #[clap(long, default_value_t = 0)]
        index: usize,
    },
    /// Verify a Zcash Mainnet deposit against the validator's local `zebrad` JSON-RPC (fail-closed).
    VerifyZcash {
        #[clap(long, default_value = "http://127.0.0.1:8232")]
        zebrad_rpc: String,
        #[clap(long)]
        rpc_user: Option<String>,
        #[clap(long)]
        rpc_pass: Option<String>,
        #[clap(long)]
        txid: String,
        #[clap(long)]
        amount: u64,
        #[clap(long)]
        recipient: String,
        #[clap(long, default_value_t = 24)]
        min_confirmations: i64,
    },
    /// Verify a Bitcoin Mainnet Taproot (P2TR) deposit against the validator's local `bitcoind` JSON-RPC (fail-closed).
    VerifyBitcoin {
        #[clap(long, default_value = "http://127.0.0.1:8332")]
        bitcoind_rpc: String,
        #[clap(long)]
        rpc_user: Option<String>,
        #[clap(long)]
        rpc_pass: Option<String>,
        #[clap(long)]
        txid: String,
        #[clap(long)]
        p2tr_spk: String,
        #[clap(long)]
        amount: u64,
        #[clap(long)]
        recipient: String,
        #[clap(long, default_value_t = 6)]
        min_confirmations: i64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqStatusResponse {
    pub height: u64,
    pub view: u64,
    pub epoch: u64,
    pub validators: usize,
    pub frost_threshold: usize,
    pub zoda_k: usize,
    pub zoda_n: usize,
    pub anchor_root: String,
    pub state_root: String,
    pub last_zoda_root: String,
    pub note_count: u64,
    pub active_nullifiers: usize,
    pub pruned_nullifiers: u64,
    pub last_notarize_bytes: usize,
    pub last_finalize_bytes: usize,
    pub last_block_ms: f64,
    pub slot_ms: u64,
    #[serde(default)]
    pub max_block_pq_txs: usize,
    #[serde(default)]
    pub max_block_pq_bytes: usize,
    #[serde(default)]
    pub pq_epoch_blocks: u64,
    pub last_block_time_ms: u64,
    pub last_block_tx_count: usize,
    pub nullified_slots: u64,
    pub qmdb_root: String,
    pub qmdb_log_bytes: u64,
    pub pending_withdrawals: Vec<PqWithdrawalDto>,
    pub zcash_escrow_pk: String,
    pub bitcoin_escrow_pk: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqWithdrawalDto {
    pub index: usize,
    pub chain_tag: String,
    pub asset_id: String,
    pub amount: u64,
    pub destination_addr_hash: String,
    pub tx_effect_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqSubmitTxRequest {
    pub tx_hex: String,
    #[serde(default)]
    pub encrypted_memos: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqSubmitTxResponse {
    pub ok: bool,
    pub height: u64,
    pub view: u64,
    pub epoch: u64,
    pub first_output_pos: u64,
    pub output_count: usize,
    pub block_ms: f64,
    pub zoda_root: String,
    pub notarize_bytes: usize,
    pub finalize_bytes: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqWitnessResponse {
    pub anchor_root: String,
    pub epoch: u64,
    pub path_hex: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqSignWithdrawalRequest {
    pub index: usize,
}

struct DevnetState {
    app: PqPoolApp,
    nodes: Vec<SimplexValidatorNode>,
    identities: Vec<ValidatorIdentity>,
    custody_info: CustodyEpochInfo,
    zoda_cfg: ZodaConfig,
    zcash_frost: ZcashFrostCommittee,
    bitcoin_frost: BitcoinTaprootCommittee,
    height: u64,
    view: u64,
    last_header_digest: Hash32,
    last_zoda_root: Hash32,
    last_notarize_bytes: usize,
    last_finalize_bytes: usize,
    last_block_ms: f64,
    da_blocks: Vec<ZodaEncodedBlock>,
}

impl DevnetState {
    fn new(n_validators: usize, zoda_k: usize, blocks_per_epoch: u64) -> Result<Self> {
        let mut pool = PqShieldedPool::new();
        pool.set_turnstile_cap(asset_id_from_denom("upenumbra"), 100_000_000_000);

        let nodes: Vec<SimplexValidatorNode> = (0..n_validators)
            .map(|i| SimplexValidatorNode::new(i, [0x40u8.wrapping_add(i as u8); 32], 0, 3))
            .collect();
        let identities: Vec<ValidatorIdentity> = nodes.iter().map(|n| n.public_identity()).collect();
        let custody_info = CustodyEpochInfo::for_validators(
            0,
            identities.iter().map(|v| v.validator_id).collect(),
        );
        let t = custody_info.frost_threshold as u32;
        let n = n_validators as u32;

        tracing::info!(
            t,
            n,
            "running frostito DKG for Zcash Orchard (pZEC) & Bitcoin Taproot (pBTC)"
        );
        let zcash_frost = ZcashFrostCommittee::run_dkg(0, t, n)
            .map_err(|e| anyhow!("zcash FROST DKG failed: {e}"))?;
        let bitcoin_frost = BitcoinTaprootCommittee::run_dkg(0, t, n)
            .map_err(|e| anyhow!("bitcoin FROST DKG failed: {e}"))?;

        tracing::info!(
            pzec_pk = %hex::encode(zcash_frost.group_key_bytes()),
            pbtc_pk = %hex::encode(bitcoin_frost.group_key_bytes()),
            "validator FROST escrow committees ready"
        );

        Ok(Self {
            app: PqPoolApp::new(pool, blocks_per_epoch),
            nodes,
            identities,
            custody_info,
            zoda_cfg: ZodaConfig {
                k: zoda_k,
                n: n_validators,
            },
            zcash_frost,
            bitcoin_frost,
            height: 0,
            view: 0,
            last_header_digest: [0u8; 32],
            last_zoda_root: [0u8; 32],
            last_notarize_bytes: 0,
            last_finalize_bytes: 0,
            last_block_ms: 0.0,
            da_blocks: Vec::new(),
        })
    }

    fn status(&self) -> PqStatusResponse {
        PqStatusResponse {
            height: self.height,
            view: self.view,
            epoch: self.app.pool.nullifiers.current_epoch,
            validators: self.nodes.len(),
            frost_threshold: self.custody_info.frost_threshold,
            zoda_k: self.zoda_cfg.k,
            zoda_n: self.zoda_cfg.n,
            anchor_root: hex::encode(self.app.pool.state_tree.root()),
            state_root: hex::encode(self.app.pool.state_root()),
            last_zoda_root: hex::encode(self.last_zoda_root),
            note_count: self.app.pool.state_tree.len(),
            active_nullifiers: self.app.pool.nullifiers.active_len(),
            pruned_nullifiers: self.app.pool.nullifiers.total_pruned_nullifiers,
            last_notarize_bytes: self.last_notarize_bytes,
            last_finalize_bytes: self.last_finalize_bytes,
            last_block_ms: self.last_block_ms,
            slot_ms: 0,
            max_block_pq_txs: penumbra_consensus_simplex::effective_max_block_pq_txs(),
            max_block_pq_bytes: penumbra_consensus_simplex::effective_max_block_pq_bytes(),
            pq_epoch_blocks: crate::simplex_node::effective_pq_epoch_blocks(),
            last_block_time_ms: 0,
            last_block_tx_count: 1,
            nullified_slots: 0,
            qmdb_root: String::new(),
            qmdb_log_bytes: 0,
            pending_withdrawals: self
                .app
                .pool
                .pending_frost_withdrawals
                .iter()
                .enumerate()
                .map(|(index, w)| PqWithdrawalDto {
                    index,
                    chain_tag: w.chain_tag.clone(),
                    asset_id: hex::encode(w.asset_id),
                    amount: w.amount,
                    destination_addr_hash: hex::encode(w.destination_addr_hash),
                    tx_effect_hash: hex::encode(w.tx_effect_hash),
                })
                .collect(),
            zcash_escrow_pk: hex::encode(self.zcash_frost.group_key_bytes()),
            bitcoin_escrow_pk: hex::encode(self.bitcoin_frost.group_key_bytes()),
        }
    }

    fn submit_tx(&mut self, tx_bytes: Vec<u8>) -> PqSubmitTxResponse {
        let first_output_pos = self.app.pool.state_tree.len();
        let out_count = postcard::from_bytes::<PqTransaction>(&tx_bytes)
            .map(|t| t.body.output_commitments.len())
            .unwrap_or(0);
        let next_h = self.height + 1;
        let next_v = self.view;
        let t0 = Instant::now();
        match run_simplex_block_round(
            &mut self.app,
            &mut self.nodes,
            &self.identities,
            next_h,
            next_v,
            self.last_header_digest,
            &[tx_bytes],
            self.zoda_cfg,
        ) {
            Ok((cert, da)) => {
                let block_ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.height = next_h;
                self.view += 1;
                self.last_header_digest = cert.header.digest();
                self.last_zoda_root = cert.header.zoda_root;
                self.last_notarize_bytes = cert.notarize_wire_bytes();
                self.last_finalize_bytes = cert.finalize_wire_bytes();
                self.last_block_ms = block_ms;
                self.da_blocks.push(da);
                if self.da_blocks.len() > 16 {
                    self.da_blocks.remove(0);
                }
                tracing::info!(
                    height = self.height,
                    view = next_v,
                    epoch = self.app.pool.nullifiers.current_epoch,
                    block_ms,
                    active_nf = self.app.pool.nullifiers.active_len(),
                    pruned_nf = self.app.pool.nullifiers.total_pruned_nullifiers,
                    "finalized PQ Simplex + ZODA block"
                );
                PqSubmitTxResponse {
                    ok: true,
                    height: self.height,
                    view: next_v,
                    epoch: self.app.pool.nullifiers.current_epoch,
                    first_output_pos,
                    output_count: out_count,
                    block_ms,
                    zoda_root: hex::encode(self.last_zoda_root),
                    notarize_bytes: self.last_notarize_bytes,
                    finalize_bytes: self.last_finalize_bytes,
                    error: None,
                }
            }
            Err(e) => PqSubmitTxResponse {
                ok: false,
                height: self.height,
                view: self.view,
                epoch: self.app.pool.nullifiers.current_epoch,
                first_output_pos,
                output_count: 0,
                block_ms: t0.elapsed().as_secs_f64() * 1000.0,
                zoda_root: String::new(),
                notarize_bytes: 0,
                finalize_bytes: 0,
                error: Some(e.to_string()),
            },
        }
    }

    fn sign_withdrawal(&self, index: usize) -> Result<FrostCustodySignature> {
        let w = self
            .app
            .pool
            .pending_frost_withdrawals
            .get(index)
            .ok_or_else(|| anyhow!("withdrawal #{index} not found"))?;
        let signers: Vec<u32> = (1..=self.custody_info.frost_threshold as u32).collect();
        let mut msg = Vec::with_capacity(72);
        msg.extend_from_slice(&w.tx_effect_hash);
        msg.extend_from_slice(&w.destination_addr_hash);
        msg.extend_from_slice(&w.amount.to_le_bytes());

        if w.chain_tag == CustodyChain::BitcoinTaproot.tag() {
            self.bitcoin_frost
                .sign_withdrawal(&signers, &msg)
                .map_err(|e| anyhow!("{e}"))
        } else {
            self.zcash_frost
                .sign_withdrawal(&signers, &msg)
                .map_err(|e| anyhow!("{e}"))
        }
    }
}

type SharedState = Arc<Mutex<DevnetState>>;

async fn handle_status(State(state): State<SharedState>) -> Result<Json<PqStatusResponse>, StatusCode> {
    let guard = state.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(guard.status()))
}

async fn handle_witness(
    State(state): State<SharedState>,
    Path(pos): Path<u64>,
) -> Result<Json<PqWitnessResponse>, StatusCode> {
    let guard = state.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let path = guard
        .app
        .pool
        .state_tree
        .witness(pos)
        .ok_or(StatusCode::NOT_FOUND)?;
    let path_bytes = postcard::to_allocvec(&path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(PqWitnessResponse {
        anchor_root: hex::encode(guard.app.pool.state_tree.root()),
        epoch: guard.app.pool.nullifiers.current_epoch,
        path_hex: hex::encode(path_bytes),
    }))
}

async fn handle_submit_tx(
    State(state): State<SharedState>,
    Json(req): Json<PqSubmitTxRequest>,
) -> (StatusCode, Json<PqSubmitTxResponse>) {
    let bytes = match hex::decode(&req.tx_hex) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(PqSubmitTxResponse {
                    ok: false,
                    height: 0,
                    view: 0,
                    epoch: 0,
                    first_output_pos: 0,
                    output_count: 0,
                    block_ms: 0.0,
                    zoda_root: String::new(),
                    notarize_bytes: 0,
                    finalize_bytes: 0,
                    error: Some(format!("invalid hex: {e}")),
                }),
            );
        }
    };
    let resp = match state.lock() {
        Ok(mut guard) => guard.submit_tx(bytes),
        Err(_) => PqSubmitTxResponse {
            ok: false,
            height: 0,
            view: 0,
            epoch: 0,
            first_output_pos: 0,
            output_count: 0,
            block_ms: 0.0,
            zoda_root: String::new(),
            notarize_bytes: 0,
            finalize_bytes: 0,
            error: Some("state lock poisoned".into()),
        },
    };
    let code = if resp.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (code, Json(resp))
}

async fn handle_sign_withdrawal(
    State(state): State<SharedState>,
    Json(req): Json<PqSignWithdrawalRequest>,
) -> Result<Json<FrostCustodySignature>, (StatusCode, String)> {
    let guard = state
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    guard
        .sign_withdrawal(req.index)
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

async fn handle_zoda_verify_latest(
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let guard = state.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let da = guard.da_blocks.last().ok_or(StatusCode::NOT_FOUND)?;
    let subset: Vec<_> = da
        .shards
        .iter()
        .step_by(2)
        .take(da.config.k)
        .cloned()
        .collect();
    let ok = reconstruct_and_verify(&da.zoda_root, &subset).is_ok();
    Ok(Json(serde_json::json!({
        "zoda_root": hex::encode(da.zoda_root),
        "reconstructed_from_k": subset.len(),
        "ok": ok,
    })))
}

/// Start the live in-process Commonware-style Simplex BFT + ZODA DA + `penumbra-2` RPC devnet.
pub async fn run_pq_devnet(
    validators: usize,
    zoda_k: usize,
    blocks_per_epoch: u64,
    rpc_bind: SocketAddr,
) -> Result<()> {
    let state = Arc::new(Mutex::new(DevnetState::new(
        validators,
        zoda_k,
        blocks_per_epoch,
    )?));
    let app = Router::new()
        .route("/status", get(handle_status))
        .route("/witness/:pos", get(handle_witness))
        .route("/submit_tx", post(handle_submit_tx))
        .route("/sign_withdrawal", post(handle_sign_withdrawal))
        .route("/zoda_verify_latest", get(handle_zoda_verify_latest))
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(rpc_bind)
        .await
        .with_context(|| format!("failed to bind pd pq-devnet on {rpc_bind}"))?;
    tracing::info!(
        %rpc_bind,
        validators,
        zoda_k,
        "pd pq-devnet listening (Commonware Simplex BFT + ZODA DA + penumbra-2 PQ pool)"
    );
    axum::serve(listener, app)
        .await
        .context("pd pq-devnet axum server error")
}

async fn handle_p2p_status(
    State(handle): State<P2pConsensusHandle>,
) -> std::result::Result<Json<PqStatusResponse>, (StatusCode, String)> {
    let snap = handle
        .snapshot()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(PqStatusResponse {
        height: snap.height,
        view: snap.view,
        epoch: snap.epoch,
        validators: snap.validators,
        frost_threshold: snap.frost_threshold,
        zoda_k: snap.zoda_k,
        zoda_n: snap.zoda_n,
        anchor_root: hex::encode(snap.anchor_root),
        state_root: hex::encode(snap.state_root),
        last_zoda_root: hex::encode(snap.last_zoda_root),
        note_count: snap.note_count,
        active_nullifiers: snap.active_nullifiers,
        pruned_nullifiers: snap.pruned_nullifiers,
        last_notarize_bytes: snap.last_notarize_bytes,
        last_finalize_bytes: snap.last_finalize_bytes,
        last_block_ms: snap.last_block_ms,
        slot_ms: snap.slot_ms,
        max_block_pq_txs: penumbra_consensus_simplex::effective_max_block_pq_txs(),
        max_block_pq_bytes: penumbra_consensus_simplex::effective_max_block_pq_bytes(),
        pq_epoch_blocks: crate::simplex_node::effective_pq_epoch_blocks(),
        last_block_time_ms: snap.last_block_time_ms,
        last_block_tx_count: snap.last_block_tx_count,
        nullified_slots: snap.nullified_slots,
        qmdb_root: hex::encode(snap.qmdb_root),
        qmdb_log_bytes: snap.qmdb_log_bytes,
        pending_withdrawals: snap
            .pending_withdrawals
            .iter()
            .enumerate()
            .map(|(i, w)| PqWithdrawalDto {
                index: i,
                chain_tag: w.chain_tag.clone(),
                asset_id: hex::encode(w.asset_id),
                amount: w.amount,
                destination_addr_hash: hex::encode(w.destination_addr_hash),
                tx_effect_hash: hex::encode(w.tx_effect_hash),
            })
            .collect(),
        zcash_escrow_pk: "p2p-frost-epoch-0".to_string(),
        bitcoin_escrow_pk: "p2p-frost-epoch-0".to_string(),
    }))
}

async fn handle_p2p_witness(
    State(handle): State<P2pConsensusHandle>,
    Path(pos): Path<u64>,
) -> std::result::Result<Json<PqWitnessResponse>, (StatusCode, String)> {
    let snap = handle
        .snapshot()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let path = handle
        .witness(pos)
        .await
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("note position {pos} not found")))?;
    let path_bytes = postcard::to_allocvec(&path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("encode witness: {e:?}")))?;
    Ok(Json(PqWitnessResponse {
        anchor_root: hex::encode(snap.anchor_root),
        epoch: snap.epoch,
        path_hex: hex::encode(path_bytes),
    }))
}

async fn handle_p2p_submit_tx(
    State(handle): State<P2pConsensusHandle>,
    Json(req): Json<PqSubmitTxRequest>,
) -> Json<PqSubmitTxResponse> {
    let tx_bytes = match hex::decode(req.tx_hex.trim()) {
        Ok(b) => b,
        Err(e) => {
            return Json(PqSubmitTxResponse {
                ok: false,
                height: 0,
                view: 0,
                epoch: 0,
                first_output_pos: 0,
                output_count: 0,
                block_ms: 0.0,
                zoda_root: String::new(),
                notarize_bytes: 0,
                finalize_bytes: 0,
                error: Some(format!("invalid tx_hex: {e}")),
            });
        }
    };
    match handle.submit_tx(tx_bytes).await {
        Ok(c) => Json(PqSubmitTxResponse {
            ok: true,
            height: c.height,
            view: c.view,
            epoch: c.epoch,
            first_output_pos: c.first_output_pos,
            output_count: c.output_count,
            block_ms: c.block_ms,
            zoda_root: hex::encode(c.zoda_root),
            notarize_bytes: c.notarize_bytes,
            finalize_bytes: c.finalize_bytes,
            error: None,
        }),
        Err(e) => Json(PqSubmitTxResponse {
            ok: false,
            height: 0,
            view: 0,
            epoch: 0,
            first_output_pos: 0,
            output_count: 0,
            block_ms: 0.0,
            zoda_root: String::new(),
            notarize_bytes: 0,
            finalize_bytes: 0,
            error: Some(e),
        }),
    }
}

async fn handle_p2p_zoda_shard(
    State(handle): State<P2pConsensusHandle>,
) -> std::result::Result<Json<ZodaShard>, (StatusCode, String)> {
    let snap = handle
        .snapshot()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    snap.last_shard
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "no finalized ZODA shard yet".to_string()))
}

/// Public validator genesis/epoch registry entry (contains ZERO private key material).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ValidatorPublicEntry {
    pub index: usize,
    pub validator_id_hex: String,
    pub epoch_root_hex: String,
    pub base_view: u64,
    pub upper_depth: u8,
    pub voting_power: u64,
    /// 40-byte uniform 160-bit Bonsai stateless root public key (80 hex chars) used to
    /// authenticate automatic next-epoch `EpochTree` rollovers without sharing private seeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonsai_pk_hex: Option<String>,
}

impl ValidatorPublicEntry {
    pub fn from_identity(id: &ValidatorIdentity) -> Self {
        Self {
            index: id.index,
            validator_id_hex: hex::encode(id.validator_id),
            epoch_root_hex: hex::encode(id.epoch_root),
            base_view: id.registration.base_view,
            upper_depth: id.registration.upper_depth,
            voting_power: id.voting_power,
            bonsai_pk_hex: None,
        }
    }

    pub fn from_identity_with_bonsai(id: &ValidatorIdentity, bonsai_pk: &[u8; 40]) -> Self {
        let mut entry = Self::from_identity(id);
        entry.bonsai_pk_hex = Some(hex::encode(bonsai_pk));
        entry
    }

    pub fn bonsai_pk(&self) -> Result<Option<[u8; 40]>> {
        let Some(ref h) = self.bonsai_pk_hex else {
            return Ok(None);
        };
        let raw = hex::decode(h.trim()).context("decode bonsai_pk_hex")?;
        let pk: [u8; 40] = raw
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("bonsai_pk_hex must be 40 bytes (80 hex chars)"))?;
        Ok(Some(pk))
    }

    pub fn to_identity(&self) -> Result<ValidatorIdentity> {
        let vid_raw = hex::decode(self.validator_id_hex.trim())
            .context("decode validator_id_hex")?;
        let validator_id: [u8; 16] = vid_raw
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("validator_id_hex must be 16 bytes (32 hex chars)"))?;
        let root_raw = hex::decode(self.epoch_root_hex.trim())
            .context("decode epoch_root_hex")?;
        let epoch_root: [u8; 16] = root_raw
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("epoch_root_hex must be 16 bytes (32 hex chars)"))?;
        Ok(ValidatorIdentity::from_public_parts(
            self.index,
            validator_id,
            epoch_root,
            self.base_view,
            self.upper_depth,
            self.voting_power.max(1),
        ))
    }
}

/// Load a single validator's 32-byte hex private seed from disk (`chmod 0600` recommended).
pub fn load_validator_seed_file(path: &std::path::Path, mainnet_mode: bool) -> Result<Hash32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)
            .with_context(|| format!("stat validator seed file {}", path.display()))?;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            if mainnet_mode {
                anyhow::bail!(
                    "validator seed file {} has unsafe permissions {:04o}; mainnet requires chmod 0600",
                    path.display(),
                    mode
                );
            }
            tracing::warn!(
                path = %path.display(),
                mode = format!("{mode:04o}"),
                "validator seed file is readable by group/other; run chmod 0600"
            );
        }
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read validator seed file {}", path.display()))?;
    let trimmed = raw.trim().strip_prefix("0x").unwrap_or(raw.trim());
    let bytes = hex::decode(trimmed)
        .with_context(|| format!("decode hex seed in {}", path.display()))?;
    let seed: Hash32 = bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("validator seed file must contain exactly 32 bytes (64 hex chars)"))?;
    if seed == [0u8; 32] {
        anyhow::bail!("validator seed must not be all-zero");
    }
    Ok(seed)
}

/// Load the shared public validator set JSON file (`Vec<ValidatorPublicEntry>`) with zero private keys,
/// returning both epoch-0 `ValidatorIdentity`s and optional 40-byte Bonsai root public keys.
pub fn load_validators_public_bundle(
    path: &std::path::Path,
) -> Result<(Vec<ValidatorIdentity>, Option<Vec<[u8; 40]>>)> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read validators public file {}", path.display()))?;
    let entries: Vec<ValidatorPublicEntry> = serde_json::from_str(&raw)
        .with_context(|| format!("parse validators public JSON in {}", path.display()))?;
    if entries.len() < 4 {
        anyhow::bail!(
            "validators public file must contain at least 4 validators, found {}",
            entries.len()
        );
    }
    let mut ids = Vec::with_capacity(entries.len());
    let mut bonsai_pks = Vec::with_capacity(entries.len());
    let mut all_have_bonsai = true;
    for (expected_idx, entry) in entries.iter().enumerate() {
        if entry.index != expected_idx {
            anyhow::bail!(
                "validators public file must be ordered 0..n-1 (expected index {expected_idx}, found {})",
                entry.index
            );
        }
        ids.push(entry.to_identity()?);
        match entry.bonsai_pk()? {
            Some(pk) => bonsai_pks.push(pk),
            None => all_have_bonsai = false,
        }
    }
    Ok((ids, if all_have_bonsai { Some(bonsai_pks) } else { None }))
}

/// Load the shared public validator set JSON file (`Vec<ValidatorPublicEntry>`) with zero private keys.
pub fn load_validators_public_file(path: &std::path::Path) -> Result<Vec<ValidatorIdentity>> {
    Ok(load_validators_public_bundle(path)?.0)
}

/// Generate a fresh `OsRng` 32-byte validator seed on disk (`chmod 0600`, refusing to overwrite)
/// and print ONLY the public `ValidatorPublicEntry` JSON to stdout.
pub fn run_pq_keygen(
    validator_id: usize,
    seed_out: PathBuf,
    epoch_upper_depth: Option<usize>,
) -> Result<ValidatorPublicEntry> {
    if seed_out.exists() {
        anyhow::bail!(
            "refusing to overwrite existing validator seed file: {}",
            seed_out.display()
        );
    }
    if let Some(parent) = seed_out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir {}", parent.display()))?;
        }
    }
    let mut seed = [0u8; 32];
    OsRng.fill_bytes(&mut seed);
    let hex_seed = format!("{}\n", hex::encode(seed));
    std::fs::write(&seed_out, hex_seed.as_bytes())
        .with_context(|| format!("write validator seed to {}", seed_out.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&seed_out, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", seed_out.display()))?;
    }
    let upper_depth = epoch_upper_depth.unwrap_or(EPOCH_UPPER_DEPTH);
    let node = SimplexValidatorNode::new(validator_id, seed, 0, upper_depth);
    let bonsai_pk = validator_bonsai_pk_from_seed(&seed);
    let entry = ValidatorPublicEntry::from_identity_with_bonsai(&node.public_identity(), &bonsai_pk);
    // Scrub local stack seed buffer before returning.
    for b in &mut seed {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    println!("{}", serde_json::to_string_pretty(&entry)?);
    Ok(entry)
}

/// Start one independent multi-process TCP P2P PQ Simplex BFT + ZODA + QMDB validator (`pd pq-node`).
#[allow(clippy::too_many_arguments)]
pub async fn run_pq_node(
    validator_id: usize,
    p2p_bind: SocketAddr,
    peers: Vec<SocketAddr>,
    zoda_k: usize,
    blocks_per_epoch: u64,
    slot_ms: u64,
    genesis_unix_ms: u64,
    nullify_timeout_ms: u64,
    data_dir: Option<PathBuf>,
    zoda_retain_blocks: usize,
    rpc_bind: SocketAddr,
    validator_seed_file: Option<PathBuf>,
    validators_public_file: Option<PathBuf>,
    mainnet_mode: bool,
) -> Result<()> {
    let validator_seed = match validator_seed_file.as_deref() {
        Some(p) => Some(load_validator_seed_file(p, mainnet_mode)?),
        None => None,
    };
    let validator_identities = match validators_public_file.as_deref() {
        Some(p) => Some(load_validators_public_file(p)?),
        None => None,
    };
    let handle = spawn_p2p_simplex_node(P2pNodeConfig {
        validator_index: validator_id,
        p2p_bind,
        peers,
        zoda_k,
        blocks_per_epoch,
        slot_ms,
        genesis_unix_ms,
        nullify_timeout_ms,
        data_dir,
        zoda_retain_blocks,
        validator_seed,
        validator_identities,
        mainnet_mode,
    })
    .await
    .map_err(|e| anyhow!("{e}"))?;

    let app = Router::new()
        .route("/status", get(handle_p2p_status))
        .route("/witness/:pos", get(handle_p2p_witness))
        .route("/submit_tx", post(handle_p2p_submit_tx))
        .route("/zoda_shard", get(handle_p2p_zoda_shard))
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(handle);

    let listener = tokio::net::TcpListener::bind(rpc_bind)
        .await
        .with_context(|| format!("failed to bind pd pq-node RPC on {rpc_bind}"))?;
    tracing::info!(
        validator_id,
        %p2p_bind,
        %rpc_bind,
        "pd pq-node RPC listening (real multi-process TCP P2P Simplex BFT + ZODA DA)"
    );
    axum::serve(listener, app)
        .await
        .context("pd pq-node axum server error")
}

/// Execute `pd custody-signer` (isolated FROST custody subcommand in the same `pd` binary).
pub async fn run_custody_signer(cmd: CustodySignerCommand) -> Result<()> {
    match cmd {
        CustodySignerCommand::Drill {
            threshold,
            validators,
            reshare_threshold,
            reshare_validators,
        } => {
            let t0 = Instant::now();
            let zec0 = ZcashFrostCommittee::run_dkg(0, threshold, validators)
                .map_err(|e| anyhow!("zec DKG: {e}"))?;
            let zec_dkg_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let signers0: Vec<u32> = (1..=threshold).collect();
            let zsig0 = zec0
                .sign_withdrawal(&signers0, b"pZEC-orchard-withdrawal-drill-0")
                .map_err(|e| anyhow!("zec sign0: {e}"))?;

            let t1 = Instant::now();
            let zec1 = zec0
                .reshare(1, reshare_threshold, reshare_validators)
                .map_err(|e| anyhow!("zec reshare: {e}"))?;
            let zec_reshare_ms = t1.elapsed().as_secs_f64() * 1000.0;
            let signers1: Vec<u32> = (1..=reshare_threshold).collect();
            let zsig1 = zec1
                .sign_withdrawal(&signers1, b"pZEC-orchard-withdrawal-drill-1")
                .map_err(|e| anyhow!("zec sign1: {e}"))?;

            let t2 = Instant::now();
            let btc0 = BitcoinTaprootCommittee::run_dkg(0, threshold, validators)
                .map_err(|e| anyhow!("btc DKG: {e}"))?;
            let btc_dkg_ms = t2.elapsed().as_secs_f64() * 1000.0;
            let bsig0 = btc0
                .sign_withdrawal(&signers0, b"pBTC-taproot-bip340-sighash-32b!")
                .map_err(|e| anyhow!("btc sign0: {e}"))?;

            println!(
                "[pd custody-signer] pZEC Orchard ({threshold}-of-{validators} -> {reshare_threshold}-of-{reshare_validators}): dkg={zec_dkg_ms:.1}ms reshare={zec_reshare_ms:.1}ms group_key_invariant={} sig0_ok={} sig1_ok={}",
                zec0.group_key_bytes() == zec1.group_key_bytes(),
                zsig0.verified,
                zsig1.verified
            );
            println!(
                "[pd custody-signer] pBTC Taproot ({threshold}-of-{validators} BIP-340): dkg={btc_dkg_ms:.1}ms pk={} sig_ok={}",
                hex::encode(&bsig0.group_key_bytes),
                bsig0.verified
            );
            Ok(())
        }
        CustodySignerCommand::StakeDrill { total_shares } => {
            let epoch0_stakes = vec![
                (0, 30_000),
                (1, 22_000),
                (2, 16_000),
                (3, 12_000),
                (4, 10_000),
                (5, 6_000),
                (6, 4_000),
            ];
            let epoch1_stakes = vec![
                (0, 10_000),
                (1, 18_000),
                (2, 14_000),
                (3, 12_000),
                (4, 10_000),
                (5, 5_000),
                (6, 3_000),
                (7, 28_000),
            ];
            let alloc0 = StakeWeightedAllocation::from_stakes(&epoch0_stakes, total_shares)
                .map_err(|e| anyhow!("epoch0 allocation: {e}"))?;
            let alloc1 = StakeWeightedAllocation::from_stakes(&epoch1_stakes, total_shares)
                .map_err(|e| anyhow!("epoch1 allocation: {e}"))?;
            let t = alloc0.threshold;

            let t0 = Instant::now();
            let zec0 = ZcashFrostCommittee::run_stake_weighted_dkg(0, alloc0.clone())
                .map_err(|e| anyhow!("pZEC stake DKG: {e}"))?;
            let zec_dkg_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let t1 = Instant::now();
            let zsig0 = zec0
                .sign_withdrawal_by_validators(&[0, 1, 2], b"pZEC-stake-weighted-epoch0")
                .map_err(|e| anyhow!("pZEC sign0: {e}"))?;
            let zec_sign_ms = t1.elapsed().as_secs_f64() * 1000.0;

            let t2 = Instant::now();
            let zec1 = zec0
                .reshare_stake_weighted(1, alloc1.clone(), &[0, 1, 2])
                .map_err(|e| anyhow!("pZEC stake reshare: {e}"))?;
            let zec_reshare_ms = t2.elapsed().as_secs_f64() * 1000.0;
            let zsig1 = zec1
                .sign_withdrawal_by_validators(&[1, 2, 3, 7], b"pZEC-stake-weighted-epoch1")
                .map_err(|e| anyhow!("pZEC sign1: {e}"))?;

            let t3 = Instant::now();
            let btc0 = BitcoinTaprootCommittee::run_stake_weighted_dkg(0, alloc0)
                .map_err(|e| anyhow!("pBTC stake DKG: {e}"))?;
            let btc_dkg_ms = t3.elapsed().as_secs_f64() * 1000.0;

            let t4 = Instant::now();
            let bsig0 = btc0
                .sign_withdrawal_by_validators(&[0, 1, 2], b"pBTC-stake-weighted-epoch0-32b!!")
                .map_err(|e| anyhow!("pBTC sign0: {e}"))?;
            let btc_sign_ms = t4.elapsed().as_secs_f64() * 1000.0;

            let t5 = Instant::now();
            let btc1 = btc0
                .reshare_stake_weighted(1, alloc1, &[0, 1, 2])
                .map_err(|e| anyhow!("pBTC stake reshare: {e}"))?;
            let btc_reshare_ms = t5.elapsed().as_secs_f64() * 1000.0;
            let bsig1 = btc1
                .sign_withdrawal_by_validators(&[1, 2, 3, 7], b"pBTC-stake-weighted-epoch1-32b!!")
                .map_err(|e| anyhow!("pBTC sign1: {e}"))?;

            println!(
                "[pd custody-signer stake-drill] pZEC Orchard ({t}-of-{total_shares} stake-weighted): dkg={zec_dkg_ms:.1}ms sign={zec_sign_ms:.1}ms reshare={zec_reshare_ms:.1}ms address_invariant={} sig0_ok={} sig1_ok={} pk={}",
                zec0.group_key_bytes() == zec1.group_key_bytes(),
                zsig0.verified,
                zsig1.verified,
                hex::encode(zec0.group_key_bytes()),
            );
            println!(
                "[pd custody-signer stake-drill] pBTC Taproot ({t}-of-{total_shares} BIP-341 P2TR): dkg={btc_dkg_ms:.1}ms sign={btc_sign_ms:.1}ms reshare={btc_reshare_ms:.1}ms address_invariant={} sig0_ok={} sig1_ok={} p2tr_spk={}",
                btc0.taproot_p2tr_script_pubkey_hex() == btc1.taproot_p2tr_script_pubkey_hex(),
                bsig0.verified,
                bsig1.verified,
                btc0.taproot_p2tr_script_pubkey_hex(),
            );
            Ok(())
        }
        CustodySignerCommand::EscrowDrill { total_shares } => {
            let stakes = [30u64, 22, 16, 12, 10, 6, 4];
            let pairs: Vec<(usize, u64)> = stakes.iter().enumerate().map(|(i, &s)| (i, s)).collect();
            let alloc = StakeWeightedAllocation::from_stakes(&pairs, total_shares)
                .map_err(|e| anyhow!("allocation: {e}"))?;
            let t = alloc.threshold;

            let nodes: Vec<SimplexValidatorNode> = (0..7)
                .map(|i| SimplexValidatorNode::new(i, [0x60u8 + i as u8; 32], 0, 2))
                .collect();
            let ids: Vec<ValidatorIdentity> = nodes
                .iter()
                .zip(stakes.iter())
                .map(|(n, &s)| n.public_identity().with_voting_power(s))
                .collect();
            let room_id = blake3_hash(b"zk.poker-escrow-drill", b"table-1-alice-vs-bob");

            let t0 = Instant::now();
            let zec_room = ZcashNestedEscrowRoom::open(room_id, alloc.clone())
                .map_err(|e| anyhow!("open ZEC nested room: {e}"))?;
            let zec_open_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let zec_coop = zec_room
                .settle_cooperative(b"zk.poker-zec-happy-path")
                .map_err(|e| anyhow!("ZEC coop: {e}"))?;

            let zec_sighash = b"zk.poker-zec-dispute-alice-wins-99pct-fee-1pct".to_vec();
            let zec_claim = DisputeClaim {
                room_id,
                chain: CustodyChain::ZcashOrchard,
                winner_seat: SEAT_ALICE,
                pot_amount: 10_000_000,
                escrow_fee_bps: 100,
                transcript_hash: blake3_hash(b"poker-pvm", b"hand-1-alice-royal-flush"),
                payout_sighash: zec_sighash.clone(),
            };
            let zec_d = zec_claim.verdict_digest();
            let mut nodes = nodes;
            let zec_verdict = DisputeVerdictCert {
                claim: zec_claim,
                view: 0,
                signatures: [0usize, 1, 2]
                    .iter()
                    .map(|&i| (i, nodes[i].sign_notarize_digest(0, &zec_d)))
                    .collect(),
            };
            let t1 = Instant::now();
            let zec_disp = zec_room
                .settle_dispute(&zec_verdict, &ids, &[0, 1, 2], &zec_sighash)
                .map_err(|e| anyhow!("ZEC dispute: {e}"))?;
            let zec_disp_ms = t1.elapsed().as_secs_f64() * 1000.0;

            let t2 = Instant::now();
            let btc_room = BitcoinNestedEscrowRoom::open(room_id, alloc)
                .map_err(|e| anyhow!("open BTC nested room: {e}"))?;
            let btc_open_ms = t2.elapsed().as_secs_f64() * 1000.0;
            let btc_coop = btc_room
                .settle_cooperative(b"zk.poker-btc-happy-path-32bytes!")
                .map_err(|e| anyhow!("BTC coop: {e}"))?;

            let btc_sighash = b"zk.poker-btc-dispute-sighash-32b".to_vec();
            let btc_claim = DisputeClaim {
                room_id,
                chain: CustodyChain::BitcoinTaproot,
                winner_seat: SEAT_BOB,
                pot_amount: 200_000,
                escrow_fee_bps: 100,
                transcript_hash: blake3_hash(b"poker-pvm", b"hand-2-bob-full-house"),
                payout_sighash: btc_sighash.clone(),
            };
            let btc_d = btc_claim.verdict_digest();
            let btc_verdict = DisputeVerdictCert {
                claim: btc_claim,
                view: 1,
                signatures: [0usize, 1, 2]
                    .iter()
                    .map(|&i| (i, nodes[i].sign_notarize_digest(1, &btc_d)))
                    .collect(),
            };
            let t3 = Instant::now();
            let btc_disp = btc_room
                .settle_dispute(&btc_verdict, &ids, &[0, 1, 2], &btc_sighash)
                .map_err(|e| anyhow!("BTC dispute: {e}"))?;
            let btc_disp_ms = t3.elapsed().as_secs_f64() * 1000.0;

            println!(
                "[pd custody-signer escrow-drill] ZEC Orchard 2-of-3 (Seat 3 = Penumbra {t}-of-{total_shares} nested): open={zec_open_ms:.1}ms coop_ok={} dispute={zec_disp_ms:.1}ms dispute_ok={} inner_shares={} pk={}",
                zec_coop.verified,
                zec_disp.verified,
                zec_disp.inner_shares_used,
                hex::encode(zec_room.group_key_bytes()),
            );
            println!(
                "[pd custody-signer escrow-drill] BTC Taproot 2-of-3 (Seat 3 = Penumbra {t}-of-{total_shares} nested): open={btc_open_ms:.1}ms coop_ok={} dispute={btc_disp_ms:.1}ms dispute_ok={} inner_shares={} p2tr_spk={}",
                btc_coop.verified,
                btc_disp.verified,
                btc_disp.inner_shares_used,
                btc_room.p2tr_script_pubkey_hex(),
            );
            Ok(())
        }
        CustodySignerCommand::SignWithdrawal { rpc, index } => {
            let client = reqwest::Client::new();
            let sig: FrostCustodySignature = client
                .post(format!("{rpc}/sign_withdrawal"))
                .json(&PqSignWithdrawalRequest { index })
                .send()
                .await
                .context("POST /sign_withdrawal")?
                .error_for_status()
                .context("custody-signer withdrawal rejected")?
                .json()
                .await
                .context("decode FrostCustodySignature")?;
            println!("{}", serde_json::to_string_pretty(&sig)?);
            Ok(())
        }
        CustodySignerCommand::VerifyZcash {
            zebrad_rpc,
            rpc_user,
            rpc_pass,
            txid,
            amount,
            recipient,
            min_confirmations,
        } => {
            let auth = rpc_user
                .as_deref()
                .map(|u| (u, rpc_pass.as_deref().unwrap_or("")));
            let spec = ZcashChainSpec::mainnet(min_confirmations);
            let att = verify_zcash_deposit(&zebrad_rpc, auth, &spec, &txid, amount, &recipient)
                .await
                .map_err(|e| anyhow!("fail-closed Zcash mainnet verification rejected: {e}"))?;
            let out = serde_json::json!({
                "attestation": att,
                "attestation_digest": hex::encode(att.digest()),
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        CustodySignerCommand::VerifyBitcoin {
            bitcoind_rpc,
            rpc_user,
            rpc_pass,
            txid,
            p2tr_spk,
            amount,
            recipient,
            min_confirmations,
        } => {
            let auth = rpc_user
                .as_deref()
                .map(|u| (u, rpc_pass.as_deref().unwrap_or("")));
            let spec = BitcoinChainSpec::mainnet(min_confirmations);
            let att = verify_bitcoin_deposit(
                &bitcoind_rpc,
                auth,
                &spec,
                &txid,
                &p2tr_spk,
                amount,
                &recipient,
            )
            .await
            .map_err(|e| anyhow!("fail-closed Bitcoin mainnet verification rejected: {e}"))?;
            let out = serde_json::json!({
                "attestation": att,
                "attestation_digest": hex::encode(att.digest()),
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pq_keygen_isolated_seed_and_public_set_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "pd-pq-keygen-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut entries = Vec::new();
        let mut seeds = Vec::new();
        for i in 0..4 {
            let seed_path = dir.join(format!("val-{i}.seed"));
            let entry = run_pq_keygen(i, seed_path.clone(), None).expect("keygen");
            assert_eq!(entry.index, i);
            // Refusing overwrite protects live validator keys.
            assert!(run_pq_keygen(i, seed_path.clone(), None).is_err());
            let loaded_seed = load_validator_seed_file(&seed_path, true).expect("load seed");
            seeds.push(loaded_seed);
            entries.push(entry);
        }
        let pub_path = dir.join("validators-public.json");
        std::fs::write(
            &pub_path,
            serde_json::to_string_pretty(&entries).expect("json"),
        )
        .expect("write public");
        let loaded_ids = load_validators_public_file(&pub_path).expect("load public");
        assert_eq!(loaded_ids.len(), 4);
        for i in 0..4 {
            let derived = SimplexValidatorNode::new(i, seeds[i], 0, EPOCH_UPPER_DEPTH)
                .public_identity();
            assert_eq!(loaded_ids[i].validator_id, derived.validator_id);
            assert_eq!(loaded_ids[i].epoch_root, derived.epoch_root);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
