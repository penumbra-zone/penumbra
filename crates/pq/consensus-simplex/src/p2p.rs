//! Real multi-process TCP P2P Commonware-style Simplex BFT + ZODA DA validator networking
//! with JAM-style deterministic slot pacing, batched mempool, `144 B` `NullifyVote` leader
//! fault recovery, and persistent pure-Rust QMDB (BLAKE3 MMR + active bitmap) storage.
//!
//! Wire messages (length-prefixed `postcard` frames over TCP):
//! - `TxGossip`: gossips client transactions to all validators' batched mempools (survives offline leaders).
//! - `Propose`: slot leader (`view % n`) snapshots the batched mempool at `slot_open_ms(view)`,
//!   ZODA-encodes the batch (`k-of-n`), and sends each validator `i` its unique shard `da.shards[i]`.
//! - `Notarize`: every validator verifies slot timing + ZODA shard + Ligerito HVZK batch +
//!   staged `app_state_root`, then broadcasts a `368 B` `ligerito-wots` `NotarizeVote`.
//! - `Finalize`: once `>= 2f + 1` valid `NotarizeVote`s arrive, each validator broadcasts a
//!   `144 B` `FinalizeFastVote`; once `>= 2f + 1` arrive, every node commits atomically to QMDB.
//! - `Nullify`: if a slot leader is offline/slow past `nullify_timeout_ms`, validators broadcast
//!   a `144 B` `NullifyVote(view)` + upper path; `>= 2f + 1` advances to `view + 1` cleanly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ligerito_wots::consensus::{
    verify_finalize_fast, verify_notarize_batch, verify_nullify, FinalizeFastVote, NotarizeVote,
    NullifyVote, VIEWS_PER_SUBTREE,
};
use ligerito_wots::Hash16;
use penumbra_pq_pool::{
    asset_id_from_denom, blake3_hash, Hash32, MerklePath, PendingFrostWithdrawal, PqShieldedPool,
    PqTransaction,
};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::pq_transport::{accept_pq_encrypted_frame, send_pq_encrypted_frame};
use crate::qmdb::QmdbStore;
use crate::simplex::{
    ConsensusApp, CustodyEpochInfo, PqPoolApp, SimplexBlockHeader, SimplexValidatorNode,
    ValidatorIdentity,
};
use crate::zoda::{encode_block_da, verify_shard, ZodaConfig, ZodaShard};

const MAX_P2P_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_MEMPOOL_TXS: usize = 1024;
pub const EPOCH_UPPER_DEPTH: usize = 4; // 16 subtrees * 32 views = 512 views per epoch
const MAX_CLOCK_SKEW_MS: u64 = 250;

/// Length-prefixed TCP P2P Simplex BFT + ZODA wire message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum P2pMessage {
    /// Gossip a raw `PqTransaction` (postcard-encoded) into every validator's batched mempool.
    TxGossip { tx_bytes: Vec<u8> },
    /// Leader proposal delivering peer `i`'s unique ZODA shard + header + batched block tx payload.
    Propose {
        header: SimplexBlockHeader,
        tx_blobs: Vec<Vec<u8>>,
        shard: ZodaShard,
    },
    /// 368 B `ligerito-wots` PQ Notarize vote + upper subtree authentication path.
    Notarize {
        view: u64,
        validator_index: usize,
        header_digest: Hash32,
        vote_bytes: Vec<u8>,
        subtree_root: Hash16,
        upper_path: Vec<Hash16>,
    },
    /// 144 B preimage-reveal PQ FinalizeFast vote.
    Finalize {
        view: u64,
        validator_index: usize,
        header_digest: Hash32,
        vote_bytes: Vec<u8>,
    },
    /// 144 B preimage-reveal PQ Nullify vote to skip an offline/slow slot leader cleanly.
    Nullify {
        view: u64,
        validator_index: usize,
        vote_bytes: Vec<u8>,
        subtree_root: Hash16,
        upper_path: Vec<Hash16>,
    },
}

/// Configuration for one independent multi-process `pd pq-node` validator.
#[derive(Clone, Debug)]
pub struct P2pNodeConfig {
    pub validator_index: usize,
    pub p2p_bind: SocketAddr,
    pub peers: Vec<SocketAddr>,
    pub zoda_k: usize,
    pub blocks_per_epoch: u64,
    /// JAM-style deterministic slot length in ms (default `3000`; `0` = instant dev/test mode).
    pub slot_ms: u64,
    /// Shared JAM genesis epoch timestamp in Unix ms (`0` = current wall clock aligned to `slot_ms`).
    pub genesis_unix_ms: u64,
    /// Time in ms past slot open (with pending txs) before casting a `144 B` `NullifyVote`.
    pub nullify_timeout_ms: u64,
    /// Optional persistent QMDB data directory (zero RocksDB; survives crash/restart).
    pub data_dir: Option<PathBuf>,
    /// Number of recent ZODA DA shards retained on disk (bounded rolling window).
    pub zoda_retain_blocks: usize,
    /// Optional deterministic validator seed override; defaults to `[0x10 + validator_index; 32]`
    /// ONLY when `mainnet_mode == false`.
    pub validator_seed: Option<Hash32>,
    /// Public identities for all `0..peers.len()` validators (zero other validators' private keys).
    /// Required when `mainnet_mode == true` or when validators use distinct private seeds.
    pub validator_identities: Option<Vec<ValidatorIdentity>>,
    /// Mainnet lockdown: forbids default devnet seeds, requires explicit `validator_seed` +
    /// `validator_identities`, and enforces `SecurityProfile::Qrom128` + 10% turnstile breaker.
    pub mainnet_mode: bool,
}

/// Result returned to RPC callers once a submitted transaction finalizes across `>= 2f + 1` peers.
#[derive(Clone, Debug)]
pub struct P2pCommitInfo {
    pub height: u64,
    pub view: u64,
    pub epoch: u64,
    pub slot_time_ms: u64,
    pub block_tx_count: usize,
    pub first_output_pos: u64,
    pub output_count: usize,
    pub block_ms: f64,
    pub zoda_root: Hash32,
    pub notarize_bytes: usize,
    pub finalize_bytes: usize,
}

/// Lock-free readable snapshot served by HTTP RPC endpoints (`/status`, `/witness/:pos`, `/zoda_shard`).
#[derive(Clone, Debug)]
pub struct P2pNodeSnapshot {
    pub validator_index: usize,
    pub height: u64,
    pub view: u64,
    pub epoch: u64,
    pub slot_ms: u64,
    pub genesis_unix_ms: u64,
    pub last_block_time_ms: u64,
    pub last_block_tx_count: usize,
    pub nullified_slots: u64,
    pub mempool_len: usize,
    pub validators: usize,
    pub frost_threshold: usize,
    pub zoda_k: usize,
    pub zoda_n: usize,
    pub anchor_root: Hash32,
    pub state_root: Hash32,
    pub qmdb_root: Hash32,
    pub qmdb_log_bytes: u64,
    pub last_zoda_root: Hash32,
    pub note_count: u64,
    pub active_nullifiers: usize,
    pub pruned_nullifiers: u64,
    pub last_notarize_bytes: usize,
    pub last_finalize_bytes: usize,
    pub last_block_ms: f64,
    pub pending_withdrawals: Vec<PendingFrostWithdrawal>,
    pub last_shard: Option<ZodaShard>,
}

/// Serializable validator checkpoint stored inside QMDB (`key = "checkpoint"`).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedCheckpoint {
    app: PqPoolApp,
    height: u64,
    view: u64,
    last_header_digest: Hash32,
    last_zoda_root: Hash32,
    last_block_time_ms: u64,
    last_block_tx_count: usize,
    nullified_slots: u64,
    last_notarize_bytes: usize,
    last_finalize_bytes: usize,
}

