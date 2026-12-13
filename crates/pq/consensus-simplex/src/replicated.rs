//! Multi-process replicated Simplex BFT + ZODA DA consensus driver for full `pd simplex-start`
//! nodes (ordering BOTH Penumbra v1 `App` transactions AND `penumbra-2` PQ shielded pool txs).
//!
//! Each validator process holds ONLY its own private seed (`validator_seed`) and verifies peers
//! solely against their published public `ValidatorIdentity` registrations over X25519+ML-KEM-768
//! encrypted TCP (`pq_transport`).
//!
//! ## Safety & Determinism
//! - Every `SimplexBlockHeader` commits `app_state_root = prev_committed_app_hash` (`JMT(H-1)`),
//!   matching Penumbra ABCI / CometBFT semantics. Honest validators refuse to notarize height `H`
//!   if their local v1+v2 Cnidarium JMT root at `H-1` diverges from the proposal.
//! - Every block carries deterministic `slot_time_ms = genesis_unix_ms + view * slot_ms` so every
//!   validator executes `App::begin_block` with the identical block timestamp and produces bit-for-bit
//!   identical `Header.app_hash` across separate processes and machines.
//! - Offline/crashed slot leaders are skipped cleanly via `>= 2f + 1` stateless PQ `NullifyVote`s.

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ligerito_wots::consensus::{
    verify_finalize_fast, verify_notarize_batch, verify_nullify, FinalizeFastVote, NotarizeVote,
    NullifyVote, VIEWS_PER_SUBTREE,
};
use penumbra_pq_pool::{blake3_hash, Hash32};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::p2p::EPOCH_UPPER_DEPTH;
use crate::pq_transport::{accept_pq_encrypted_frame, send_pq_encrypted_frame};
use crate::simplex::{SimplexBlockHeader, SimplexValidatorNode, ValidatorIdentity};
use crate::zoda::{encode_block_da, verify_shard, ZodaConfig, ZodaShard};

const MAX_REPLICATED_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_MEMPOOL_TXS_PER_KIND: usize = 1024;
const MAX_CLOCK_SKEW_MS: u64 = 500;

/// Wire message for full replicated v1+v2 Simplex BFT + ZODA DA consensus.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ReplicatedWireMsg {
    /// Gossip a Penumbra v1 (`kind = 1`) or `penumbra-2` PQ (`kind = 2`) transaction.
    TxGossip { kind: u8, tx_bytes: Vec<u8> },
    /// Slot leader proposal carrying deterministic `slot_time_ms`, ordered v1 + PQ batches,
    /// and peer `i`'s unique ZODA DA shard.
    Propose {
        header: SimplexBlockHeader,
        slot_time_ms: u64,
        v1_txs: Vec<Vec<u8>>,
        pq_txs: Vec<Vec<u8>>,
        shard: ZodaShard,
    },
    /// Stateless PQ WOTS+C `NotarizeVote` with full Merkle authentication path.
    Notarize {
        view: u64,
        validator_index: usize,
        header_digest: Hash32,
        vote_bytes: Vec<u8>,
    },
    /// Preimage-reveal PQ `FinalizeFastVote` with full Merkle authentication path.
    Finalize {
        view: u64,
        validator_index: usize,
        header_digest: Hash32,
        vote_bytes: Vec<u8>,
    },
    /// Preimage-reveal PQ `NullifyVote` to skip an offline/slow slot leader cleanly.
    Nullify {
        view: u64,
        validator_index: usize,
        vote_bytes: Vec<u8>,
    },
}

/// Configuration for one isolated-secret validator running full replicated `pd simplex-start`.
#[derive(Clone, Debug)]
pub struct ReplicatedP2pConfig {
    pub validator_index: usize,
    pub p2p_bind: SocketAddr,
    pub peers: Vec<SocketAddr>,
    pub zoda_k: usize,
    pub slot_ms: u64,
    pub genesis_unix_ms: u64,
    pub nullify_timeout_ms: u64,
    pub validator_seed: Option<Hash32>,
    pub validator_identities: Option<Vec<ValidatorIdentity>>,
    pub mainnet_mode: bool,
    pub initial_height: u64,
    pub initial_app_hash: Hash32,
}

