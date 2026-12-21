//! Multi-process replicated Simplex BFT + ZODA DA consensus driver for full `pd simplex-start`
//! nodes (ordering BOTH Penumbra v1 `App` transactions AND `penumbra-2` PQ shielded pool txs).
//!
//! ## Security & Liveness Properties
//! - **Isolated secrets:** Each validator holds ONLY its own 32-byte `validator_seed` and verifies
//!   peers solely from published public `ValidatorIdentity` + `40 B` uniform 160-bit Bonsai root
//!   pubkeys over X25519+ML-KEM-768 encrypted TCP (`pq_transport`).
//! - **Persistent anti-equivocation high-water mark:** Every signed `Notarize`, `Finalize`, and
//!   `Nullify` vote is atomically `fsync`ed (`replicated_hwm.postcard`) BEFORE transmission, preventing
//!   crash-restart WOTS+C double-signing or `Nullify+Finalize` equivocation.
//! - **Automatic Bonsai-signed epoch-tree rollover:** Halfway through epoch `e`, each validator
//!   builds its next-epoch `EpochTree`, signs the new `(epoch_index, base_view, validator_id, epoch_root)`
//!   with its uniform 160-bit stateless Bonsai root key (`7,848 B` sig, ~200 µs verify), and gossips
//!   `EpochAnnounce` so the cluster runs indefinitely across epochs `0 -> 1 -> 2 -> ...`.
//! - **Cryptographically verified crash-restart `BlockSync`:** Restarted or lagging validators fetch
//!   archived finalized blocks (`SyncRequest`/`SyncResponse`), verify `>= 2f+1` PQ `Notarize` +
//!   `FinalizeFast` quorum certificates, ZODA root, and `app_state_root == JMT(H-1)`, execute each
//!   block in lock-step, verify any trailing `Nullify` quorum cert, and rejoin consensus seamlessly.
//! - **Automatic equivocation / fault evidence:** Detects and cryptographically verifies
//!   `DoubleNotarize` and `NullifyAndFinalize` faults, gossips them to peers, and delivers them
//!   on `ReplicatedFinalizedBlock.faults` for on-chain slashing / auditability.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ligerito_wots::bonsai::{
    verify_bonsai, BonsaiKeyPair, BonsaiPublicKey, BonsaiSignature, BONSAI_PK_BYTES,
};
use ligerito_wots::consensus::{
    verify_finalize_fast, verify_notarize_batch, verify_nullify, FinalizeFastVote, NotarizeVote,
    NullifyVote, VIEWS_PER_SUBTREE,
};
use ligerito_wots::Hash16;
use penumbra_pq_pool::{blake3_hash, Hash32};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Semaphore};

use crate::p2p::EPOCH_UPPER_DEPTH;
use crate::pq_transport::{PeerRateLimiter, PqAuthSession};
use crate::simplex::{SimplexBlockHeader, SimplexValidatorNode, ValidatorIdentity};
use crate::zoda::{encode_block_da, verify_shard, ZodaConfig, ZodaShard};

const MAX_REPLICATED_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_MEMPOOL_TXS_PER_KIND: usize = 1024;
/// Hard protocol cap on PQ transactions per proposed block so congestion spills cleanly
/// into subsequent blocks instead of triggering view-nullification death spirals.
/// Conservative default for low-resource (4–8 vCPU) validators; override via `PENUMBRA_MAX_BLOCK_PQ_TXS`.
pub const MAX_BLOCK_PQ_TXS: usize = 64;
/// Hard protocol cap on total PQ transaction bytes per proposed block.
/// Conservative default (8 MB) for low-resource validators; override via `PENUMBRA_MAX_BLOCK_PQ_BYTES`.
pub const MAX_BLOCK_PQ_BYTES: usize = 8 * 1024 * 1024;

pub fn effective_max_block_pq_txs() -> usize {
    std::env::var("PENUMBRA_MAX_BLOCK_PQ_TXS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(MAX_BLOCK_PQ_TXS)
        .clamp(1, 1024)
}

pub fn effective_max_block_pq_bytes() -> usize {
    std::env::var("PENUMBRA_MAX_BLOCK_PQ_BYTES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(MAX_BLOCK_PQ_BYTES)
        .clamp(512 * 1024, MAX_REPLICATED_FRAME_BYTES)
}
const MAX_CLOCK_SKEW_MS: u64 = 500;
const MAX_SYNC_BATCH_BLOCKS: usize = 32;
const MAX_INMEM_ARCHIVE_BLOCKS: usize = 512;
const MAX_HWM_RETAINED_VIEWS: usize = 1024;
const MAX_CONCURRENT_HANDSHAKES: usize = 32;
const MAX_FRAMES_PER_SEC_PER_PEER: u32 = 500;
const MAX_BYTES_PER_SEC_PER_PEER: usize = 32 * 1024 * 1024;
const PEER_OUTBOX_CAP: usize = 256;

/// Deterministically derive a validator's long-term uniform 160-bit Bonsai root keypair from its
/// private 32-byte validator seed (used to authenticate next-epoch `EpochTree` registrations).
pub fn validator_bonsai_keypair_from_seed(seed: &Hash32) -> BonsaiKeyPair {
    let bseed = blake3_hash(b"penumbra2-validator-bonsai-root-v1", seed);
    BonsaiKeyPair::from_seed(&bseed)
}

/// Deterministically derive a validator's 40-byte public Bonsai root key from its private seed.
pub fn validator_bonsai_pk_from_seed(seed: &Hash32) -> [u8; BONSAI_PK_BYTES] {
    validator_bonsai_keypair_from_seed(seed).pk.to_bytes()
}

/// Derive a validator's per-epoch `EpochTree` seed (`epoch 0` uses `seed` directly for full
/// compatibility with existing `validators-public.json` genesis registrations).
pub fn epoch_seed_for(seed: &Hash32, epoch_index: u64) -> Hash32 {
    if epoch_index == 0 {
        return *seed;
    }
    let mut pre = [0u8; 40];
    pre[..32].copy_from_slice(seed);
    pre[32..40].copy_from_slice(&epoch_index.to_le_bytes());
    blake3_hash(b"penumbra2-simplex-epoch-seed-v1", &pre)
}

/// Domain-separated message signed by a validator's 160-bit Bonsai key to register epoch `e`.
pub fn epoch_announce_digest(
    validator_index: usize,
    epoch_index: u64,
    base_view: u64,
    upper_depth: u8,
    validator_id: Hash16,
    epoch_root: Hash16,
) -> Hash32 {
    let mut pre = Vec::with_capacity(64);
    pre.extend_from_slice(&(validator_index as u64).to_le_bytes());
    pre.extend_from_slice(&epoch_index.to_le_bytes());
    pre.extend_from_slice(&base_view.to_le_bytes());
    pre.push(upper_depth);
    pre.extend_from_slice(&validator_id);
    pre.extend_from_slice(&epoch_root);
    blake3_hash(b"penumbra2-simplex-epoch-announce-v1", &pre)
}

/// Bonsai-authenticated next-epoch `EpochTree` registration payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpochAnnouncePayload {
    pub validator_index: usize,
    pub epoch_index: u64,
    pub base_view: u64,
    pub upper_depth: u8,
    pub validator_id: Hash16,
    pub epoch_root: Hash16,
    pub bonsai_sig: Vec<u8>,
}

/// Verify a Bonsai-signed `EpochAnnouncePayload` against the validator's published 40-byte Bonsai pk.
pub fn verify_epoch_announce(
    payload: &EpochAnnouncePayload,
    bonsai_pk_bytes: &[u8; BONSAI_PK_BYTES],
) -> bool {
    let Some(sig) = BonsaiSignature::from_bytes(&payload.bonsai_sig) else {
        return false;
    };
    let pk = BonsaiPublicKey::from_bytes(bonsai_pk_bytes);
    let msg = epoch_announce_digest(
        payload.validator_index,
        payload.epoch_index,
        payload.base_view,
        payload.upper_depth,
        payload.validator_id,
        payload.epoch_root,
    );
    verify_bonsai(&pk, &msg, &sig)
}

/// Cryptographically verifiable slashable consensus equivocation evidence.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ConsensusFaultEvidence {
    /// Validator signed two distinct block digests in the same Simplex `view`.
    DoubleNotarize {
        view: u64,
        validator_index: usize,
        digest_a: Hash32,
        vote_a: Vec<u8>,
        digest_b: Hash32,
        vote_b: Vec<u8>,
    },
    /// Validator revealed BOTH its `Nullify` secret AND its `Finalize` secret in the same `view`.
    NullifyAndFinalize {
        view: u64,
        validator_index: usize,
        header_digest: Hash32,
        nullify_vote: Vec<u8>,
        finalize_vote: Vec<u8>,
    },
}

impl ConsensusFaultEvidence {
    pub fn dedup_key(&self) -> (u64, usize, u8) {
        match self {
            Self::DoubleNotarize {
                view,
                validator_index,
                ..
            } => (*view, *validator_index, 1),
            Self::NullifyAndFinalize {
                view,
                validator_index,
                ..
            } => (*view, *validator_index, 2),
        }
    }
}

/// Independently verify a `ConsensusFaultEvidence` proof against the offending validator's
/// epoch `ValidatorIdentity` registration.
pub fn verify_consensus_fault(fault: &ConsensusFaultEvidence, id: &ValidatorIdentity) -> bool {
    let path_len = id.registration.path_len();
    match fault {
        ConsensusFaultEvidence::DoubleNotarize {
            view,
            validator_index,
            digest_a,
            vote_a,
            digest_b,
            vote_b,
        } => {
            if *validator_index != id.index || digest_a == digest_b {
                return false;
            }
            let Some(va) = NotarizeVote::from_bytes(vote_a, path_len) else {
                return false;
            };
            let Some(vb) = NotarizeVote::from_bytes(vote_b, path_len) else {
                return false;
            };
            verify_notarize_batch(*view, digest_a, &[(&id.registration, &va)])
                && verify_notarize_batch(*view, digest_b, &[(&id.registration, &vb)])
        }
        ConsensusFaultEvidence::NullifyAndFinalize {
            view,
            validator_index,
            nullify_vote,
            finalize_vote,
            ..
        } => {
            if *validator_index != id.index {
                return false;
            }
            let Some(nv) = NullifyVote::from_bytes(nullify_vote, path_len) else {
                return false;
            };
            let Some(fv) = FinalizeFastVote::from_bytes(finalize_vote, path_len) else {
                return false;
            };
            verify_nullify(&id.registration, *view, &nv)
                && verify_finalize_fast(&id.registration, *view, &fv)
        }
    }
}

/// Archived finalized block + quorum certificates exchanged during crash-restart `BlockSync`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchivedReplicatedBlock {
    pub header: SimplexBlockHeader,
    pub slot_time_ms: u64,
    pub v1_txs: Vec<Vec<u8>>,
    pub pq_txs: Vec<Vec<u8>>,
    pub notarize_votes: Vec<(usize, Vec<u8>)>,
    pub finalize_votes: Vec<(usize, Vec<u8>)>,
    pub faults: Vec<ConsensusFaultEvidence>,
}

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
    /// Bonsai-signed next-epoch `EpochTree` root registration (`epoch_index > 0`).
    EpochAnnounce(EpochAnnouncePayload),
    /// Catch-up request from a restarted or lagging validator.
    SyncRequest {
        from_height: u64,
        reply_index: usize,
    },
    /// Catch-up response carrying archived finalized blocks + quorum certs + verified epoch roots.
    SyncResponse {
        blocks: Vec<ArchivedReplicatedBlock>,
        epoch_announces: Vec<EpochAnnouncePayload>,
        nullify_certs: Vec<(u64, Vec<(usize, Vec<u8>)>)>,
        peer_height: u64,
        peer_view: u64,
    },
    /// Gossiped slashable equivocation evidence (`DoubleNotarize` or `NullifyAndFinalize`).
    FaultEvidence(ConsensusFaultEvidence),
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
    /// Published 40-byte uniform 160-bit Bonsai root pubkeys per validator (`0..n-1`) for
    /// authenticating automatic epoch-tree rollovers.
    pub validator_bonsai_pks: Option<Vec<[u8; BONSAI_PK_BYTES]>>,
    /// Optional `EpochTree` upper depth override (default `EPOCH_UPPER_DEPTH = 4`, i.e. 512 views).
    pub epoch_upper_depth: Option<usize>,
    /// Optional persistent directory for `fsync`ed anti-equivocation HWM & block sync archive.
    pub data_dir: Option<PathBuf>,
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
    pub epoch_index: u64,
    pub v1_txs: Vec<Vec<u8>>,
    pub pq_txs: Vec<Vec<u8>>,
    pub my_shard: ZodaShard,
    pub faults: Vec<ConsensusFaultEvidence>,
    /// Must be resolved with the post-commit `JMT(height)` root (`last_app_hash`) so the
    /// consensus actor embeds it in `Header(height + 1).app_state_root`!
    pub commit_ack: oneshot::Sender<Hash32>,
}