enum ActorCmd {
    Net(P2pMessage),
    SubmitTx {
        tx_bytes: Vec<u8>,
        reply: oneshot::Sender<Result<P2pCommitInfo, String>>,
    },
    Witness {
        pos: u64,
        reply: oneshot::Sender<Option<MerklePath>>,
    },
}

/// Handle used by `pd pq-node`'s HTTP RPC server to interact with the live P2P Simplex actor.
#[derive(Clone)]
pub struct P2pConsensusHandle {
    tx: mpsc::UnboundedSender<ActorCmd>,
    snapshot: Arc<RwLock<P2pNodeSnapshot>>,
}

impl P2pConsensusHandle {
    pub fn snapshot(&self) -> Result<P2pNodeSnapshot, String> {
        self.snapshot
            .read()
            .map(|g| g.clone())
            .map_err(|_| "snapshot lock poisoned".to_string())
    }

    pub async fn submit_tx(&self, tx_bytes: Vec<u8>) -> Result<P2pCommitInfo, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCmd::SubmitTx {
                tx_bytes,
                reply: reply_tx,
            })
            .map_err(|_| "consensus actor stopped".to_string())?;
        tokio::time::timeout(Duration::from_secs(30), reply_rx)
            .await
            .map_err(|_| "timed out waiting for Simplex finality".to_string())?
            .map_err(|_| "consensus actor dropped waiter".to_string())?
    }

    pub async fn witness(&self, pos: u64) -> Option<MerklePath> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(ActorCmd::Witness {
                pos,
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok().flatten()
    }
}

struct StagedProposal {
    header: SimplexBlockHeader,
    header_digest: Hash32,
    staged_app: PqPoolApp,
    my_shard: ZodaShard,
    /// Per-transaction `(tx_waiter_key, first_output_pos, output_count)` for batched blocks!
    tx_placements: Vec<(Hash32, u64, usize)>,
    started_at: Instant,
}

fn default_validator_seed(index: usize) -> Hash32 {
    [0x10u8.wrapping_add(index as u8); 32]
}