/// One finalized block delivered in lock-step to `pd simplex-start`'s v1+v2 execution loop.
pub struct ReplicatedFinalizedBlock {
    pub height: u64,
    pub view: u64,
    pub slot_time_ms: u64,
    pub prev_app_hash: Hash32,
    pub header_digest: Hash32,
    pub zoda_root: Hash32,
    pub notarize_bytes: usize,
    pub finalize_bytes: usize,
    pub nullified_slots: u64,
    pub v1_txs: Vec<Vec<u8>>,
    pub pq_txs: Vec<Vec<u8>>,
    pub my_shard: ZodaShard,
    /// Must be resolved with the post-commit `JMT(height)` root (`last_app_hash`) so the
    /// consensus actor embeds it in `Header(height + 1).app_state_root`!
    pub commit_ack: oneshot::Sender<Hash32>,
}

enum DriverCmd {
    Net(ReplicatedWireMsg),
    GossipV1(Vec<u8>),
    GossipPq(Vec<u8>),
}

/// Handle used by `pd simplex-start` RPC/gRPC handlers to submit v1 & PQ txs to the P2P mesh.
#[derive(Clone)]
pub struct ReplicatedConsensusHandle {
    tx: mpsc::UnboundedSender<DriverCmd>,
    nullified_slots: Arc<AtomicU64>,
    identities: Arc<Vec<ValidatorIdentity>>,
    zoda_cfg: ZodaConfig,
}

impl ReplicatedConsensusHandle {
    pub fn gossip_v1_tx(&self, tx_bytes: Vec<u8>) {
        let _ = self.tx.send(DriverCmd::GossipV1(tx_bytes));
    }

    pub fn gossip_pq_tx(&self, tx_bytes: Vec<u8>) {
        let _ = self.tx.send(DriverCmd::GossipPq(tx_bytes));
    }

    pub fn nullified_slots(&self) -> u64 {
        self.nullified_slots.load(Ordering::Relaxed)
    }

    pub fn identities(&self) -> &[ValidatorIdentity] {
        &self.identities
    }

    pub fn zoda_cfg(&self) -> ZodaConfig {
        self.zoda_cfg
    }
}

struct StagedReplicatedProposal {
    header: SimplexBlockHeader,
    header_digest: Hash32,
    slot_time_ms: u64,
    v1_txs: Vec<Vec<u8>>,
    pq_txs: Vec<Vec<u8>>,
    my_shard: ZodaShard,
}

fn default_replicated_seed(index: usize) -> Hash32 {
    [0x10u8.wrapping_add(index as u8); 32]
}