enum DriverCmd {
    Net(ReplicatedWireMsg),
    GossipV1(Vec<u8>),
    GossipPq(Vec<u8>),
    EpochAnnounceReady(u64, SimplexValidatorNode, EpochAnnouncePayload),
    UpdateVotingPowers(Vec<(usize, u64)>),
    Shutdown,
}

/// Handle used by `pd simplex-start` RPC/gRPC handlers to submit v1 & PQ txs to the P2P mesh.
#[derive(Clone)]
pub struct ReplicatedConsensusHandle {
    tx: mpsc::UnboundedSender<DriverCmd>,
    nullified_slots: Arc<AtomicU64>,
    current_epoch: Arc<AtomicU64>,
    detected_faults: Arc<RwLock<Vec<ConsensusFaultEvidence>>>,
    identities: Arc<Vec<ValidatorIdentity>>,
    bonsai_pks: Arc<Vec<[u8; BONSAI_PK_BYTES]>>,
    voting_powers: Arc<RwLock<Vec<u64>>>,
    zoda_cfg: ZodaConfig,
}

impl ReplicatedConsensusHandle {
    pub fn gossip_v1_tx(&self, tx_bytes: Vec<u8>) {
        let _ = self.tx.send(DriverCmd::GossipV1(tx_bytes));
    }

    pub fn gossip_pq_tx(&self, tx_bytes: Vec<u8>) {
        let _ = self.tx.send(DriverCmd::GossipPq(tx_bytes));
    }

    /// Apply dynamic on-chain staking validator voting-power updates from `App::cometbft_validator_updates()`.
    pub fn update_voting_powers(&self, updates: Vec<(usize, u64)>) {
        if !updates.is_empty() {
            let _ = self.tx.send(DriverCmd::UpdateVotingPowers(updates));
        }
    }