fn tx_waiter_key(tx_bytes: &[u8]) -> Hash32 {
    blake3_hash(b"penumbra2-p2p-tx-waiter-v1", tx_bytes)
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn write_frame(addr: SocketAddr, payload: Arc<Vec<u8>>) {
    for attempt in 0..3u32 {
        if let Ok(Ok(mut stream)) =
            tokio::time::timeout(Duration::from_millis(400), TcpStream::connect(addr)).await
        {
            if send_pq_encrypted_frame(&mut stream, &payload).await.is_ok() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(20 * (attempt as u64 + 1))).await;
    }
    tracing::debug!(%addr, "peer unreachable for PQ-encrypted P2P Simplex frame");
}

fn send_msg_async(addr: SocketAddr, msg: &P2pMessage) {
    if let Ok(bytes) = postcard::to_allocvec(msg) {
        let payload = Arc::new(bytes);
        tokio::spawn(async move {
            write_frame(addr, payload).await;
        });
    }
}

fn broadcast_msg_async(peers: &[SocketAddr], my_index: usize, msg: &P2pMessage) {
    if let Ok(bytes) = postcard::to_allocvec(msg) {
        let payload = Arc::new(bytes);
        for (i, &addr) in peers.iter().enumerate() {
            if i == my_index {
                continue;
            }
            let p = payload.clone();
            tokio::spawn(async move {
                write_frame(addr, p).await;
            });
        }
    }
}

/// Spawn one independent TCP P2P Simplex BFT + ZODA + QMDB validator node.
pub async fn spawn_p2p_simplex_node(cfg: P2pNodeConfig) -> Result<P2pConsensusHandle, String> {
    let n = cfg.peers.len();
    if n < 4 {
        return Err(format!("Simplex BFT requires at least 4 validators, got {n}"));
    }
    if cfg.validator_index >= n {
        return Err(format!(
            "validator_index {} out of range for {} peers",
            cfg.validator_index, n
        ));
    }
    let zoda_cfg = ZodaConfig {
        k: cfg.zoda_k,
        n,
    };
    let quorum = (2 * n) / 3 + 1;

    let genesis_unix_ms = if cfg.genesis_unix_ms > 0 {
        cfg.genesis_unix_ms
    } else if cfg.slot_ms > 0 {
        let now = now_unix_ms();
        now - (now % cfg.slot_ms)
    } else {
        now_unix_ms()
    };

    // Build ONLY this validator's private signer; load peer public identities without ever
    // deriving or holding any other validator's private seed when `validator_identities` is set.
    if cfg.mainnet_mode && (cfg.validator_seed.is_none() || cfg.validator_identities.is_none()) {
        return Err(
            "mainnet_mode requires explicit validator_seed and validator_identities (devnet seeds forbidden)"
                .to_string(),
        );
    }
    let my_seed = cfg
        .validator_seed
        .unwrap_or_else(|| default_validator_seed(cfg.validator_index));
    let my_node = SimplexValidatorNode::new(cfg.validator_index, my_seed, 0, EPOCH_UPPER_DEPTH);
    let my_public = my_node.public_identity();

    let identities: Vec<ValidatorIdentity> = if let Some(pub_ids) = cfg.validator_identities.clone() {
        if pub_ids.len() != n {
            return Err(format!(
                "validator_identities length {} does not match peers length {}",
                pub_ids.len(),
                n
            ));
        }
        let expected = &pub_ids[cfg.validator_index];
        if expected.validator_id != my_public.validator_id
            || expected.epoch_root != my_public.epoch_root
            || expected.registration.base_view != my_public.registration.base_view
            || expected.registration.upper_depth != my_public.registration.upper_depth
        {
            return Err(format!(
                "local validator_seed at index {} does not match published validator_identities entry",
                cfg.validator_index
            ));
        }
        pub_ids
    } else {
        if cfg.validator_seed.is_some() {
            return Err(
                "custom validator_seed requires validator_identities so peers share the matching public epoch_root"
                    .to_string(),
            );
        }
        (0..n)
            .map(|i| {
                if i == cfg.validator_index {
                    my_public.clone()
                } else {
                    SimplexValidatorNode::new(i, default_validator_seed(i), 0, EPOCH_UPPER_DEPTH)
                        .public_identity()
                }
            })
            .collect()
    };
    let custody = CustodyEpochInfo::for_validators(
        0,
        identities.iter().map(|v| v.validator_id).collect(),
    );

    // Initialize or reload persistent QMDB store!
    let mut qmdb = match &cfg.data_dir {
        Some(dir) => Some(QmdbStore::open(dir).map_err(|e| format!("open qmdb: {e}"))?),
        None => None,
    };

    let (
        app,
        height,
        view,
        last_header_digest,
        last_zoda_root,
        last_block_time_ms,
        last_block_tx_count,
        nullified_slots,
        last_notarize_bytes,
        last_finalize_bytes,
        last_shard,
    ) = if let Some(ref db) = qmdb {
        if let Some(raw_cp) = db.get(b"checkpoint") {
            let cp: PersistedCheckpoint = postcard::from_bytes(raw_cp)
                .map_err(|e| format!("decode QMDB checkpoint: {e:?}"))?;
            let shard = if cp.height > 0 {
                db.load_zoda_shard(cp.height).ok().flatten()
            } else {
                None
            };
            tracing::info!(
                validator = cfg.validator_index,
                height = cp.height,
                view = cp.view,
                qmdb_root = %hex::encode(db.root()),
                qmdb_log_bytes = db.log_bytes(),
                "recovered PQ Simplex validator state from QMDB on disk"
            );
            (
                cp.app,
                cp.height,
                cp.view,
                cp.last_header_digest,
                cp.last_zoda_root,
                cp.last_block_time_ms,
                cp.last_block_tx_count,
                cp.nullified_slots,
                cp.last_notarize_bytes,
                cp.last_finalize_bytes,
                shard,
            )
        } else {
            let mut pool = PqShieldedPool::new();
            if cfg.mainnet_mode {
                pool.min_security_profile = penumbra_pq_pool::SecurityProfile::Qrom128;
                pool.turnstile_window_bps = 1000;
            }
            pool.set_turnstile_cap(asset_id_from_denom("upenumbra"), 100_000_000_000);
            pool.set_turnstile_cap(asset_id_from_denom("pZEC"), 21_000_000_000_000);
            pool.set_turnstile_cap(asset_id_from_denom("pBTC"), 21_000_000_000_000);
            (
                PqPoolApp::new(pool, cfg.blocks_per_epoch),
                0,
                0,
                [0u8; 32],
                [0u8; 32],
                genesis_unix_ms,
                0,
                0,
                0,
                0,
                None,
            )
        }
    } else {
        let mut pool = PqShieldedPool::new();
        if cfg.mainnet_mode {
            pool.min_security_profile = penumbra_pq_pool::SecurityProfile::Qrom128;
            pool.turnstile_window_bps = 1000;
        }
        pool.set_turnstile_cap(asset_id_from_denom("upenumbra"), 100_000_000_000);
        pool.set_turnstile_cap(asset_id_from_denom("pZEC"), 21_000_000_000_000);
        pool.set_turnstile_cap(asset_id_from_denom("pBTC"), 21_000_000_000_000);
        (
            PqPoolApp::new(pool, cfg.blocks_per_epoch),
            0,
            0,
            [0u8; 32],
            [0u8; 32],
            genesis_unix_ms,
            0,
            0,
            0,
            0,
            None,
        )
    };

    let qmdb_root = qmdb.as_mut().map(|d| d.root()).unwrap_or([0u8; 32]);
    let qmdb_log_bytes = qmdb.as_ref().map(|d| d.log_bytes()).unwrap_or(0);

    let initial_snapshot = P2pNodeSnapshot {
        validator_index: cfg.validator_index,
        height,
        view,
        epoch: app.pool.nullifiers.current_epoch,
        slot_ms: cfg.slot_ms,
        genesis_unix_ms,
        last_block_time_ms,
        last_block_tx_count,
        nullified_slots,
        mempool_len: 0,
        validators: n,
        frost_threshold: custody.frost_threshold,
        zoda_k: zoda_cfg.k,
        zoda_n: zoda_cfg.n,
        anchor_root: app.pool.state_tree.root(),
        state_root: app.pool.state_root(),
        qmdb_root,
        qmdb_log_bytes,
        last_zoda_root,
        note_count: app.pool.state_tree.len(),
        active_nullifiers: app.pool.nullifiers.active_len(),
        pruned_nullifiers: app.pool.nullifiers.total_pruned_nullifiers,
        last_notarize_bytes,
        last_finalize_bytes,
        last_block_ms: 0.0,
        pending_withdrawals: app.pool.pending_frost_withdrawals.clone(),
        last_shard: last_shard.clone(),
    };
    let snapshot = Arc::new(RwLock::new(initial_snapshot));

    let listener = TcpListener::bind(cfg.p2p_bind)
        .await
        .map_err(|e| format!("bind p2p {}: {e}", cfg.p2p_bind))?;
    tracing::info!(
        validator = cfg.validator_index,
        p2p_bind = %cfg.p2p_bind,
        validators = n,
        quorum,
        zoda_k = zoda_cfg.k,
        slot_ms = cfg.slot_ms,
        genesis_unix_ms,
        nullify_timeout_ms = cfg.nullify_timeout_ms,
        height,
        view,
        "PQ Simplex P2P validator listening (X25519+ML-KEM-768+ChaCha20Poly1305)"
    );

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

    // Spawn PQ-encrypted TCP listener task (every connection uses X25519+ML-KEM-768 handshake).
    let net_tx = cmd_tx.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((mut stream, _remote)) => {
                    let tx = net_tx.clone();
                    tokio::spawn(async move {
                        if let Ok(Ok(buf)) = tokio::time::timeout(
                            Duration::from_secs(5),
                            accept_pq_encrypted_frame(&mut stream, MAX_P2P_FRAME_BYTES),
                        )
                        .await
                        {
                            if let Ok(msg) = postcard::from_bytes::<P2pMessage>(&buf) {
                                let _ = tx.send(ActorCmd::Net(msg));
                            }
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("P2P accept error: {e}");
                }
            }
        }
    });

    let mut actor = SimplexP2pActor {
        my_index: cfg.validator_index,
        peers: cfg.peers,
        zoda_cfg,
        quorum,
        slot_ms: cfg.slot_ms,
        genesis_unix_ms,
        nullify_timeout_ms: cfg.nullify_timeout_ms.max(100),
        zoda_retain_blocks: cfg.zoda_retain_blocks.max(4),
        node: my_node,
        identities,
        app,
        qmdb,
        height,
        view,
        last_header_digest,
        last_zoda_root,
        last_block_time_ms,
        last_block_tx_count,
        nullified_slots,
        last_notarize_bytes,
        last_finalize_bytes,
        last_block_ms: 0.0,
        last_shard,
        mempool: Vec::new(),
        mempool_seen: HashSet::new(),
        view_tx_pending_since_ms: None,
        proposals: BTreeMap::new(),
        buffered_proposals: BTreeMap::new(),
        notarizes: BTreeMap::new(),
        finalizes: BTreeMap::new(),
        nullifies: BTreeMap::new(),
        notarized_views: BTreeMap::new(),
        finalized_views: BTreeMap::new(),
        nullified_views: BTreeMap::new(),
        proposed_views: BTreeMap::new(),
        tx_waiters: HashMap::new(),
        snapshot: snapshot.clone(),
    };
    tokio::spawn(async move {
        actor.run(cmd_rx).await;
    });

    Ok(P2pConsensusHandle {
        tx: cmd_tx,
        snapshot,
    })
}

struct SimplexP2pActor {
    my_index: usize,
    peers: Vec<SocketAddr>,
    zoda_cfg: ZodaConfig,
    quorum: usize,
    slot_ms: u64,
    genesis_unix_ms: u64,
    nullify_timeout_ms: u64,
    zoda_retain_blocks: usize,
    node: SimplexValidatorNode,
    identities: Vec<ValidatorIdentity>,
    app: PqPoolApp,
    qmdb: Option<QmdbStore>,
    height: u64,
    view: u64,
    last_header_digest: Hash32,
    last_zoda_root: Hash32,
    last_block_time_ms: u64,
    last_block_tx_count: usize,
    nullified_slots: u64,
    last_notarize_bytes: usize,
    last_finalize_bytes: usize,
    last_block_ms: f64,
    last_shard: Option<ZodaShard>,
    /// Ordered mempool batch `(tx_key, tx_bytes)` collected across the JAM slot window.
    mempool: Vec<(Hash32, Vec<u8>)>,
    mempool_seen: HashSet<Hash32>,
    /// Wall-clock ms when the current view first had a pending tx (drives offline-leader timeout).
    view_tx_pending_since_ms: Option<u64>,
    proposals: BTreeMap<u64, StagedProposal>,
    buffered_proposals: BTreeMap<u64, (SimplexBlockHeader, Vec<Vec<u8>>, ZodaShard)>,
    notarizes: BTreeMap<u64, BTreeMap<usize, (Hash32, NotarizeVote)>>,
    finalizes: BTreeMap<u64, BTreeMap<usize, (Hash32, FinalizeFastVote)>>,
    nullifies: BTreeMap<u64, BTreeMap<usize, NullifyVote>>,
    notarized_views: BTreeMap<u64, bool>,
    finalized_views: BTreeMap<u64, bool>,
    nullified_views: BTreeMap<u64, bool>,
    proposed_views: BTreeMap<u64, bool>,
    tx_waiters: HashMap<Hash32, Vec<oneshot::Sender<Result<P2pCommitInfo, String>>>>,
    snapshot: Arc<RwLock<P2pNodeSnapshot>>,
}