fn tx_dedup_key(kind: u8, bytes: &[u8]) -> Hash32 {
    let mut pre = Vec::with_capacity(1 + bytes.len());
    pre.push(kind);
    pre.extend_from_slice(bytes);
    blake3_hash(b"penumbra2-replicated-tx-key-v1", &pre)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn write_replicated_frame(addr: SocketAddr, payload: Arc<Vec<u8>>) {
    for attempt in 0..5u32 {
        if let Ok(Ok(mut stream)) =
            tokio::time::timeout(Duration::from_millis(400), TcpStream::connect(addr)).await
        {
            if send_pq_encrypted_frame(&mut stream, &payload).await.is_ok() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(25 * (attempt as u64 + 1))).await;
    }
    tracing::debug!(%addr, "peer unreachable for replicated PQ Simplex frame");
}

fn send_replicated_async(addr: SocketAddr, msg: &ReplicatedWireMsg) {
    if let Ok(bytes) = postcard::to_allocvec(msg) {
        let payload = Arc::new(bytes);
        tokio::spawn(async move {
            write_replicated_frame(addr, payload).await;
        });
    }
}

fn broadcast_replicated_async(peers: &[SocketAddr], my_index: usize, msg: &ReplicatedWireMsg) {
    if let Ok(bytes) = postcard::to_allocvec(msg) {
        let payload = Arc::new(bytes);
        for (i, &addr) in peers.iter().enumerate() {
            if i == my_index {
                continue;
            }
            let p = payload.clone();
            tokio::spawn(async move {
                write_replicated_frame(addr, p).await;
            });
        }
    }
}

/// Spawn one independent replicated v1+v2 PQ Simplex BFT + ZODA DA consensus validator.
pub async fn spawn_replicated_simplex_driver(
    cfg: ReplicatedP2pConfig,
) -> Result<(ReplicatedConsensusHandle, mpsc::Receiver<ReplicatedFinalizedBlock>), String> {
    let n = cfg.peers.len();
    if n < 4 {
        return Err(format!(
            "replicated Simplex BFT requires at least 4 validators, got {n}"
        ));
    }
    if cfg.validator_index >= n {
        return Err(format!(
            "validator_index {} out of range for {} peers",
            cfg.validator_index, n
        ));
    }
    if cfg.mainnet_mode && (cfg.validator_seed.is_none() || cfg.validator_identities.is_none()) {
        return Err(
            "mainnet_mode requires explicit validator_seed and validator_identities (devnet seeds forbidden)"
                .to_string(),
        );
    }

    let zoda_cfg = ZodaConfig {
        k: cfg.zoda_k.clamp(1, n),
        n,
    };
    let quorum = (2 * n) / 3 + 1;
    let slot_ms = cfg.slot_ms.max(100);
    let genesis_unix_ms = if cfg.genesis_unix_ms > 0 {
        cfg.genesis_unix_ms
    } else {
        let now = now_unix_ms();
        now - (now % slot_ms) + slot_ms
    };

    // Build ONLY this validator's private signer; verify against published public identities.
    let my_seed = cfg
        .validator_seed
        .unwrap_or_else(|| default_replicated_seed(cfg.validator_index));
    let my_node = SimplexValidatorNode::new(cfg.validator_index, my_seed, 0, EPOCH_UPPER_DEPTH);
    let my_public = my_node.public_identity();

    let identities: Vec<ValidatorIdentity> = if let Some(pub_ids) = cfg.validator_identities.clone()
    {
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
                    SimplexValidatorNode::new(i, default_replicated_seed(i), 0, EPOCH_UPPER_DEPTH)
                        .public_identity()
                }
            })
            .collect()
    };

    let listener = TcpListener::bind(cfg.p2p_bind)
        .await
        .map_err(|e| format!("bind replicated P2P {}: {e}", cfg.p2p_bind))?;

    tracing::info!(
        validator = cfg.validator_index,
        p2p_bind = %cfg.p2p_bind,
        validators = n,
        quorum,
        zoda_k = zoda_cfg.k,
        slot_ms,
        genesis_unix_ms,
        nullify_timeout_ms = cfg.nullify_timeout_ms,
        initial_height = cfg.initial_height,
        initial_app_hash = %hex::encode(cfg.initial_app_hash),
        "replicated v1+v2 PQ Simplex P2P validator listening (X25519+ML-KEM-768+ChaCha20Poly1305)"
    );

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (block_tx, block_rx) = mpsc::channel::<ReplicatedFinalizedBlock>(4);
    let nullified_counter = Arc::new(AtomicU64::new(0));
    let shared_ids = Arc::new(identities.clone());

    // Spawn PQ-encrypted TCP listener.
    let net_tx = cmd_tx.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((mut stream, _remote)) => {
                    let tx = net_tx.clone();
                    tokio::spawn(async move {
                        if let Ok(Ok(buf)) = tokio::time::timeout(
                            Duration::from_secs(5),
                            accept_pq_encrypted_frame(&mut stream, MAX_REPLICATED_FRAME_BYTES),
                        )
                        .await
                        {
                            if let Ok(msg) = postcard::from_bytes::<ReplicatedWireMsg>(&buf) {
                                let _ = tx.send(DriverCmd::Net(msg));
                            }
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("replicated P2P accept error: {e}");
                }
            }
        }
    });

    let mut actor = ReplicatedSimplexActor {
        my_index: cfg.validator_index,
        peers: cfg.peers,
        zoda_cfg,
        quorum,
        slot_ms,
        genesis_unix_ms,
        nullify_timeout_ms: cfg.nullify_timeout_ms.max(150),
        node: my_node,
        identities,
        height: cfg.initial_height,
        view: 0,
        last_header_digest: [0u8; 32],
        last_app_hash: cfg.initial_app_hash,
        last_slot_time_ms: 0,
        nullified_slots: 0,
        nullified_counter: nullified_counter.clone(),
        v1_mempool: Vec::new(),
        v1_seen: HashSet::new(),
        pq_mempool: Vec::new(),
        pq_seen: HashSet::new(),
        proposals: BTreeMap::new(),
        notarizes: BTreeMap::new(),
        finalizes: BTreeMap::new(),
        nullifies: BTreeMap::new(),
        notarized_views: BTreeMap::new(),
        finalized_views: BTreeMap::new(),
        nullified_views: BTreeMap::new(),
        proposed_views: BTreeMap::new(),
        pending_commit: None,
        block_tx,
    };

    tokio::spawn(async move {
        actor.run(cmd_rx).await;
    });

    Ok((
        ReplicatedConsensusHandle {
            tx: cmd_tx,
            nullified_slots: nullified_counter,
            identities: shared_ids,
            zoda_cfg,
        },
        block_rx,
    ))
}

struct PendingCommitState {
    height: u64,
    view: u64,
    header_digest: Hash32,
    slot_time_ms: u64,
    ack_rx: oneshot::Receiver<Hash32>,
}