    pub fn voting_powers(&self) -> Vec<u64> {
        self.voting_powers
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn bonsai_pks(&self) -> &[[u8; BONSAI_PK_BYTES]] {
        &self.bonsai_pks
    }

    pub fn nullified_slots(&self) -> u64 {
        self.nullified_slots.load(Ordering::Relaxed)
    }

    pub fn current_epoch(&self) -> u64 {
        self.current_epoch.load(Ordering::Relaxed)
    }

    pub fn detected_faults(&self) -> Vec<ConsensusFaultEvidence> {
        self.detected_faults
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn identities(&self) -> &[ValidatorIdentity] {
        &self.identities
    }

    pub fn zoda_cfg(&self) -> ZodaConfig {
        self.zoda_cfg
    }

    /// Inject a raw wire message (used by adversarial fault-detection tests).
    pub fn inject_wire_msg(&self, msg: ReplicatedWireMsg) {
        let _ = self.tx.send(DriverCmd::Net(msg));
    }

    /// Gracefully stop the consensus actor (used by crash-restart tests).
    pub fn shutdown(&self) {
        let _ = self.tx.send(DriverCmd::Shutdown);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SerializableValidatorId {
    index: usize,
    validator_id: Hash16,
    epoch_root: Hash16,
    base_view: u64,
    upper_depth: u8,
    voting_power: u64,
}

impl From<&ValidatorIdentity> for SerializableValidatorId {
    fn from(v: &ValidatorIdentity) -> Self {
        Self {
            index: v.index,
            validator_id: v.validator_id,
            epoch_root: v.epoch_root,
            base_view: v.registration.base_view,
            upper_depth: v.registration.upper_depth,
            voting_power: v.voting_power,
        }
    }
}

impl SerializableValidatorId {
    fn to_identity(&self) -> ValidatorIdentity {
        ValidatorIdentity::from_public_parts(
            self.index,
            self.validator_id,
            self.epoch_root,
            self.base_view,
            self.upper_depth,
            self.voting_power,
        )
    }
}

/// Crash-safe persistent consensus high-water mark & epoch registry (`fsync`ed before every vote).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedReplicatedHwm {
    last_committed_height: u64,
    last_committed_view: u64,
    last_header_digest: Hash32,
    last_slot_time_ms: u64,
    nullified_slots: u64,
    epoch_index: u64,
    /// `(view -> header_digest)` for every `NotarizeVote` ever signed by this validator.
    signed_notarizes: BTreeMap<u64, Hash32>,
    /// `(view -> header_digest)` for every `FinalizeFastVote` ever signed by this validator.
    signed_finalizes: BTreeMap<u64, Hash32>,
    /// Every `view` for which this validator ever signed a `NullifyVote`.
    signed_nullifies: BTreeMap<u64, bool>,
    /// Verified epoch registrations (`epoch_index -> (validator_index -> identity)`).
    epoch_registrations: BTreeMap<u64, BTreeMap<usize, SerializableValidatorId>>,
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

fn write_atomic_fsync(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync {}: {e}", tmp.display()))?;
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(())
}

/// Persistent mutually Bonsai-authenticated PQ connection pool (one long-lived encrypted
/// `ML-KEM-768 + X25519 + ChaCha20-Poly1305` stream per validator peer with automatic reconnect).
struct PeerOutboxPool {
    my_index: usize,
    senders: Vec<Option<mpsc::Sender<Arc<Vec<u8>>>>>,
}

impl PeerOutboxPool {
    fn spawn(
        my_index: usize,
        peers: &[SocketAddr],
        my_bonsai_kp: &BonsaiKeyPair,
        bonsai_pks: &[[u8; BONSAI_PK_BYTES]],
        net_tx: &mpsc::UnboundedSender<DriverCmd>,
    ) -> Self {
        let shared_pks = Arc::new(bonsai_pks.to_vec());
        let mut senders = Vec::with_capacity(peers.len());
        for (peer_idx, &addr) in peers.iter().enumerate() {
            if peer_idx == my_index {
                senders.push(None);
                continue;
            }
            let (tx, mut rx) = mpsc::channel::<Arc<Vec<u8>>>(PEER_OUTBOX_CAP);
            let kp = my_bonsai_kp.clone();
            let pks = shared_pks.clone();
            let inbound_tx = net_tx.clone();
            tokio::spawn(async move {
                let mut writer: Option<crate::pq_transport::PqAuthWriter> = None;
                // Eagerly establish the persistent Bonsai-authenticated PQ3 stream on startup so
                // view 0 doesn't pay cold handshake latency during the first slot!
                for pre_attempt in 0..3u32 {
                    if let Ok(Ok(stream)) =
                        tokio::time::timeout(Duration::from_millis(600), TcpStream::connect(addr))
                            .await
                    {
                        if let Ok(Ok(sess)) = tokio::time::timeout(
                            Duration::from_secs(5),
                            PqAuthSession::connect_client(stream, my_index, peer_idx, &kp, &pks),
                        )
                        .await
                        {
                            let (w, mut r) = (sess.writer, sess.reader);
                            let r_tx = inbound_tx.clone();
                            tokio::spawn(async move {
                                let mut limiter = PeerRateLimiter::new(
                                    MAX_FRAMES_PER_SEC_PER_PEER,
                                    MAX_BYTES_PER_SEC_PER_PEER,
                                );
                                loop {
                                    match r.recv_frame(MAX_REPLICATED_FRAME_BYTES).await {
                                        Ok(buf) => {
                                            if !limiter.allow(buf.len()) {
                                                continue;
                                            }
                                            if let Ok(msg) =
                                                postcard::from_bytes::<ReplicatedWireMsg>(&buf)
                                            {
                                                if r_tx.send(DriverCmd::Net(msg)).is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                            });
                            writer = Some(w);
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(40 * (pre_attempt as u64 + 1))).await;
                }
                while let Some(payload) = rx.recv().await {
                    let mut sent = false;
                    for attempt in 0..3u32 {
                        if writer.is_none() {
                            if let Ok(Ok(stream)) = tokio::time::timeout(
                                Duration::from_millis(600),
                                TcpStream::connect(addr),
                            )
                            .await
                            {
                                if let Ok(Ok(sess)) = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    PqAuthSession::connect_client(
                                        stream, my_index, peer_idx, &kp, &pks,
                                    ),
                                )
                                .await
                                {
                                    let (w, mut r) = (sess.writer, sess.reader);
                                    let r_tx = inbound_tx.clone();
                                    tokio::spawn(async move {
                                        let mut limiter = PeerRateLimiter::new(
                                            MAX_FRAMES_PER_SEC_PER_PEER,
                                            MAX_BYTES_PER_SEC_PER_PEER,
                                        );
                                        loop {
                                            match r.recv_frame(MAX_REPLICATED_FRAME_BYTES).await {
                                                Ok(buf) => {
                                                    if !limiter.allow(buf.len()) {
                                                        tracing::warn!(
                                                            peer = peer_idx,
                                                            "rate-limited incoming PQ3 frame"
                                                        );
                                                        continue;
                                                    }
                                                    if let Ok(msg) =
                                                        postcard::from_bytes::<ReplicatedWireMsg>(
                                                            &buf,
                                                        )
                                                    {
                                                        if r_tx.send(DriverCmd::Net(msg)).is_err() {
                                                            break;
                                                        }
                                                    }
                                                }
                                                Err(_) => break,
                                            }
                                        }
                                    });
                                    writer = Some(w);
                                }
                            }
                        }
                        if let Some(ref mut w) = writer {
                            match tokio::time::timeout(
                                Duration::from_secs(2),
                                w.send_frame(&payload),
                            )
                            .await
                            {
                                Ok(Ok(())) => {
                                    sent = true;
                                    break;
                                }
                                _ => {
                                    // Drop stale stream and reconnect on next attempt!
                                    writer = None;
                                }
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(30 * (attempt as u64 + 1))).await;
                    }
                    if !sent {
                        tracing::debug!(peer = peer_idx, %addr, "peer unreachable for persistent PQ3 frame");
                    }
                }
            });
            senders.push(Some(tx));
        }
        Self { my_index, senders }
    }

    fn send_to(&self, peer_index: usize, msg: &ReplicatedWireMsg) {
        if peer_index == self.my_index {
            return;
        }
        if let Some(Some(tx)) = self.senders.get(peer_index) {
            if let Ok(bytes) = postcard::to_allocvec(msg) {
                let _ = tx.try_send(Arc::new(bytes));
            }
        }
    }

    fn broadcast(&self, msg: &ReplicatedWireMsg) {
        if let Ok(bytes) = postcard::to_allocvec(msg) {
            let payload = Arc::new(bytes);
            for (idx, opt_tx) in self.senders.iter().enumerate() {
                if idx == self.my_index {
                    continue;
                }
                if let Some(tx) = opt_tx {
                    let _ = tx.try_send(payload.clone());
                }
            }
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

    let pub_upper_depth = cfg
        .validator_identities
        .as_ref()
        .and_then(|ids| ids.first())
        .map(|id| id.registration.upper_depth as usize);
    let upper_depth = match (cfg.epoch_upper_depth, pub_upper_depth) {
        (Some(req), Some(pub_d)) if req != pub_d => {
            return Err(format!(
                "epoch_upper_depth mismatch: CLI requested {req} but validators-public.json was generated with {pub_d}"
            ));
        }
        (Some(req), _) => req,
        (None, Some(pub_d)) => pub_d,
        (None, None) => EPOCH_UPPER_DEPTH,
    };
    let views_per_epoch = (VIEWS_PER_SUBTREE as u64) << upper_depth;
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

    // Build ONLY this validator's private signer + Bonsai root key; verify against published public identities.
    let my_seed = cfg
        .validator_seed
        .unwrap_or_else(|| default_replicated_seed(cfg.validator_index));
    let my_bonsai_kp = validator_bonsai_keypair_from_seed(&my_seed);
    let my_bonsai_pk = my_bonsai_kp.pk.to_bytes();

    let epoch0_node = SimplexValidatorNode::new(cfg.validator_index, my_seed, 0, upper_depth);
    let my_public0 = epoch0_node.public_identity();

    let identities0: Vec<ValidatorIdentity> = if let Some(pub_ids) = cfg.validator_identities.clone()
    {
        if pub_ids.len() != n {
            return Err(format!(
                "validator_identities length {} does not match peers length {}",
                pub_ids.len(),
                n
            ));
        }
        let expected = &pub_ids[cfg.validator_index];
        if expected.validator_id != my_public0.validator_id
            || expected.epoch_root != my_public0.epoch_root
            || expected.registration.base_view != my_public0.registration.base_view
            || expected.registration.upper_depth != my_public0.registration.upper_depth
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
                    my_public0.clone()
                } else {
                    SimplexValidatorNode::new(i, default_replicated_seed(i), 0, upper_depth)
                        .public_identity()
                }
            })
            .collect()
    };

    let bonsai_pks: Vec<[u8; BONSAI_PK_BYTES]> =
        if let Some(pks) = cfg.validator_bonsai_pks.clone() {
            if pks.len() != n {
                return Err(format!(
                    "validator_bonsai_pks length {} does not match peers length {}",
                    pks.len(),
                    n
                ));
            }
            if pks[cfg.validator_index] != my_bonsai_pk {
                return Err(format!(
                    "local validator_seed Bonsai pk at index {} does not match published validator_bonsai_pks",
                    cfg.validator_index
                ));
            }
            pks
        } else {
            (0..n)
                .map(|i| {
                    if i == cfg.validator_index {
                        my_bonsai_pk
                    } else {
                        validator_bonsai_pk_from_seed(&default_replicated_seed(i))
                    }
                })
                .collect()
        };

    // Load crash-safe persistent high-water mark & block archive if `data_dir` is set.
    let hwm_path = cfg
        .data_dir
        .as_ref()
        .map(|d| d.join("replicated_hwm.postcard"));
    let blocks_dir = cfg.data_dir.as_ref().map(|d| d.join("replicated_blocks"));
    if let Some(ref bdir) = blocks_dir {
        let _ = std::fs::create_dir_all(bdir);
    }

    let mut hwm = match hwm_path.as_deref().and_then(|p| std::fs::read(p).ok()) {
        Some(bytes) => postcard::from_bytes::<PersistedReplicatedHwm>(&bytes)
            .map_err(|e| format!("corrupt replicated_hwm.postcard (refusing unsafe boot): {e:?}"))?,
        None => PersistedReplicatedHwm::default(),
    };

    // Seed epoch 0 registrations into `epoch_registrations`.
    let mut epoch_registrations: BTreeMap<u64, BTreeMap<usize, ValidatorIdentity>> = BTreeMap::new();
    let mut ep0_map = BTreeMap::new();
    for id in &identities0 {
        ep0_map.insert(id.index, id.clone());
    }
    epoch_registrations.insert(0, ep0_map);
    for (ep, map) in &hwm.epoch_registrations {
        let entry = epoch_registrations.entry(*ep).or_default();
        for (&idx, sv) in map {
            entry.insert(idx, sv.to_identity());
        }
    }

    // Reconcile restored HWM with `initial_height` from Cnidarium RocksDB.
    let (mut height, mut view, mut last_header_digest, mut last_slot_time_ms, mut nullified_slots, mut epoch_index) =
        (cfg.initial_height, 0u64, [0u8; 32], 0u64, 0u64, 0u64);
    let mut restarted_from_disk = false;
    if hwm.last_committed_height > 0 && hwm.last_committed_height == cfg.initial_height {
        height = hwm.last_committed_height;
        view = hwm.last_committed_view.saturating_add(1);
        last_header_digest = hwm.last_header_digest;
        last_slot_time_ms = hwm.last_slot_time_ms;
        nullified_slots = hwm.nullified_slots;
        epoch_index = view / views_per_epoch;
        restarted_from_disk = true;
    } else if hwm.last_committed_height > 0 {
        // Preserve signed_notarizes / signed_finalizes / signed_nullifies unconditionally so we
        // NEVER equivocate even if storage rolled back or re-synced!
        restarted_from_disk = true;
    }

    // Build this validator's active `EpochTree` for `epoch_index`.
    let active_node = if epoch_index == 0 {
        epoch0_node
    } else {
        let base_view = epoch_index * views_per_epoch;
        SimplexValidatorNode::new(
            cfg.validator_index,
            epoch_seed_for(&my_seed, epoch_index),
            base_view,
            upper_depth,
        )
    };
    let active_identities = build_epoch_identities_vec(n, epoch_index, &epoch_registrations);

    // Preload recent archived blocks from disk (if any) so we can serve SyncRequest immediately.
    let mut block_archive: BTreeMap<u64, ArchivedReplicatedBlock> = BTreeMap::new();
    if let Some(ref bdir) = blocks_dir {
        if let Ok(entries) = std::fs::read_dir(bdir) {
            for ent in entries.flatten() {
                if ent.path().extension().and_then(|s| s.to_str()) == Some("postcard") {
                    if let Ok(raw) = std::fs::read(ent.path()) {
                        if let Ok(blk) = postcard::from_bytes::<ArchivedReplicatedBlock>(&raw) {
                            block_archive.insert(blk.header.height, blk);
                        }
                    }
                }
            }
            while block_archive.len() > MAX_INMEM_ARCHIVE_BLOCKS {
                if let Some(&oldest) = block_archive.keys().next() {
                    block_archive.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    // Ensure HWM stores epoch 0 registrations on first boot.
    if hwm.epoch_registrations.is_empty() {
        let mut s0 = BTreeMap::new();
        for id in &identities0 {
            s0.insert(id.index, SerializableValidatorId::from(id));
        }
        hwm.epoch_registrations.insert(0, s0);
    }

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
        views_per_epoch,
        height,
        view,
        epoch_index,
        restarted_from_disk,
        initial_app_hash = %hex::encode(cfg.initial_app_hash),
        "replicated v1+v2 PQ Simplex P2P validator listening (HWM + Bonsai epoch rollover + BlockSync)"
    );

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (block_tx, block_rx) = mpsc::channel::<ReplicatedFinalizedBlock>(8);
    let nullified_counter = Arc::new(AtomicU64::new(nullified_slots));
    let epoch_counter = Arc::new(AtomicU64::new(epoch_index));
    let detected_faults = Arc::new(RwLock::new(Vec::new()));
    let shared_ids = Arc::new(active_identities.clone());
    let initial_voting_powers: Vec<u64> = active_identities
        .iter()
        .map(|id| id.voting_power.max(1))
        .collect();
    let shared_voting_powers = Arc::new(RwLock::new(initial_voting_powers.clone()));
    let shared_bonsai_pks = Arc::new(bonsai_pks.clone());
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    // Spawn mutually Bonsai-authenticated persistent PQ3 TCP listener with handshake flood cap
    // and per-peer frame/byte rate limiting.
    let net_tx = cmd_tx.clone();
    let srv_my_idx = cfg.validator_index;
    let srv_kp = my_bonsai_kp.clone();
    let srv_pks = Arc::new(bonsai_pks.clone());
    let handshake_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => {
                    break;
                }
                res = listener.accept() => {
                    match res {
                        Ok((stream, _remote)) => {
                            let Ok(permit) = handshake_sem.clone().try_acquire_owned() else {
                                tracing::warn!(validator = srv_my_idx, "dropped inbound P2P conn: concurrent handshake cap reached");
                                continue;
                            };
                            let tx = net_tx.clone();
                            let kp = srv_kp.clone();
                            let pks = srv_pks.clone();
                            tokio::spawn(async move {
                                let sess_res = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    PqAuthSession::accept_server(stream, srv_my_idx, &kp, &pks),
                                )
                                .await;
                                // Release handshake concurrency slot immediately after handshake!
                                drop(permit);
                                let Ok(Ok(mut sess)) = sess_res else {
                                    return;
                                };
                                let peer_idx = sess.peer_index;
                                let mut limiter = PeerRateLimiter::new(
                                    MAX_FRAMES_PER_SEC_PER_PEER,
                                    MAX_BYTES_PER_SEC_PER_PEER,
                                );
                                loop {
                                    match sess.reader.recv_frame(MAX_REPLICATED_FRAME_BYTES).await {
                                        Ok(buf) => {
                                            if !limiter.allow(buf.len()) {
                                                tracing::warn!(
                                                    validator = srv_my_idx,
                                                    peer = peer_idx,
                                                    "rate-limited persistent PQ3 peer stream"
                                                );
                                                continue;
                                            }
                                            if let Ok(msg) = postcard::from_bytes::<ReplicatedWireMsg>(&buf) {
                                                if tx.send(DriverCmd::Net(msg)).is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            tracing::warn!("replicated P2P accept error: {e}");
                        }
                    }
                }
            }
        }
    });

    let peer_pool = PeerOutboxPool::spawn(
        cfg.validator_index,
        &cfg.peers,
        &my_bonsai_kp,
        &bonsai_pks,
        &cmd_tx,
    );

    let now_init = now_unix_ms();
    let sync_grace_until_ms = if restarted_from_disk {
        now_init.saturating_add(slot_ms.max(1000))
    } else {
        0
    };
    let mut actor = ReplicatedSimplexActor {
        my_index: cfg.validator_index,
        my_seed,
        my_bonsai_kp,
        peers: cfg.peers,
        peer_pool,
        bonsai_pks,
        zoda_cfg,
        quorum,
        voting_powers: initial_voting_powers,
        shared_voting_powers: shared_voting_powers.clone(),
        slot_ms,
        genesis_unix_ms,
        nullify_timeout_ms: cfg.nullify_timeout_ms.max(150),
        upper_depth,
        views_per_epoch,
        epoch_index,
        node: active_node,
        next_epoch_node: None,
        next_epoch_announce: None,
        next_epoch_preparing: None,
        self_cmd_tx: cmd_tx.clone(),
        identities: active_identities,
        epoch_registrations,
        verified_epoch_announces: BTreeMap::new(),
        hwm_path,
        blocks_dir,
        hwm,
        height,
        view,
        view_entered_at_ms: now_init.max(sync_grace_until_ms),
        last_header_digest,
        last_app_hash: cfg.initial_app_hash,
        last_slot_time_ms,
        nullified_slots,
        nullified_counter: nullified_counter.clone(),
        epoch_counter: epoch_counter.clone(),
        detected_faults: detected_faults.clone(),
        seen_fault_keys: HashSet::new(),
        pending_block_faults: Vec::new(),
        v1_mempool: Vec::new(),
        v1_seen: HashSet::new(),
        pq_mempool: Vec::new(),
        pq_seen: HashSet::new(),
        proposals: BTreeMap::new(),
        buffered_proposals: BTreeMap::new(),
        notarizes: BTreeMap::new(),
        finalizes: BTreeMap::new(),
        nullifies: BTreeMap::new(),
        nullify_certs: BTreeMap::new(),
        notarized_views: BTreeMap::new(),
        finalized_views: BTreeMap::new(),
        nullified_views: BTreeMap::new(),
        proposed_views: BTreeMap::new(),
        block_archive,
        sync_queue: VecDeque::new(),
        highest_peer_view: view,
        sync_grace_until_ms,
        last_sync_request_ms: 0,
        last_epoch_broadcast_ms: 0,
        pending_commit: None,
        block_tx,
        shutdown_listener: Some(shutdown_tx),
    };

    // If restarted from disk, immediately ask peers for any blocks we missed while offline!
    if restarted_from_disk {
        actor.request_sync_from_peers();
    }

    tokio::spawn(async move {
        actor.run(cmd_rx).await;
    });

    Ok((
        ReplicatedConsensusHandle {
            tx: cmd_tx,
            nullified_slots: nullified_counter,
            current_epoch: epoch_counter,
            detected_faults,
            identities: shared_ids,
            bonsai_pks: shared_bonsai_pks,
            voting_powers: shared_voting_powers,
            zoda_cfg,
        },
        block_rx,
    ))
}

fn build_epoch_identities_vec(
    n: usize,
    epoch_index: u64,
    epoch_registrations: &BTreeMap<u64, BTreeMap<usize, ValidatorIdentity>>,
) -> Vec<ValidatorIdentity> {
    let ep_map = epoch_registrations.get(&epoch_index);
    (0..n)
        .map(|i| {
            ep_map
                .and_then(|m| m.get(&i))
                .cloned()
                .unwrap_or_else(|| ValidatorIdentity::inert(i, 1))
        })
        .collect()
}

struct PendingCommitState {
    height: u64,
    view: u64,
    header_digest: Hash32,
    slot_time_ms: u64,
    archived: ArchivedReplicatedBlock,
    ack_rx: oneshot::Receiver<Hash32>,
}

struct ReplicatedSimplexActor {
    my_index: usize,
    my_seed: Hash32,
    my_bonsai_kp: BonsaiKeyPair,
    peers: Vec<SocketAddr>,
    peer_pool: PeerOutboxPool,
    bonsai_pks: Vec<[u8; BONSAI_PK_BYTES]>,
    zoda_cfg: ZodaConfig,
    quorum: usize,
    voting_powers: Vec<u64>,
    shared_voting_powers: Arc<RwLock<Vec<u64>>>,
    slot_ms: u64,
    genesis_unix_ms: u64,
    nullify_timeout_ms: u64,
    upper_depth: usize,
    views_per_epoch: u64,
    epoch_index: u64,
    node: SimplexValidatorNode,
    next_epoch_node: Option<(u64, SimplexValidatorNode)>,
    next_epoch_announce: Option<EpochAnnouncePayload>,
    next_epoch_preparing: Option<u64>,
    self_cmd_tx: mpsc::UnboundedSender<DriverCmd>,
    identities: Vec<ValidatorIdentity>,
    epoch_registrations: BTreeMap<u64, BTreeMap<usize, ValidatorIdentity>>,
    verified_epoch_announces: BTreeMap<(u64, usize), EpochAnnouncePayload>,
    hwm_path: Option<PathBuf>,
    blocks_dir: Option<PathBuf>,
    hwm: PersistedReplicatedHwm,
    height: u64,
    view: u64,
    view_entered_at_ms: u64,
    last_header_digest: Hash32,
    last_app_hash: Hash32,
    last_slot_time_ms: u64,
    nullified_slots: u64,
    nullified_counter: Arc<AtomicU64>,
    epoch_counter: Arc<AtomicU64>,
    detected_faults: Arc<RwLock<Vec<ConsensusFaultEvidence>>>,
    seen_fault_keys: HashSet<(u64, usize, u8)>,
    pending_block_faults: Vec<ConsensusFaultEvidence>,
    v1_mempool: Vec<(Hash32, Vec<u8>)>,
    v1_seen: HashSet<Hash32>,
    pq_mempool: Vec<(Hash32, Vec<u8>)>,
    pq_seen: HashSet<Hash32>,
    proposals: BTreeMap<u64, StagedReplicatedProposal>,
    /// Early proposals arriving 1..=4 views ahead of our local view (e.g. while our 3rd Nullify
    /// vote is still in flight) are buffered and replayed the instant `self.view` advances!
    buffered_proposals: BTreeMap<u64, (SimplexBlockHeader, u64, Vec<Vec<u8>>, Vec<Vec<u8>>, ZodaShard)>,
    notarizes: BTreeMap<u64, BTreeMap<usize, (Hash32, NotarizeVote)>>,
    finalizes: BTreeMap<u64, BTreeMap<usize, (Hash32, FinalizeFastVote)>>,
    nullifies: BTreeMap<u64, BTreeMap<usize, NullifyVote>>,
    nullify_certs: BTreeMap<u64, Vec<(usize, Vec<u8>)>>,
    notarized_views: BTreeMap<u64, bool>,
    finalized_views: BTreeMap<u64, bool>,
    nullified_views: BTreeMap<u64, bool>,
    proposed_views: BTreeMap<u64, bool>,
    block_archive: BTreeMap<u64, ArchivedReplicatedBlock>,
    sync_queue: VecDeque<ArchivedReplicatedBlock>,
    highest_peer_view: u64,
    sync_grace_until_ms: u64,
    last_sync_request_ms: u64,
    last_epoch_broadcast_ms: u64,
    pending_commit: Option<PendingCommitState>,
    block_tx: mpsc::Sender<ReplicatedFinalizedBlock>,
    shutdown_listener: Option<oneshot::Sender<()>>,
}

impl ReplicatedSimplexActor {
    async fn run(&mut self, mut rx: mpsc::UnboundedReceiver<DriverCmd>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            self.poll_pending_commit();
            self.drain_sync_queue();
            tokio::select! {
                maybe_cmd = rx.recv() => {
                    let Some(cmd) = maybe_cmd else { break; };
                    match cmd {
                        DriverCmd::Shutdown => {
                            if let Some(tx) = self.shutdown_listener.take() {
                                let _ = tx.send(());
                            }
                            break;
                        }
                        DriverCmd::GossipV1(tx_bytes) => {
                            if self.enqueue_tx(1, tx_bytes.clone()) {
                                self.peer_pool
                                    .broadcast(&ReplicatedWireMsg::TxGossip { kind: 1, tx_bytes });
                            }
                        }
                        DriverCmd::GossipPq(tx_bytes) => {
                            if self.enqueue_tx(2, tx_bytes.clone()) {
                                self.peer_pool
                                    .broadcast(&ReplicatedWireMsg::TxGossip { kind: 2, tx_bytes });
                            }
                        }
                        DriverCmd::Net(msg) => {
                            self.handle_net(msg);
                        }
                        DriverCmd::UpdateVotingPowers(updates) => {
                            let mut changed = false;
                            for (idx, power) in updates {
                                if idx < self.voting_powers.len() {
                                    let clamped = power.max(1);
                                    if self.voting_powers[idx] != clamped {
                                        self.voting_powers[idx] = clamped;
                                        changed = true;
                                    }
                                }
                            }
                            if changed {
                                if let Ok(mut g) = self.shared_voting_powers.write() {
                                    *g = self.voting_powers.clone();
                                }
                                tracing::info!(
                                    validator = self.my_index,
                                    voting_powers = ?self.voting_powers,
                                    quorum_power = self.quorum_power(),
                                    "updated live stake-weighted Simplex BFT voting powers"
                                );
                            }
                        }
                        DriverCmd::EpochAnnounceReady(next_epoch, next_node, payload) => {
                            if self.next_epoch_preparing == Some(next_epoch) {
                                self.next_epoch_preparing = None;
                            }
                            if next_epoch > self.epoch_index
                                && self.next_epoch_announce.as_ref().map(|a| a.epoch_index)
                                    != Some(next_epoch)
                            {
                                let next_id = next_node.public_identity();
                                self.record_verified_epoch_announce(payload.clone(), next_id);
                                self.next_epoch_node = Some((next_epoch, next_node));
                                self.next_epoch_announce = Some(payload.clone());
                                self.last_epoch_broadcast_ms = now_unix_ms();
                                self.persist_hwm_fsync();
                                tracing::info!(
                                    validator = self.my_index,
                                    next_epoch,
                                    next_base = payload.base_view,
                                    "signed and broadcast Bonsai 160-bit EpochAnnounce for upcoming epoch (async)"
                                );
                                self.peer_pool
                                    .broadcast(&ReplicatedWireMsg::EpochAnnounce(payload));
                                self.maybe_rollover_epoch();
                            }
                        }
                    }
                }
                _ = ticker.tick() => {
                    self.poll_pending_commit();
                    self.drain_sync_queue();
                    self.on_clock_tick();
                }
            }
        }
    }

    fn persist_hwm_fsync(&mut self) {
        let Some(ref path) = self.hwm_path else {
            return;
        };
        // Bound HWM vote maps to last MAX_HWM_RETAINED_VIEWS while always preserving recent/active views.
        let cutoff = self.view.saturating_sub(MAX_HWM_RETAINED_VIEWS as u64);
        self.hwm.signed_notarizes.retain(|&v, _| v >= cutoff);
        self.hwm.signed_finalizes.retain(|&v, _| v >= cutoff);
        self.hwm.signed_nullifies.retain(|&v, _| v >= cutoff);
        if let Ok(bytes) = postcard::to_allocvec(&self.hwm) {
            if let Err(e) = write_atomic_fsync(path, &bytes) {
                tracing::error!(validator = self.my_index, "CRITICAL: failed to fsync HWM: {e}");
            }
        }
    }

    fn persist_archived_block(&mut self, blk: ArchivedReplicatedBlock) {
        let h = blk.header.height;
        if let Some(ref bdir) = self.blocks_dir {
            let p = bdir.join(format!("{h:012}.postcard"));
            if let Ok(bytes) = postcard::to_allocvec(&blk) {
                let _ = write_atomic_fsync(&p, &bytes);
            }
        }
        self.block_archive.insert(h, blk);
        while self.block_archive.len() > MAX_INMEM_ARCHIVE_BLOCKS {
            if let Some(&oldest) = self.block_archive.keys().next() {
                self.block_archive.remove(&oldest);
            } else {
                break;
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
                    self.view_entered_at_ms = now_unix_ms();
                    self.last_header_digest = pending.header_digest;
                    self.last_app_hash = new_app_hash;
                    self.last_slot_time_ms = pending.slot_time_ms;
                    self.hwm.last_committed_height = self.height;
                    self.hwm.last_committed_view = pending.view;
                    self.hwm.last_header_digest = self.last_header_digest;
                    self.hwm.last_slot_time_ms = self.last_slot_time_ms;
                    self.hwm.nullified_slots = self.nullified_slots;
                    self.persist_archived_block(pending.archived);
                    self.maybe_rollover_epoch();
                    self.hwm.epoch_index = self.epoch_index;
                    self.persist_hwm_fsync();
                    self.prune_old_views(pending.view);
                    self.replay_buffered_proposal_for_current_view();
                }
            }
        }
    }

    fn replay_buffered_proposal_for_current_view(&mut self) {
        if let Some((hdr, st, v1, pq, sh)) = self.buffered_proposals.remove(&self.view) {
            self.handle_propose(hdr, st, v1, pq, sh);
        }
    }

    fn total_voting_power(&self) -> u64 {
        self.voting_powers
            .iter()
            .copied()
            .fold(0u64, |acc, p| acc.saturating_add(p.max(1)))
    }

    fn quorum_power(&self) -> u64 {
        let total = self.total_voting_power().max(self.quorum as u64);
        total.saturating_mul(2) / 3 + 1
    }

    fn sum_voting_power(&self, indices: impl IntoIterator<Item = usize>) -> u64 {
        indices.into_iter().fold(0u64, |acc, idx| {
            let p = self.voting_powers.get(idx).copied().unwrap_or(0);
            acc.saturating_add(p)
        })
    }

    fn current_leader(&self) -> usize {
        (self.view as usize) % self.peers.len()
    }

    fn slot_open_ms(&self, view: u64) -> u64 {
        self.genesis_unix_ms
            .saturating_add(view.saturating_mul(self.slot_ms))
    }

    fn epoch_for_view(&self, view: u64) -> u64 {
        view / self.views_per_epoch
    }

    fn identity_for_view(&self, view: u64, validator_index: usize) -> Option<ValidatorIdentity> {
        let ep = self.epoch_for_view(view);
        if ep == self.epoch_index {
            self.identities.get(validator_index).cloned()
        } else {
            self.epoch_registrations
                .get(&ep)
                .and_then(|m| m.get(&validator_index))
                .cloned()
        }
    }

    /// Quarter-way through epoch `e`, asynchronously build our `epoch_{e+1}` `EpochTree` and
    /// sign it with our 160-bit stateless Bonsai root key on a blocking worker thread so we NEVER
    /// stall consensus block production or voting, then broadcast `EpochAnnounce` repeatedly until
    /// rollover!
    fn maybe_prepare_and_broadcast_next_epoch(&mut self) {
        let next_epoch = self.epoch_index + 1;
        let epoch_base = self.epoch_index * self.views_per_epoch;
        let prep_view = epoch_base + (self.views_per_epoch / 4).max(1);
        if self.view < prep_view {
            return;
        }
        let now = now_unix_ms();
        if self.next_epoch_announce.as_ref().map(|a| a.epoch_index) != Some(next_epoch) {
            if self.next_epoch_preparing == Some(next_epoch) {
                return;
            }
            self.next_epoch_preparing = Some(next_epoch);
            let my_index = self.my_index;
            let my_seed = self.my_seed;
            let upper_depth = self.upper_depth;
            let next_base = next_epoch * self.views_per_epoch;
            let kp = self.my_bonsai_kp.clone();
            let tx = self.self_cmd_tx.clone();
            tokio::task::spawn_blocking(move || {
                let next_node = SimplexValidatorNode::new(
                    my_index,
                    epoch_seed_for(&my_seed, next_epoch),
                    next_base,
                    upper_depth,
                );
                let next_id = next_node.public_identity();
                let digest = epoch_announce_digest(
                    my_index,
                    next_epoch,
                    next_id.registration.base_view,
                    next_id.registration.upper_depth,
                    next_id.validator_id,
                    next_id.epoch_root,
                );
                let sig = kp.sign_deterministic(&digest).to_bytes();
                let payload = EpochAnnouncePayload {
                    validator_index: my_index,
                    epoch_index: next_epoch,
                    base_view: next_id.registration.base_view,
                    upper_depth: next_id.registration.upper_depth,
                    validator_id: next_id.validator_id,
                    epoch_root: next_id.epoch_root,
                    bonsai_sig: sig,
                };
                let _ = tx.send(DriverCmd::EpochAnnounceReady(
                    next_epoch, next_node, payload,
                ));
            });
        } else if now.saturating_sub(self.last_epoch_broadcast_ms) >= 400 {
            if let Some(ref payload) = self.next_epoch_announce {
                self.last_epoch_broadcast_ms = now;
                self.peer_pool
                    .broadcast(&ReplicatedWireMsg::EpochAnnounce(payload.clone()));
            }
        }
    }

    fn record_verified_epoch_announce(
        &mut self,
        payload: EpochAnnouncePayload,
        id: ValidatorIdentity,
    ) {
        let ep = payload.epoch_index;
        let idx = payload.validator_index;
        self.epoch_registrations
            .entry(ep)
            .or_default()
            .insert(idx, id.clone());
        self.hwm
            .epoch_registrations
            .entry(ep)
            .or_default()
            .insert(idx, SerializableValidatorId::from(&id));
        self.verified_epoch_announces.insert((ep, idx), payload);
    }

    fn handle_epoch_announce(&mut self, payload: EpochAnnouncePayload) {
        if payload.validator_index >= self.peers.len() || payload.epoch_index == 0 {
            return;
        }
        let expected_base = payload.epoch_index * self.views_per_epoch;
        if payload.base_view != expected_base || payload.upper_depth as usize != self.upper_depth {
            return;
        }
        if self
            .verified_epoch_announces
            .contains_key(&(payload.epoch_index, payload.validator_index))
        {
            return;
        }
        let pk = &self.bonsai_pks[payload.validator_index];
        if !verify_epoch_announce(&payload, pk) {
            tracing::warn!(
                validator = self.my_index,
                from = payload.validator_index,
                epoch = payload.epoch_index,
                "rejected EpochAnnounce with invalid 160-bit Bonsai signature"
            );
            return;
        }
        let id = ValidatorIdentity::from_public_parts(
            payload.validator_index,
            payload.validator_id,
            payload.epoch_root,
            payload.base_view,
            payload.upper_depth,
            1,
        );
        tracing::info!(
            validator = self.my_index,
            peer = payload.validator_index,
            epoch = payload.epoch_index,
            epoch_root = %hex::encode(payload.epoch_root),
            "verified peer Bonsai-signed EpochAnnounce"
        );
        self.record_verified_epoch_announce(payload, id);
        self.persist_hwm_fsync();
    }

    /// Atomically rotate `self.node` and `self.identities` when `self.view` enters epoch `e + 1`.
    fn maybe_rollover_epoch(&mut self) {
        let target_epoch = self.epoch_for_view(self.view);
        if target_epoch <= self.epoch_index {
            return;
        }
        let reg_power = self
            .epoch_registrations
            .get(&target_epoch)
            .map(|m| self.sum_voting_power(m.keys().copied()))
            .unwrap_or(0);
        let reg_count = self
            .epoch_registrations
            .get(&target_epoch)
            .map(|m| m.len())
            .unwrap_or(0);
        if reg_power < self.quorum_power() {
            // Wait until >= 2/3 stake weight has announced its Bonsai-signed epoch root!
            return;
        }
        let new_node = match self.next_epoch_node.take() {
            Some((ep, node)) if ep == target_epoch => node,
            _ => {
                let base_view = target_epoch * self.views_per_epoch;
                let node = SimplexValidatorNode::new(
                    self.my_index,
                    epoch_seed_for(&self.my_seed, target_epoch),
                    base_view,
                    self.upper_depth,
                );
                let id = node.public_identity();
                self.epoch_registrations
                    .entry(target_epoch)
                    .or_default()
                    .insert(self.my_index, id.clone());
                self.hwm
                    .epoch_registrations
                    .entry(target_epoch)
                    .or_default()
                    .insert(self.my_index, SerializableValidatorId::from(&id));
                node
            }
        };
        self.epoch_index = target_epoch;
        self.epoch_counter.store(target_epoch, Ordering::Relaxed);
        self.node = new_node;
        self.identities =
            build_epoch_identities_vec(self.peers.len(), target_epoch, &self.epoch_registrations);
        self.next_epoch_announce = None;
        tracing::info!(
            validator = self.my_index,
            new_epoch = target_epoch,
            view = self.view,
            registered_validators = reg_count,
            "rolled over Simplex EpochTree via Bonsai-signed registrations"
        );
    }

    fn record_fault(&mut self, ev: ConsensusFaultEvidence, broadcast: bool) {
        let key = ev.dedup_key();
        if !self.seen_fault_keys.insert(key) {
            return;
        }
        tracing::error!(
            validator = self.my_index,
            fault = ?ev,
            "EQUIVOCATION DETECTED: verified slashable Simplex consensus fault evidence"
        );
        if let Ok(mut g) = self.detected_faults.write() {
            g.push(ev.clone());
        }
        self.pending_block_faults.push(ev.clone());
        if broadcast {
            self.peer_pool
                .broadcast(&ReplicatedWireMsg::FaultEvidence(ev));
        }
    }

    fn request_sync_from_peers(&mut self) {
        let now = now_unix_ms();
        if now.saturating_sub(self.last_sync_request_ms) < 350 {
            return;
        }
        self.last_sync_request_ms = now;
        self.peer_pool.broadcast(&ReplicatedWireMsg::SyncRequest {
            from_height: self.height + 1,
            reply_index: self.my_index,
        });
    }

    fn handle_sync_request(&self, from_height: u64, reply_index: usize) {
        if reply_index >= self.peers.len() || reply_index == self.my_index {
            return;
        }
        let mut blocks = Vec::new();
        for h in from_height..from_height.saturating_add(MAX_SYNC_BATCH_BLOCKS as u64) {
            if let Some(blk) = self.block_archive.get(&h) {
                blocks.push(blk.clone());
            } else if let Some(ref bdir) = self.blocks_dir {
                let p = bdir.join(format!("{h:012}.postcard"));
                if let Ok(raw) = std::fs::read(&p) {
                    if let Ok(blk) = postcard::from_bytes::<ArchivedReplicatedBlock>(&raw) {
                        blocks.push(blk);
                        continue;
                    }
                }
                break;
            } else {
                break;
            }
        }
        let epoch_announces: Vec<EpochAnnouncePayload> =
            self.verified_epoch_announces.values().cloned().collect();
        let nullify_certs: Vec<(u64, Vec<(usize, Vec<u8>)>)> = self
            .nullify_certs
            .iter()
            .map(|(&v, cert)| (v, cert.clone()))
            .collect();
        if blocks.is_empty() && self.view <= from_height && nullify_certs.is_empty() {
            return;
        }
        self.peer_pool.send_to(
            reply_index,
            &ReplicatedWireMsg::SyncResponse {
                blocks,
                epoch_announces,
                nullify_certs,
                peer_height: self.height,
                peer_view: self.view,
            },
        );
    }

    fn handle_sync_response(
        &mut self,
        blocks: Vec<ArchivedReplicatedBlock>,
        epoch_announces: Vec<EpochAnnouncePayload>,
        nullify_certs: Vec<(u64, Vec<(usize, Vec<u8>)>)>,
        peer_height: u64,
        peer_view: u64,
    ) {
        if peer_view > self.highest_peer_view {
            self.highest_peer_view = peer_view;
        }
        // 1. Verify and ingest any Bonsai-signed epoch registrations first so blocks from
        //    later epochs verify cleanly!
        for ann in epoch_announces {
            self.handle_epoch_announce(ann);
        }

        // 2. Store any verified nullify quorum certs (used after synced blocks catch up).
        for (v, cert) in nullify_certs {
            if v >= self.view && self.verify_nullify_cert(v, &cert) {
                self.nullify_certs.entry(v).or_insert(cert);
            }
        }

        // 3. Enqueue sequential blocks strictly above our current height.
        let mut max_queued = self
            .sync_queue
            .back()
            .map(|b| b.header.height)
            .unwrap_or(self.height);
        for blk in blocks {
            if blk.header.height == max_queued + 1 {
                max_queued = blk.header.height;
                self.sync_queue.push_back(blk);
            }
        }
        self.drain_sync_queue();

        // Keep pulling sync batches rapidly when behind peers (no 350ms stall during catch-up).
        if self.height < peer_height && self.sync_queue.is_empty() && self.pending_commit.is_none()
        {
            self.last_sync_request_ms = 0;
            self.request_sync_from_peers();
        }
        // Also immediately re-sync if our view is still behind peer_view after applying blocks.
        if self.view < peer_view && self.sync_queue.is_empty() && self.pending_commit.is_none() {
            self.last_sync_request_ms = 0;
            self.request_sync_from_peers();
        }
    }

    fn verify_nullify_cert(&self, view: u64, cert: &[(usize, Vec<u8>)]) -> bool {
        let mut valid_signers = HashSet::new();
        for (idx, vbytes) in cert {
            let Some(id) = self.identity_for_view(view, *idx) else {
                continue;
            };
            let Some(vote) = NullifyVote::from_bytes(vbytes, id.registration.path_len()) else {
                continue;
            };
            if verify_nullify(&id.registration, view, &vote) {
                valid_signers.insert(*idx);
            }
        }
        self.sum_voting_power(valid_signers) >= self.quorum_power()
    }

    fn verify_archived_block(&self, blk: &ArchivedReplicatedBlock) -> Option<(Hash32, ZodaShard)> {
        if blk.header.height != self.height + 1 {
            return None;
        }
        if blk.header.parent_hash != self.last_header_digest {
            return None;
        }
        if blk.header.app_state_root != self.last_app_hash {
            return None;
        }
        if (blk.v1_txs.len() + blk.pq_txs.len()) as u32 != blk.header.tx_count {
            return None;
        }
        let da_payload = postcard::to_allocvec(&(&blk.v1_txs, &blk.pq_txs)).ok()?;
        if da_payload.len() as u64 != blk.header.da_payload_bytes {
            return None;
        }
        let da = encode_block_da(&da_payload, self.zoda_cfg).ok()?;
        if da.zoda_root != blk.header.zoda_root {
            return None;
        }
        let digest = blk.header.digest();
        let view = blk.header.view;

        // Verify >= 2f+1 distinct valid PQ NotarizeVotes.
        let mut n_signers = HashSet::new();
        for (idx, vbytes) in &blk.notarize_votes {
            let Some(id) = self.identity_for_view(view, *idx) else {
                continue;
            };
            let Some(vote) = NotarizeVote::from_bytes(vbytes, id.registration.path_len()) else {
                continue;
            };
            if verify_notarize_batch(view, &digest, &[(&id.registration, &vote)]) {
                n_signers.insert(*idx);
            }
        }
        if self.sum_voting_power(n_signers) < self.quorum_power() {
            return None;
        }

        // Verify >= 2/3 stake weight of distinct valid PQ FinalizeFastVotes.
        let mut f_signers = HashSet::new();
        for (idx, vbytes) in &blk.finalize_votes {
            let Some(id) = self.identity_for_view(view, *idx) else {
                continue;
            };
            let Some(vote) = FinalizeFastVote::from_bytes(vbytes, id.registration.path_len()) else {
                continue;
            };
            if verify_finalize_fast(&id.registration, view, &vote) {
                f_signers.insert(*idx);
            }
        }
        if self.sum_voting_power(f_signers) < self.quorum_power() {
            return None;
        }

        Some((digest, da.shards[self.my_index].clone()))
    }

    fn drain_sync_queue(&mut self) {
        if self.pending_commit.is_some() {
            return;
        }
        while let Some(front) = self.sync_queue.front() {
            if front.header.height <= self.height {
                self.sync_queue.pop_front();
                continue;
            }
            if front.header.height > self.height + 1 {
                return;
            }
            let Some(blk) = self.sync_queue.pop_front() else {
                return;
            };
            let Some((digest, my_shard)) = self.verify_archived_block(&blk) else {
                tracing::warn!(
                    validator = self.my_index,
                    height = blk.header.height,
                    view = blk.header.view,
                    "rejected invalid synced block (quorum cert, ZODA root, or app_state_root failed)"
                );
                return;
            };
            // Advance skipped views between self.view and blk.header.view into nullified_slots.
            if blk.header.view > self.view {
                self.nullified_slots = self
                    .nullified_slots
                    .saturating_add(blk.header.view - self.view);
                self.nullified_counter
                    .store(self.nullified_slots, Ordering::Relaxed);
            }
            let notarize_bytes: usize = blk.notarize_votes.iter().map(|(_, b)| b.len()).sum();
            let finalize_bytes: usize = blk.finalize_votes.iter().map(|(_, b)| b.len()).sum();
            let (ack_tx, ack_rx) = oneshot::channel();
            let finalized = ReplicatedFinalizedBlock {
                height: blk.header.height,
                view: blk.header.view,
                slot_time_ms: blk.slot_time_ms,
                prev_app_hash: blk.header.app_state_root,
                header_digest: digest,
                zoda_root: blk.header.zoda_root,
                notarize_bytes,
                finalize_bytes,
                nullified_slots: self.nullified_slots,
                epoch_index: self.epoch_for_view(blk.header.view),
                v1_txs: blk.v1_txs.clone(),
                pq_txs: blk.pq_txs.clone(),
                my_shard,
                faults: blk.faults.clone(),
                commit_ack: ack_tx,
            };
            if self.block_tx.try_send(finalized).is_ok() {
                tracing::info!(
                    validator = self.my_index,
                    height = blk.header.height,
                    view = blk.header.view,
                    "verified and applying synced Simplex block via BlockSync"
                );
                self.pending_commit = Some(PendingCommitState {
                    height: blk.header.height,
                    view: blk.header.view,
                    header_digest: digest,
                    slot_time_ms: blk.slot_time_ms,
                    archived: blk,
                    ack_rx,
                });
            }
            return;
        }
        // Apply any verified trailing nullify quorum certs once caught up on blocks.
        let mut advanced_view = false;
        while let Some(cert) = self.nullify_certs.get(&self.view).cloned() {
            if self.verify_nullify_cert(self.view, &cert) {
                self.nullified_slots += 1;
                self.nullified_counter
                    .store(self.nullified_slots, Ordering::Relaxed);
                self.view += 1;
                self.view_entered_at_ms = now_unix_ms();
                advanced_view = true;
                self.maybe_rollover_epoch();
            } else {
                break;
            }
        }
        if advanced_view {
            self.replay_buffered_proposal_for_current_view();
        }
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
                if header.view > self.highest_peer_view {
                    self.highest_peer_view = header.view;
                }
                if header.height > self.height + 1 {
                    self.request_sync_from_peers();
                    return;
                }
                if header.view > self.view
                    || (self.pending_commit.is_some() && header.view >= self.view)
                {
                    if header.view <= self.view.saturating_add(4)
                        && header.height <= self.height.saturating_add(2)
                    {
                        self.buffered_proposals
                            .entry(header.view)
                            .or_insert((header, slot_time_ms, v1_txs, pq_txs, shard));
                    } else {
                        self.request_sync_from_peers();
                    }
                    return;
                }
                self.handle_propose(header, slot_time_ms, v1_txs, pq_txs, shard);
            }
            ReplicatedWireMsg::Notarize {
                view,
                validator_index,
                header_digest,
                vote_bytes,
            } => {
                if view > self.highest_peer_view {
                    self.highest_peer_view = view;
                }
                if view > self.view.saturating_add(1) {
                    self.request_sync_from_peers();
                }
                self.handle_notarize(view, validator_index, header_digest, vote_bytes);
            }
            ReplicatedWireMsg::Finalize {
                view,
                validator_index,
                header_digest,
                vote_bytes,
            } => {
                if view > self.highest_peer_view {
                    self.highest_peer_view = view;
                }
                if view > self.view.saturating_add(1) {
                    self.request_sync_from_peers();
                }
                self.handle_finalize(view, validator_index, header_digest, vote_bytes);
            }
            ReplicatedWireMsg::Nullify {
                view,
                validator_index,
                vote_bytes,
            } => {
                if view > self.highest_peer_view {
                    self.highest_peer_view = view;
                }
                if view > self.view.saturating_add(1) {
                    self.request_sync_from_peers();
                }
                self.handle_nullify(view, validator_index, vote_bytes);
            }
            ReplicatedWireMsg::EpochAnnounce(payload) => {
                self.handle_epoch_announce(payload);
            }
            ReplicatedWireMsg::SyncRequest {
                from_height,
                reply_index,
            } => {
                self.handle_sync_request(from_height, reply_index);
            }
            ReplicatedWireMsg::SyncResponse {
                blocks,
                epoch_announces,
                nullify_certs,
                peer_height,
                peer_view,
            } => {
                self.handle_sync_response(
                    blocks,
                    epoch_announces,
                    nullify_certs,
                    peer_height,
                    peer_view,
                );
            }
            ReplicatedWireMsg::FaultEvidence(ev) => {
                let (view, vidx, _) = ev.dedup_key();
                if let Some(id) = self.identity_for_view(view, vidx) {
                    if verify_consensus_fault(&ev, &id) {
                        self.record_fault(ev, false);
                    }
                }
            }
        }
    }

    fn on_clock_tick(&mut self) {
        if self.pending_commit.is_some() || !self.sync_queue.is_empty() {
            return;
        }
        // Check Bonsai-signed epoch rollover preparation & boundary swap.
        self.maybe_prepare_and_broadcast_next_epoch();
        self.maybe_rollover_epoch();

        // Guard against signing past our currently loaded EpochTree capacity (if rollover hasn't reached quorum yet).
        let epoch_end = self
            .node
            .epoch_tree()
            .epoch_base_view
            .saturating_add(self.views_per_epoch);
        if self.view >= epoch_end {
            return;
        }

        let now = now_unix_ms();
        let slot_open = self.slot_open_ms(self.view);

        // If peers are already at a strictly higher view (or we just restarted from disk and
        // are inside our initial 1-slot sync grace window), fast-sync via BlockSync instead of
        // casting spurious NullifyVotes for historical views!
        if self.highest_peer_view > self.view || now < self.sync_grace_until_ms {
            self.view_entered_at_ms = now;
            self.request_sync_from_peers();
            return;
        }

        // 1. Slot leader proposes a replicated v1+v2 block at `slot_open_ms(view)`.
        if self.current_leader() == self.my_index
            && !self.proposed_views.contains_key(&self.view)
            && !self.nullified_views.contains_key(&self.view)
            && now >= slot_open
        {
            self.lead_proposal(slot_open);
            return;
        }

        // 2. Offline / stalled leader detection -> broadcast stateless PQ NullifyVote(view)!
        //    In Simplex BFT, casting Nullify(v) after Notarize(v) (as long as we have NOT cast
        //    Finalize(v)) is 100% legal and REQUIRED to avoid 2-vs-2 split-view deadlocks!
        //    Anchor the deadline to `slot_open.max(view_entered_at_ms)` so validators restarting
        //    after an upgrade halt still grant each view its full `nullify_timeout_ms` window.
        let nullify_deadline = slot_open
            .max(self.view_entered_at_ms)
            .saturating_add(self.nullify_timeout_ms);
        if !self.finalized_views.contains_key(&self.view)
            && !self.nullified_views.contains_key(&self.view)
            && now >= nullify_deadline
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
        let max_pq_txs = effective_max_block_pq_txs();
        let max_pq_bytes = effective_max_block_pq_bytes();
        let mut pq_txs: Vec<Vec<u8>> = Vec::with_capacity(self.pq_mempool.len().min(max_pq_txs));
        let mut pq_bytes = 0usize;
        for (_, b) in &self.pq_mempool {
            if pq_txs.len() >= max_pq_txs {
                break;
            }
            if !pq_txs.is_empty() && pq_bytes.saturating_add(b.len()) > max_pq_bytes {
                break;
            }
            if b.len() > max_pq_bytes {
                continue;
            }
            pq_bytes = pq_bytes.saturating_add(b.len());
            pq_txs.push(b.clone());
        }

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

        for i in 0..self.peers.len() {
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
            self.peer_pool.send_to(i, &msg);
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
        if self.pending_commit.is_some() || !self.sync_queue.is_empty() {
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

        let header_digest = header.digest();
        // Persistent anti-equivocation HWM check BEFORE signing NotarizeVote!
        if let Some(&prev_digest) = self.hwm.signed_notarizes.get(&header.view) {
            if prev_digest != header_digest {
                tracing::error!(
                    validator = self.my_index,
                    view = header.view,
                    "ANTI-EQUIVOCATION HWM GUARD: refusing to sign second distinct NotarizeVote for view"
                );
                return;
            }
        }
        self.hwm.signed_notarizes.insert(header.view, header_digest);
        self.persist_hwm_fsync();

        let vote = match self.node.verify_da_and_notarize(&header, &shard) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(validator = self.my_index, "notarize failed: {e}");
                return;
            }
        };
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

        self.peer_pool.broadcast(&ReplicatedWireMsg::Notarize {
            view: header.view,
            validator_index: self.my_index,
            header_digest,
            vote_bytes,
        });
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
        if view < self.view.saturating_sub(4) || view > max_view || validator_index >= self.peers.len()
        {
            return;
        }
        let Some(id) = self.identity_for_view(view, validator_index) else {
            return;
        };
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

        // Equivocation detection: check if `validator_index` already notarized a DIFFERENT digest in `view`!
        if let Some((prev_digest, prev_vote)) = self
            .notarizes
            .get(&view)
            .and_then(|m| m.get(&validator_index))
        {
            if *prev_digest != header_digest {
                let ev = ConsensusFaultEvidence::DoubleNotarize {
                    view,
                    validator_index,
                    digest_a: *prev_digest,
                    vote_a: prev_vote.to_bytes(),
                    digest_b: header_digest,
                    vote_b: vote_bytes,
                };
                self.record_fault(ev, true);
                return;
            }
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
        if view < self.view.saturating_sub(4) || view > max_view || validator_index >= self.peers.len()
        {
            return;
        }
        let Some(id) = self.identity_for_view(view, validator_index) else {
            return;
        };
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

        // Equivocation detection: check if `validator_index` ALSO cast a valid NullifyVote in `view`!
        if let Some(prev_nullify) = self
            .nullifies
            .get(&view)
            .and_then(|m| m.get(&validator_index))
        {
            let ev = ConsensusFaultEvidence::NullifyAndFinalize {
                view,
                validator_index,
                header_digest,
                nullify_vote: prev_nullify.to_bytes(),
                finalize_vote: vote_bytes.clone(),
            };
            self.record_fault(ev, true);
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
        // Persistent anti-equivocation HWM guard: NEVER sign Nullify after signing Finalize for `view`!
        if self.hwm.signed_finalizes.contains_key(&view) {
            tracing::error!(
                validator = self.my_index,
                view,
                "ANTI-EQUIVOCATION HWM GUARD: refusing to sign NullifyVote after FinalizeFastVote"
            );
            return;
        }
        self.hwm.signed_nullifies.insert(view, true);
        self.persist_hwm_fsync();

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
        self.peer_pool.broadcast(&ReplicatedWireMsg::Nullify {
            view,
            validator_index: self.my_index,
            vote_bytes,
        });
        self.try_advance_nullify(view);
    }

    fn handle_nullify(&mut self, view: u64, validator_index: usize, vote_bytes: Vec<u8>) {
        let max_view = self.view.saturating_add(VIEWS_PER_SUBTREE as u64);
        if view < self.view.saturating_sub(4) || view > max_view || validator_index >= self.peers.len()
        {
            return;
        }
        let Some(id) = self.identity_for_view(view, validator_index) else {
            return;
        };
        let Some(vote) = NullifyVote::from_bytes(&vote_bytes, id.registration.path_len()) else {
            return;
        };
        if !verify_nullify(&id.registration, view, &vote) {
            return;
        }

        // Equivocation detection: check if `validator_index` ALSO cast a valid FinalizeFastVote in `view`!
        if let Some((fdigest, prev_fin)) = self
            .finalizes
            .get(&view)
            .and_then(|m| m.get(&validator_index))
        {
            let ev = ConsensusFaultEvidence::NullifyAndFinalize {
                view,
                validator_index,
                header_digest: *fdigest,
                nullify_vote: vote_bytes.clone(),
                finalize_vote: prev_fin.to_bytes(),
            };
            self.record_fault(ev, true);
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
        let nullify_power = self
            .nullifies
            .get(&view)
            .map(|m| self.sum_voting_power(m.keys().copied()))
            .unwrap_or(0);
        if nullify_power >= self.quorum_power() {
            // Archive the verified Nullify quorum cert so catching-up peers can verify view advance.
            if let Some(m) = self.nullifies.get(&view) {
                let cert: Vec<(usize, Vec<u8>)> =
                    m.iter().map(|(&idx, v)| (idx, v.to_bytes())).collect();
                self.nullify_certs.insert(view, cert);
                if self.nullify_certs.len() > 128 {
                    if let Some(&oldest) = self.nullify_certs.keys().next() {
                        self.nullify_certs.remove(&oldest);
                    }
                }
            }
            self.nullified_slots += 1;
            self.nullified_counter
                .store(self.nullified_slots, Ordering::Relaxed);
            self.hwm.nullified_slots = self.nullified_slots;
            self.view = view + 1;
            self.view_entered_at_ms = now_unix_ms();
            self.maybe_rollover_epoch();
            self.hwm.epoch_index = self.epoch_index;
            self.persist_hwm_fsync();
            self.prune_old_views(view);
            tracing::warn!(
                validator = self.my_index,
                nullified_view = view,
                new_view = self.view,
                new_leader = self.current_leader(),
                "Simplex BFT Nullify quorum (2f+1) reached -> skipped offline leader"
            );
            // Replay any early proposal that arrived for our new view while Nullify was in flight!
            self.replay_buffered_proposal_for_current_view();
            // If we are the new slot leader and the slot is already open, propose immediately!
            let now = now_unix_ms();
            let slot_open = self.slot_open_ms(self.view);
            if self.current_leader() == self.my_index && now >= slot_open {
                let epoch_end = self
                    .node
                    .epoch_tree()
                    .epoch_base_view
                    .saturating_add(self.views_per_epoch);
                if self.view < epoch_end {
                    self.lead_proposal(slot_open);
                }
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

        let notarize_power = self
            .notarizes
            .get(&view)
            .map(|m| {
                self.sum_voting_power(
                    m.iter()
                        .filter(|(_, (d, _))| *d == digest)
                        .map(|(&idx, _)| idx),
                )
            })
            .unwrap_or(0);

        if notarize_power >= self.quorum_power()
            && !self.finalized_views.contains_key(&view)
            && !self.nullified_views.contains_key(&view)
        {
            // Persistent anti-equivocation HWM guard BEFORE signing FinalizeFastVote!
            if self.hwm.signed_nullifies.contains_key(&view) {
                tracing::error!(
                    validator = self.my_index,
                    view,
                    "ANTI-EQUIVOCATION HWM GUARD: refusing to sign FinalizeFastVote after NullifyVote"
                );
                return;
            }
            self.hwm.signed_finalizes.insert(view, digest);
            self.persist_hwm_fsync();

            let (fvote, _) = self.node.sign_finalize_fast(&header);
            let vote_bytes = fvote.to_bytes();
            self.finalized_views.insert(view, true);
            self.finalizes
                .entry(view)
                .or_default()
                .insert(self.my_index, (digest, fvote));
            self.peer_pool.broadcast(&ReplicatedWireMsg::Finalize {
                view,
                validator_index: self.my_index,
                header_digest: digest,
                vote_bytes,
            });
        }

        let finalize_power = self
            .finalizes
            .get(&view)
            .map(|m| {
                self.sum_voting_power(
                    m.iter()
                        .filter(|(_, (d, _))| *d == digest)
                        .map(|(&idx, _)| idx),
                )
            })
            .unwrap_or(0);

        if finalize_power >= self.quorum_power() {
            let Some(committed) = self.proposals.remove(&view) else {
                return;
            };
            let notarize_votes: Vec<(usize, Vec<u8>)> = self
                .notarizes
                .get(&view)
                .map(|m| {
                    m.iter()
                        .filter(|(_, (d, _))| *d == digest)
                        .map(|(&idx, (_, v))| (idx, v.to_bytes()))
                        .collect()
                })
                .unwrap_or_default();
            let finalize_votes: Vec<(usize, Vec<u8>)> = self
                .finalizes
                .get(&view)
                .map(|m| {
                    m.iter()
                        .filter(|(_, (d, _))| *d == digest)
                        .map(|(&idx, (_, v))| (idx, v.to_bytes()))
                        .collect()
                })
                .unwrap_or_default();
            let notarize_bytes: usize = notarize_votes.iter().map(|(_, b)| b.len()).sum();
            let finalize_bytes: usize = finalize_votes.iter().map(|(_, b)| b.len()).sum();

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

            let faults = std::mem::take(&mut self.pending_block_faults);
            let archived = ArchivedReplicatedBlock {
                header: committed.header.clone(),
                slot_time_ms: committed.slot_time_ms,
                v1_txs: committed.v1_txs.clone(),
                pq_txs: committed.pq_txs.clone(),
                notarize_votes,
                finalize_votes,
                faults: faults.clone(),
            };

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
                epoch_index: self.epoch_index,
                v1_txs: committed.v1_txs,
                pq_txs: committed.pq_txs,
                my_shard: committed.my_shard,
                faults,
                commit_ack: ack_tx,
            };
            if self.block_tx.try_send(block).is_ok() {
                self.pending_commit = Some(PendingCommitState {
                    height: committed.header.height,
                    view,
                    header_digest: digest,
                    slot_time_ms: committed.slot_time_ms,
                    archived,
                    ack_rx,
                });
            }
        }
    }

    fn prune_old_views(&mut self, committed_view: u64) {
        let keep_since = committed_view.saturating_sub(4);
        self.proposals.retain(|&v, _| v > committed_view);
        self.buffered_proposals.retain(|&v, _| v > committed_view);
        self.notarizes.retain(|&v, _| v >= keep_since);
        self.finalizes.retain(|&v, _| v >= keep_since);
        self.nullifies.retain(|&v, _| v >= keep_since);
        self.notarized_views.retain(|&v, _| v > committed_view);
        self.finalized_views.retain(|&v, _| v > committed_view);
        self.nullified_views.retain(|&v, _| v > committed_view);
        self.proposed_views.retain(|&v, _| v > committed_view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_4_isolated_validators(
        upper_depth: usize,
    ) -> (
        [Hash32; 4],
        Vec<ValidatorIdentity>,
        Vec<[u8; BONSAI_PK_BYTES]>,
    ) {
        let seeds: [Hash32; 4] = [[0x51u8; 32], [0x62u8; 32], [0x73u8; 32], [0x84u8; 32]];
        let public_ids: Vec<ValidatorIdentity> = seeds
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let id = SimplexValidatorNode::new(i, s, 0, upper_depth).public_identity();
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
        let bonsai_pks: Vec<[u8; BONSAI_PK_BYTES]> =
            seeds.iter().map(validator_bonsai_pk_from_seed).collect();
        (seeds, public_ids, bonsai_pks)
    }

    fn deterministic_next_root(prev: Hash32, height: u64, slot_time_ms: u64) -> Hash32 {
        let mut pre = Vec::with_capacity(48);
        pre.extend_from_slice(&prev);
        pre.extend_from_slice(&height.to_le_bytes());
        pre.extend_from_slice(&slot_time_ms.to_le_bytes());
        blake3_hash(b"next-v1-v2-jmt", &pre)
    }

    #[tokio::test]
    async fn test_4_node_replicated_v1_v2_finality_and_leader_nullify_failover() {
        let mut ports = Vec::new();
        for _ in 0..4 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }
        let (seeds, public_ids, bonsai_pks) = mk_4_isolated_validators(EPOCH_UPPER_DEPTH);

        // Spawn ONLY validators 1, 2, 3 (validator 0 — view 0 leader — is OFFLINE!).
        let genesis = now_unix_ms() + 700;
        let initial_root = blake3_hash(b"genesis-v1-v2-jmt", b"test-chain");
        let mut handles = Vec::new();
        let mut receivers = Vec::new();
        for i in 1..4 {
            let (h, rx) = spawn_replicated_simplex_driver(ReplicatedP2pConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 2,
                slot_ms: 450,
                genesis_unix_ms: genesis,
                nullify_timeout_ms: 300,
                validator_seed: Some(seeds[i]),
                validator_identities: Some(public_ids.clone()),
                validator_bonsai_pks: Some(bonsai_pks.clone()),
                epoch_upper_depth: Some(EPOCH_UPPER_DEPTH),
                data_dir: None,
                mainnet_mode: true,
                initial_height: 0,
                initial_app_hash: initial_root,
            })
            .await
            .expect("spawn replicated validator");
            handles.push(h);
            receivers.push(rx);
        }

        handles[0].gossip_v1_tx(b"penumbra-v1-dex-swap-tx".to_vec());
        handles[2].gossip_pq_tx(b"penumbra-v2-ligerito-pq-tx".to_vec());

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
            let new_root = deterministic_next_root(blk.prev_app_hash, blk.height, blk.slot_time_ms);
            committed_hashes.push((blk.header_digest, new_root));
            let _ = blk.commit_ack.send(new_root);
        }
        assert_eq!(committed_hashes[0], committed_hashes[1]);
        assert_eq!(committed_hashes[1], committed_hashes[2]);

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
        for h in handles {
            h.shutdown();
        }
    }

    #[tokio::test]
    async fn test_crash_restart_hwm_and_block_sync_catchup() {
        let mut ports = Vec::new();
        for _ in 0..4 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }
        let base_dir = std::env::temp_dir().join(format!("simplex-sync-test-{}", now_unix_ms()));
        let (seeds, public_ids, bonsai_pks) = mk_4_isolated_validators(EPOCH_UPPER_DEPTH);
        let genesis = now_unix_ms() + 600;
        let initial_root = blake3_hash(b"genesis-sync-test", b"v1");

        let mut handles = Vec::new();
        let mut rxs = Vec::new();
        for i in 0..4 {
            let (h, rx) = spawn_replicated_simplex_driver(ReplicatedP2pConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 2,
                slot_ms: 150,
                genesis_unix_ms: genesis,
                nullify_timeout_ms: 350,
                validator_seed: Some(seeds[i]),
                validator_identities: Some(public_ids.clone()),
                validator_bonsai_pks: Some(bonsai_pks.clone()),
                epoch_upper_depth: Some(EPOCH_UPPER_DEPTH),
                data_dir: Some(base_dir.join(format!("val-{i}"))),
                mainnet_mode: true,
                initial_height: 0,
                initial_app_hash: initial_root,
            })
            .await
            .expect("spawn");
            handles.push(h);
            rxs.push(rx);
        }

        // Drive all 4 validators through height 2.
        let mut val0_root = initial_root;
        for target_h in 1..=2u64 {
            for (i, rx) in rxs.iter_mut().enumerate() {
                let blk = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("pre-crash block")
                    .expect("open");
                assert_eq!(blk.height, target_h);
                let nr = deterministic_next_root(blk.prev_app_hash, blk.height, blk.slot_time_ms);
                if i == 0 {
                    val0_root = nr;
                }
                let _ = blk.commit_ack.send(nr);
            }
        }
        // Give HWM fsync 50ms then CRASH validator 0!
        tokio::time::sleep(Duration::from_millis(80)).await;
        handles[0].shutdown();
        drop(rxs.remove(0));
        handles.remove(0);

        // Surviving 3 validators (1, 2, 3) keep finalizing through height 5 while node 0 is DEAD!
        let mut survivor_root = val0_root;
        for target_h in 3..=5u64 {
            for rx in rxs.iter_mut() {
                let blk = tokio::time::timeout(Duration::from_secs(6), rx.recv())
                    .await
                    .expect("survivor block")
                    .expect("open");
                assert_eq!(blk.height, target_h);
                let nr = deterministic_next_root(blk.prev_app_hash, blk.height, blk.slot_time_ms);
                survivor_root = nr;
                let _ = blk.commit_ack.send(nr);
            }
        }

        // Verify persisted HWM file exists for validator 0!
        assert!(base_dir.join("val-0/replicated_hwm.postcard").exists());

        // RESTART validator 0 from its persisted HWM + height 2 app_hash!
        // Background-drive survivors while node 0 catches up via BlockSync to height >= 5!
        let (h0_new, mut rx0_new) = spawn_replicated_simplex_driver(ReplicatedP2pConfig {
            validator_index: 0,
            p2p_bind: ports[0],
            peers: ports.clone(),
            zoda_k: 2,
            slot_ms: 150,
            genesis_unix_ms: genesis,
            nullify_timeout_ms: 350,
            validator_seed: Some(seeds[0]),
            validator_identities: Some(public_ids.clone()),
            validator_bonsai_pks: Some(bonsai_pks.clone()),
            epoch_upper_depth: Some(EPOCH_UPPER_DEPTH),
            data_dir: Some(base_dir.join("val-0")),
            mainnet_mode: true,
            initial_height: 2,
            initial_app_hash: val0_root,
        })
        .await
        .expect("restart val 0");

        let mut caught_up_root = val0_root;
        for expected_h in 3..=5u64 {
            let blk = tokio::time::timeout(Duration::from_secs(8), rx0_new.recv())
                .await
                .expect("val0 sync catchup timeout")
                .expect("open");
            assert_eq!(blk.height, expected_h);
            let nr = deterministic_next_root(blk.prev_app_hash, blk.height, blk.slot_time_ms);
            caught_up_root = nr;
            let _ = blk.commit_ack.send(nr);
        }
        assert_eq!(
            caught_up_root, survivor_root,
            "restarted validator 0 must match surviving quorum app_hash bit-for-bit after BlockSync"
        );

        h0_new.shutdown();
        for h in handles {
            h.shutdown();
        }
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[tokio::test]
    async fn test_bonsai_signed_epoch_tree_rollover_past_boundary() {
        // Use `upper_depth = 0` (`32` views per epoch) with fast 100ms slots so 4 isolated
        // validators cross from epoch 0 (views 0..31) into epoch 1 (view >= 32) via real
        // uniform 160-bit Bonsai-signed `EpochAnnounce` messages!
        let mut ports = Vec::new();
        for _ in 0..4 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }
        let (seeds, public_ids, bonsai_pks) = mk_4_isolated_validators(0);
        let genesis = now_unix_ms() + 700;
        let initial_root = blake3_hash(b"genesis-epoch-rollover", b"v1");

        let mut handles = Vec::new();
        let mut rxs = Vec::new();
        for i in 0..4 {
            let (h, rx) = spawn_replicated_simplex_driver(ReplicatedP2pConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 2,
                slot_ms: 150,
                genesis_unix_ms: genesis,
                nullify_timeout_ms: 400,
                validator_seed: Some(seeds[i]),
                validator_identities: Some(public_ids.clone()),
                validator_bonsai_pks: Some(bonsai_pks.clone()),
                epoch_upper_depth: Some(0), // 32 views per epoch
                data_dir: None,
                mainnet_mode: true,
                initial_height: 0,
                initial_app_hash: initial_root,
            })
            .await
            .expect("spawn");
            handles.push(h);
            rxs.push(rx);
        }

        // Drive 34 blocks (crossing view 31 -> view 32 = Epoch 1!)
        let mut saw_epoch_1 = false;
        for expected_h in 1..=34u64 {
            let mut roots = Vec::new();
            for rx in rxs.iter_mut() {
                let blk = tokio::time::timeout(Duration::from_secs(6), rx.recv())
                    .await
                    .expect("rollover block timeout")
                    .expect("open");
                assert_eq!(blk.height, expected_h);
                if blk.epoch_index >= 1 {
                    saw_epoch_1 = true;
                }
                let nr = deterministic_next_root(blk.prev_app_hash, blk.height, blk.slot_time_ms);
                roots.push(nr);
                let _ = blk.commit_ack.send(nr);
            }
            assert_eq!(roots[0], roots[1]);
            assert_eq!(roots[1], roots[2]);
            assert_eq!(roots[2], roots[3]);
        }
        assert!(
            saw_epoch_1,
            "cluster must seamlessly roll over to epoch 1 via Bonsai-signed EpochAnnounce"
        );
        for h in handles {
            assert_eq!(h.current_epoch(), 1);
            h.shutdown();
        }
    }

    #[test]
    fn test_equivocation_double_notarize_and_nullify_finalize_fault_verification() {
        let mut byz = SimplexValidatorNode::new(2, [0x77u8; 32], 0, EPOCH_UPPER_DEPTH);
        let id = byz.public_identity();
        let view = 5u64;

        // 1. DoubleNotarize: validator signs two distinct block digests in the same view.
        let digest_a = blake3_hash(b"block-a", b"v5");
        let digest_b = blake3_hash(b"block-b", b"v5");
        let va = byz.sign_notarize_digest(view, &digest_a).to_bytes();
        let vb = byz.sign_notarize_digest(view, &digest_b).to_bytes();
        let fault_dn = ConsensusFaultEvidence::DoubleNotarize {
            view,
            validator_index: 2,
            digest_a,
            vote_a: va.clone(),
            digest_b,
            vote_b: vb,
        };
        assert!(verify_consensus_fault(&fault_dn, &id));

        // Non-equivocation (same digest twice) MUST be rejected!
        let fake_dn = ConsensusFaultEvidence::DoubleNotarize {
            view,
            validator_index: 2,
            digest_a,
            vote_a: va.clone(),
            digest_b: digest_a,
            vote_b: va,
        };
        assert!(!verify_consensus_fault(&fake_dn, &id));

        // 2. NullifyAndFinalize: validator reveals BOTH Nullify and Finalize in the same view!
        let header = SimplexBlockHeader {
            height: 6,
            view,
            parent_hash: [1u8; 32],
            app_state_root: [2u8; 32],
            zoda_root: [3u8; 32],
            da_payload_bytes: 0,
            tx_count: 0,
        };
        let nvote = byz.sign_nullify(view).to_bytes();
        let (fvote, _) = byz.sign_finalize_fast(&header);
        let fault_nf = ConsensusFaultEvidence::NullifyAndFinalize {
            view,
            validator_index: 2,
            header_digest: header.digest(),
            nullify_vote: nvote,
            finalize_vote: fvote.to_bytes(),
        };
        assert!(verify_consensus_fault(&fault_nf, &id));
    }

    #[tokio::test]
    async fn test_stake_weighted_quorum_and_dynamic_power_update() {
        let mut ports = Vec::new();
        for _ in 0..4 {
            let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            ports.push(l.local_addr().expect("addr"));
            drop(l);
        }
        let (seeds, mut public_ids, bonsai_pks) = mk_4_isolated_validators(EPOCH_UPPER_DEPTH);
        // Set stake weights [50, 30, 10, 10] -> total 100, quorum 67.
        // Only {0, 1} (80 >= 67) have quorum; {1, 2, 3} (50 < 67) cannot finalize without 0!
        let weights = [50u64, 30, 10, 10];
        for (i, id) in public_ids.iter_mut().enumerate() {
            id.voting_power = weights[i];
        }
        let genesis = now_unix_ms() + 450;
        let initial_root = blake3_hash(b"genesis-stake-weighted", b"v1");

        // Spawn ONLY validators 0 and 1 (combined stake = 80 >= 67!) — must finalize!
        let mut handles = Vec::new();
        let mut rxs = Vec::new();
        for i in 0..2 {
            let (h, rx) = spawn_replicated_simplex_driver(ReplicatedP2pConfig {
                validator_index: i,
                p2p_bind: ports[i],
                peers: ports.clone(),
                zoda_k: 2,
                slot_ms: 150,
                genesis_unix_ms: genesis,
                nullify_timeout_ms: 300,
                validator_seed: Some(seeds[i]),
                validator_identities: Some(public_ids.clone()),
                validator_bonsai_pks: Some(bonsai_pks.clone()),
                epoch_upper_depth: Some(EPOCH_UPPER_DEPTH),
                data_dir: None,
                mainnet_mode: true,
                initial_height: 0,
                initial_app_hash: initial_root,
            })
            .await
            .expect("spawn");
            assert_eq!(h.voting_powers(), vec![50, 30, 10, 10]);
            handles.push(h);
            rxs.push(rx);
        }

        // Height 1 MUST finalize with just 2 validators holding 80% stake!
        for rx in &mut rxs {
            let blk = tokio::time::timeout(Duration::from_secs(6), rx.recv())
                .await
                .expect("80% stake pair must finalize")
                .expect("open");
            assert_eq!(blk.height, 1);
            let nr = deterministic_next_root(blk.prev_app_hash, blk.height, blk.slot_time_ms);
            let _ = blk.commit_ack.send(nr);
        }

        // Now dynamically update voting powers to [25, 25, 25, 25] -> {0, 1} now have only 50 < 67!
        for h in &handles {
            h.update_voting_powers(vec![(0, 25), (1, 25), (2, 25), (3, 25)]);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(handles[0].voting_powers(), vec![25, 25, 25, 25]);

        // With 50% stake (< 67%), height 2 must NOT finalize while validators 2 & 3 are offline!
        assert!(
            tokio::time::timeout(Duration::from_millis(700), rxs[0].recv())
                .await
                .is_err(),
            "50% stake must NOT finalize without >= 67% supermajority"
        );

        for h in handles {
            h.shutdown();
        }
    }
}