impl SimplexP2pActor {
    async fn run(&mut self, mut rx: mpsc::UnboundedReceiver<ActorCmd>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                maybe_cmd = rx.recv() => {
                    let Some(cmd) = maybe_cmd else { break; };
                    match cmd {
                        ActorCmd::Witness { pos, reply } => {
                            let _ = reply.send(self.app.pool.state_tree.witness(pos));
                        }
                        ActorCmd::SubmitTx { tx_bytes, reply } => {
                            self.handle_submit_tx(tx_bytes, reply);
                        }
                        ActorCmd::Net(msg) => {
                            self.handle_net(msg);
                        }
                    }
                }
                _ = ticker.tick() => {
                    self.on_clock_tick();
                }
            }
        }
    }

    fn current_leader(&self) -> usize {
        (self.view as usize) % self.peers.len()
    }

    /// JAM-style deterministic wall-clock open timestamp for `view`.
    fn slot_open_ms(&self, view: u64) -> u64 {
        self.genesis_unix_ms.saturating_add(view.saturating_mul(self.slot_ms))
    }

    fn enqueue_mempool(&mut self, tx_bytes: Vec<u8>) -> bool {
        if self.mempool.len() >= MAX_MEMPOOL_TXS || tx_bytes.len() > MAX_P2P_FRAME_BYTES {
            return false;
        }
        let key = tx_waiter_key(&tx_bytes);
        if !self.mempool_seen.insert(key) {
            return false;
        }
        self.mempool.push((key, tx_bytes));
        if self.view_tx_pending_since_ms.is_none() {
            self.view_tx_pending_since_ms = Some(now_unix_ms());
        }
        if let Ok(mut snap) = self.snapshot.write() {
            snap.mempool_len = self.mempool.len();
        }
        true
    }

    fn handle_submit_tx(
        &mut self,
        tx_bytes: Vec<u8>,
        reply: oneshot::Sender<Result<P2pCommitInfo, String>>,
    ) {
        if postcard::from_bytes::<PqTransaction>(&tx_bytes).is_err() {
            let _ = reply.send(Err("invalid postcard PqTransaction".to_string()));
            return;
        }
        let key = tx_waiter_key(&tx_bytes);
        self.tx_waiters.entry(key).or_default().push(reply);

        if self.enqueue_mempool(tx_bytes.clone()) {
            // Gossip to ALL peers so if the current slot leader is offline, the next leader
            // already holds the batched mempool after NullifyVote skips the dead slot!
            broadcast_msg_async(
                &self.peers,
                self.my_index,
                &P2pMessage::TxGossip { tx_bytes },
            );
        }

        // In instant dev/test mode (`slot_ms == 0`), leader proposes immediately.
        if self.slot_ms == 0 {
            self.on_clock_tick();
        }
    }

    fn handle_net(&mut self, msg: P2pMessage) {
        match msg {
            P2pMessage::TxGossip { tx_bytes } => {
                if postcard::from_bytes::<PqTransaction>(&tx_bytes).is_ok() {
                    self.enqueue_mempool(tx_bytes);
                    if self.slot_ms == 0 {
                        self.on_clock_tick();
                    }
                }
            }
            P2pMessage::Propose {
                header,
                tx_blobs,
                shard,
            } => {
                if header.view > self.view
                    && header.view <= self.view.saturating_add(4)
                    && header.height == self.height + 1
                {
                    self.buffered_proposals
                        .entry(header.view)
                        .or_insert((header, tx_blobs, shard));
                } else {
                    self.handle_propose(header, tx_blobs, shard);
                }
            }
            P2pMessage::Notarize {
                view,
                validator_index,
                header_digest,
                vote_bytes,
                subtree_root,
                upper_path,
            } => {
                self.handle_notarize(
                    view,
                    validator_index,
                    header_digest,
                    vote_bytes,
                    subtree_root,
                    upper_path,
                );
            }
            P2pMessage::Finalize {
                view,
                validator_index,
                header_digest,
                vote_bytes,
            } => {
                self.handle_finalize(view, validator_index, header_digest, vote_bytes);
            }
            P2pMessage::Nullify {
                view,
                validator_index,
                vote_bytes,
                subtree_root,
                upper_path,
            } => {
                self.handle_nullify(view, validator_index, vote_bytes, subtree_root, upper_path);
            }
        }
    }

    /// Driven every 50 ms by the JAM-style deterministic slot clock:
    /// 1. If our slot is open (`now >= slot_open_ms(view)`) and we are leader with queued txs,
    ///    snapshot the entire mempool batch into ONE ZODA-encoded Simplex block!
    /// 2. If `now >= deadline(view)` with pending txs and no proposal/finality from the leader,
    ///    emit our `144 B` `NullifyVote(view)` so `>= 2f+1` peers cleanly skip the offline leader!
    fn on_clock_tick(&mut self) {
        if self.mempool.is_empty() {
            return;
        }
        let now = now_unix_ms();
        let slot_open = self.slot_open_ms(self.view);

        // 1. Leader proposes the entire batched mempool once the JAM slot opens.
        if self.current_leader() == self.my_index
            && !self.proposed_views.contains_key(&self.view)
            && !self.nullified_views.contains_key(&self.view)
            && (self.slot_ms == 0 || now >= slot_open)
        {
            let batch: Vec<Vec<u8>> = self.mempool.iter().map(|(_, b)| b.clone()).collect();
            self.lead_proposal(batch);
            return;
        }

        // 2. Offline / stalled leader detection -> cast 144 B PQ NullifyVote(view)!
        //    In Simplex BFT, casting Nullify(v) after Notarize(v) (as long as we have NOT cast
        //    Finalize(v)) is legal and required to prevent 2-vs-2 split-view deadlocks.
        if !self.finalized_views.contains_key(&self.view)
            && !self.nullified_views.contains_key(&self.view)
        {
            let pending_since = self.view_tx_pending_since_ms.unwrap_or(now);
            let wait_anchor = if self.slot_ms == 0 {
                pending_since
            } else {
                slot_open.max(pending_since)
            };
            if now >= wait_anchor.saturating_add(self.nullify_timeout_ms) {
                self.cast_nullify(self.view);
            }
        }
    }

    fn cast_nullify(&mut self, view: u64) {
        // BFT safety invariant: NEVER cast NullifyVote if we already cast FinalizeFastVote for this view!
        if self.nullified_views.contains_key(&view) || self.finalized_views.contains_key(&view) {
            return;
        }
        let nvote = self.node.sign_nullify(view);
        let vote_bytes = nvote.to_bytes();
        let subtree_root = self.identities[self.my_index].epoch_root;
        let upper_path = self.node.upper_path_for_view(view);

        self.nullified_views.insert(view, true);
        self.nullifies
            .entry(view)
            .or_default()
            .insert(self.my_index, nvote);

        tracing::warn!(
            validator = self.my_index,
            view,
            leader = (view as usize) % self.peers.len(),
            "slot leader timed out -> broadcasting stateless PQ NullifyVote"
        );
        broadcast_msg_async(
            &self.peers,
            self.my_index,
            &P2pMessage::Nullify {
                view,
                validator_index: self.my_index,
                vote_bytes,
                subtree_root,
                upper_path,
            },
        );
        self.try_advance_nullify(view);
    }

    fn lead_proposal(&mut self, tx_blobs: Vec<Vec<u8>>) {
        let view = self.view;
        if self.proposed_views.contains_key(&view) || tx_blobs.is_empty() {
            return;
        }
        let next_h = self.height + 1;

        // Filter/stage valid txs into ONE batched block so one invalid tx cannot poison valid peers.
        let mut staged = self.app.clone();
        if let Err(e) = staged.begin_block(next_h, view) {
            self.fail_txs(&tx_blobs, e);
            return;
        }
        let mut valid_blobs = Vec::with_capacity(tx_blobs.len());
        let mut rejected_blobs = Vec::new();
        for blob in tx_blobs {
            let mut trial = staged.clone();
            match trial.deliver_tx(&blob) {
                Ok(()) => {
                    staged = trial;
                    valid_blobs.push(blob);
                }
                Err(e) => {
                    rejected_blobs.push((blob, e));
                }
            }
        }
        for (bad_blob, err) in rejected_blobs {
            let k = tx_waiter_key(&bad_blob);
            self.mempool.retain(|(mk, _)| *mk != k);
            self.mempool_seen.remove(&k);
            if let Some(waiters) = self.tx_waiters.remove(&k) {
                for w in waiters {
                    let _ = w.send(Err(err.clone()));
                }
            }
        }
        if valid_blobs.is_empty() {
            return;
        }
        if let Err(e) = staged.end_block(next_h) {
            self.fail_txs(&valid_blobs, e);
            return;
        }
        let app_state_root = match staged.commit() {
            Ok(r) => r,
            Err(e) => {
                self.fail_txs(&valid_blobs, e);
                return;
            }
        };

        let da_payload = match postcard::to_allocvec(&valid_blobs) {
            Ok(b) => b,
            Err(e) => {
                self.fail_txs(&valid_blobs, format!("encode da: {e:?}"));
                return;
            }
        };
        let encoded_da = match encode_block_da(&da_payload, self.zoda_cfg) {
            Ok(d) => d,
            Err(e) => {
                self.fail_txs(&valid_blobs, format!("zoda encode: {e}"));
                return;
            }
        };
        let header = SimplexBlockHeader {
            height: next_h,
            view,
            parent_hash: self.last_header_digest,
            app_state_root,
            zoda_root: encoded_da.zoda_root,
            da_payload_bytes: da_payload.len() as u64,
            tx_count: valid_blobs.len() as u32,
        };

        self.proposed_views.insert(view, true);

        for (i, &peer_addr) in self.peers.iter().enumerate() {
            if i == self.my_index {
                continue;
            }
            let msg = P2pMessage::Propose {
                header: header.clone(),
                tx_blobs: valid_blobs.clone(),
                shard: encoded_da.shards[i].clone(),
            };
            send_msg_async(peer_addr, &msg);
        }

        let my_shard = encoded_da.shards[self.my_index].clone();
        self.handle_propose(header, valid_blobs, my_shard);
    }

    fn fail_txs(&mut self, tx_blobs: &[Vec<u8>], err: String) {
        for blob in tx_blobs {
            let key = tx_waiter_key(blob);
            self.mempool.retain(|(mk, _)| *mk != key);
            self.mempool_seen.remove(&key);
            if let Some(waiters) = self.tx_waiters.remove(&key) {
                for w in waiters {
                    let _ = w.send(Err(err.clone()));
                }
            }
        }
    }

    fn handle_propose(
        &mut self,
        header: SimplexBlockHeader,
        tx_blobs: Vec<Vec<u8>>,
        shard: ZodaShard,
    ) {
        if header.view != self.view || header.height != self.height + 1 {
            return;
        }
        if header.parent_hash != self.last_header_digest {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                "ignoring proposal with mismatched parent_hash"
            );
            return;
        }
        if self.proposals.contains_key(&header.view) {
            return;
        }
        // JAM deterministic clock guard: reject proposals arriving early beyond MAX_CLOCK_SKEW_MS!
        if self.slot_ms > 0 {
            let open_ms = self.slot_open_ms(header.view);
            if now_unix_ms().saturating_add(MAX_CLOCK_SKEW_MS) < open_ms {
                tracing::warn!(
                    validator = self.my_index,
                    view = header.view,
                    "rejecting early proposal before JAM slot open"
                );
                return;
            }
        }

        let t0 = Instant::now();

        // 1. Validate header fields & ZODA-gated verification: verify OUR unique shard FIRST!
        if tx_blobs.is_empty()
            || header.tx_count as usize != tx_blobs.len()
            || shard.k != self.zoda_cfg.k
            || shard.n != self.zoda_cfg.n
            || shard.index != self.my_index
            || !verify_shard(&header.zoda_root, &shard)
        {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                "rejecting proposal: invalid header counts or ZODA DA shard"
            );
            return;
        }

        // 2. Verify payload matches ZODA commitment & header.da_payload_bytes.
        let Ok(da_payload) = postcard::to_allocvec(&tx_blobs) else {
            return;
        };
        if header.da_payload_bytes as usize != da_payload.len() {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                "rejecting proposal: da_payload_bytes mismatch"
            );
            return;
        }
        let Ok(re_encoded) = encode_block_da(&da_payload, self.zoda_cfg) else {
            return;
        };
        if re_encoded.zoda_root != header.zoda_root {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                "rejecting proposal: payload zoda_root mismatch"
            );
            return;
        }

        // 3. Deterministically stage & verify all Ligerito HVZK + WOTS+C transactions in the batch!
        let mut tx_placements = Vec::with_capacity(tx_blobs.len());
        let mut staged = self.app.clone();
        if staged.begin_block(header.height, header.view).is_err() {
            return;
        }
        for blob in &tx_blobs {
            let tx_first_pos = staged.pool.state_tree.len();
            let out_count = postcard::from_bytes::<PqTransaction>(blob)
                .map(|tx| tx.body.output_commitments.len())
                .unwrap_or(0);
            if staged.deliver_tx(blob).is_err() {
                tracing::warn!(
                    validator = self.my_index,
                    view = header.view,
                    "rejecting proposal: transaction verification failed"
                );
                return;
            }
            tx_placements.push((tx_waiter_key(blob), tx_first_pos, out_count));
        }
        if staged.end_block(header.height).is_err() {
            return;
        }
        let Ok(computed_root) = staged.commit() else {
            return;
        };
        if computed_root != header.app_state_root {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                "rejecting proposal: app_state_root mismatch"
            );
            return;
        }

        // 4. Sign 368 B PQ WOTS+C NotarizeVote!
        let vote = match self.node.verify_da_and_notarize(&header, &shard) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(validator = self.my_index, "notarize failed: {e}");
                return;
            }
        };
        let header_digest = header.digest();
        let vote_bytes = vote.to_bytes();
        let subtree_root = self.identities[self.my_index].epoch_root;
        let upper_path = self.node.upper_path_for_view(header.view);

        self.proposals.insert(
            header.view,
            StagedProposal {
                header: header.clone(),
                header_digest,
                staged_app: staged,
                my_shard: shard,
                tx_placements,
                started_at: t0,
            },
        );
        self.notarized_views.insert(header.view, true);
        self.notarizes
            .entry(header.view)
            .or_default()
            .insert(self.my_index, (header_digest, vote));

        broadcast_msg_async(
            &self.peers,
            self.my_index,
            &P2pMessage::Notarize {
                view: header.view,
                validator_index: self.my_index,
                header_digest,
                vote_bytes,
                subtree_root,
                upper_path,
            },
        );

        self.try_advance_view(header.view);
    }

    fn handle_notarize(
        &mut self,
        view: u64,
        validator_index: usize,
        header_digest: Hash32,
        vote_bytes: Vec<u8>,
        _subtree_root: Hash16,
        _upper_path: Vec<Hash16>,
    ) {
        let max_view = self.view.saturating_add(VIEWS_PER_SUBTREE as u64);
        if view < self.view || view > max_view || validator_index >= self.identities.len() {
            return;
        }
        let v = &self.identities[validator_index];
        let Some(vote) = NotarizeVote::from_bytes(&vote_bytes, v.registration.path_len()) else {
            return;
        };
        let items = [(&v.registration, &vote)];
        if !verify_notarize_batch(view, &header_digest, &items) {
            return;
        }

        self.notarizes
            .entry(view)
            .or_default()
            .insert(validator_index, (header_digest, vote));

        self.try_advance_view(view);
    }

    fn handle_finalize(
        &mut self,
        view: u64,
        validator_index: usize,
        header_digest: Hash32,
        vote_bytes: Vec<u8>,
    ) {
        let max_view = self.view.saturating_add(VIEWS_PER_SUBTREE as u64);
        if view < self.view || view > max_view || validator_index >= self.identities.len() {
            return;
        }
        let v = &self.identities[validator_index];
        let Some(fvote) = FinalizeFastVote::from_bytes(&vote_bytes, v.registration.path_len())
        else {
            return;
        };
        if !verify_finalize_fast(&v.registration, view, &fvote) {
            return;
        }

        self.finalizes
            .entry(view)
            .or_default()
            .insert(validator_index, (header_digest, fvote));

        self.try_advance_view(view);
    }

    fn handle_nullify(
        &mut self,
        view: u64,
        validator_index: usize,
        vote_bytes: Vec<u8>,
        _subtree_root: Hash16,
        _upper_path: Vec<Hash16>,
    ) {
        let max_view = self.view.saturating_add(VIEWS_PER_SUBTREE as u64);
        if view < self.view || view > max_view || validator_index >= self.identities.len() {
            return;
        }
        let v = &self.identities[validator_index];
        let Some(nvote) = NullifyVote::from_bytes(&vote_bytes, v.registration.path_len()) else {
            return;
        };
        if !verify_nullify(&v.registration, view, &nvote) {
            tracing::warn!(
                validator = self.my_index,
                from = validator_index,
                view,
                "rejecting invalid stateless PQ NullifyVote"
            );
            return;
        }
        self.nullifies
            .entry(view)
            .or_default()
            .insert(validator_index, nvote);
        self.try_advance_nullify(view);
    }

    fn try_advance_nullify(&mut self, view: u64) {
        if view != self.view {
            return;
        }
        let count = self.nullifies.get(&view).map(|m| m.len()).unwrap_or(0);
        if count >= self.quorum {
            self.view += 1;
            self.nullified_slots += 1;
            self.view_tx_pending_since_ms = if self.mempool.is_empty() {
                None
            } else {
                Some(now_unix_ms())
            };
            self.prune_old_views();
            self.persist_checkpoint_if_configured(None);
            self.refresh_snapshot();
            if let Some((hdr, blobs, sh)) = self.buffered_proposals.remove(&self.view) {
                self.handle_propose(hdr, blobs, sh);
            }
            tracing::info!(
                validator = self.my_index,
                nullified_view = view,
                next_view = self.view,
                nullify_quorum = count,
                "advanced past offline leader via 2f+1 PQ NullifyVotes"
            );
            // If we are now the leader for the new view and slot is open (or instant mode), lead right away!
            self.on_clock_tick();
        }
    }

    fn prune_old_views(&mut self) {
        self.proposals.retain(|&v, _| v >= self.view);
        self.buffered_proposals.retain(|&v, _| v >= self.view);
        self.notarizes.retain(|&v, _| v >= self.view);
        self.finalizes.retain(|&v, _| v >= self.view);
        self.nullifies.retain(|&v, _| v >= self.view);
        self.notarized_views.retain(|&v, _| v >= self.view);
        self.finalized_views.retain(|&v, _| v >= self.view);
        self.nullified_views.retain(|&v, _| v >= self.view);
        self.proposed_views.retain(|&v, _| v >= self.view);
    }

    fn persist_checkpoint_if_configured(&mut self, new_shard: Option<(u64, &ZodaShard)>) {
        let Some(ref mut db) = self.qmdb else {
            return;
        };
        let cp = PersistedCheckpoint {
            app: self.app.clone(),
            height: self.height,
            view: self.view,
            last_header_digest: self.last_header_digest,
            last_zoda_root: self.last_zoda_root,
            last_block_time_ms: self.last_block_time_ms,
            last_block_tx_count: self.last_block_tx_count,
            nullified_slots: self.nullified_slots,
            last_notarize_bytes: self.last_notarize_bytes,
            last_finalize_bytes: self.last_finalize_bytes,
        };
        if let Ok(cp_bytes) = postcard::to_allocvec(&cp) {
            let _ = db.put(b"checkpoint".to_vec(), cp_bytes);
            let _ = db.put(b"state_root".to_vec(), self.app.pool.state_root().to_vec());
            let _ = db.put(b"zoda_root".to_vec(), self.last_zoda_root.to_vec());
            // Commit every outbound IBC v2 EVM packet under `ibcv2/packets/<evm_chain_id>/<seq>`
            // so Ethereum / L2 / BNB light clients can verify BLAKE3 MMR inclusion proofs directly!
            for pkt in &self.app.pool.pending_ibcv2_packets {
                let key = pkt.qmdb_key();
                if db.get(&key).is_none() {
                    if let Ok(val) = postcard::to_allocvec(pkt) {
                        let _ = db.put(key, val);
                    }
                }
            }
            let _ = db.commit();
            // Auto-compact superseded QMDB records on epoch boundaries so disk stays bounded!
            if self.height > 0 && self.height % self.app.blocks_per_epoch == 0 {
                let _ = db.prune_inactive();
            }
        }
        if let Some((h, shard)) = new_shard {
            let _ = db.save_zoda_shard(h, shard, self.zoda_retain_blocks);
        }
    }

    fn refresh_snapshot(&self) {
        let qmdb_root = self.qmdb.as_ref().map(|d| d.root()).unwrap_or([0u8; 32]);
        let qmdb_log_bytes = self.qmdb.as_ref().map(|d| d.log_bytes()).unwrap_or(0);
        if let Ok(mut snap) = self.snapshot.write() {
            snap.height = self.height;
            snap.view = self.view;
            snap.epoch = self.app.pool.nullifiers.current_epoch;
            snap.last_block_time_ms = self.last_block_time_ms;
            snap.last_block_tx_count = self.last_block_tx_count;
            snap.nullified_slots = self.nullified_slots;
            snap.mempool_len = self.mempool.len();
            snap.anchor_root = self.app.pool.state_tree.root();
            snap.state_root = self.app.pool.state_root();
            snap.qmdb_root = qmdb_root;
            snap.qmdb_log_bytes = qmdb_log_bytes;
            snap.last_zoda_root = self.last_zoda_root;
            snap.note_count = self.app.pool.state_tree.len();
            snap.active_nullifiers = self.app.pool.nullifiers.active_len();
            snap.pruned_nullifiers = self.app.pool.nullifiers.total_pruned_nullifiers;
            snap.last_notarize_bytes = self.last_notarize_bytes;
            snap.last_finalize_bytes = self.last_finalize_bytes;
            snap.last_block_ms = self.last_block_ms;
            snap.pending_withdrawals = self.app.pool.pending_frost_withdrawals.clone();
            snap.last_shard = self.last_shard.clone();
        }
    }

    fn try_advance_view(&mut self, view: u64) {
        if view != self.view {
            return;
        }
        let Some((header, header_digest)) = self
            .proposals
            .get(&view)
            .map(|p| (p.header.clone(), p.header_digest))
        else {
            return;
        };

        // Phase 1: Check >= 2f+1 matching NotarizeVotes -> cast 144 B FinalizeFastVote!
        // BFT safety invariant: NEVER cast FinalizeFastVote if we already cast NullifyVote for `view`!
        let notarize_count = self
            .notarizes
            .get(&view)
            .map(|m| m.values().filter(|(d, _)| *d == header_digest).count())
            .unwrap_or(0);
        if notarize_count >= self.quorum
            && !self.finalized_views.contains_key(&view)
            && !self.nullified_views.contains_key(&view)
        {
            let (fast, _full) = self.node.sign_finalize_fast(&header);
            let fast_bytes = fast.to_bytes();
            self.finalized_views.insert(view, true);
            self.finalizes
                .entry(view)
                .or_default()
                .insert(self.my_index, (header_digest, fast));
            broadcast_msg_async(
                &self.peers,
                self.my_index,
                &P2pMessage::Finalize {
                    view,
                    validator_index: self.my_index,
                    header_digest,
                    vote_bytes: fast_bytes,
                },
            );
        }

        // Phase 2: Check >= 2f+1 matching FinalizeFastVotes -> atomic COMMIT + QMDB persist!
        let finalize_count = self
            .finalizes
            .get(&view)
            .map(|m| m.values().filter(|(d, _)| *d == header_digest).count())
            .unwrap_or(0);
        if finalize_count >= self.quorum {
            if let Some(staged) = self.proposals.remove(&view) {
                let block_ms = staged.started_at.elapsed().as_secs_f64() * 1000.0;
                let slot_time_ms = self.slot_open_ms(view);
                let block_tx_count = staged.tx_placements.len();

                self.app = staged.staged_app;
                self.height = staged.header.height;
                self.view += 1;
                self.last_header_digest = staged.header_digest;
                self.last_zoda_root = staged.header.zoda_root;
                self.last_block_time_ms = slot_time_ms;
                self.last_block_tx_count = block_tx_count;
                let path_bytes = self.identities[self.my_index].registration.path_len() * 16;
                self.last_notarize_bytes =
                    notarize_count * (ligerito_wots::consensus::NOTARIZE_BODY_BYTES + path_bytes);
                self.last_finalize_bytes =
                    finalize_count * (ligerito_wots::consensus::FINALIZE_FAST_BODY_BYTES + path_bytes);
                self.last_block_ms = block_ms;
                let committed_shard = staged.my_shard;
                self.last_shard = Some(committed_shard.clone());

                // Remove committed txs from mempool; keep any newly queued txs for next slot.
                let committed_keys: HashSet<Hash32> =
                    staged.tx_placements.iter().map(|(k, _, _)| *k).collect();
                self.mempool.retain(|(k, _)| !committed_keys.contains(k));
                for k in &committed_keys {
                    self.mempool_seen.remove(k);
                }
                self.view_tx_pending_since_ms = if self.mempool.is_empty() {
                    None
                } else {
                    Some(now_unix_ms())
                };

                self.prune_old_views();
                self.persist_checkpoint_if_configured(Some((self.height, &committed_shard)));
                self.refresh_snapshot();

                tracing::info!(
                    validator = self.my_index,
                    height = self.height,
                    view,
                    slot_time_ms,
                    txs = block_tx_count,
                    epoch = self.app.pool.nullifiers.current_epoch,
                    notarizes = notarize_count,
                    finalizes = finalize_count,
                    block_ms,
                    "committed batched PQ Simplex + ZODA block to QMDB"
                );

                // Resolve all RPC waiters with each tx's exact output position in the batch!
                for (tx_key, first_output_pos, output_count) in staged.tx_placements {
                    let info = P2pCommitInfo {
                        height: self.height,
                        view,
                        epoch: self.app.pool.nullifiers.current_epoch,
                        slot_time_ms,
                        block_tx_count,
                        first_output_pos,
                        output_count,
                        block_ms,
                        zoda_root: self.last_zoda_root,
                        notarize_bytes: self.last_notarize_bytes,
                        finalize_bytes: self.last_finalize_bytes,
                    };
                    if let Some(waiters) = self.tx_waiters.remove(&tx_key) {
                        for w in waiters {
                            let _ = w.send(Ok(info.clone()));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zoda::reconstruct_and_verify;
    use penumbra_pq_pool::{ExternalValueFlow, PqNote, PqSpendKey, PqTransactionPlan, PqTxProver};

    #[tokio::test]
    async fn test_7_node_tcp_p2p_simplex_zoda_consensus() {
        let mut ports = Vec::new();
        for _ in 0..7 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }

        let mut handles = Vec::new();
        for i in 0..7 {
            let h = spawn_p2p_simplex_node(P2pNodeConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 3,
                blocks_per_epoch: 4,
                slot_ms: 0,
                genesis_unix_ms: 0,
                nullify_timeout_ms: 500,
                data_dir: None,
                zoda_retain_blocks: 16,
                validator_seed: None,
                validator_identities: None,
                mainnet_mode: false,
            })
            .await
            .expect("spawn p2p node");
            handles.push(h);
        }

        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0xCCu8; 32]);
        let prover = PqTxProver::new();
        let snap0 = handles[3].snapshot().expect("snap");
        let note = PqNote::new(um, 50_000, alice.address(0), [7u8; 32]);
        let plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![],
            outputs: vec![note],
            swaps: vec![],
            external_flows: vec![ExternalValueFlow::IbcV1Mint {
                channel_id: "channel-0".to_string(),
                packet_seq: 1,
                denom: "upenumbra".to_string(),
                asset_id: um,
                amount: 50_000,
                sender: "osmo1test".to_string(),
            }],
        };
        let tmp_pool = PqShieldedPool::new();
        assert_eq!(tmp_pool.state_tree.root(), snap0.anchor_root);
        let (tx, _) = prover
            .prove_tx(&plan, &tmp_pool.state_tree, &alice)
            .expect("prove");
        let tx_bytes = postcard::to_allocvec(&tx).expect("encode");

        let commit = handles[3]
            .submit_tx(tx_bytes.clone())
            .await
            .expect("P2P Simplex finality");
        assert_eq!(commit.height, 1);
        assert_eq!(commit.view, 0);

        tokio::time::sleep(Duration::from_millis(100)).await;
        let expected_state_root = handles[0].snapshot().expect("snap0").state_root;
        let expected_zoda_root = handles[0].snapshot().expect("snap0").last_zoda_root;
        for (i, h) in handles.iter().enumerate() {
            let s = h.snapshot().expect("snap");
            assert_eq!(s.height, 1, "validator {i} height");
            assert_eq!(s.state_root, expected_state_root, "validator {i} state_root");
            assert_eq!(s.last_zoda_root, expected_zoda_root, "validator {i} zoda_root");
        }

        let subset = vec![
            handles[1].snapshot().expect("s1").last_shard.expect("sh1"),
            handles[4].snapshot().expect("s4").last_shard.expect("sh4"),
            handles[6].snapshot().expect("s6").last_shard.expect("sh6"),
        ];
        let recovered = reconstruct_and_verify(&expected_zoda_root, &subset).expect("zoda recover");
        let recovered_txs: Vec<Vec<u8>> = postcard::from_bytes(&recovered).expect("decode txs");
        assert_eq!(recovered_txs, vec![tx_bytes]);
    }

    #[tokio::test]
    async fn test_jam_slot_batching_and_offline_leader_nullify() {
        // Prove BOTH txs BEFORE starting the slot clock so heavy parallel CPU load during
        // `cargo test` never shifts the slot 0/1 timing window.
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0xAAu8; 32]);
        let bob = PqSpendKey::from_seed([0xBBu8; 32]);
        let prover = PqTxProver::new();
        let tmp_pool = PqShieldedPool::new();

        let (tx1, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 10_000, alice.address(0), [1u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::IbcV1Mint {
                        channel_id: "channel-0".to_string(),
                        packet_seq: 10,
                        denom: "upenumbra".to_string(),
                        asset_id: um,
                        amount: 10_000,
                        sender: "osmo1alice".to_string(),
                    }],
                },
                &tmp_pool.state_tree,
                &alice,
            )
            .expect("prove1");
        let (tx2, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 20_000, bob.address(0), [2u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::IbcV1Mint {
                        channel_id: "channel-0".to_string(),
                        packet_seq: 11,
                        denom: "upenumbra".to_string(),
                        asset_id: um,
                        amount: 20_000,
                        sender: "osmo1bob".to_string(),
                    }],
                },
                &tmp_pool.state_tree,
                &bob,
            )
            .expect("prove2");
        let b1 = postcard::to_allocvec(&tx1).expect("enc1");
        let b2 = postcard::to_allocvec(&tx2).expect("enc2");

        // Spawn ONLY 6 of 7 validators (validator 0 — the view 0 leader — is OFFLINE!).
        let mut ports = Vec::new();
        for _ in 0..7 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }
        let genesis = now_unix_ms() + 700; // slot 0 opens in 700ms
        let mut handles = Vec::new();
        for i in 1..7 {
            let h = spawn_p2p_simplex_node(P2pNodeConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 3,
                blocks_per_epoch: 4,
                slot_ms: 500,
                genesis_unix_ms: genesis,
                nullify_timeout_ms: 300,
                data_dir: None,
                zoda_retain_blocks: 16,
                validator_seed: None,
                validator_identities: None,
                mainnet_mode: false,
            })
            .await
            .expect("spawn p2p node");
            handles.push(h);
        }

        // Submit TWO txs concurrently before slot 0 opens -> leader 0 is OFFLINE ->
        // 6 honest peers cast 144 B NullifyVote(0) -> skip to slot 1 -> leader 1 batches BOTH txs!
        let (r1, r2) = tokio::join!(handles[1].submit_tx(b1), handles[4].submit_tx(b2));
        let c1 = r1.expect("tx1 committed");
        let c2 = r2.expect("tx2 committed");

        // Both txs landed in ONE batched block at view=1 (skipping offline leader 0 via NullifyVote)!
        assert_eq!(c1.height, 1);
        assert_eq!(c2.height, 1);
        assert_eq!(c1.view, 1);
        assert_eq!(c2.view, 1);
        assert_eq!(c1.block_tx_count, 2);
        assert_eq!(c2.block_tx_count, 2);
        assert_eq!(c1.slot_time_ms, genesis + 500);
        assert_ne!(c1.first_output_pos, c2.first_output_pos);

        tokio::time::sleep(Duration::from_millis(80)).await;
        for h in &handles {
            let s = h.snapshot().expect("snap");
            assert_eq!(s.height, 1);
            assert_eq!(s.nullified_slots, 1);
            assert_eq!(s.last_block_tx_count, 2);
        }
    }

    #[tokio::test]
    async fn test_isolated_secret_mainnet_p2p_consensus_and_fail_closed() {
        let mut ports = Vec::new();
        for _ in 0..4 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }

        // Fail-closed check: mainnet_mode MUST refuse default devnet seeds.
        let fail_res = spawn_p2p_simplex_node(P2pNodeConfig {
            validator_index: 0,
            p2p_bind: ports[0],
            peers: ports.clone(),
            zoda_k: 2,
            blocks_per_epoch: 4,
            slot_ms: 0,
            genesis_unix_ms: 0,
            nullify_timeout_ms: 500,
            data_dir: None,
            zoda_retain_blocks: 8,
            validator_seed: None,
            validator_identities: None,
            mainnet_mode: true,
        })
        .await;
        assert!(fail_res.is_err(), "mainnet_mode must fail closed without explicit seed/identities");

        // Four completely independent secret seeds; each validator ONLY receives its own seed
        // plus the shared PUBLIC ValidatorIdentity list (zero other validators' private keys).
        let seeds: [Hash32; 4] = [[0xA1u8; 32], [0xB2u8; 32], [0xC3u8; 32], [0xD4u8; 32]];
        let public_ids: Vec<ValidatorIdentity> = seeds
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let id = SimplexValidatorNode::new(i, s, 0, EPOCH_UPPER_DEPTH).public_identity();
                ValidatorIdentity::from_public_parts(
                    id.index,
                    id.validator_id,
                    id.epoch_root,
                    id.registration.base_view,
                    id.registration.upper_depth,
                    id.voting_power,
                )
            })
            .collect();

        let mut handles = Vec::new();
        for i in 0..4 {
            let h = spawn_p2p_simplex_node(P2pNodeConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 2,
                blocks_per_epoch: 4,
                slot_ms: 0,
                genesis_unix_ms: 0,
                nullify_timeout_ms: 500,
                data_dir: None,
                zoda_retain_blocks: 8,
                validator_seed: Some(seeds[i]),
                validator_identities: Some(public_ids.clone()),
                mainnet_mode: true,
            })
            .await
            .expect("spawn isolated-secret mainnet validator");
            handles.push(h);
        }

        // Submit a Qrom128-proved transaction to validator 2 and verify all 4 isolated validators finalize.
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0xEEu8; 32]);
        let prover = PqTxProver::with_profile(penumbra_pq_pool::SecurityProfile::Qrom128);
        let note = PqNote::new(um, 25_000, alice.address(0), [9u8; 32]);
        let plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![],
            outputs: vec![note],
            swaps: vec![],
            external_flows: vec![ExternalValueFlow::IbcV1Mint {
                channel_id: "channel-0".to_string(),
                packet_seq: 99,
                denom: "upenumbra".to_string(),
                asset_id: um,
                amount: 25_000,
                sender: "osmo1mainnet".to_string(),
            }],
        };
        let tmp_pool = PqShieldedPool::new();
        let (tx, _) = prover
            .prove_tx(&plan, &tmp_pool.state_tree, &alice)
            .expect("prove Qrom128 tx");
        let tx_bytes = postcard::to_allocvec(&tx).expect("encode");

        let commit = handles[2]
            .submit_tx(tx_bytes)
            .await
            .expect("isolated-secret mainnet P2P finality");
        assert_eq!(commit.height, 1);

        tokio::time::sleep(Duration::from_millis(80)).await;
        let expected_root = handles[0].snapshot().expect("s0").state_root;
        for (i, h) in handles.iter().enumerate() {
            let s = h.snapshot().expect("snap");
            assert_eq!(s.height, 1, "isolated validator {i} height");
            assert_eq!(s.state_root, expected_root, "isolated validator {i} state_root");
        }
    }
}