struct ReplicatedSimplexActor {
    my_index: usize,
    peers: Vec<SocketAddr>,
    zoda_cfg: ZodaConfig,
    quorum: usize,
    slot_ms: u64,
    genesis_unix_ms: u64,
    nullify_timeout_ms: u64,
    node: SimplexValidatorNode,
    identities: Vec<ValidatorIdentity>,
    height: u64,
    view: u64,
    last_header_digest: Hash32,
    last_app_hash: Hash32,
    last_slot_time_ms: u64,
    nullified_slots: u64,
    nullified_counter: Arc<AtomicU64>,
    v1_mempool: Vec<(Hash32, Vec<u8>)>,
    v1_seen: HashSet<Hash32>,
    pq_mempool: Vec<(Hash32, Vec<u8>)>,
    pq_seen: HashSet<Hash32>,
    proposals: BTreeMap<u64, StagedReplicatedProposal>,
    notarizes: BTreeMap<u64, BTreeMap<usize, (Hash32, NotarizeVote)>>,
    finalizes: BTreeMap<u64, BTreeMap<usize, (Hash32, FinalizeFastVote)>>,
    nullifies: BTreeMap<u64, BTreeMap<usize, NullifyVote>>,
    notarized_views: BTreeMap<u64, bool>,
    finalized_views: BTreeMap<u64, bool>,
    nullified_views: BTreeMap<u64, bool>,
    proposed_views: BTreeMap<u64, bool>,
    pending_commit: Option<PendingCommitState>,
    block_tx: mpsc::Sender<ReplicatedFinalizedBlock>,
}

impl ReplicatedSimplexActor {
    async fn run(&mut self, mut rx: mpsc::UnboundedReceiver<DriverCmd>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            self.poll_pending_commit();
            tokio::select! {
                maybe_cmd = rx.recv() => {
                    let Some(cmd) = maybe_cmd else { break; };
                    match cmd {
                        DriverCmd::GossipV1(tx_bytes) => {
                            if self.enqueue_tx(1, tx_bytes.clone()) {
                                broadcast_replicated_async(
                                    &self.peers,
                                    self.my_index,
                                    &ReplicatedWireMsg::TxGossip { kind: 1, tx_bytes },
                                );
                            }
                        }
                        DriverCmd::GossipPq(tx_bytes) => {
                            if self.enqueue_tx(2, tx_bytes.clone()) {
                                broadcast_replicated_async(
                                    &self.peers,
                                    self.my_index,
                                    &ReplicatedWireMsg::TxGossip { kind: 2, tx_bytes },
                                );
                            }
                        }
                        DriverCmd::Net(msg) => {
                            self.handle_net(msg);
                        }
                    }
                }
                _ = ticker.tick() => {
                    self.poll_pending_commit();
                    self.on_clock_tick();
                }
            }
        }
    }

    fn poll_pending_commit(&mut self) {
        let done = if let Some(ref mut pending) = self.pending_commit {
            match pending.ack_rx.try_recv() {
                Ok(new_app_hash) => Some(Ok(new_app_hash)),
                Err(oneshot::error::TryRecvError::Empty) => None,
                Err(oneshot::error::TryRecvError::Closed) => Some(Err(())),
            }
        } else {
            None
        };
        if let Some(res) = done {
            if let Some(pending) = self.pending_commit.take() {
                if let Ok(new_app_hash) = res {
                    self.height = pending.height;
                    self.view = pending.view + 1;
                    self.last_header_digest = pending.header_digest;
                    self.last_app_hash = new_app_hash;
                    self.last_slot_time_ms = pending.slot_time_ms;
                    self.prune_old_views(pending.view);
                }
            }
        }
    }

    fn current_leader(&self) -> usize {
        (self.view as usize) % self.peers.len()
    }

    fn slot_open_ms(&self, view: u64) -> u64 {
        self.genesis_unix_ms
            .saturating_add(view.saturating_mul(self.slot_ms))
    }

    fn enqueue_tx(&mut self, kind: u8, tx_bytes: Vec<u8>) -> bool {
        if tx_bytes.is_empty() || tx_bytes.len() > MAX_REPLICATED_FRAME_BYTES {
            return false;
        }
        let key = tx_dedup_key(kind, &tx_bytes);
        match kind {
            1 => {
                if self.v1_mempool.len() >= MAX_MEMPOOL_TXS_PER_KIND || !self.v1_seen.insert(key) {
                    return false;
                }
                self.v1_mempool.push((key, tx_bytes));
                true
            }
            2 => {
                if self.pq_mempool.len() >= MAX_MEMPOOL_TXS_PER_KIND || !self.pq_seen.insert(key) {
                    return false;
                }
                self.pq_mempool.push((key, tx_bytes));
                true
            }
            _ => false,
        }
    }

    fn handle_net(&mut self, msg: ReplicatedWireMsg) {
        match msg {
            ReplicatedWireMsg::TxGossip { kind, tx_bytes } => {
                self.enqueue_tx(kind, tx_bytes);
            }
            ReplicatedWireMsg::Propose {
                header,
                slot_time_ms,
                v1_txs,
                pq_txs,
                shard,
            } => {
                self.handle_propose(header, slot_time_ms, v1_txs, pq_txs, shard);
            }
            ReplicatedWireMsg::Notarize {
                view,
                validator_index,
                header_digest,
                vote_bytes,
            } => {
                self.handle_notarize(view, validator_index, header_digest, vote_bytes);
            }
            ReplicatedWireMsg::Finalize {
                view,
                validator_index,
                header_digest,
                vote_bytes,
            } => {
                self.handle_finalize(view, validator_index, header_digest, vote_bytes);
            }
            ReplicatedWireMsg::Nullify {
                view,
                validator_index,
                vote_bytes,
            } => {
                self.handle_nullify(view, validator_index, vote_bytes);
            }
        }
    }

    fn on_clock_tick(&mut self) {
        if self.pending_commit.is_some() {
            return;
        }
        // Guard against exhausting the registered EpochTree view capacity.
        let epoch_cap = (VIEWS_PER_SUBTREE as u64) << EPOCH_UPPER_DEPTH;
        if self.view >= self.node.epoch_tree().epoch_base_view.saturating_add(epoch_cap) {
            return;
        }

        let now = now_unix_ms();
        let slot_open = self.slot_open_ms(self.view);

        // 1. Slot leader proposes a replicated v1+v2 block at `slot_open_ms(view)`.
        if self.current_leader() == self.my_index
            && !self.proposed_views.contains_key(&self.view)
            && !self.nullified_views.contains_key(&self.view)
            && now >= slot_open
        {
            self.lead_proposal(slot_open);
            return;
        }

        // 2. Offline / crashed leader detection -> broadcast stateless PQ NullifyVote(view)!
        if !self.proposals.contains_key(&self.view)
            && !self.nullified_views.contains_key(&self.view)
            && now >= slot_open.saturating_add(self.nullify_timeout_ms)
        {
            self.cast_nullify(self.view);
        }
    }

    fn lead_proposal(&mut self, slot_open: u64) {
        let view = self.view;
        if self.proposed_views.contains_key(&view) {
            return;
        }
        let next_h = self.height + 1;
        let slot_time_ms = slot_open.max(self.last_slot_time_ms.saturating_add(1));
        let v1_txs: Vec<Vec<u8>> = self.v1_mempool.iter().map(|(_, b)| b.clone()).collect();
        let pq_txs: Vec<Vec<u8>> = self.pq_mempool.iter().map(|(_, b)| b.clone()).collect();

        let Ok(da_payload) = postcard::to_allocvec(&(&v1_txs, &pq_txs)) else {
            return;
        };
        let Ok(da) = encode_block_da(&da_payload, self.zoda_cfg) else {
            return;
        };
        let header = SimplexBlockHeader {
            height: next_h,
            view,
            parent_hash: self.last_header_digest,
            app_state_root: self.last_app_hash,
            zoda_root: da.zoda_root,
            da_payload_bytes: da_payload.len() as u64,
            tx_count: (v1_txs.len() + pq_txs.len()) as u32,
        };
        self.proposed_views.insert(view, true);

        for (i, &addr) in self.peers.iter().enumerate() {
            if i == self.my_index {
                continue;
            }
            let msg = ReplicatedWireMsg::Propose {
                header: header.clone(),
                slot_time_ms,
                v1_txs: v1_txs.clone(),
                pq_txs: pq_txs.clone(),
                shard: da.shards[i].clone(),
            };
            send_replicated_async(addr, &msg);
        }

        // Process our own shard locally.
        self.handle_propose(
            header,
            slot_time_ms,
            v1_txs,
            pq_txs,
            da.shards[self.my_index].clone(),
        );
    }

    fn handle_propose(
        &mut self,
        header: SimplexBlockHeader,
        slot_time_ms: u64,
        v1_txs: Vec<Vec<u8>>,
        pq_txs: Vec<Vec<u8>>,
        shard: ZodaShard,
    ) {
        if self.pending_commit.is_some() {
            return;
        }
        if header.view != self.view || header.height != self.height + 1 {
            return;
        }
        if self.proposals.contains_key(&header.view) {
            return;
        }
        if header.parent_hash != self.last_header_digest {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                "rejecting replicated proposal: parent_hash mismatch"
            );
            return;
        }
        if header.app_state_root != self.last_app_hash {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                expected = %hex::encode(self.last_app_hash),
                got = %hex::encode(header.app_state_root),
                "rejecting replicated proposal: v1+v2 app_state_root mismatch (state divergence)"
            );
            return;
        }
        let open_ms = self.slot_open_ms(header.view);
        if now_unix_ms().saturating_add(MAX_CLOCK_SKEW_MS) < open_ms {
            return;
        }
        if slot_time_ms <= self.last_slot_time_ms {
            return;
        }
        if (v1_txs.len() + pq_txs.len()) as u32 != header.tx_count
            || shard.k != self.zoda_cfg.k
            || shard.n != self.zoda_cfg.n
            || shard.index != self.my_index
            || !verify_shard(&header.zoda_root, &shard)
        {
            tracing::warn!(
                validator = self.my_index,
                view = header.view,
                "rejecting replicated proposal: invalid ZODA shard or tx_count"
            );
            return;
        }
        let Ok(da_payload) = postcard::to_allocvec(&(&v1_txs, &pq_txs)) else {
            return;
        };
        if da_payload.len() as u64 != header.da_payload_bytes {
            return;
        }
        let Ok(re_encoded) = encode_block_da(&da_payload, self.zoda_cfg) else {
            return;
        };
        if re_encoded.zoda_root != header.zoda_root {
            return;
        }

        let vote = match self.node.verify_da_and_notarize(&header, &shard) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(validator = self.my_index, "notarize failed: {e}");
                return;
            }
        };
        let header_digest = header.digest();
        let vote_bytes = vote.to_bytes();

        self.proposals.insert(
            header.view,
            StagedReplicatedProposal {
                header: header.clone(),
                header_digest,
                slot_time_ms,
                v1_txs,
                pq_txs,
                my_shard: shard,
            },
        );
        self.notarized_views.insert(header.view, true);
        self.notarizes
            .entry(header.view)
            .or_default()
            .insert(self.my_index, (header_digest, vote));

        broadcast_replicated_async(
            &self.peers,
            self.my_index,
            &ReplicatedWireMsg::Notarize {
                view: header.view,
                validator_index: self.my_index,
                header_digest,
                vote_bytes,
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
    ) {
        let max_view = self.view.saturating_add(VIEWS_PER_SUBTREE as u64);
        if view < self.view || view > max_view || validator_index >= self.identities.len() {
            return;
        }
        let id = &self.identities[validator_index];
        let Some(vote) = NotarizeVote::from_bytes(&vote_bytes, id.registration.path_len()) else {
            return;
        };
        if !verify_notarize_batch(view, &header_digest, &[(&id.registration, &vote)]) {
            tracing::warn!(
                validator = self.my_index,
                from = validator_index,
                view,
                "rejected invalid replicated PQ NotarizeVote"
            );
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
        let id = &self.identities[validator_index];
        let Some(vote) = FinalizeFastVote::from_bytes(&vote_bytes, id.registration.path_len()) else {
            return;
        };
        if !verify_finalize_fast(&id.registration, view, &vote) {
            tracing::warn!(
                validator = self.my_index,
                from = validator_index,
                view,
                "rejected invalid replicated PQ FinalizeFastVote"
            );
            return;
        }
        self.finalizes
            .entry(view)
            .or_default()
            .insert(validator_index, (header_digest, vote));
        self.try_advance_view(view);
    }

    fn cast_nullify(&mut self, view: u64) {
        if self.nullified_views.contains_key(&view) || self.finalized_views.contains_key(&view) {
            return;
        }
        let nvote = self.node.sign_nullify(view);
        let vote_bytes = nvote.to_bytes();
        self.nullified_views.insert(view, true);
        self.nullifies
            .entry(view)
            .or_default()
            .insert(self.my_index, nvote);
        tracing::warn!(
            validator = self.my_index,
            view,
            leader = (view as usize) % self.peers.len(),
            "replicated slot leader timed out -> broadcasting stateless PQ NullifyVote"
        );
        broadcast_replicated_async(
            &self.peers,
            self.my_index,
            &ReplicatedWireMsg::Nullify {
                view,
                validator_index: self.my_index,
                vote_bytes,
            },
        );
        self.try_advance_nullify(view);
    }

    fn handle_nullify(&mut self, view: u64, validator_index: usize, vote_bytes: Vec<u8>) {
        let max_view = self.view.saturating_add(VIEWS_PER_SUBTREE as u64);
        if view < self.view || view > max_view || validator_index >= self.identities.len() {
            return;
        }
        let id = &self.identities[validator_index];
        let Some(vote) = NullifyVote::from_bytes(&vote_bytes, id.registration.path_len()) else {
            return;
        };
        if !verify_nullify(&id.registration, view, &vote) {
            return;
        }
        self.nullifies
            .entry(view)
            .or_default()
            .insert(validator_index, vote);
        self.try_advance_nullify(view);
    }

    fn try_advance_nullify(&mut self, view: u64) {
        if view != self.view || self.pending_commit.is_some() {
            return;
        }
        let count = self.nullifies.get(&view).map(|m| m.len()).unwrap_or(0);
        if count >= self.quorum {
            self.nullified_slots += 1;
            self.nullified_counter
                .store(self.nullified_slots, Ordering::Relaxed);
            self.view = view + 1;
            self.prune_old_views(view);
            tracing::warn!(
                validator = self.my_index,
                nullified_view = view,
                new_view = self.view,
                new_leader = self.current_leader(),
                "Simplex BFT Nullify quorum (2f+1) reached -> skipped offline leader"
            );
            // If we are the new slot leader and the slot is already open, propose immediately!
            let now = now_unix_ms();
            let slot_open = self.slot_open_ms(self.view);
            if self.current_leader() == self.my_index && now >= slot_open {
                self.lead_proposal(slot_open);
            }
        }
    }

    fn try_advance_view(&mut self, view: u64) {
        if view != self.view || self.pending_commit.is_some() {
            return;
        }
        let Some(staged) = self.proposals.get(&view) else {
            return;
        };
        let digest = staged.header_digest;
        let header = staged.header.clone();

        let notarize_count = self
            .notarizes
            .get(&view)
            .map(|m| m.values().filter(|(d, _)| *d == digest).count())
            .unwrap_or(0);

        if notarize_count >= self.quorum
            && !self.finalized_views.contains_key(&view)
            && !self.nullified_views.contains_key(&view)
        {
            let (fvote, _) = self.node.sign_finalize_fast(&header);
            let vote_bytes = fvote.to_bytes();
            self.finalized_views.insert(view, true);
            self.finalizes
                .entry(view)
                .or_default()
                .insert(self.my_index, (digest, fvote));
            broadcast_replicated_async(
                &self.peers,
                self.my_index,
                &ReplicatedWireMsg::Finalize {
                    view,
                    validator_index: self.my_index,
                    header_digest: digest,
                    vote_bytes,
                },
            );
        }

        let finalize_count = self
            .finalizes
            .get(&view)
            .map(|m| m.values().filter(|(d, _)| *d == digest).count())
            .unwrap_or(0);

        if finalize_count >= self.quorum {
            let Some(committed) = self.proposals.remove(&view) else {
                return;
            };
            let notarize_bytes: usize = self
                .notarizes
                .get(&view)
                .map(|m| {
                    m.values()
                        .filter(|(d, _)| *d == digest)
                        .map(|(_, v)| v.to_bytes().len())
                        .sum()
                })
                .unwrap_or(0);
            let finalize_bytes: usize = self
                .finalizes
                .get(&view)
                .map(|m| {
                    m.values()
                        .filter(|(d, _)| *d == digest)
                        .map(|(_, v)| v.to_bytes().len())
                        .sum()
                })
                .unwrap_or(0);

            // Remove committed txs from local mempools.
            let committed_v1: HashSet<Hash32> = committed
                .v1_txs
                .iter()
                .map(|b| tx_dedup_key(1, b))
                .collect();
            self.v1_mempool.retain(|(k, _)| !committed_v1.contains(k));
            for k in &committed_v1 {
                self.v1_seen.remove(k);
            }
            let committed_pq: HashSet<Hash32> = committed
                .pq_txs
                .iter()
                .map(|b| tx_dedup_key(2, b))
                .collect();
            self.pq_mempool.retain(|(k, _)| !committed_pq.contains(k));
            for k in &committed_pq {
                self.pq_seen.remove(k);
            }

            let (ack_tx, ack_rx) = oneshot::channel();
            let block = ReplicatedFinalizedBlock {
                height: committed.header.height,
                view,
                slot_time_ms: committed.slot_time_ms,
                prev_app_hash: committed.header.app_state_root,
                header_digest: digest,
                zoda_root: committed.header.zoda_root,
                notarize_bytes,
                finalize_bytes,
                nullified_slots: self.nullified_slots,
                v1_txs: committed.v1_txs,
                pq_txs: committed.pq_txs,
                my_shard: committed.my_shard,
                commit_ack: ack_tx,
            };
            if self.block_tx.try_send(block).is_ok() {
                self.pending_commit = Some(PendingCommitState {
                    height: committed.header.height,
                    view,
                    header_digest: digest,
                    slot_time_ms: committed.slot_time_ms,
                    ack_rx,
                });
            }
        }
    }

    fn prune_old_views(&mut self, committed_view: u64) {
        self.proposals.retain(|&v, _| v > committed_view);
        self.notarizes.retain(|&v, _| v > committed_view);
        self.finalizes.retain(|&v, _| v > committed_view);
        self.nullifies.retain(|&v, _| v > committed_view);
        self.notarized_views.retain(|&v, _| v > committed_view);
        self.finalized_views.retain(|&v, _| v > committed_view);
        self.nullified_views.retain(|&v, _| v > committed_view);
        self.proposed_views.retain(|&v, _| v > committed_view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_4_node_replicated_v1_v2_finality_and_leader_nullify_failover() {
        let mut ports = Vec::new();
        for _ in 0..4 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }

        // 4 independent isolated secrets -> only PUBLIC identities shared across peers.
        let seeds: [Hash32; 4] = [[0x51u8; 32], [0x62u8; 32], [0x73u8; 32], [0x84u8; 32]];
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

        // Spawn ONLY validators 1, 2, 3 (validator 0 — view 0 leader — is OFFLINE!).
        let genesis = now_unix_ms() + 250;
        let initial_root = blake3_hash(b"genesis-v1-v2-jmt", b"test-chain");
        let mut handles = Vec::new();
        let mut receivers = Vec::new();
        for i in 1..4 {
            let (h, rx) = spawn_replicated_simplex_driver(ReplicatedP2pConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 2,
                slot_ms: 250,
                genesis_unix_ms: genesis,
                nullify_timeout_ms: 200,
                validator_seed: Some(seeds[i]),
                validator_identities: Some(public_ids.clone()),
                mainnet_mode: true,
                initial_height: 0,
                initial_app_hash: initial_root,
            })
            .await
            .expect("spawn replicated validator");
            handles.push(h);
            receivers.push(rx);
        }

        // Gossip one v1 tx and one PQ tx to different validators.
        handles[0].gossip_v1_tx(b"penumbra-v1-dex-swap-tx".to_vec());
        handles[2].gossip_pq_tx(b"penumbra-v2-ligerito-pq-tx".to_vec());

        // Expect all 3 surviving validators to Nullify view 0 (dead leader 0) and finalize block 1 at view 1!
        let mut committed_hashes = Vec::new();
        for rx in &mut receivers {
            let blk = tokio::time::timeout(Duration::from_secs(6), rx.recv())
                .await
                .expect("block 1 timeout")
                .expect("channel open");
            assert_eq!(blk.height, 1);
            assert_eq!(blk.view, 1);
            assert_eq!(blk.nullified_slots, 1);
            assert_eq!(blk.prev_app_hash, initial_root);
            assert!(blk.v1_txs.iter().any(|b| b == b"penumbra-v1-dex-swap-tx"));
            assert!(blk.pq_txs.iter().any(|b| b == b"penumbra-v2-ligerito-pq-tx"));
            let mut next_pre = Vec::new();
            next_pre.extend_from_slice(&blk.prev_app_hash);
            next_pre.extend_from_slice(&blk.height.to_le_bytes());
            next_pre.extend_from_slice(&blk.slot_time_ms.to_le_bytes());
            let new_root = blake3_hash(b"next-v1-v2-jmt", &next_pre);
            committed_hashes.push((blk.header_digest, new_root));
            let _ = blk.commit_ack.send(new_root);
        }
        assert_eq!(committed_hashes[0], committed_hashes[1]);
        assert_eq!(committed_hashes[1], committed_hashes[2]);

        // Verify block 2 (view 2, leader 2) commits the EXACT post-block-1 `new_root` as `prev_app_hash`!
        let expected_h1_root = committed_hashes[0].1;
        for rx in &mut receivers {
            let blk2 = tokio::time::timeout(Duration::from_secs(6), rx.recv())
                .await
                .expect("block 2 timeout")
                .expect("channel open");
            assert_eq!(blk2.height, 2);
            assert_eq!(blk2.view, 2);
            assert_eq!(blk2.prev_app_hash, expected_h1_root);
            let _ = blk2.commit_ack.send(blake3_hash(b"h2", &blk2.header_digest));
        }
    }
}
