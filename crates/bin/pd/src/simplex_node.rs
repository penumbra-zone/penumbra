//! Full Penumbra node (`penumbra_sdk_app::App` + full gRPC/gRPC-Web `:8080` + real `penumbra_sdk_dex`
//! + `penumbra-2` PQ shielded pool) driven directly by our 7-validator PQ Simplex BFT + ZODA DA
//! + 5-of-7 `frostito` custody engine — **ZERO Go CometBFT required**.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use crate::simplex_ibc::{SimplexSignedHeaderDto, SimplexTendermintBridge, ValidatorKeySpec};
use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use cnidarium::Storage;
use penumbra_consensus_simplex::{
    encode_block_da, reconstruct_and_verify, spawn_replicated_simplex_driver,
    verify_deposit_quorum_via_proxy, verify_finality_cert, BatchFillReceipt, BatchOrder,
    BitcoinNestedEscrowRoom, BitcoinTaprootCommittee, ChainTapeEvent, ChannelSnapshot,
    CharterMode, ConsensusFaultEvidence, CurveType, CustodyChain, CustodyEpochInfo,
    DepositAttestation, DepositQuorumCert, DerivativeKind, DisputeClaim, DisputeVerdictCert,
    EscrowProxyRegistry, EscrowProxyScope, EscrowSecurityBudget, EscrowSlashFault,
    FrostCustodySignature, GovernanceAction, LaunchedToken, OnChainRegistry,
    OnChainRegistrySnapshot, OwnershipTierProof, ReplicatedP2pConfig, SimplexBlockHeader,
    SimplexFinalityCert, SimplexValidatorNode, StakeWeightedAllocation, TieredSyndicateChat,
    effective_max_block_pq_bytes, effective_max_block_pq_txs,
    TokenLaunchParams, TokenLaunchpad, TokenProposal, ValidatorIdentity, ZcashFrostCommittee,
    ZcashNestedEscrowRoom, ZodaConfig, ZodaEncodedBlock, EPOCH_UPPER_DEPTH, RESERVED_TICKERS,
    SEAT_ALICE, SEAT_BOB, BuyListingReceipt, CreateListingParams, EncryptedListing,
    EncryptedMarketplace, EscrowFloatMetrics, EscrowGovernanceConfig, JurorProfile,
    LendingMarginEngine, LqtSnapshot, MarginSnapshot, MarketOrder, PerpSnapshot,
    PqLiquidityTournamentEngine, RegisterGuildParams, ShieldedPerpEngine, SubcourtInfo,
    SyndicateGuild, VendorProfile, swap_asset_to_quote, R1_FEE_BPS, R1_JURORS, R2_FEE_BPS,
    R2_JURORS, R3_FEE_BPS, R3_JURORS, SETTLEMENT_FEE_BPS,
};
#[cfg(feature = "poker-escrow")]
use penumbra_consensus_simplex::{
    commit_poker_initial_state, poker_pvm_program_id, prove_poker_pvm_escrow,
    verify_poker_pvm_escrow, PokerHandSpec, ZkVmPokerProof,
};
use penumbra_pq_pool::{
    asset_id_from_denom, blake3_hash, ExternalValueFlow, Hash32, PqNote, PqShieldedPool,
    PqSpendKey, PqTransaction, PqTransactionPlan, PqTxProver, SecurityProfile,
};
use penumbra_sdk_app::genesis::{AppState, Content as GenesisContent};
use penumbra_sdk_app::{app::App, SUBSTORE_PREFIXES};
use penumbra_sdk_asset::{asset::REGISTRY, Value as SdkValue};
use penumbra_sdk_dex::{
    lp::{position::Position, Reserves},
    DirectedTradingPair, TradingPair,
};
use penumbra_sdk_keys::Address as SdkAddress;
use penumbra_sdk_num::Amount;
use penumbra_sdk_proto::tendermint::p2p::DefaultNodeInfo;
use penumbra_sdk_proto::util::tendermint_proxy::v1::{
    tendermint_proxy_service_server::TendermintProxyService, AbciQueryRequest, AbciQueryResponse,
    BroadcastTxAsyncRequest, BroadcastTxAsyncResponse, BroadcastTxSyncRequest,
    BroadcastTxSyncResponse, GetBlockByHeightRequest, GetBlockByHeightResponse, GetStatusRequest,
    GetStatusResponse, GetTxRequest, GetTxResponse, SyncInfo,
};
use penumbra_sdk_sct::component::clock::EpochRead as _;
use rand_chacha::ChaCha20Rng;
use rand_core::{OsRng, SeedableRng};
use sha2::{Digest, Sha256};
use tendermint::{
    abci::types::CommitInfo,
    account,
    block::{header::Version, Header},
    v0_37::abci::request,
    Hash, Time,
};
use tokio::sync::{mpsc, oneshot};
use tower_http::cors::CorsLayer;

use crate::pq::{
    PqSignWithdrawalRequest, PqStatusResponse, PqSubmitTxRequest, PqSubmitTxResponse,
    PqWithdrawalDto,
};

const NOBLE_USDC_DENOM: &str = "transfer/channel-2/uusdc";

struct BlockRecord {
    height: u64,
    block_hash: [u8; 32],
    app_hash: [u8; 32],
    timestamp_ms: u64,
    txs: Vec<Vec<u8>>,
}

struct SharedProxyState {
    chain_id: String,
    latest_height: u64,
    blocks: BTreeMap<u64, BlockRecord>,
    tx_index: HashMap<[u8; 32], (u64, Vec<u8>)>,
}

/// In-process `TendermintProxyService` backed directly by our Simplex BFT engine (no CometBFT!).
#[derive(Clone)]
pub struct SimplexProxy {
    inner: Arc<RwLock<SharedProxyState>>,
    tx_submit: mpsc::UnboundedSender<(Vec<u8>, Option<oneshot::Sender<Result<(), String>>>)>,
}

#[tonic::async_trait]
impl TendermintProxyService for SimplexProxy {
    async fn get_tx(
        &self,
        req: tonic::Request<GetTxRequest>,
    ) -> std::result::Result<tonic::Response<GetTxResponse>, tonic::Status> {
        let hash = req.into_inner().hash;
        let arr: [u8; 32] = hash
            .as_slice()
            .try_into()
            .map_err(|_| tonic::Status::invalid_argument("tx hash must be 32 bytes"))?;
        let guard = self
            .inner
            .read()
            .map_err(|_| tonic::Status::internal("proxy lock poisoned"))?;
        let Some((height, tx_bytes)) = guard.tx_index.get(&arr) else {
            return Err(tonic::Status::not_found("transaction not found"));
        };
        Ok(tonic::Response::new(GetTxResponse {
            hash: arr.to_vec(),
            height: *height,
            index: 0,
            tx_result: None,
            tx: tx_bytes.clone(),
        }))
    }

    async fn broadcast_tx_async(
        &self,
        req: tonic::Request<BroadcastTxAsyncRequest>,
    ) -> std::result::Result<tonic::Response<BroadcastTxAsyncResponse>, tonic::Status> {
        let params = req.into_inner().params;
        let hash = Sha256::digest(&params).to_vec();
        self.tx_submit
            .send((params, None))
            .map_err(|_| tonic::Status::unavailable("simplex mempool closed"))?;
        Ok(tonic::Response::new(BroadcastTxAsyncResponse {
            code: 0,
            data: vec![],
            log: String::new(),
            hash,
        }))
    }

    async fn broadcast_tx_sync(
        &self,
        req: tonic::Request<BroadcastTxSyncRequest>,
    ) -> std::result::Result<tonic::Response<BroadcastTxSyncResponse>, tonic::Status> {
        let params = req.into_inner().params;
        let hash = Sha256::digest(&params).to_vec();
        let (tx, rx) = oneshot::channel();
        self.tx_submit
            .send((params, Some(tx)))
            .map_err(|_| tonic::Status::unavailable("simplex mempool closed"))?;
        match tokio::time::timeout(Duration::from_secs(15), rx).await {
            Ok(Ok(Ok(()))) => Ok(tonic::Response::new(BroadcastTxSyncResponse {
                code: 0,
                data: vec![],
                log: String::new(),
                hash,
            })),
            Ok(Ok(Err(e))) => Ok(tonic::Response::new(BroadcastTxSyncResponse {
                code: 1,
                data: vec![],
                log: e,
                hash,
            })),
            _ => Err(tonic::Status::deadline_exceeded(
                "timed out waiting for Simplex block inclusion",
            )),
        }
    }

    async fn get_status(
        &self,
        _req: tonic::Request<GetStatusRequest>,
    ) -> std::result::Result<tonic::Response<GetStatusResponse>, tonic::Status> {
        let guard = self
            .inner
            .read()
            .map_err(|_| tonic::Status::internal("proxy lock poisoned"))?;
        let (height, block_hash, app_hash, ts_ms) = guard
            .blocks
            .get(&guard.latest_height)
            .map(|b| (b.height, b.block_hash.to_vec(), b.app_hash.to_vec(), b.timestamp_ms))
            .unwrap_or((guard.latest_height, vec![0u8; 32], vec![0u8; 32], 0));
        let mut node_info = DefaultNodeInfo::default();
        node_info.network = guard.chain_id.clone();
        node_info.moniker = "pd-simplex-pq".to_string();

        Ok(tonic::Response::new(GetStatusResponse {
            node_info: Some(node_info),
            sync_info: Some(SyncInfo {
                latest_block_hash: block_hash,
                latest_app_hash: app_hash,
                latest_block_height: height,
                latest_block_time: Some(pbjson_types::Timestamp {
                    seconds: (ts_ms / 1000) as i64,
                    nanos: ((ts_ms % 1000) * 1_000_000) as i32,
                }),
                catching_up: false,
            }),
            validator_info: Some(Default::default()),
        }))
    }

    async fn abci_query(
        &self,
        _req: tonic::Request<AbciQueryRequest>,
    ) -> std::result::Result<tonic::Response<AbciQueryResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "abci_query not used by Simplex engine",
        ))
    }

    async fn get_block_by_height(
        &self,
        req: tonic::Request<GetBlockByHeightRequest>,
    ) -> std::result::Result<tonic::Response<GetBlockByHeightResponse>, tonic::Status> {
        let height = req.into_inner().height as u64;
        let guard = self
            .inner
            .read()
            .map_err(|_| tonic::Status::internal("proxy lock poisoned"))?;
        let Some(rec) = guard.blocks.get(&height) else {
            return Err(tonic::Status::not_found(format!(
                "block height {height} not found"
            )));
        };
        Ok(tonic::Response::new(GetBlockByHeightResponse {
            block_id: Some(penumbra_sdk_proto::tendermint::types::BlockId {
                hash: rec.block_hash.to_vec(),
                part_set_header: Some(penumbra_sdk_proto::tendermint::types::PartSetHeader {
                    total: 1,
                    hash: rec.block_hash.to_vec(),
                }),
            }),
            block: Some(penumbra_sdk_proto::tendermint::types::Block {
                header: Some(penumbra_sdk_proto::tendermint::types::Header {
                    chain_id: guard.chain_id.clone(),
                    height: rec.height as i64,
                    time: Some(pbjson_types::Timestamp {
                        seconds: (rec.timestamp_ms / 1000) as i64,
                        nanos: ((rec.timestamp_ms % 1000) * 1_000_000) as i32,
                    }),
                    app_hash: rec.app_hash.to_vec(),
                    ..Default::default()
                }),
                data: Some(penumbra_sdk_proto::tendermint::types::Data {
                    txs: rec.txs.clone(),
                }),
                evidence: None,
                last_commit: None,
            }),
        }))
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct EscrowValidatorDto {
    validator_index: usize,
    vault_id: String,
    voting_power: u64,
    shares: usize,
    consensus_key_generation: u64,
    nft_generation: u64,
    nft_asset_id: Option<String>,
    scope_bits: u8,
    operator_label: String,
    accrued_fees_zec: u64,
    accrued_fees_btc: u64,
    slash_count: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct EscrowRoomDto {
    room_id: String,
    chain: String,
    label: String,
    pot_amount: u64,
    escrow_fee_bps: u16,
    escrow_address_hex: String,
    inner_threshold: u32,
    inner_total_shares: u32,
    status: String,
    settlement_path: Option<String>,
    signature_hex: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct EscrowDepositReceipt {
    chain: String,
    l1_txid: String,
    amount: u64,
    recipient_pq_addr: String,
    attestation_digest: String,
    quorum_voting_power: u64,
    total_voting_power: u64,
    verified_via_proxy_nft: bool,
    timestamp_ms: u64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct EscrowWithdrawReceipt {
    chain: String,
    amount: u64,
    destination_l1_addr: String,
    threshold: u32,
    total_shares: u32,
    signing_validators: Vec<usize>,
    signature_hex: String,
    group_key_hex: String,
    verified: bool,
    timestamp_ms: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
struct SecurityBudgetDto {
    total_bonded_um: u64,
    um_price_usd: f64,
    bonded_um_usd: f64,
    slashable_67pct_usd: f64,
    max_escrow_tvl_usd: f64,
    gross_escrow_tvl_usd: f64,
    risk_weighted_tvl_usd: f64,
    utilization_pct: f64,
    collateral_ratio: Option<f64>,
    safety_ratio_x: f64,
    nested_room_weight_x: f64,
    pzec_mint_seq: u64,
    pbtc_mint_seq: u64,
    mintable_enabled: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
struct EscrowInfoResponse {
    zcash_escrow_pk: String,
    zcash_network: String,
    zcash_unified_address: String,
    zcash_ufvk: String,
    zcash_scanned_height: u32,
    zcash_tip_height: u32,
    zcash_scanner_connected: bool,
    bitcoin_p2tr_spk: String,
    zcash_quantum_recoverable: bool,
    zcash_qr_commitment: Option<String>,
    bitcoin_quantum_recoverable: bool,
    bitcoin_pq_tapleaf_root: Option<String>,
    total_shares: u32,
    threshold: u32,
    epoch: u64,
    security_budget: SecurityBudgetDto,
    validators: Vec<EscrowValidatorDto>,
    rooms: Vec<EscrowRoomDto>,
    deposits: Vec<EscrowDepositReceipt>,
    withdrawals: Vec<EscrowWithdrawReceipt>,
}

#[derive(Debug, serde::Deserialize)]
struct ZcashAddressQuery {
    recipient: String,
}

#[derive(Debug, serde::Deserialize)]
struct EscrowQuantumRecoveryRequest {
    chain: String,
    destination_pq_addr: String,
}

#[derive(Clone, Debug, serde::Serialize)]
struct EscrowQuantumRecoveryResponse {
    chain: String,
    epoch: u64,
    profile: String,
    qr_commitment: String,
    sk_commitment: String,
    destination_pq_addr: String,
    recovering_validators: Vec<usize>,
    recovery_shares_used: usize,
    proof_bytes: usize,
    prove_ms: f64,
    verify_ms: f64,
    verified: bool,
}

#[derive(Debug, serde::Deserialize)]
struct EvmDepositRequest {
    chain_id: u64,
    asset: String,
    amount_micro: u64,
    tx_hash: Option<String>,
    recipient_pq_addr: String,
    verify_live_rpc: Option<bool>,
    rpc_url: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
struct EvmDepositReceiptDto {
    chain_id: u64,
    chain_name: String,
    asset: String,
    amount_micro: u64,
    tx_hash: String,
    recipient_pq_addr: String,
    live_rpc_verified: bool,
    confirmations: u64,
    quorum_voting_power: u64,
    total_voting_power: u64,
    qmdb_root: String,
    timestamp_ms: u64,
}

#[derive(Debug, serde::Deserialize)]
struct EvmWithdrawRequest {
    chain_id: u64,
    asset: String,
    amount_micro: u64,
    recipient_evm_addr: String,
}

#[derive(Clone, Debug, serde::Serialize)]
struct EvmWithdrawReceiptDto {
    sequence: u64,
    chain_id: u64,
    chain_name: String,
    asset: String,
    amount_micro: u64,
    recipient_evm_addr: String,
    qmdb_key: String,
    qmdb_root: String,
    mmr_proof_hex: String,
    mmr_verified: bool,
    timestamp_ms: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
struct EvmBridgeInfoResponse {
    chains: Vec<penumbra_consensus_simplex::EvmTestnetSpec>,
    qmdb_root: String,
    deposits: Vec<EvmDepositReceiptDto>,
    withdrawals: Vec<EvmWithdrawReceiptDto>,
}

#[derive(Clone, Debug, serde::Serialize)]
struct TurnstileAssetDto {
    symbol: String,
    denom: String,
    cap: u64,
    migrated: u64,
    remaining: u64,
}

#[derive(Debug, serde::Deserialize)]
struct PoolMigrateItemRequest {
    asset: String,
    amount: u64,
    penumbra1_nullifier: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct PoolMigrateRequest {
    items: Vec<PoolMigrateItemRequest>,
    recipient_pq_addr: String,
    mode: Option<String>,
    qrom: Option<bool>,
    /// Optional hex-encoded signed `penumbra-1` transaction burning the legacy shielded note(s).
    /// When supplied, `pd` verifies & commits the `penumbra-1` burn via `App::deliver_tx_bytes`
    /// BEFORE admitting the `penumbra-2` `PoolMigrateIn` transaction (fail-closed atomic coupling).
    v1_burn_tx_hex: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
struct PoolMigrateItemReceipt {
    asset: String,
    amount: u64,
    penumbra1_nullifier: String,
    output_position: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
struct PoolMigrateReceiptDto {
    sequence: u64,
    mode: String,
    profile: String,
    recipient_pq_addr: String,
    height: u64,
    view: u64,
    epoch: u64,
    tx_count: usize,
    r1cs_constraints: usize,
    proof_bytes: usize,
    prove_ms: f64,
    block_ms: f64,
    zoda_root: String,
    items: Vec<PoolMigrateItemReceipt>,
    timestamp_ms: u64,
}

/// A consensus mint for a penumbra-1 migration. The recipient rebuilds its note from these
/// fields: `rseed = BLAKE3("penumbra2-ibc-mint-rseed", "<channel>:<seq>:false:<amount>")`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct MigrationMintDto {
    channel: String,
    seq: u64,
    denom: String,
    /// decimal string: amounts exceed JavaScript's 2^53 safe-integer range
    amount: String,
    receiver: String,
    position: u64,
    height: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
struct PoolMigrateInfoResponse {
    epoch: u64,
    anchor_root: String,
    assets: Vec<TurnstileAssetDto>,
    recent: Vec<PoolMigrateReceiptDto>,
    /// consensus mints from penumbra-1 migration withdrawals (newest first)
    minted: Vec<MigrationMintDto>,
}

#[derive(Debug, serde::Deserialize)]
struct EscrowDepositRequest {
    chain: String,
    l1_txid: String,
    amount: u64,
    recipient_pq_addr: String,
}

#[derive(Debug, serde::Deserialize)]
struct EscrowWithdrawRequest {
    chain: String,
    amount: u64,
    destination_l1_addr: String,
}

#[derive(Debug, serde::Deserialize)]
struct EscrowOpenRoomRequest {
    chain: String,
    label: String,
    pot_amount: u64,
    escrow_fee_bps: Option<u16>,
    total_shares: Option<u32>,
}

#[derive(Debug, serde::Deserialize)]
struct EscrowSettleRoomRequest {
    room_id: String,
    mode: String,
    winner_seat: Option<u32>,
    transcript_note: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct EscrowRotateProxyRequest {
    validator_index: usize,
    operator_label: Option<String>,
    scope_bits: Option<u8>,
}

#[derive(Debug, serde::Deserialize)]
struct EscrowSlashProxyRequest {
    validator_index: usize,
    fault_kind: String,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchCreateRequest {
    name: String,
    symbol: String,
    quote_asset: String,
    total_supply: u64,
    start_price_micro: u64,
    end_price_micro: u64,
    curve: CurveType,
    num_positions: u32,
    fee_bps: u16,
    description: Option<String>,
    icon_svg: Option<String>,
    #[serde(default)]
    charter_mode: CharterMode,
    #[serde(default)]
    subscription_target_quote: Option<u64>,
    #[serde(default)]
    permanent_treasury_bps: Option<u16>,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchSubscribeRequest {
    token_id: String,
    subscriber: Option<String>,
    quote_amount: u64,
    #[serde(default)]
    token_id_hash_hex: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchFinalizeRequest {
    token_id: String,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchOpenDerivativeRequest {
    token_id: String,
    kind: DerivativeKind,
    owner: Option<String>,
    shares: u64,
    #[serde(default)]
    strike_price_micro: u64,
    collateral_micro: u64,
    #[serde(default = "default_deriv_duration")]
    duration_blocks: u64,
}

fn default_deriv_duration() -> u64 {
    300
}

#[derive(Debug, serde::Deserialize)]
struct LaunchSettleDerivativeRequest {
    token_id: String,
    position_id: u64,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchAttachLegalRequest {
    token_id: String,
    jurisdiction: String,
    entity_name: String,
    file_number: String,
    registered_agent: String,
    formation_order_id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchTreasuryAllocateRequest {
    token_id: String,
    asset_symbol: String,
    quote_amount: u64,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchTradeRequest {
    token_id: String,
    trader: Option<String>,
    is_buy: bool,
    amount_in: u64,
    simulate_sniper_race: Option<bool>,
}

#[derive(Debug, serde::Serialize)]
struct LaunchTradeResponse {
    fills: Vec<BatchFillReceipt>,
    token: LaunchedToken,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchProposeRequest {
    token_id: String,
    title: String,
    description: String,
    action: GovernanceAction,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchVoteRequest {
    token_id: String,
    proposal_id: u64,
    voter_secret_tag: String,
    voting_power: u64,
    support: bool,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchExecuteRequest {
    token_id: String,
    proposal_id: u64,
}

#[derive(Debug, serde::Deserialize)]
struct LaunchAddLpRequest {
    token_id: String,
    owner: Option<String>,
    price_micro_quote: u64,
    token_reserve: u64,
    quote_reserve: u64,
}

#[derive(Debug, serde::Deserialize)]
struct PerpOpenRequest {
    market_id: String,
    is_long: bool,
    margin_micro: u64,
    leverage_x: f64,
}

#[derive(Debug, serde::Deserialize)]
struct PerpAddMarginRequest {
    position_id: u64,
    added_margin_micro: u64,
}

#[derive(Debug, serde::Deserialize)]
struct PerpCloseRequest {
    position_id: u64,
}

#[derive(Debug, serde::Deserialize)]
struct PerpMarkUpdateRequest {
    market_id: String,
    mark_price_micro: u64,
}

#[derive(Debug, serde::Deserialize)]
struct ChatQueryParams {
    token_id: String,
    #[serde(default)]
    viewer_bps: u16,
    #[serde(default)]
    mute_below_bps: u16,
}

#[derive(Debug, serde::Deserialize)]
struct ChatSendRequest {
    token_id: String,
    sender_label: Option<String>,
    sender_bps: u16,
    min_read_bps: u16,
    body: String,
}

#[derive(Debug, serde::Deserialize)]
struct ChatVerifyRequest {
    token_id: String,
    held_shares: u64,
}

struct PqBridgeState {
    pool: PqShieldedPool,
    zcash_frost: ZcashFrostCommittee,
    bitcoin_frost: BitcoinTaprootCommittee,
    stake_allocation: StakeWeightedAllocation,
    security_budget: EscrowSecurityBudget,
    proxy_registry: EscrowProxyRegistry,
    proxy_signers: BTreeMap<usize, (Hash32, SimplexValidatorNode)>,
    proxy_view: u64,
    zec_rooms: BTreeMap<String, ZcashNestedEscrowRoom>,
    btc_rooms: BTreeMap<String, BitcoinNestedEscrowRoom>,
    room_records: BTreeMap<String, EscrowRoomDto>,
    seen_escrow_deposits: std::collections::HashSet<(String, String)>,
    deposits: Vec<EscrowDepositReceipt>,
    withdrawals: Vec<EscrowWithdrawReceipt>,
    evm_qmdb: penumbra_consensus_simplex::QmdbStore,
    seen_evm_deposits: std::collections::HashSet<(u64, String)>,
    evm_deposits: Vec<EvmDepositReceiptDto>,
    evm_withdrawals: Vec<EvmWithdrawReceiptDto>,
    evm_next_seq: u64,
    migration_receipts: Vec<PoolMigrateReceiptDto>,
    migration_seq: u64,
    /// penumbra-1 → penumbra-2 migrations minted by consensus (newest first, bounded).
    migration_mints: Vec<MigrationMintDto>,
    launchpad: TokenLaunchpad,
    perps: ShieldedPerpEngine,
    margin: LendingMarginEngine,
    tournament: PqLiquidityTournamentEngine,
    chat: TieredSyndicateChat,
    market_state_path: PathBuf,
    marketplace: EncryptedMarketplace,
    /// Maps marketplace `order_id` -> on-chain shielded `escrow_id` verified in `pool.active_escrows`.
    order_escrows: BTreeMap<String, [u8; 32]>,
    /// Prevents reusing the same on-chain `escrow_id` across two marketplace orders.
    linked_escrows: std::collections::HashSet<[u8; 32]>,
    /// Maps margin engine `offer_id` (u64) -> on-chain shielded `LoanOfferOpen` `offer_id` (Hash32).
    margin_offer_links: BTreeMap<u64, [u8; 32]>,
    linked_loan_offers: std::collections::HashSet<[u8; 32]>,
    /// Maps margin engine `position_id` (u64) -> on-chain shielded `MarginPositionOpen` `position_id` (Hash32).
    margin_pos_links: BTreeMap<u64, [u8; 32]>,
    linked_margin_positions: std::collections::HashSet<[u8; 32]>,
    /// Tracks how much of `pool.syndicate_treasuries[(token_id_hash, quote_asset)]` has already been
    /// credited into `launchpad` subscriptions so one on-chain tx cannot be claimed twice.
    syndicate_treasury_accounted: BTreeMap<([u8; 32], [u8; 32]), u128>,
    registry: OnChainRegistry,
    chain_tape: Vec<ChainTapeEvent>,
    next_tape_id: u64,
    custody_info: CustodyEpochInfo,
    zoda_cfg: ZodaConfig,
    height: u64,
    view: u64,
    slot_ms: u64,
    nullified_slots: u64,
    last_app_hash: Hash32,
    last_block_time_ms: u64,
    last_block_tx_count: usize,
    last_zoda_root: Hash32,
    last_notarize_bytes: usize,
    last_finalize_bytes: usize,
    last_block_ms: f64,
    da_blocks: Vec<ZodaEncodedBlock>,
    tm_bridge: SimplexTendermintBridge,
    pq_state_path: PathBuf,
    da_pins_dir: PathBuf,
    da_stored_bytes: u64,
    consensus_faults: Vec<ConsensusFaultEvidence>,
    ibc_relayed_msgs: u64,
    encrypted_notes: Vec<PqEncryptedNoteEntry>,
    app_version: u64,
    chain_halted: bool,
    next_upgrade_height: Option<u64>,
}

/// Options for running `pd simplex-start` as one isolated-secret validator in a real
/// multi-process X25519+ML-KEM-768 TCP P2P Simplex BFT + ZODA DA cluster replicating
/// BOTH Penumbra v1 `App` (gRPC/DEX/Cnidarium) AND `penumbra-2` PQ shielded pool state.
#[derive(Clone, Debug)]
pub struct SimplexP2pOptions {
    pub validator_index: usize,
    pub p2p_bind: SocketAddr,
    pub peers: Vec<SocketAddr>,
    pub zoda_k: usize,
    pub genesis_unix_ms: u64,
    pub nullify_timeout_ms: u64,
    pub validator_seed_file: Option<PathBuf>,
    pub validators_public_file: Option<PathBuf>,
    pub epoch_upper_depth: Option<usize>,
}

/// Detect whether `pd` is running in strict Penumbra Mainnet lockdown mode.
pub fn is_mainnet_mode(chain_id: &str) -> bool {
    if std::env::var("PENUMBRA_MAINNET_MODE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }
    chain_id.eq_ignore_ascii_case("penumbra-1")
}

/// Encrypted note inbox entry exposed via `GET /pq/notes?since=<pos>` for Zafu's background scanner.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PqEncryptedNoteEntry {
    position: u64,
    height: u64,
    commitment_hex: String,
    memo_hex: String,
}

#[derive(Debug, serde::Deserialize)]
struct PqNotesQuery {
    #[serde(default)]
    since: u64,
    #[serde(default)]
    limit: Option<usize>,
}

struct PendingPqTx {
    tx_bytes: Vec<u8>,
    encrypted_memos: Vec<String>,
    reply: oneshot::Sender<PqSubmitTxResponse>,
}

#[derive(Debug, serde::Deserialize)]
struct FaucetRequest {
    address: String,
    um: Option<u64>,
    usdc: Option<u64>,
    opzec: Option<u64>,
    pbtc: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize)]
struct FaucetMintedItem {
    symbol: String,
    denom: String,
    amount_base: u64,
    display_amount: String,
}

#[derive(Clone, Debug, serde::Serialize)]
struct FaucetResponse {
    ok: bool,
    address: String,
    height: u64,
    minted: Vec<FaucetMintedItem>,
}

struct PendingFaucetMint {
    address: SdkAddress,
    address_str: String,
    notes: Vec<(String, penumbra_sdk_asset::asset::Metadata, u64, String)>,
    reply: oneshot::Sender<Result<FaucetResponse, String>>,
}

struct PendingIbcRelay {
    raw_actions: Vec<(String, Vec<u8>)>,
    reply: oneshot::Sender<Result<(u64, String, Vec<tendermint::abci::Event>), String>>,
}

/// Atomically persist PQ pool state with `fsync` before rename so power loss never corrupts the snapshot.
/// Public compute-credit market state: providers, SKUs (model, price, capacity, outstanding,
/// backing) and open channels.
async fn handle_compute_market(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st.bridge.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let m = &g.pool.compute;
    let skus: Vec<_> = m
        .skus
        .values()
        .map(|s| {
            serde_json::json!({
                "sku_id": hex::encode(s.sku_id),
                "provider_id": hex::encode(s.provider_id),
                "model_id": hex::encode(s.model_id),
                "credit_denom": penumbra_pq_pool::compute::credit_denom(&s.sku_id),
                "ai_tokens_per_credit": s.ai_tokens_per_credit,
                "price_um": s.price_um,
                "capacity_per_epoch": s.capacity_per_epoch,
                "mint_cap": s.mint_cap(),
                "outstanding": s.outstanding,
                "backing_um": s.backing_um.to_string(),
            })
        })
        .collect();
    let providers: Vec<_> = m
        .providers
        .values()
        .map(|p| serde_json::json!({
            "provider_id": hex::encode(p.provider_id),
            "nft_seq": p.nft_seq,
            "bond_um": p.bond_um,
            "skus": p.skus.iter().map(hex::encode).collect::<Vec<_>>(),
            "exited": p.exited,
            "endpoint": p.endpoint,
            "registered_height": p.registered_height,
            "settled_units": p.settled_units,
            "settled_um": p.settled_um.to_string(),
            "channels_settled": p.channels_settled,
            "channels_expired": p.channels_expired,
            "exit_height": p.exit_height,
            "bond_claimed": p.bond_claimed,
        }))
        .collect();
    let channels: Vec<_> = m
        .channels
        .values()
        .map(|c| serde_json::json!({
            "channel_id": hex::encode(c.channel_id),
            "sku_id": hex::encode(c.sku_id),
            "credits": c.credits,
            "hash_root": hex::encode(c.hash_root),
            "expiry_height": c.expiry_height,
            "settled_units": c.settled_units,
        }))
        .collect();
    Ok(Json(serde_json::json!({ "height": m.height, "providers": providers, "skus": skus, "channels": channels })))
}

/// Hub registry of open-source models, each with the SKUs (providers) that serve it.
async fn handle_compute_models(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st.bridge.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let m = &g.pool.compute;
    let models: Vec<_> = m
        .models
        .values()
        .map(|r| {
            let skus: Vec<_> = m
                .skus
                .values()
                .filter(|s| s.model_id == r.model_id && m.providers.get(&s.provider_id).map_or(false, |p| !p.exited))
                .map(|s| serde_json::json!({
                    "sku_id": hex::encode(s.sku_id),
                    "provider_id": hex::encode(s.provider_id),
                    "ai_tokens_per_credit": s.ai_tokens_per_credit,
                    "price_um": s.price_um,
                    "available_credits": s.mint_cap().saturating_sub(s.outstanding),
                    "endpoint": m.providers.get(&s.provider_id).and_then(|p| p.endpoint.clone()),
                    "provider": m.providers.get(&s.provider_id).map(|p| serde_json::json!({
                        "bond_um": p.bond_um,
                        "registered_height": p.registered_height,
                        "settled_units": p.settled_units,
                        "channels_settled": p.channels_settled,
                        "channels_expired": p.channels_expired,
                    })),
                }))
                .collect();
            serde_json::json!({
                "model_id": hex::encode(r.model_id),
                "name": r.name,
                "license": r.license,
                "format": r.format,
                "total_bytes": r.total_bytes,
                "parent_model_id": r.parent_model_id.map(hex::encode),
                "published_height": r.published_height,
                "skus": skus,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "models": models })))
}

fn persist_pq_pool_fsync(path: &std::path::Path, bytes: &[u8]) {
    let tmp = path.with_extension("postcard.tmp");
    if let Ok(mut f) = std::fs::File::create(&tmp) {
        use std::io::Write as _;
        if f.write_all(bytes).is_ok() && f.sync_all().is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

const PREVERIFY_CACHE_CAP: usize = 4096;
/// Default blocks per Tachyon epoch rollover (~1 hour @ 2 s slot).
/// Override via `PENUMBRA_PQ_EPOCH_BLOCKS` (e.g., lower values for pruning drills, higher on mainnet).
pub const DEFAULT_PQ_EPOCH_BLOCKS: u64 = 1800;
const DEFAULT_FAUCET_RPM: usize = 30;
const DEFAULT_SUBMIT_TX_RPS: usize = 256;

pub(crate) fn effective_pq_epoch_blocks() -> u64 {
    std::env::var("PENUMBRA_PQ_EPOCH_BLOCKS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_PQ_EPOCH_BLOCKS)
        .max(1)
}

fn env_usize_or(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

struct SlidingWindowLimiter {
    hits: Mutex<VecDeque<Instant>>,
    window: Duration,
    max_requests: usize,
}

impl SlidingWindowLimiter {
    fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            hits: Mutex::new(VecDeque::with_capacity(max_requests.min(1024))),
            window,
            max_requests,
        }
    }

    fn allow(&self) -> bool {
        if self.max_requests == 0 {
            return true;
        }
        let now = Instant::now();
        let mut q = match self.hits.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        while let Some(&front) = q.front() {
            if now.duration_since(front) >= self.window {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= self.max_requests {
            return false;
        }
        q.push_back(now);
        true
    }
}

struct PreverifiedEntry {
    tx: PqTransaction,
    metrics: penumbra_pq_pool::TxVerifyMetrics,
    verified_min_profile: penumbra_pq_pool::SecurityProfile,
}

struct PreverifyCache {
    entries: HashMap<Hash32, PreverifiedEntry>,
    order: VecDeque<Hash32>,
    cap: usize,
}

impl PreverifyCache {
    fn new(cap: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(cap.min(1024)),
            order: VecDeque::with_capacity(cap.min(1024)),
            cap: cap.max(1),
        }
    }

    fn insert(&mut self, key: Hash32, entry: PreverifiedEntry) {
        if self.entries.contains_key(&key) {
            self.entries.insert(key, entry);
            return;
        }
        while self.entries.len() >= self.cap {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            } else {
                break;
            }
        }
        self.order.push_back(key);
        self.entries.insert(key, entry);
    }

    fn take_if_valid(
        &mut self,
        key: &Hash32,
        anchors: &std::collections::BTreeSet<Hash32>,
        min_profile: penumbra_pq_pool::SecurityProfile,
    ) -> Option<(PqTransaction, penumbra_pq_pool::TxVerifyMetrics)> {
        let entry = self.entries.remove(key)?;
        if entry.verified_min_profile >= min_profile && anchors.contains(&entry.tx.body.anchor_root) {
            Some((entry.tx, entry.metrics))
        } else {
            None
        }
    }
}

#[derive(Clone)]
struct PqHttpState {
    bridge: Arc<Mutex<PqBridgeState>>,
    preverify_cache: Arc<Mutex<PreverifyCache>>,
    faucet_limiter: Arc<SlidingWindowLimiter>,
    submit_tx_limiter: Arc<SlidingWindowLimiter>,
    zcash_vault: Option<Arc<Mutex<crate::zcash_scanner::ZcashVaultRuntime>>>,
    custody_rpc_url: Option<String>,
    custody_rpc_token: Option<String>,
    replicated_handle: Option<penumbra_consensus_simplex::ReplicatedConsensusHandle>,
    pq_submit: mpsc::UnboundedSender<PendingPqTx>,
    v1_submit: mpsc::UnboundedSender<(Vec<u8>, Option<oneshot::Sender<Result<(), String>>>)>,
    faucet_submit: mpsc::UnboundedSender<PendingFaucetMint>,
    ibc_relay_submit: mpsc::UnboundedSender<PendingIbcRelay>,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn make_begin_block(
    chain_id: &str,
    height: u64,
    timestamp_ms: u64,
    app_hash: [u8; 32],
    v1_votes: &[tendermint::abci::types::VoteInfo],
) -> Result<request::BeginBlock> {
    let time = Time::from_unix_timestamp(
        (timestamp_ms / 1000) as i64,
        ((timestamp_ms % 1000) * 1_000_000) as u32,
    )
    .map_err(|e| anyhow!("invalid timestamp: {e}"))?;
    let mut header_hash = [0u8; 32];
    let mut h = Sha256::new();
    h.update(b"penumbra2-simplex-block");
    h.update(height.to_le_bytes());
    h.update(app_hash);
    header_hash.copy_from_slice(&h.finalize());

    Ok(request::BeginBlock {
        hash: Hash::Sha256(header_hash),
        header: Header {
            version: Version { block: 11, app: 0 },
            chain_id: chain_id.parse().map_err(|e| anyhow!("invalid chain_id: {e}"))?,
            height: height.try_into().map_err(|e| anyhow!("invalid height: {e}"))?,
            time,
            last_block_id: None,
            last_commit_hash: None,
            data_hash: None,
            validators_hash: Hash::Sha256([1u8; 32]),
            next_validators_hash: Hash::Sha256([1u8; 32]),
            consensus_hash: Hash::Sha256([2u8; 32]),
            app_hash: app_hash
                .to_vec()
                .try_into()
                .map_err(|e| anyhow!("invalid app_hash: {e}"))?,
            last_results_hash: None,
            evidence_hash: None,
            proposer_address: account::Id::new([0u8; 20]),
        },
        // The simplex quorum finalized the previous block. penumbra-1 counts uptime from these
        // votes, so its genesis validators (one per simplex validator) are reported as having
        // signed; without this they would be jailed for downtime.
        last_commit_info: CommitInfo {
            round: 0u16.into(),
            votes: v1_votes.to_vec(),
        },
        byzantine_validators: vec![],
    })
}

/// penumbra-1 genesis validators of a simplex chain, one per simplex validator.
///
/// penumbra-1 governance only passes proposals with validator votes, so a simplex chain needs
/// v1 validators. Their spend keys are generated on first start and kept in
/// `<home>/v1-validators/validator-<i>.seed` (BIP-39 phrase, account 0): the identity and
/// governance key is the wallet's spend verification key, as `pcli validator` expects, so
/// `pcli init soft-kms import-phrase` with that phrase can `pcli validator vote cast`.
struct V1GenesisValidator {
    validator: penumbra_sdk_stake::validator::Validator,
    address: SdkAddress,
}

/// Self-delegated stake of each v1 genesis validator (1M UM).
const V1_VALIDATOR_STAKE: u128 = 1_000_000 * 1_000_000;
/// UM each v1 genesis validator wallet holds for vote transaction fees (1k UM).
const V1_VALIDATOR_FEE_UM: u128 = 1_000 * 1_000_000;

fn v1_validator_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("v1-validators")
}

/// Load the v1 validator keys from `data_dir`, creating them when `create` is set.
fn load_v1_validators(data_dir: &std::path::Path, n: usize, create: bool) -> Result<Vec<V1GenesisValidator>> {
    use penumbra_sdk_keys::keys::{Bip44Path, SeedPhrase, SpendKey};
    use penumbra_sdk_stake::{FundingStreams, GovernanceKey, IdentityKey};
    let dir = v1_validator_dir(data_dir);
    if !dir.exists() {
        if !create {
            return Ok(Vec::new());
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        for i in 0..n {
            let path = dir.join(format!("validator-{i}.seed"));
            std::fs::write(&path, SeedPhrase::generate(OsRng).to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    let mut out = Vec::new();
    for i in 0..n {
        let path = dir.join(format!("validator-{i}.seed"));
        let phrase: SeedPhrase = std::fs::read_to_string(&path)
            .with_context(|| format!("read {}", path.display()))?
            .trim()
            .parse()
            .with_context(|| format!("parse {}", path.display()))?;
        let sk = SpendKey::from_seed_phrase_bip44(phrase.clone(), &Bip44Path::new(0));
        let fvk = sk.full_viewing_key();
        let vk = fvk.spend_verification_key().clone();
        // simplex does the consensus signing; the v1 consensus key only names the validator in
        // `last_commit_info`, derived from the phrase so it is stable across restarts
        let mut h = Sha256::new();
        h.update(b"penumbra2-simplex-v1-consensus-key");
        h.update(phrase.to_string().as_bytes());
        let seed: [u8; 32] = h.finalize().into();
        let cons = ed25519_consensus::SigningKey::from(seed).verification_key();
        let consensus_key = tendermint::PublicKey::from_raw_ed25519(cons.as_bytes())
            .ok_or_else(|| anyhow!("bad ed25519 consensus key"))?;
        let validator = penumbra_sdk_stake::validator::Validator {
            identity_key: IdentityKey(vk.into()),
            governance_key: GovernanceKey(vk),
            consensus_key,
            name: format!("simplex-validator-{i}"),
            website: String::new(),
            description: format!("penumbra-1 identity of simplex validator {i}"),
            enabled: true,
            funding_streams: FundingStreams::default(),
            sequence_number: 0,
        };
        out.push(V1GenesisValidator { validator, address: fvk.payment_address(0u32.into()).0 });
    }
    Ok(out)
}

/// Derive deterministic public Penumbra v1 genesis validator descriptors solely from `chain_id`
/// and the shared public `ValidatorIdentity` list (ZERO private validator keys shared across peers).
/// Guarantees bit-for-bit identical v1 `GenesisContent` and genesis Cnidarium JMT `app_hash` across
/// all independent validator processes in a multi-process P2P cluster.
fn load_deterministic_v1_validators(
    chain_id: &str,
    public_ids: &[ValidatorIdentity],
) -> Result<Vec<V1GenesisValidator>> {
    use penumbra_sdk_keys::keys::{Bip44Path, SeedPhrase, SpendKey};
    use penumbra_sdk_stake::{FundingStreams, GovernanceKey, IdentityKey};

    let mut out = Vec::with_capacity(public_ids.len());
    for id in public_ids {
        let mut pre = Vec::with_capacity(chain_id.len() + 40);
        pre.extend_from_slice(chain_id.as_bytes());
        pre.extend_from_slice(&(id.index as u64).to_le_bytes());
        pre.extend_from_slice(&id.validator_id);
        pre.extend_from_slice(&id.epoch_root);
        let rng_seed = blake3_hash(b"penumbra2-v1-genesis-val-rng-v1", &pre);
        let mut rng = ChaCha20Rng::from_seed(rng_seed);
        let phrase = SeedPhrase::generate(&mut rng);
        let sk = SpendKey::from_seed_phrase_bip44(phrase, &Bip44Path::new(0));
        let fvk = sk.full_viewing_key();
        let vk = fvk.spend_verification_key().clone();
        let cons_seed = blake3_hash(b"penumbra2-v1-genesis-cons-key-v1", &pre);
        let cons = ed25519_consensus::SigningKey::from(cons_seed).verification_key();
        let consensus_key = tendermint::PublicKey::from_raw_ed25519(cons.as_bytes())
            .ok_or_else(|| anyhow!("bad deterministic ed25519 consensus key"))?;
        let validator = penumbra_sdk_stake::validator::Validator {
            identity_key: IdentityKey(vk.into()),
            governance_key: GovernanceKey(vk),
            consensus_key,
            name: format!("simplex-validator-{}", id.index),
            website: String::new(),
            description: format!("penumbra-1 identity of replicated simplex validator {}", id.index),
            enabled: true,
            funding_streams: FundingStreams::default(),
            sequence_number: 0,
        };
        out.push(V1GenesisValidator {
            validator,
            address: fvk.payment_address(0u32.into()).0,
        });
    }
    Ok(out)
}

/// `last_commit_info` votes for the v1 validators: every one signed.
fn v1_commit_votes(vals: &[V1GenesisValidator]) -> Vec<tendermint::abci::types::VoteInfo> {
    use tendermint::abci::types::{BlockSignatureInfo, Validator, VoteInfo};
    vals.iter()
        .map(|v| VoteInfo {
            validator: Validator {
                address: account::Id::from(v.validator.consensus_key).as_bytes().try_into().expect("20-byte address"),
                power: tendermint::vote::Power::from(1u8),
            },
            sig_info: BlockSignatureInfo::Flag(tendermint::block::BlockIdFlag::Commit),
        })
        .collect()
}

/// Seed DEX realistic multi-level DEX orderbooks (`UM/USDC`, `opZEC/USDC`, `pBTC/USDC`, `UM/opZEC`)
/// directly into `penumbra_sdk_dex` so Veil `/trade`, `/api/book/v2`, and `SimulateTrade`
/// immediately display live concentrated liquidity!
async fn seed_initial_dex_liquidity(
    app: &mut App,
    chain_id: &str,
    deterministic: bool,
) -> Result<()> {
    let mut det_rng = ChaCha20Rng::from_seed(blake3_hash(
        b"penumbra2-genesis-dex-liquidity-v1",
        chain_id.as_bytes(),
    ));
    let mut next_pos = |pair: DirectedTradingPair,
                        fee: u32,
                        p: u128,
                        q: u128,
                        r1: u128,
                        r2: u128| {
        let reserves = Reserves {
            r1: Amount::from(r1),
            r2: Amount::from(r2),
        };
        if deterministic {
            Position::new(&mut det_rng, pair, fee, Amount::from(p), Amount::from(q), reserves)
        } else {
            Position::new(OsRng, pair, fee, Amount::from(p), Amount::from(q), reserves)
        }
    };
    let um = REGISTRY
        .parse_denom("upenumbra")
        .ok_or_else(|| anyhow!("failed to parse upenumbra"))?;
    let usdc = REGISTRY
        .parse_denom(NOBLE_USDC_DENOM)
        .ok_or_else(|| anyhow!("failed to parse NOBLE_USDC_DENOM"))?;
    let pzec = REGISTRY
        .parse_denom("opZEC")
        .ok_or_else(|| anyhow!("failed to parse opZEC"))?;
    let pbtc = REGISTRY
        .parse_denom("pBTC")
        .ok_or_else(|| anyhow!("failed to parse pBTC"))?;

    app.register_asset_denom(&um).await;
    app.register_asset_denom(&usdc).await;
    app.register_asset_denom(&pzec).await;
    app.register_asset_denom(&pbtc).await;

    let mut count = 0usize;

    // 1. UM / USDC orderbook (6 decimals each): bids $0.36..$0.45, asks $0.46..$0.55
    let um_to_usdc = DirectedTradingPair::new(um.id(), usdc.id());
    for i in 0..10u128 {
        let bid_cents = 45 - i;
        let bid = next_pos(um_to_usdc, 15, bid_cents, 100, 0, (25_000 + i * 10_000) * 1_000_000);
        app.seed_dex_position(bid).await?;

        let ask_cents = 46 + i;
        let ask = next_pos(um_to_usdc, 15, ask_cents, 100, (50_000 + i * 20_000) * 1_000_000, 0);
        app.seed_dex_position(ask).await?;
        count += 2;
    }

    // 2. opZEC / USDC orderbook: bids $44..$47, asks $49..$52
    let pzec_to_usdc = DirectedTradingPair::new(pzec.id(), usdc.id());
    for i in 0..4u128 {
        let bid = next_pos(pzec_to_usdc, 20, 47 - i, 1, 0, 50_000 * 1_000_000);
        app.seed_dex_position(bid).await?;
        let ask = next_pos(pzec_to_usdc, 20, 49 + i, 1, 1_000 * 1_000_000, 0);
        app.seed_dex_position(ask).await?;
        count += 2;
    }

    // 3. pBTC / USDC orderbook: bids $91k..$94k, asks $96k..$99k
    let pbtc_to_usdc = DirectedTradingPair::new(pbtc.id(), usdc.id());
    for i in 0..4u128 {
        let bid = next_pos(pbtc_to_usdc, 20, 94_000 - i * 1_000, 1, 0, 200_000 * 1_000_000);
        app.seed_dex_position(bid).await?;
        let ask = next_pos(pbtc_to_usdc, 20, 96_000 + i * 1_000, 1, 5 * 1_000_000, 0);
        app.seed_dex_position(ask).await?;
        count += 2;
    }

    tracing::info!(
        positions = count,
        "seeded concentrated DEX liquidity positions (UM/USDC, opZEC/USDC, pBTC/USDC)"
    );
    Ok(())
}

/// Map `penumbra-2` BLAKE3 asset IDs onto real Penumbra SDK `asset::Id`s for DEX swap routing.
fn map_pq_asset_to_sdk_id(pq_asset: &Hash32) -> Option<penumbra_sdk_asset::asset::Id> {
    if *pq_asset == asset_id_from_denom("upenumbra") {
        REGISTRY.parse_denom("upenumbra").map(|m| m.id())
    } else if *pq_asset == asset_id_from_denom("USDC")
        || *pq_asset == asset_id_from_denom(NOBLE_USDC_DENOM)
    {
        REGISTRY.parse_denom(NOBLE_USDC_DENOM).map(|m| m.id())
    } else if *pq_asset == asset_id_from_denom("opZEC") || *pq_asset == asset_id_from_denom("pZEC") {
        REGISTRY.parse_denom("opZEC").map(|m| m.id())
    } else if *pq_asset == asset_id_from_denom("pBTC") {
        REGISTRY.parse_denom("pBTC").map(|m| m.id())
    } else {
        None
    }
}

async fn handle_pq_notes(
    State(st): State<PqHttpState>,
    axum::extract::Query(q): axum::extract::Query<PqNotesQuery>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let lim = q.limit.unwrap_or(200).min(1000);
    let notes: Vec<PqEncryptedNoteEntry> = g
        .encrypted_notes
        .iter()
        .filter(|e| e.position >= q.since)
        .take(lim)
        .cloned()
        .collect();
    Ok(Json(serde_json::json!({
        "height": g.height,
        "note_count": g.pool.state_tree.len(),
        "pq_pool_state_root": hex::encode(g.pool.state_commitment()),
        "notes": notes,
    })))
}

async fn handle_consensus_validators(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    if let Some(ref handle) = st.replicated_handle {
        let powers = handle.voting_powers();
        let ids = handle.identities();
        let pks = handle.bonsai_pks();
        let total_vp: u64 = powers.iter().copied().fold(0u64, |a, b| a.saturating_add(b));
        let quorum_vp = total_vp.saturating_mul(2) / 3 + 1;
        let validators: Vec<serde_json::Value> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                serde_json::json!({
                    "index": id.index,
                    "validator_id": hex::encode(id.validator_id),
                    "epoch_root": hex::encode(id.epoch_root),
                    "voting_power": powers.get(i).copied().unwrap_or(id.voting_power),
                    "bonsai_pk_hex": pks.get(i).map(hex::encode).unwrap_or_default(),
                })
            })
            .collect();
        return Ok(Json(serde_json::json!({
            "replicated_p2p": true,
            "epoch_index": handle.current_epoch(),
            "nullified_slots": handle.nullified_slots(),
            "total_voting_power": total_vp,
            "quorum_voting_power": quorum_vp,
            "validators": validators,
        })));
    }
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let total_vp: u64 = g.proxy_registry.vaults.values().map(|v| v.voting_power).sum();
    let quorum_vp = total_vp.saturating_mul(2) / 3 + 1;
    let validators: Vec<serde_json::Value> = g
        .proxy_registry
        .vaults
        .values()
        .map(|v| {
            serde_json::json!({
                "index": v.validator_index,
                "validator_id": hex::encode(v.vault_id),
                "voting_power": v.voting_power,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "replicated_p2p": false,
        "epoch_index": 0,
        "nullified_slots": g.nullified_slots,
        "total_voting_power": total_vp,
        "quorum_voting_power": quorum_vp,
        "validators": validators,
    })))
}

async fn handle_upgrade_status(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "app_version": g.app_version,
        "binary_app_version": penumbra_sdk_app::APP_VERSION,
        "chain_halted": g.chain_halted,
        "next_upgrade_height": g.next_upgrade_height,
        "height": g.height,
        "app_hash": hex::encode(g.last_app_hash),
        "pq_pool_notes": g.pool.state_tree.len(),
        "pq_pool_root": hex::encode(g.pool.state_commitment()),
    })))
}

async fn handle_pq_status(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<PqStatusResponse>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(PqStatusResponse {
        height: g.height,
        view: g.view,
        epoch: g.pool.nullifiers.current_epoch,
        validators: g.custody_info.validator_count,
        frost_threshold: g.custody_info.frost_threshold,
        zoda_k: g.zoda_cfg.k,
        zoda_n: g.zoda_cfg.n,
        anchor_root: hex::encode(g.pool.state_tree.root()),
        state_root: hex::encode(g.pool.state_root()),
        last_zoda_root: hex::encode(g.last_zoda_root),
        note_count: g.pool.state_tree.len(),
        active_nullifiers: g.pool.nullifiers.active_len(),
        pruned_nullifiers: g.pool.nullifiers.total_pruned_nullifiers,
        last_notarize_bytes: g.last_notarize_bytes,
        last_finalize_bytes: g.last_finalize_bytes,
        last_block_ms: g.last_block_ms,
        slot_ms: g.slot_ms,
        max_block_pq_txs: effective_max_block_pq_txs(),
        max_block_pq_bytes: effective_max_block_pq_bytes(),
        pq_epoch_blocks: effective_pq_epoch_blocks(),
        last_block_time_ms: g.last_block_time_ms,
        last_block_tx_count: g.last_block_tx_count,
        nullified_slots: g.nullified_slots,
        qmdb_root: hex::encode(g.last_app_hash),
        qmdb_log_bytes: 0,
        pending_withdrawals: g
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
        zcash_escrow_pk: hex::encode(g.zcash_frost.group_key_bytes()),
        bitcoin_escrow_pk: hex::encode(g.bitcoin_frost.group_key_bytes()),
    }))
}

async fn handle_pq_witness(
    State(st): State<PqHttpState>,
    Path(pos): Path<u64>,
) -> std::result::Result<Json<crate::pq::PqWitnessResponse>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let path = g.pool.state_tree.witness(pos).ok_or(StatusCode::NOT_FOUND)?;
    let path_bytes = postcard::to_allocvec(&path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(crate::pq::PqWitnessResponse {
        anchor_root: hex::encode(g.pool.state_tree.root()),
        epoch: g.pool.nullifiers.current_epoch,
        path_hex: hex::encode(path_bytes),
    }))
}

async fn handle_pq_submit_tx(
    State(st): State<PqHttpState>,
    Json(req): Json<PqSubmitTxRequest>,
) -> Json<PqSubmitTxResponse> {
    if !st.submit_tx_limiter.allow() {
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
            error: Some("submit_tx rate limit exceeded; retry shortly".to_string()),
        });
    }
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
    if tx_bytes.len() > 512 * 1024 {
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
            error: Some("PQ transaction exceeds 512 KB byte cap".to_string()),
        });
    }
    // CheckTx mempool pre-verification: spread Ligerito verification smoothly across the slot
    // and reject invalid/forged proofs at the edge before entering the mempool.
    let (snap_anchors, snap_min_profile) = match st.bridge.lock() {
        Ok(g) => (g.pool.valid_anchors.clone(), g.pool.min_security_profile),
        Err(_) => (
            std::collections::BTreeSet::new(),
            penumbra_pq_pool::SecurityProfile::Classical100,
        ),
    };
    let preverify_key = blake3_hash(b"penumbra2-pq-preverify", &tx_bytes);
    let tx_bytes_check = tx_bytes.clone();
    let verify_res = tokio::task::spawn_blocking(move || {
        let tx = postcard::from_bytes::<PqTransaction>(&tx_bytes_check)
            .map_err(|e| format!("decode PqTransaction: {e:?}"))?;
        let metrics = penumbra_pq_pool::verify_tx_independent_with_min_profile(
            &tx,
            &snap_anchors,
            snap_min_profile,
            |_| false,
        )
        .map_err(|e| e.to_string())?;
        Ok::<_, String>((tx, metrics))
    })
    .await;
    match verify_res {
        Ok(Ok((tx, metrics))) => {
            if let Ok(mut cache) = st.preverify_cache.lock() {
                cache.insert(
                    preverify_key,
                    PreverifiedEntry {
                        tx,
                        metrics,
                        verified_min_profile: snap_min_profile,
                    },
                );
            }
        }
        Ok(Err(e)) => {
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
                error: Some(e),
            });
        }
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
                error: Some(format!("preverify join error: {e}")),
            });
        }
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    if st
        .pq_submit
        .send(PendingPqTx {
            tx_bytes,
            encrypted_memos: req.encrypted_memos,
            reply: reply_tx,
        })
        .is_err()
    {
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
            error: Some("simplex block driver stopped".to_string()),
        });
    }
    match tokio::time::timeout(Duration::from_secs(20), reply_rx).await {
        Ok(Ok(resp)) => Json(resp),
        _ => Json(PqSubmitTxResponse {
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
            error: Some("timed out waiting for Simplex block finality".to_string()),
        }),
    }
}

async fn handle_pq_sign_withdrawal(
    State(st): State<PqHttpState>,
    Json(req): Json<PqSignWithdrawalRequest>,
) -> std::result::Result<Json<FrostCustodySignature>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let w = g
        .pool
        .pending_frost_withdrawals
        .get(req.index)
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("withdrawal #{} not found", req.index)))?;
    let signers: Vec<u32> = (1..=g.stake_allocation.threshold).collect();
    let mut msg = Vec::with_capacity(72);
    msg.extend_from_slice(&w.tx_effect_hash);
    msg.extend_from_slice(&w.destination_addr_hash);
    msg.extend_from_slice(&w.amount.to_le_bytes());

    let sig = if w.chain_tag == CustodyChain::BitcoinTaproot.tag() {
        g.bitcoin_frost
            .sign_withdrawal(&signers, &msg)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    } else {
        g.zcash_frost
            .sign_withdrawal(&signers, &msg)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    Ok(Json(sig))
}

fn build_escrow_info(g: &PqBridgeState) -> EscrowInfoResponse {
    let validators = g
        .proxy_registry
        .vaults
        .values()
        .map(|v| {
            let shares = g
                .stake_allocation
                .validator_shares
                .get(&v.validator_index)
                .map(|s| s.len())
                .unwrap_or(0);
            let (nft_asset_id, scope_bits, operator_label) = match &v.active_nft {
                Some(n) => (
                    Some(hex::encode(n.nft_asset_id)),
                    n.scope.0,
                    n.operator_label.clone(),
                ),
                None => (None, 0, "revoked".to_string()),
            };
            EscrowValidatorDto {
                validator_index: v.validator_index,
                vault_id: hex::encode(v.vault_id),
                voting_power: v.voting_power,
                shares,
                consensus_key_generation: v.consensus_key_generation,
                nft_generation: v.current_generation,
                nft_asset_id,
                scope_bits,
                operator_label,
                accrued_fees_zec: v.accrued_fees_zec,
                accrued_fees_btc: v.accrued_fees_btc,
                slash_count: v.slash_history.len(),
            }
        })
        .collect();

    let max_tvl = g.security_budget.max_escrow_tvl_usd_cents() as f64 / 100.0;
    let rw_tvl = g.security_budget.risk_weighted_tvl_usd_cents() as f64 / 100.0;
    let utilization_pct = if max_tvl > 0.0 {
        (rw_tvl / max_tvl * 100.0).min(999.9)
    } else {
        0.0
    };
    let security_budget = SecurityBudgetDto {
        total_bonded_um: g.security_budget.total_bonded_um,
        um_price_usd: g.security_budget.um_price_micro_usdc as f64 / 1_000_000.0,
        bonded_um_usd: g.security_budget.bonded_um_usd_cents() as f64 / 100.0,
        slashable_67pct_usd: g.security_budget.slashable_67pct_usd_cents() as f64 / 100.0,
        max_escrow_tvl_usd: max_tvl,
        gross_escrow_tvl_usd: g.security_budget.gross_escrow_tvl_usd_cents() as f64 / 100.0,
        risk_weighted_tvl_usd: rw_tvl,
        utilization_pct,
        collateral_ratio: g.security_budget.collateral_ratio(),
        safety_ratio_x: g.security_budget.safety_ratio_bps as f64 / 10_000.0,
        nested_room_weight_x: g.security_budget.nested_room_weight_bps as f64 / 10_000.0,
        pzec_mint_seq: g.security_budget.pzec_mint_seq,
        pbtc_mint_seq: g.security_budget.pbtc_mint_seq,
        mintable_enabled: g.security_budget.mintable_enabled,
    };

    EscrowInfoResponse {
        zcash_escrow_pk: hex::encode(g.zcash_frost.group_key_bytes()),
        zcash_network: String::new(),
        zcash_unified_address: String::new(),
        zcash_ufvk: String::new(),
        zcash_scanned_height: 0,
        zcash_tip_height: 0,
        zcash_scanner_connected: false,
        bitcoin_p2tr_spk: g.bitcoin_frost.taproot_p2tr_script_pubkey_hex(),
        zcash_quantum_recoverable: g.zcash_frost.is_quantum_recoverable(),
        zcash_qr_commitment: g
            .zcash_frost
            .qr_metadata
            .as_ref()
            .map(|m| hex::encode(m.qr_commitment)),
        bitcoin_quantum_recoverable: g.bitcoin_frost.is_quantum_recoverable(),
        bitcoin_pq_tapleaf_root: g
            .bitcoin_frost
            .pq_tapleaf
            .as_ref()
            .map(|l| hex::encode(l.tapleaf_merkle_root)),
        total_shares: g.stake_allocation.total_shares,
        threshold: g.stake_allocation.threshold,
        epoch: g.pool.nullifiers.current_epoch,
        security_budget,
        validators,
        rooms: g.room_records.values().cloned().collect(),
        deposits: g.deposits.clone(),
        withdrawals: g.withdrawals.clone(),
    }
}

async fn handle_escrow_info(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<EscrowInfoResponse>, StatusCode> {
    let mut info = {
        let g = st
            .bridge
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        build_escrow_info(&g)
    };
    if let Some(ref vault_arc) = st.zcash_vault {
        if let Ok(zv) = vault_arc.lock() {
            info.zcash_network = zv.network_label.clone();
            info.zcash_unified_address = zv.default_ua.clone();
            info.zcash_ufvk = zv.ufvk.clone();
            info.zcash_scanned_height = zv.last_scanned_height;
            info.zcash_tip_height = zv.tip_height;
            info.zcash_scanner_connected = zv.scanner_connected;
        }
    } else if let Some(ref base_url) = st.custody_rpc_url {
        let probe_url = format!("{}/info", base_url.trim_end_matches('/'));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build();
        let mut connected = false;
        if let Ok(http) = client {
            let mut req = http.get(&probe_url);
            if let Some(ref tok) = st.custody_rpc_token {
                req = req.bearer_auth(tok);
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(dto) = resp
                        .json::<crate::custody_daemon::CoordinatorInfoDto>()
                        .await
                    {
                        info.zcash_network = format!(
                            "external-threshold-custody ({}, {}/{} signers, t={})",
                            dto.backend, dto.online_signers, dto.total_signers, dto.threshold
                        );
                        info.zcash_unified_address = dto.unified_address;
                        info.zcash_scanner_connected = dto.quorum_ready;
                        connected = true;
                    }
                }
            }
        }
        if !connected {
            info.zcash_network = format!("external-threshold-custody (unreachable: {base_url})");
            info.zcash_scanner_connected = false;
        }
    } else {
        info.zcash_network = "external-threshold-custody (in-process sk disabled)".to_string();
        info.zcash_scanner_connected = false;
    }
    Ok(Json(info))
}

async fn handle_escrow_zcash_address(
    State(st): State<PqHttpState>,
    axum::extract::Query(q): axum::extract::Query<ZcashAddressQuery>,
) -> std::result::Result<Json<crate::zcash_scanner::ZcashUserAddressInfo>, (StatusCode, String)> {
    if let Some(ref vault_arc) = st.zcash_vault {
        let mut zv = vault_arc
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "zcash vault lock poisoned".to_string()))?;
        let info = zv
            .get_or_register_user_address(&q.recipient)
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        return Ok(Json(info));
    }
    let Some(ref base_url) = st.custody_rpc_url else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "in-process single-key Zcash custody is disabled in mainnet/replicated-P2P mode; use external threshold custody".to_string(),
        ));
    };
    let recipient = q.recipient.trim();
    if recipient.is_empty() || recipient.len() > 256 {
        return Err((StatusCode::BAD_REQUEST, "invalid recipient".to_string()));
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("http client: {e}")))?;
    let mut url = reqwest::Url::parse(&format!(
        "{}/deposit-address",
        base_url.trim_end_matches('/')
    ))
    .map_err(|e| (StatusCode::BAD_GATEWAY, format!("invalid custody url: {e}")))?;
    url.query_pairs_mut().append_pair("recipient", recipient);
    let mut req = http.get(url);
    if let Some(ref tok) = st.custody_rpc_token {
        req = req.bearer_auth(tok);
    }
    let resp = req.send().await.map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("external threshold custody unreachable: {e}"),
        )
    })?;
    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!("external threshold custody returned HTTP {code}: {body}"),
        ));
    }
    let dto = resp
        .json::<crate::custody_daemon::CoordinatorDepositAddressDto>()
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                format!("invalid external threshold custody JSON: {e}"),
            )
        })?;
    if dto.zcash_unified_address.trim().is_empty() || dto.verified_signers < dto.threshold {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "external threshold custody failed quorum verification".to_string(),
        ));
    }
    let is_testnet =
        !(dto.network.eq_ignore_ascii_case("main") || dto.network.eq_ignore_ascii_case("mainnet"));
    let zip321_uri = format!("zcash:{}", dto.zcash_unified_address);
    Ok(Json(crate::zcash_scanner::ZcashUserAddressInfo {
        network: format!("external-{} ({})", dto.backend, dto.network),
        is_testnet,
        asset_in: "ZEC".to_string(),
        asset_out: "opZEC".to_string(),
        recipient_pq_addr: recipient.to_string(),
        unified_address: dto.zcash_unified_address,
        zip321_uri,
        diversifier_index: 0,
        zcash_scanned_height: 0,
        zcash_tip_height: 0,
        scanner_connected: true,
        last_error: None,
        minted_notes: Vec::new(),
    }))
}

/// Allocate a strictly monotonic WOTS+C proxy view (NEVER wraps `% 32` / NEVER reuses a one-time key!)
/// and refresh each authorized proxy's subtree / epoch tree cleanly across 32-view and 128-view boundaries.
fn sign_proxy_quorum_monotonic(
    g: &mut PqBridgeState,
    indices: &[usize],
    digest: &Hash32,
) -> (u64, Vec<(usize, penumbra_consensus_simplex::NotarizeVote)>, u64) {
    const PROXY_UPPER_DEPTH: usize = 2; // 4 subtrees * 32 views = 128 views per proxy EpochTree
    const PROXY_EPOCH_VIEWS: u64 = 128;

    let view = g.proxy_view;
    g.proxy_view = g.proxy_view.saturating_add(1);
    let base_view = (view / 32) * 32;

    let mut sigs = Vec::with_capacity(indices.len());
    let mut signed_power = 0u64;
    for &idx in indices {
        if let Some((seed, node)) = g.proxy_signers.get_mut(&idx) {
            // Rotate the proxy's EpochTree cleanly before exceeding its 128-view capacity
            let tree_base = node.epoch_tree().epoch_base_view;
            let tree_end = tree_base.saturating_add(PROXY_EPOCH_VIEWS);
            if view < tree_base || view >= tree_end {
                let new_seed = blake3_hash(
                    b"penumbra2-proxy-epoch-rotate",
                    format!("{idx}:{view}").as_bytes(),
                );
                *seed = new_seed;
                *node = SimplexValidatorNode::new(idx, new_seed, base_view, PROXY_UPPER_DEPTH);
            }
            let vote = node.sign_notarize_digest(view, digest);
            // Sync active NFT's EpochRegistration cleanly
            if let Some(vault) = g.proxy_registry.vaults.get_mut(&idx) {
                signed_power = signed_power.saturating_add(vault.voting_power);
                if let Some(nft) = vault.active_nft.as_mut() {
                    let pub_id = node.public_identity();
                    nft.proxy_identity.validator_id = pub_id.validator_id;
                    nft.proxy_identity.epoch_root = pub_id.epoch_root;
                    nft.proxy_identity.registration = pub_id.registration;
                }
            }
            sigs.push((idx, vote));
        }
    }
    (view, sigs, signed_power)
}

async fn handle_escrow_deposit(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowDepositRequest>,
) -> std::result::Result<Json<EscrowDepositReceipt>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if req.amount == 0 {
        return Err((StatusCode::BAD_REQUEST, "amount must be > 0".to_string()));
    }
    let clean_txid = req.l1_txid.trim().to_string();
    let clean_recipient = req.recipient_pq_addr.trim().to_string();
    if clean_txid.is_empty() || clean_recipient.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "l1_txid and recipient_pq_addr must be non-empty".to_string(),
        ));
    }
    let is_btc = req.chain.eq_ignore_ascii_case("bitcoin") || req.chain.eq_ignore_ascii_case("btc");
    let chain_tag = if is_btc {
        "bitcoin-taproot".to_string()
    } else {
        "zcash-orchard".to_string()
    };
    let replay_key = (chain_tag.clone(), clean_txid.clone());
    if g.seen_escrow_deposits.contains(&replay_key) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("duplicate L1 deposit replay rejected for {chain_tag}:{clean_txid}"),
        ));
    }
    let att = DepositAttestation {
        chain_tag: chain_tag.clone(),
        genesis_hash: if is_btc {
            "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f".to_string()
        } else {
            "00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08".to_string()
        },
        branch_id: if is_btc { "mainnet".into() } else { "42e13092".into() },
        block_hash: hex::encode(blake3_hash(b"l1-block", clean_txid.as_bytes())),
        confirmations: if is_btc { 6 } else { 24 },
        txid: clean_txid.clone(),
        amount: req.amount,
        recipient_pq_addr: clean_recipient.clone(),
    };
    let digest = att.digest();
    let epoch = g.pool.nullifiers.current_epoch;
    let total_power: u64 = g
        .proxy_registry
        .vaults
        .values()
        .map(|v| v.voting_power)
        .fold(0u64, |a, b| a.saturating_add(b));
    let authorized_indices: Vec<usize> = g
        .proxy_registry
        .vaults
        .keys()
        .copied()
        .filter(|&i| {
            g.proxy_registry
                .is_authorized(i, EscrowProxyScope::DEPOSIT_WATCH, epoch)
        })
        .collect();
    let (view, sigs, signed_power) = sign_proxy_quorum_monotonic(&mut g, &authorized_indices, &digest);
    let cert = DepositQuorumCert {
        attestation: att,
        view,
        signatures: sigs,
    };
    verify_deposit_quorum_via_proxy(&cert, &g.proxy_registry, epoch)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("proxy deposit quorum failed: {e}")))?;
    // Enforce dynamic staked-UM security budget cap & advance TokenFactory MintCapability(seq)!
    g.security_budget
        .check_and_record_mint(is_btc, req.amount)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    g.seen_escrow_deposits.insert(replay_key);

    let receipt = EscrowDepositReceipt {
        chain: chain_tag,
        l1_txid: clean_txid,
        amount: req.amount,
        recipient_pq_addr: clean_recipient,
        attestation_digest: hex::encode(digest),
        quorum_voting_power: signed_power,
        total_voting_power: total_power,
        verified_via_proxy_nft: true,
        timestamp_ms: now_unix_ms(),
    };
    g.deposits.insert(0, receipt.clone());
    g.deposits.truncate(20);
    Ok(Json(receipt))
}

async fn handle_escrow_withdraw(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowWithdrawRequest>,
) -> std::result::Result<Json<EscrowWithdrawReceipt>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if req.amount == 0 {
        return Err((StatusCode::BAD_REQUEST, "amount must be > 0".to_string()));
    }
    let is_btc = req.chain.eq_ignore_ascii_case("bitcoin") || req.chain.eq_ignore_ascii_case("btc");
    let epoch = g.pool.nullifiers.current_epoch;
    let authorized_signers: Vec<usize> = g
        .proxy_registry
        .vaults
        .keys()
        .copied()
        .filter(|&i| {
            g.proxy_registry
                .is_authorized(i, EscrowProxyScope::FROST_SIGNER, epoch)
        })
        .collect();
    let sighash = blake3_hash(
        b"penumbra2-l1-withdrawal",
        format!("{}:{}:{}", req.chain, req.destination_l1_addr, req.amount).as_bytes(),
    );
    let sig = if is_btc {
        g.bitcoin_frost
            .sign_withdrawal_by_validators(&authorized_signers, &sighash)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("pBTC FROST sign failed: {e}")))?
    } else {
        g.zcash_frost
            .sign_withdrawal_by_validators(&authorized_signers, &sighash)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("opZEC FROST sign failed: {e}")))?
    };

    let receipt = EscrowWithdrawReceipt {
        chain: sig.chain.tag().to_string(),
        amount: req.amount,
        destination_l1_addr: req.destination_l1_addr,
        threshold: sig.threshold,
        total_shares: sig.num_validators,
        signing_validators: authorized_signers,
        signature_hex: hex::encode(&sig.signature_bytes),
        group_key_hex: hex::encode(&sig.group_key_bytes),
        verified: sig.verified,
        timestamp_ms: now_unix_ms(),
    };
    g.security_budget.record_burn(is_btc, req.amount);
    g.withdrawals.insert(0, receipt.clone());
    g.withdrawals.truncate(20);
    Ok(Json(receipt))
}

async fn handle_escrow_room_open(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowOpenRoomRequest>,
) -> std::result::Result<Json<EscrowRoomDto>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if req.pot_amount == 0 {
        return Err((StatusCode::BAD_REQUEST, "pot_amount must be > 0".to_string()));
    }
    if g.room_records.len() >= 256 {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "escrow room capacity limit reached".to_string(),
        ));
    }
    let fee_bps = req.escrow_fee_bps.unwrap_or(100);
    if fee_bps > 2_500 {
        return Err((
            StatusCode::BAD_REQUEST,
            "escrow_fee_bps must be <= 2500 (25%)".to_string(),
        ));
    }
    let is_btc = req.chain.eq_ignore_ascii_case("bitcoin") || req.chain.eq_ignore_ascii_case("btc");
    let total_shares = req.total_shares.unwrap_or(21).clamp(7, 100);
    let stakes: Vec<(usize, u64)> = g
        .proxy_registry
        .vaults
        .values()
        .map(|v| (v.validator_index, v.voting_power.max(1)))
        .collect();
    let alloc = StakeWeightedAllocation::from_stakes(&stakes, total_shares)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let room_id = blake3_hash(
        b"penumbra2-escrow-room",
        format!("{}:{}:{}:{}", req.label, req.chain, now_unix_ms(), g.room_records.len()).as_bytes(),
    );
    let room_id_hex = hex::encode(room_id);

    g.security_budget
        .check_and_record_room_open(is_btc, req.pot_amount)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let escrow_addr = if is_btc {
        let room = match BitcoinNestedEscrowRoom::open(room_id, alloc.clone()) {
            Ok(r) => r,
            Err(e) => {
                g.security_budget.record_room_close(is_btc, req.pot_amount);
                return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
            }
        };
        let spk = room.p2tr_script_pubkey_hex();
        g.btc_rooms.insert(room_id_hex.clone(), room);
        spk
    } else {
        let room = match ZcashNestedEscrowRoom::open(room_id, alloc.clone()) {
            Ok(r) => r,
            Err(e) => {
                g.security_budget.record_room_close(is_btc, req.pot_amount);
                return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
            }
        };
        let pk = hex::encode(room.group_key_bytes());
        g.zec_rooms.insert(room_id_hex.clone(), room);
        pk
    };

    let dto = EscrowRoomDto {
        room_id: room_id_hex.clone(),
        chain: if is_btc {
            "bitcoin-taproot".to_string()
        } else {
            "zcash-orchard".to_string()
        },
        label: req.label,
        pot_amount: req.pot_amount,
        escrow_fee_bps: fee_bps,
        escrow_address_hex: escrow_addr,
        inner_threshold: alloc.threshold,
        inner_total_shares: alloc.total_shares,
        status: "open".to_string(),
        settlement_path: None,
        signature_hex: None,
    };
    g.room_records.insert(room_id_hex, dto.clone());
    Ok(Json(dto))
}

async fn handle_escrow_room_settle(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowSettleRoomRequest>,
) -> std::result::Result<Json<EscrowRoomDto>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let Some(mut dto) = g.room_records.get(&req.room_id).cloned() else {
        return Err((StatusCode::NOT_FOUND, format!("room {} not found", req.room_id)));
    };
    if dto.status != "open" {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("room {} is already settled", req.room_id),
        ));
    }
    let is_btc = dto.chain == "bitcoin-taproot";
    let is_dispute = req.mode.eq_ignore_ascii_case("dispute");
    let winner_seat = req.winner_seat.unwrap_or(SEAT_ALICE);
    if winner_seat != SEAT_ALICE && winner_seat != SEAT_BOB {
        return Err((StatusCode::BAD_REQUEST, "winner_seat must be 1 (Alice) or 2 (Bob)".into()));
    }
    let sighash = blake3_hash(
        b"penumbra2-room-payout",
        format!(
            "{}:{}:{}:{}",
            dto.room_id,
            req.mode,
            winner_seat,
            req.transcript_note.as_deref().unwrap_or("settled")
        )
        .as_bytes(),
    );

    let settlement = if !is_dispute {
        if is_btc {
            let room = g
                .btc_rooms
                .get(&req.room_id)
                .ok_or_else(|| (StatusCode::NOT_FOUND, "btc room missing".to_string()))?;
            room.settle_cooperative(&sighash)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
        } else {
            let room = g
                .zec_rooms
                .get(&req.room_id)
                .ok_or_else(|| (StatusCode::NOT_FOUND, "zec room missing".to_string()))?;
            room.settle_cooperative(&sighash)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
        }
    } else {
        let mut room_id_bytes = [0u8; 32];
        if let Ok(decoded) = hex::decode(&dto.room_id) {
            if decoded.len() == 32 {
                room_id_bytes.copy_from_slice(&decoded);
            }
        }
        let claim = DisputeClaim {
            room_id: room_id_bytes,
            chain: if is_btc {
                CustodyChain::BitcoinTaproot
            } else {
                CustodyChain::ZcashOrchard
            },
            winner_seat,
            pot_amount: dto.pot_amount,
            escrow_fee_bps: dto.escrow_fee_bps,
            transcript_hash: blake3_hash(
                b"zk.poker-transcript",
                req.transcript_note.as_deref().unwrap_or("dispute").as_bytes(),
            ),
            payout_sighash: sighash.to_vec(),
        };
        let fee = claim.protocol_fee();
        let digest = claim.verdict_digest();
        let epoch = g.pool.nullifiers.current_epoch;

        let judges: Vec<usize> = g
            .proxy_registry
            .vaults
            .keys()
            .copied()
            .filter(|&i| {
                g.proxy_registry
                    .is_authorized(i, EscrowProxyScope::DISPUTE_JUDGE, epoch)
            })
            .collect();
        let (view, sigs, _) = sign_proxy_quorum_monotonic(&mut g, &judges, &digest);
        let verdict = DisputeVerdictCert {
            claim,
            view,
            signatures: sigs,
        };
        let settled = if is_btc {
            let room = g
                .btc_rooms
                .get(&req.room_id)
                .ok_or_else(|| (StatusCode::NOT_FOUND, "btc room missing".to_string()))?;
            room.settle_dispute_via_proxy(&verdict, &g.proxy_registry, epoch, &judges, &sighash)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
        } else {
            let room = g
                .zec_rooms
                .get(&req.room_id)
                .ok_or_else(|| (StatusCode::NOT_FOUND, "zec room missing".to_string()))?;
            room.settle_dispute_via_proxy(&verdict, &g.proxy_registry, epoch, &judges, &sighash)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
        };
        g.proxy_registry.credit_protocol_fee(!is_btc, fee);
        settled
    };

    dto.status = "settled".to_string();
    dto.settlement_path = Some(settlement.path);
    dto.signature_hex = Some(hex::encode(settlement.signature_bytes));
    g.security_budget.record_room_close(is_btc, dto.pot_amount);
    g.room_records.insert(req.room_id, dto.clone());
    Ok(Json(dto))
}

async fn handle_escrow_proxy_rotate(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowRotateProxyRequest>,
) -> std::result::Result<Json<EscrowInfoResponse>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let epoch = g.pool.nullifiers.current_epoch;
    let next_gen = g
        .proxy_registry
        .vaults
        .get(&req.validator_index)
        .map(|v| v.current_generation + 1)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "validator vault not found".to_string()))?;
    let seed = blake3_hash(
        b"penumbra2-rotated-proxy-seed",
        format!("{}:{}", req.validator_index, next_gen).as_bytes(),
    );
    let hot_node = SimplexValidatorNode::new(req.validator_index, seed, 0, 2);
    let scope = EscrowProxyScope::new(
        req.scope_bits
            .unwrap_or(EscrowProxyScope::OPERATOR_DEFAULT.0),
    );
    let label = req
        .operator_label
        .unwrap_or_else(|| format!("escrow-proxy-v{}-gen{}", req.validator_index, next_gen));
    g.proxy_registry
        .mint_operator_nft(
            req.validator_index,
            scope,
            hot_node.public_identity(),
            epoch,
            None,
            label,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    g.proxy_signers.insert(req.validator_index, (seed, hot_node));
    Ok(Json(build_escrow_info(&g)))
}

async fn handle_escrow_proxy_slash(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowSlashProxyRequest>,
) -> std::result::Result<Json<EscrowInfoResponse>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let epoch = g.pool.nullifiers.current_epoch;
    let gen = g
        .proxy_registry
        .vaults
        .get(&req.validator_index)
        .and_then(|v| v.active_nft.as_ref().map(|n| n.generation))
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "no active operator NFT to slash".to_string()))?;
    let fault = match req.fault_kind.as_str() {
        "unauthorized_spend" => EscrowSlashFault::UnauthorizedL1Spend {
            chain_tag: "bitcoin-taproot".into(),
            sighash_hex: "deadbeef".into(),
        },
        "false_deposit" => EscrowSlashFault::FalseDepositAttestation {
            chain_tag: "zcash-orchard".into(),
            txid: "spoofed_testnet_tx".into(),
        },
        _ => EscrowSlashFault::LivenessOffline {
            epoch,
            missed_rounds: 3,
        },
    };
    g.proxy_registry
        .apply_escrow_slash(req.validator_index, gen, epoch, fault)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let total_vp: u64 = g.proxy_registry.vaults.values().map(|v| v.voting_power).sum();
    g.security_budget.total_bonded_um = total_vp.saturating_mul(100);
    Ok(Json(build_escrow_info(&g)))
}

async fn handle_escrow_quantum_recovery(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowQuantumRecoveryRequest>,
) -> std::result::Result<Json<EscrowQuantumRecoveryResponse>, (StatusCode, String)> {
    let dest = req.destination_pq_addr.trim().to_string();
    if dest.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "destination_pq_addr must be non-empty".to_string(),
        ));
    }
    let is_btc = req.chain.eq_ignore_ascii_case("bitcoin") || req.chain.eq_ignore_ascii_case("btc");
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let epoch = g.pool.nullifiers.current_epoch;
    let authorized_validators: Vec<usize> = g
        .proxy_registry
        .vaults
        .keys()
        .copied()
        .filter(|&i| {
            g.proxy_registry
                .is_authorized(i, EscrowProxyScope::FROST_SIGNER, epoch)
        })
        .collect();
    let frozen_anchor = blake3_hash(
        if is_btc {
            b"penumbra2-btc-frozen-qday-block"
        } else {
            b"penumbra2-zec-frozen-orchard-root"
        },
        &g.height.to_le_bytes(),
    );
    let proof = if is_btc {
        g.bitcoin_frost
            .execute_quantum_recovery_by_validators(&authorized_validators, frozen_anchor, dest.clone())
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
    } else {
        g.zcash_frost
            .execute_quantum_recovery_by_validators(&authorized_validators, frozen_anchor, dest.clone())
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
    };
    let verify_ms = penumbra_consensus_simplex::verify_quantum_recovery_hvzk(&proof)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let sym = if is_btc { "pBTC" } else { "opZEC" };
    push_tape(
        &mut g,
        "qr",
        sym,
        "PQ",
        format!(
            "Q-Day Recovery {} ({} shares · {:.1}KB QROM-128 · {:.1}ms)",
            sym,
            proof.statement.recovery_shares_used,
            proof.proof_bytes as f64 / 1024.0,
            verify_ms
        ),
        None,
    );

    Ok(Json(EscrowQuantumRecoveryResponse {
        chain: proof.statement.chain.tag().to_string(),
        epoch: proof.statement.epoch,
        profile: format!("{:?}", proof.profile),
        qr_commitment: hex::encode(proof.statement.qr_commitment),
        sk_commitment: hex::encode(proof.statement.sk_commitment),
        destination_pq_addr: proof.statement.destination_pq_addr,
        recovering_validators: proof.statement.recovering_validators,
        recovery_shares_used: proof.statement.recovery_shares_used,
        proof_bytes: proof.proof_bytes,
        prove_ms: proof.prove_ms,
        verify_ms,
        verified: true,
    }))
}

async fn handle_evm_info(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<EvmBridgeInfoResponse>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(EvmBridgeInfoResponse {
        chains: penumbra_consensus_simplex::supported_evm_testnets(),
        qmdb_root: hex::encode(g.evm_qmdb.root()),
        deposits: g.evm_deposits.clone(),
        withdrawals: g.evm_withdrawals.clone(),
    }))
}

async fn handle_evm_deposit(
    State(st): State<PqHttpState>,
    Json(req): Json<EvmDepositRequest>,
) -> std::result::Result<Json<EvmDepositReceiptDto>, (StatusCode, String)> {
    let spec = penumbra_consensus_simplex::evm_testnet_by_id(req.chain_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let asset = req.asset.trim().to_uppercase();
    if !spec.supported_assets.iter().any(|a| a == &asset) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("asset '{asset}' not supported on {}", spec.name),
        ));
    }
    if req.amount_micro == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "amount_micro must be > 0".to_string(),
        ));
    }
    let clean_recipient = req.recipient_pq_addr.trim().to_string();
    if clean_recipient.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "recipient_pq_addr must be non-empty".to_string(),
        ));
    }

    let verify_live = req.verify_live_rpc.unwrap_or(false);
    let tx_hash = match req.tx_hash.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => {
            let _ = penumbra_consensus_simplex::parse_evm_tx_hash(h)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            h.to_lowercase()
        }
        None => {
            if verify_live {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "tx_hash required when verify_live_rpc=true".to_string(),
                ));
            }
            let synth = blake3_hash(
                b"penumbra2-evm-testnet-tx",
                format!(
                    "{}:{}:{}:{}:{}",
                    spec.chain_id,
                    asset,
                    req.amount_micro,
                    clean_recipient,
                    now_unix_ms()
                )
                .as_bytes(),
            );
            format!("0x{}", hex::encode(synth))
        }
    };

    // Fail-closed live JSON-RPC check using ONLY the static allowlisted chain RPC (prevents SSRF/spoofing!)
    let (live_rpc_verified, confirmations, block_hash_str) = if verify_live {
        let rpc_url = &spec.default_rpc_url;
        let verified = penumbra_consensus_simplex::verify_evm_deposit_rpc(
            rpc_url,
            spec.chain_id,
            &tx_hash,
            spec.min_confirmations,
        )
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("EVM RPC verify failed: {e}")))?;
        (true, verified.confirmations, hex::encode(verified.state_proof_hash))
    } else {
        (
            false,
            spec.min_confirmations,
            hex::encode(blake3_hash(b"evm-testnet-block", tx_hash.as_bytes())),
        )
    };

    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let replay_key = (spec.chain_id, tx_hash.clone());
    if g.seen_evm_deposits.contains(&replay_key) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("duplicate EVM deposit replay rejected for chain {} tx {}", spec.chain_id, tx_hash),
        ));
    }

    let att = DepositAttestation {
        chain_tag: format!("evm-{}", spec.chain_id),
        genesis_hash: format!("evm-chain-{}", spec.chain_id),
        branch_id: spec.slug.clone(),
        block_hash: block_hash_str,
        confirmations: confirmations as i64,
        txid: tx_hash.clone(),
        amount: req.amount_micro,
        recipient_pq_addr: clean_recipient.clone(),
    };
    let digest = att.digest();
    let epoch = g.pool.nullifiers.current_epoch;
    let total_power: u64 = g
        .proxy_registry
        .vaults
        .values()
        .map(|v| v.voting_power)
        .fold(0u64, |a, b| a.saturating_add(b));
    let authorized_indices: Vec<usize> = g
        .proxy_registry
        .vaults
        .keys()
        .copied()
        .filter(|&i| {
            g.proxy_registry
                .is_authorized(i, EscrowProxyScope::DEPOSIT_WATCH, epoch)
        })
        .collect();
    let (view, sigs, signed_power) = sign_proxy_quorum_monotonic(&mut g, &authorized_indices, &digest);
    let cert = DepositQuorumCert {
        attestation: att,
        view,
        signatures: sigs,
    };
    verify_deposit_quorum_via_proxy(&cert, &g.proxy_registry, epoch)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("EVM proxy quorum failed: {e}")))?;

    // Commit inbound deposit receipt into QMDB & mark replay key spent!
    let qmdb_key = format!("ibcv2/deposits/{}/{}", spec.chain_id, tx_hash).into_bytes();
    let qmdb_val = format!("{}:{}:{}", asset, req.amount_micro, clean_recipient).into_bytes();
    let _ = g.evm_qmdb.put(qmdb_key, qmdb_val);
    let qmdb_root = g
        .evm_qmdb
        .commit()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    g.seen_evm_deposits.insert(replay_key);

    let receipt = EvmDepositReceiptDto {
        chain_id: spec.chain_id,
        chain_name: spec.name.clone(),
        asset: asset.clone(),
        amount_micro: req.amount_micro,
        tx_hash,
        recipient_pq_addr: clean_recipient,
        live_rpc_verified,
        confirmations,
        quorum_voting_power: signed_power,
        total_voting_power: total_power,
        qmdb_root: hex::encode(qmdb_root),
        timestamp_ms: now_unix_ms(),
    };
    g.evm_deposits.insert(0, receipt.clone());
    g.evm_deposits.truncate(20);

    push_tape(
        &mut g,
        "evm",
        &asset,
        &spec.native_symbol,
        format!(
            "Deposit {:.4} {} from {} ({})",
            req.amount_micro as f64 / 1_000_000.0,
            asset,
            spec.name,
            if live_rpc_verified { "live RPC" } else { "testnet" }
        ),
        None,
    );

    Ok(Json(receipt))
}

async fn handle_evm_withdraw(
    State(st): State<PqHttpState>,
    Json(req): Json<EvmWithdrawRequest>,
) -> std::result::Result<Json<EvmWithdrawReceiptDto>, (StatusCode, String)> {
    let spec = penumbra_consensus_simplex::evm_testnet_by_id(req.chain_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let asset = req.asset.trim().to_uppercase();
    if !spec.supported_assets.iter().any(|a| a == &asset) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("asset '{asset}' not supported on {}", spec.name),
        ));
    }
    if req.amount_micro == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "amount_micro must be > 0".to_string(),
        ));
    }
    let addr_bytes = penumbra_consensus_simplex::parse_evm_address(&req.recipient_evm_addr)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let clean_addr = format!("0x{}", hex::encode(addr_bytes));

    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let seq = g.evm_next_seq;
    g.evm_next_seq = g.evm_next_seq.saturating_add(1);

    let qmdb_key_str = format!("ibcv2/packets/{}/{}", spec.chain_id, seq);
    let pkt_payload = format!("{}:{}:{}:{}", spec.chain_id, asset, req.amount_micro, clean_addr);
    g.evm_qmdb
        .put(qmdb_key_str.as_bytes().to_vec(), pkt_payload.as_bytes().to_vec())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let qmdb_root = g
        .evm_qmdb
        .commit()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let proof = g
        .evm_qmdb
        .prove_inclusion(qmdb_key_str.as_bytes())
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to build QMDB MMR inclusion proof".to_string(),
            )
        })?;
    let mmr_verified = penumbra_consensus_simplex::verify_qmdb_inclusion(
        &qmdb_root,
        qmdb_key_str.as_bytes(),
        pkt_payload.as_bytes(),
        &proof,
    );
    if !mmr_verified {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "QMDB MMR inclusion self-check failed".to_string(),
        ));
    }
    let proof_bytes = postcard::to_allocvec(&proof)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:?}")))?;

    let receipt = EvmWithdrawReceiptDto {
        sequence: seq,
        chain_id: spec.chain_id,
        chain_name: spec.name.clone(),
        asset: asset.clone(),
        amount_micro: req.amount_micro,
        recipient_evm_addr: clean_addr,
        qmdb_key: qmdb_key_str,
        qmdb_root: hex::encode(qmdb_root),
        mmr_proof_hex: hex::encode(proof_bytes),
        mmr_verified,
        timestamp_ms: now_unix_ms(),
    };
    g.evm_withdrawals.insert(0, receipt.clone());
    g.evm_withdrawals.truncate(20);

    push_tape(
        &mut g,
        "evm",
        &asset,
        &spec.native_symbol,
        format!(
            "Withdraw {:.4} {} -> {} (QMDB MMR #{})",
            req.amount_micro as f64 / 1_000_000.0,
            asset,
            spec.name,
            seq
        ),
        None,
    );

    Ok(Json(receipt))
}

async fn handle_testnet_faucet(
    State(st): State<PqHttpState>,
    Json(req): Json<FaucetRequest>,
) -> std::result::Result<Json<FaucetResponse>, (StatusCode, String)> {
    if !st.faucet_limiter.allow() {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "faucet rate limit exceeded; try again shortly".to_string(),
        ));
    }
    let addr_str = req.address.trim().to_string();
    let address: SdkAddress = addr_str.parse().map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("invalid Penumbra address (expected penumbra1…): {e}"),
        )
    })?;

    // Default generous testnet kit: 10,000 UM + 25,000 USDC + 100 opZEC + 2 pBTC
    let um_amt = req.um.unwrap_or(10_000_000_000).min(1_000_000_000_000);
    let usdc_amt = req.usdc.unwrap_or(25_000_000_000).min(1_000_000_000_000);
    let opzec_amt = req.opzec.unwrap_or(10_000_000_000).min(1_000_000_000_000);
    let pbtc_amt = req.pbtc.unwrap_or(200_000_000).min(100_000_000_000);

    let specs = [
        ("UM", "upenumbra", um_amt, 1_000_000.0),
        ("USDC", NOBLE_USDC_DENOM, usdc_amt, 1_000_000.0),
        ("opZEC", "opZEC", opzec_amt, 100_000_000.0),
        ("pBTC", "pBTC", pbtc_amt, 100_000_000.0),
    ];

    let mut notes = Vec::new();
    for (sym, denom_str, amt, scale) in specs {
        if amt == 0 {
            continue;
        }
        let meta = REGISTRY.parse_denom(denom_str).ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("unknown denom {denom_str}"),
            )
        })?;
        notes.push((
            sym.to_string(),
            meta,
            amt,
            format!("{:.4} {}", amt as f64 / scale, sym),
        ));
    }
    if notes.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "request at least one non-zero asset".to_string()));
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    st.faucet_submit
        .send(PendingFaucetMint {
            address,
            address_str: addr_str,
            notes,
            reply: reply_tx,
        })
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "simplex driver stopped".to_string()))?;

    let resp = tokio::time::timeout(Duration::from_secs(20), reply_rx)
        .await
        .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "timed out waiting for faucet block".to_string()))?
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "driver dropped faucet reply".to_string()))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(resp))
}

const TURNSTILE_ASSETS: &[(&str, &str, u64)] = &[
    ("UM", "upenumbra", 100_000_000_000),
    ("USDC", "USDC", 100_000_000_000_000),
    ("opZEC", "opZEC", 21_000_000_000_000),
    ("pBTC", "pBTC", 21_000_000_000_000),
    ("ETH", "ETH", 10_000_000_000_000),
    ("OSMO", "OSMO", 100_000_000_000_000),
    ("BNB", "BNB", 10_000_000_000_000),
    ("GM", "GM", 1_000_000_000_000),
];

fn normalize_migrate_denom(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("um") || trimmed.eq_ignore_ascii_case("upenumbra") {
        "upenumbra".to_string()
    } else if trimmed.eq_ignore_ascii_case("usdc") || trimmed.contains("uusdc") {
        "USDC".to_string()
    } else if trimmed.eq_ignore_ascii_case("zec")
        || trimmed.eq_ignore_ascii_case("pzec")
        || trimmed.eq_ignore_ascii_case("opzec")
    {
        "opZEC".to_string()
    } else if trimmed.eq_ignore_ascii_case("btc") || trimmed.eq_ignore_ascii_case("pbtc") {
        "pBTC".to_string()
    } else {
        trimmed.to_uppercase()
    }
}

async fn handle_migrate_info(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<PoolMigrateInfoResponse>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let assets = TURNSTILE_ASSETS
        .iter()
        .map(|&(sym, denom, default_cap)| {
            let aid = asset_id_from_denom(denom);
            let cap = g.pool.turnstile_caps.get(&aid).copied().unwrap_or(default_cap);
            let migrated = g.pool.turnstile_migrated.get(&aid).copied().unwrap_or(0);
            TurnstileAssetDto {
                symbol: sym.to_string(),
                denom: denom.to_string(),
                cap,
                migrated,
                remaining: cap.saturating_sub(migrated),
            }
        })
        .collect();
    Ok(Json(PoolMigrateInfoResponse {
        epoch: g.pool.nullifiers.current_epoch,
        anchor_root: hex::encode(g.pool.state_tree.root()),
        assets,
        recent: g.migration_receipts.clone(),
        minted: g.migration_mints.clone(),
    }))
}

fn migrate_hash(domain: &[u8], parts: &[&[u8]]) -> Hash32 {
    let mut buf = Vec::new();
    for p in parts {
        buf.extend_from_slice(&(p.len() as u32).to_le_bytes());
        buf.extend_from_slice(p);
    }
    blake3_hash(domain, &buf)
}

async fn handle_migrate_pool(
    State(st): State<PqHttpState>,
    Json(req): Json<PoolMigrateRequest>,
) -> std::result::Result<Json<PoolMigrateReceiptDto>, (StatusCode, String)> {
    // This devnet helper minted v2 notes behind an optional, unlinked v1 burn and to keys
    // derived from the public recipient string. Migration now goes through penumbra-1:
    // an Ics20Withdrawal on the penumbra-2 migration channel, minted by consensus.
    let _ = (&st, &req);
    return Err((
        StatusCode::GONE,
        "use a penumbra-1 Ics20Withdrawal on channel-18446744073709551615 to your penumbra2_ address".to_string(),
    ));
    #[allow(unreachable_code)]
    if req.items.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "select at least one asset to migrate".to_string()));
    }
    if req.items.len() > 16 {
        return Err((StatusCode::BAD_REQUEST, "at most 16 assets per migration request".to_string()));
    }
    let recipient = req.recipient_pq_addr.trim().to_string();
    if recipient.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "recipient_pq_addr is required".to_string()));
    }
    let mode = match req.mode.as_deref().unwrap_or("instant") {
        "private_drip" => "private_drip".to_string(),
        _ => "instant".to_string(),
    };
    let use_qrom = req.qrom.unwrap_or(false);

    // If the client provided a signed penumbra-1 burn transaction, execute & verify it against
    // `penumbra_sdk_app::App::deliver_tx_bytes` FIRST (fail-closed atomic v1-burn -> v2-mint!).
    if let Some(ref v1_hex) = req.v1_burn_tx_hex {
        let clean = v1_hex.trim().trim_start_matches("0x");
        if !clean.is_empty() {
            let v1_bytes = hex::decode(clean).map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("invalid v1_burn_tx_hex: {e}"),
                )
            })?;
            let (v1_tx_reply, v1_tx_rx_once) = oneshot::channel();
            st.v1_submit
                .send((v1_bytes, Some(v1_tx_reply)))
                .map_err(|_| {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "simplex driver stopped".to_string(),
                    )
                })?;
            let v1_res = tokio::time::timeout(Duration::from_secs(20), v1_tx_rx_once)
                .await
                .map_err(|_| {
                    (
                        StatusCode::GATEWAY_TIMEOUT,
                        "timed out waiting for penumbra-1 burn tx".to_string(),
                    )
                })?
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "driver dropped penumbra-1 burn reply".to_string(),
                    )
                })?;
            if let Err(err_msg) = v1_res {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("penumbra-1 burn tx rejected (aborted v2 mint): {err_msg}"),
                ));
            }
        }
    }

    let (epoch, state_tree, base_seq) = {
        let mut g = st
            .bridge
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
        let seq = g.migration_seq;
        g.migration_seq = g.migration_seq.saturating_add(1);
        (g.pool.nullifiers.current_epoch, g.pool.state_tree.clone(), seq)
    };

    let seed = blake3_hash(b"penumbra2-migrate-recipient-v1", recipient.as_bytes());
    let spend_key = PqSpendKey::from_seed(seed);

    let mut tx_batches: Vec<Vec<(String, u64, Hash32)>> = Vec::new();
    if mode == "private_drip" {
        let mut chunk_idx = 0usize;
        for (idx, item) in req.items.iter().enumerate() {
            if item.amount == 0 {
                return Err((StatusCode::BAD_REQUEST, format!("amount for {} must be > 0", item.asset)));
            }
            let denom = normalize_migrate_denom(&item.asset);
            let parts: Vec<u64> = if item.amount >= 300 {
                let third = (item.amount / 3 / 10) * 10;
                if third > 0 && third * 2 < item.amount {
                    vec![third, third, item.amount - third * 2]
                } else {
                    vec![item.amount]
                }
            } else {
                vec![item.amount]
            };
            for (p_i, part_amt) in parts.into_iter().enumerate() {
                let nf = if let Some(ref nf_hex) = item.penumbra1_nullifier {
                    let clean = nf_hex.trim().trim_start_matches("0x");
                    let raw = hex::decode(clean).map_err(|_| {
                        (StatusCode::BAD_REQUEST, format!("invalid penumbra1_nullifier hex: {nf_hex}"))
                    })?;
                    if raw.len() != 32 {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "penumbra1_nullifier must be 32 bytes (64 hex chars)".to_string(),
                        ));
                    }
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&raw);
                    if p_i == 0 {
                        arr
                    } else {
                        migrate_hash(b"penumbra1-drip-nf-v1", &[&arr, &(p_i as u64).to_le_bytes()])
                    }
                } else {
                    migrate_hash(
                        b"penumbra1-migrate-nf-v1",
                        &[
                            &base_seq.to_le_bytes(),
                            &(idx as u64).to_le_bytes(),
                            &(chunk_idx as u64).to_le_bytes(),
                            denom.as_bytes(),
                            &part_amt.to_le_bytes(),
                        ],
                    )
                };
                chunk_idx += 1;
                tx_batches.push(vec![(denom.clone(), part_amt, nf)]);
            }
        }
    } else {
        let mut single = Vec::with_capacity(req.items.len());
        for (idx, item) in req.items.iter().enumerate() {
            if item.amount == 0 {
                return Err((StatusCode::BAD_REQUEST, format!("amount for {} must be > 0", item.asset)));
            }
            let denom = normalize_migrate_denom(&item.asset);
            let nf = if let Some(ref nf_hex) = item.penumbra1_nullifier {
                let clean = nf_hex.trim().trim_start_matches("0x");
                let raw = hex::decode(clean).map_err(|_| {
                    (StatusCode::BAD_REQUEST, format!("invalid penumbra1_nullifier hex: {nf_hex}"))
                })?;
                if raw.len() != 32 {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "penumbra1_nullifier must be 32 bytes (64 hex chars)".to_string(),
                    ));
                }
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&raw);
                arr
            } else {
                migrate_hash(
                    b"penumbra1-migrate-nf-v1",
                    &[
                        &base_seq.to_le_bytes(),
                        &(idx as u64).to_le_bytes(),
                        denom.as_bytes(),
                        &item.amount.to_le_bytes(),
                    ],
                )
            };
            single.push((denom, item.amount, nf));
        }
        tx_batches.push(single);
    }

    let prover = PqTxProver::with_profile(if use_qrom {
        SecurityProfile::Qrom128
    } else {
        SecurityProfile::Classical100
    });

    let mut total_prove_ms = 0.0f64;
    let mut total_proof_bytes = 0usize;
    let mut total_r1cs_constraints = 0usize;
    let mut last_resp: Option<PqSubmitTxResponse> = None;
    let mut item_receipts = Vec::new();

    for (batch_idx, batch) in tx_batches.iter().enumerate() {
        let mut outputs = Vec::with_capacity(batch.len());
        let mut external_flows = Vec::with_capacity(batch.len());
        for (i, (denom, amt, nf)) in batch.iter().enumerate() {
            let aid = asset_id_from_denom(denom);
            let rseed = migrate_hash(
                b"penumbra2-migrate-rseed",
                &[
                    &base_seq.to_le_bytes(),
                    &(batch_idx as u64).to_le_bytes(),
                    &(i as u64).to_le_bytes(),
                    nf,
                ],
            );
            outputs.push(PqNote::new(aid, *amt, spend_key.address(i as u32), rseed));
            external_flows.push(ExternalValueFlow::PoolMigrateIn {
                asset_id: aid,
                amount: *amt,
                penumbra1_nullifier: *nf,
            });
        }
        let plan = PqTransactionPlan {
            epoch,
            spends: vec![],
            outputs,
            swaps: vec![],
            external_flows,
        };
        let (tx, metrics) = prover
            .prove_tx(&plan, &state_tree, &spend_key)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("R1CS/Ligerito prove failed: {e}")))?;
        total_prove_ms += metrics.prove_ms;
        total_proof_bytes += metrics.proof_bytes;
        total_r1cs_constraints += metrics.r1cs_constraints as usize;

        let tx_bytes = postcard::to_allocvec(&tx)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("serialize tx: {e:?}")))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        st.pq_submit
            .send(PendingPqTx {
                tx_bytes,
                encrypted_memos: Vec::new(),
                reply: reply_tx,
            })
            .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "simplex driver stopped".to_string()))?;
        let resp = tokio::time::timeout(Duration::from_secs(20), reply_rx)
            .await
            .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "timed out waiting for finality".to_string()))?
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "driver dropped reply".to_string()))?;
        if !resp.ok {
            return Err((
                StatusCode::BAD_REQUEST,
                resp.error.unwrap_or_else(|| "migration tx rejected by pool".to_string()),
            ));
        }
        for (i, (denom, amt, nf)) in batch.iter().enumerate() {
            item_receipts.push(PoolMigrateItemReceipt {
                asset: denom.clone(),
                amount: *amt,
                penumbra1_nullifier: hex::encode(nf),
                output_position: resp.first_output_pos.saturating_add(i as u64),
            });
        }
        last_resp = Some(resp);
    }

    let final_resp = last_resp.ok_or_else(|| {
        (StatusCode::INTERNAL_SERVER_ERROR, "no migration batch executed".to_string())
    })?;

    let receipt = PoolMigrateReceiptDto {
        sequence: base_seq,
        mode: mode.clone(),
        profile: if use_qrom { "Qrom128" } else { "Fast128" }.to_string(),
        recipient_pq_addr: recipient,
        height: final_resp.height,
        view: final_resp.view,
        epoch: final_resp.epoch,
        tx_count: tx_batches.len(),
        r1cs_constraints: total_r1cs_constraints,
        proof_bytes: total_proof_bytes,
        prove_ms: total_prove_ms,
        block_ms: final_resp.block_ms,
        zoda_root: final_resp.zoda_root,
        items: item_receipts.clone(),
        timestamp_ms: now_unix_ms(),
    };

    if let Ok(mut g) = st.bridge.lock() {
        g.migration_receipts.insert(0, receipt.clone());
        g.migration_receipts.truncate(20);
        let summary_assets: Vec<String> = req
            .items
            .iter()
            .map(|it| format!("{} {}", it.amount, normalize_migrate_denom(&it.asset)))
            .collect();
        push_tape(
            &mut g,
            "migrate",
            "PQ-POOL",
            &mode,
            format!(
                "v1→v2 Turnstile ({}) · {} · {} R1CS constraints",
                mode,
                summary_assets.join(" + "),
                total_r1cs_constraints
            ),
            None,
        );
    }

    Ok(Json(receipt))
}

async fn handle_launch_tokens(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<Vec<LaunchedToken>>, StatusCode> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    g.launchpad.refresh_all_navs();
    let mut list: Vec<LaunchedToken> = g.launchpad.tokens.values().cloned().collect();
    list.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
    Ok(Json(list))
}

fn push_tape(
    g: &mut PqBridgeState,
    kind: &str,
    symbol: &str,
    quote_asset: &str,
    summary: String,
    token_id: Option<String>,
) {
    g.next_tape_id += 1;
    let ev = ChainTapeEvent {
        id: g.next_tape_id,
        height: g.height,
        timestamp_sec: now_unix_ms() / 1000,
        kind: kind.to_string(),
        symbol: symbol.to_string(),
        quote_asset: quote_asset.to_string(),
        summary,
        token_id,
    };
    g.chain_tape.insert(0, ev);
    g.chain_tape.truncate(40);
}

async fn handle_chain_tape(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<Vec<ChainTapeEvent>>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(g.chain_tape.clone()))
}

async fn handle_gov_tallies(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let tallies: Vec<serde_json::Value> = g
        .pool
        .gov_tallies
        .iter()
        .map(|(&proposal_id, t)| {
            serde_json::json!({
                "proposal_id": proposal_id,
                "yes": t.yes.to_string(),
                "no": t.no.to_string(),
                "abstain": t.abstain.to_string(),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "tallies": tallies,
        "total_vote_nullifiers": g.pool.used_vote_nullifiers.len(),
    })))
}

async fn handle_stake_delegations(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let validators: Vec<serde_json::Value> = g
        .pool
        .delegated_by_validator
        .iter()
        .map(|(val_id, vp)| {
            serde_json::json!({
                "validator_id": hex::encode(val_id),
                "delegated_amount": vp.to_string(),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "validators": validators })))
}

async fn handle_active_auctions(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let auctions: Vec<serde_json::Value> = g
        .pool
        .active_auctions
        .values()
        .map(|a| {
            serde_json::json!({
                "auction_id": hex::encode(a.auction_id),
                "input_asset": hex::encode(a.input_asset),
                "output_asset": hex::encode(a.output_asset),
                "input_amount": a.input_amount,
                "min_output": a.min_output,
                "max_output": a.max_output,
                "start_height": a.start_height,
                "end_height": a.end_height,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "active": auctions,
        "withdrawn_count": g.pool.withdrawn_auctions.len(),
    })))
}

async fn handle_launch_add_lp(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchAddLpRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let owner = req.owner.unwrap_or_else(|| "shielded_mm".to_string());
    g.launchpad
        .add_market_maker_lp(
            &req.token_id,
            owner.clone(),
            req.price_micro_quote,
            req.token_reserve,
            req.quote_reserve,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let tok = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .cloned()
        .ok_or_else(|| (StatusCode::NOT_FOUND, "token not found".to_string()))?;
    let summary = format!(
        "+LP @ {:.5} {} ({} tok / {:.2} {})",
        req.price_micro_quote as f64 / 1_000_000.0,
        tok.quote_asset,
        req.token_reserve,
        req.quote_reserve as f64 / 1_000_000.0,
        tok.quote_asset
    );
    push_tape(
        &mut g,
        "lp",
        &tok.symbol,
        &tok.quote_asset,
        summary,
        Some(tok.token_id.clone()),
    );
    Ok(Json(tok))
}

async fn handle_registry_json(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<OnChainRegistrySnapshot>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(g.registry.snapshot()))
}

async fn handle_icon_blob(
    State(st): State<PqHttpState>,
    Path(icon_hash): Path<String>,
) -> impl IntoResponse {
    let Ok(g) = st.bridge.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(blob) = g.registry.get_verified_icon(icon_hash.trim()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, blob.mime.clone()),
            (
                header::CACHE_CONTROL,
                "public, max-age=31536000, immutable".to_string(),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_string(),
            ),
        ],
        blob.bytes.clone(),
    )
        .into_response()
}

async fn handle_launch_create(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchCreateRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;

    // Fail-closed reserved-ticker, ASCII symbol, name length, and icon checks BEFORE mutating launchpad state!
    let sym_upper = req.symbol.trim().to_uppercase();
    if sym_upper.is_empty()
        || sym_upper.len() > 12
        || !sym_upper.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "symbol must be 1..=12 ASCII alphanumeric characters".to_string(),
        ));
    }
    let clean_name = req.name.trim();
    if clean_name.is_empty() || clean_name.len() > 32 || clean_name.chars().any(|c| c.is_control()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "name must be 1..=32 printable characters".to_string(),
        ));
    }
    if RESERVED_TICKERS.contains(&sym_upper.as_str()) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("symbol '{sym_upper}' is reserved for canonical protocol/bridge assets"),
        ));
    }
    let icon_opt = req
        .icon_svg
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| ("image/svg+xml", s.as_bytes().to_vec()));
    if let Some((mime, ref bytes)) = icon_opt {
        penumbra_consensus_simplex::validate_and_hash_icon(mime, bytes)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    }

    let params = TokenLaunchParams {
        name: req.name.clone(),
        symbol: req.symbol.clone(),
        quote_asset: req.quote_asset,
        total_supply: req.total_supply,
        start_price_micro: req.start_price_micro,
        end_price_micro: req.end_price_micro,
        curve: req.curve,
        num_positions: req.num_positions,
        fee_bps: req.fee_bps,
        charter_mode: req.charter_mode,
        subscription_target_quote: req.subscription_target_quote,
        permanent_treasury_bps: req.permanent_treasury_bps,
    };
    let tok = g
        .launchpad
        .launch_token(params, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let height = g.height;
    let zoda_root = Some(hex::encode(g.last_zoda_root));
    let desc = req
        .description
        .unwrap_or_else(|| format!("Fair-launch token ${} on Penumbra v2.", tok.symbol));
    if let Err(e) = g.registry.register_token_factory_asset(
        &tok.token_id,
        &tok.asset_id,
        &tok.symbol,
        &tok.name,
        &desc,
        icon_opt,
        zoda_root,
        height,
    ) {
        g.launchpad.tokens.remove(&tok.token_id);
        return Err((StatusCode::BAD_REQUEST, e.to_string()));
    }
    let tape_msg = if tok.charter_mode == CharterMode::PermanentCapital {
        let mid = format!("{}-{}", tok.symbol, tok.quote_asset);
        g.perps.register_market(
            &mid,
            &tok.symbol,
            &tok.quote_asset,
            tok.spot_price_micro,
            5,
            Some(tok.token_id.clone()),
        );
        format!("Chartered permanent-capital ${} · open subscription", tok.symbol)
    } else {
        format!("Fair launched ${} · LP burned", tok.symbol)
    };
    push_tape(
        &mut g,
        "launch",
        &tok.symbol,
        &tok.quote_asset,
        tape_msg,
        Some(tok.token_id.clone()),
    );
    Ok(Json(tok))
}

async fn handle_launch_subscribe(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchSubscribeRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let quote_asset_str = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .map(|t| t.quote_asset.clone())
        .ok_or_else(|| (StatusCode::NOT_FOUND, "token not found".to_string()))?;
    let tid_hash = penumbra_pq_pool::syndicate_token_hash(&req.token_id);
    if let Some(ref h) = req.token_id_hash_hex {
        if !h.trim().is_empty() {
            let parsed = decode_hex_32(h).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            if parsed != tid_hash {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "token_id_hash_hex does not match target syndicate token_id".to_string(),
                ));
            }
        }
    }
    let quote_asset_id = asset_id_from_denom(canonical_market_denom(&quote_asset_str));
    let onchain_total = g
        .pool
        .syndicate_treasuries
        .get(&(tid_hash, quote_asset_id))
        .copied()
        .unwrap_or(0);
    let already_accounted = g
        .syndicate_treasury_accounted
        .get(&(tid_hash, quote_asset_id))
        .copied()
        .unwrap_or(0);
    let uncredited = onchain_total.saturating_sub(already_accounted);
    if uncredited < req.quote_amount as u128 {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "Syndicate subscription must be funded by a real on-chain SyndicateSubscribe PqTransaction via Zafu (uncredited on-chain deposit: {}, required: {}).",
                uncredited, req.quote_amount
            ),
        ));
    }

    let height = g.height;
    let entry = g
        .launchpad
        .subscribe_voc_ipo(
            &req.token_id,
            req.subscriber.unwrap_or_else(|| "shielded-subscriber".to_string()),
            req.quote_amount,
            height,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    *g.syndicate_treasury_accounted
        .entry((tid_hash, quote_asset_id))
        .or_default() = already_accounted.saturating_add(req.quote_amount as u128);
    let tok = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .cloned()
        .ok_or_else(|| (StatusCode::NOT_FOUND, "token not found".to_string()))?;
    push_tape(
        &mut g,
        "ipo",
        &tok.symbol,
        &tok.quote_asset,
        format!(
            "Shielded subscription {:.2} {} -> {} ${} shares (on-chain keyless treasury)",
            entry.quote_committed as f64 / 1_000_000.0,
            tok.quote_asset,
            entry.shares_allocated,
            tok.symbol
        ),
        Some(tok.token_id.clone()),
    );
    Ok(Json(tok))
}

async fn handle_launch_finalize(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchFinalizeRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let _ = g
        .launchpad
        .finalize_voc_subscription(&req.token_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let tok = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .cloned()
        .ok_or_else(|| (StatusCode::NOT_FOUND, "token not found".to_string()))?;
    push_tape(
        &mut g,
        "ipo",
        &tok.symbol,
        &tok.quote_asset,
        format!("Finalized ${} charter subscription · secondary market live", tok.symbol),
        Some(tok.token_id.clone()),
    );
    Ok(Json(tok))
}

async fn handle_launch_derivative_open(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchOpenDerivativeRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let height = g.height;
    let pos = g
        .launchpad
        .open_derivative(
            &req.token_id,
            req.kind,
            req.owner.unwrap_or_else(|| "shielded-trader".to_string()),
            req.shares,
            req.strike_price_micro,
            req.collateral_micro,
            req.duration_blocks,
            height,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let tok = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .cloned()
        .ok_or_else(|| (StatusCode::NOT_FOUND, "token not found".to_string()))?;
    push_tape(
        &mut g,
        "deriv",
        &tok.symbol,
        &tok.quote_asset,
        format!(
            "Opened {:?} #{} ({} ${}, isolated collateral {:.2} {})",
            pos.kind,
            pos.id,
            pos.shares,
            tok.symbol,
            pos.collateral_locked_micro as f64 / 1_000_000.0,
            tok.quote_asset
        ),
        Some(tok.token_id.clone()),
    );
    Ok(Json(tok))
}

async fn handle_launch_derivative_settle(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchSettleDerivativeRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let pos = g
        .launchpad
        .settle_derivative(&req.token_id, req.position_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let tok = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .cloned()
        .ok_or_else(|| (StatusCode::NOT_FOUND, "token not found".to_string()))?;
    push_tape(
        &mut g,
        "deriv",
        &tok.symbol,
        &tok.quote_asset,
        format!(
            "Settled #{} ({}) PnL {:+.2} {}",
            pos.id,
            pos.status,
            pos.realized_pnl_micro as f64 / 1_000_000.0,
            tok.quote_asset
        ),
        Some(tok.token_id.clone()),
    );
    Ok(Json(tok))
}

async fn handle_launch_attach_legal(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchAttachLegalRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let height = g.height;
    let tok = g
        .launchpad
        .attest_legal_entity(
            &req.token_id,
            req.jurisdiction,
            req.entity_name,
            req.file_number,
            req.registered_agent,
            req.formation_order_id,
            height,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if let Some(ref le) = tok.legal_entity {
        push_tape(
            &mut g,
            "legal",
            &tok.symbol,
            &tok.quote_asset,
            format!(
                "Legal wrapper attested: {} ({}, #{})",
                le.entity_name, le.jurisdiction, le.file_number
            ),
            Some(tok.token_id.clone()),
        );
    }
    Ok(Json(tok))
}

async fn handle_launch_treasury_allocate(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchTreasuryAllocateRequest>,
) -> std::result::Result<Json<LaunchedToken>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let tok = g
        .launchpad
        .allocate_treasury_asset(&req.token_id, &req.asset_symbol, req.quote_amount)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    push_tape(
        &mut g,
        "treasury",
        &tok.symbol,
        &tok.quote_asset,
        format!(
            "Co-owned treasury acquired {:.2} {} of {} (NAV {:.2} {})",
            req.quote_amount as f64 / 1_000_000.0,
            tok.quote_asset,
            req.asset_symbol.to_uppercase(),
            tok.total_nav_quote_micro as f64 / 1_000_000.0,
            tok.quote_asset
        ),
        Some(tok.token_id.clone()),
    );
    Ok(Json(tok))
}

async fn handle_launch_trade(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchTradeRequest>,
) -> std::result::Result<Json<LaunchTradeResponse>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let height = g.height;
    let trader = req.trader.unwrap_or_else(|| "shielded_user".to_string());
    let mut orders = Vec::new();
    if req.is_buy && req.simulate_sniper_race.unwrap_or(false) {
        orders.push(BatchOrder {
            trader: "mev_sniper_bot".to_string(),
            is_buy: true,
            amount_in: req.amount_in,
        });
    }
    orders.push(BatchOrder {
        trader,
        is_buy: req.is_buy,
        amount_in: req.amount_in,
    });
    let fills = g
        .launchpad
        .execute_uniform_slot_batch(&req.token_id, &orders, height)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let token = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .cloned()
        .ok_or_else(|| (StatusCode::NOT_FOUND, "token not found".to_string()))?;
    // Auto-graduate to Verified tier in the on-chain registry once bonding curve completes!
    if token.progress_pct >= 99.9 {
        let _ = g.registry.promote_to_verified(&token.asset_id);
    }
    // Keep any matching Syndicate Perp market mark price & anonymous liquidation buckets synced with spot!
    let perp_mkt_id = format!("{}-{}", token.symbol, token.quote_asset);
    let _ = g.perps.update_mark_and_sweep(&perp_mkt_id, token.spot_price_micro);
    if let Some(last) = fills.last() {
        let side = if last.is_buy { "buy" } else { "sell" };
        let summary = if last.is_buy {
            format!(
                "{:.2} {} -> {} ${}",
                last.amount_in as f64 / 1_000_000.0,
                token.quote_asset,
                last.amount_out,
                token.symbol
            )
        } else {
            format!(
                "{} ${} -> {:.2} {}",
                last.amount_in,
                token.symbol,
                last.amount_out as f64 / 1_000_000.0,
                token.quote_asset
            )
        };
        push_tape(
            &mut g,
            side,
            &token.symbol,
            &token.quote_asset,
            summary,
            Some(token.token_id.clone()),
        );
    }
    Ok(Json(LaunchTradeResponse { fills, token }))
}

async fn handle_launch_propose(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchProposeRequest>,
) -> std::result::Result<Json<TokenProposal>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let prop = g
        .launchpad
        .create_proposal(&req.token_id, req.title, req.description, req.action)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(prop))
}

async fn handle_launch_vote(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchVoteRequest>,
) -> std::result::Result<Json<TokenProposal>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let nf = blake3_hash(
        b"penumbra2-shielded-gov-vote-nf",
        format!("{}:{}:{}", req.token_id, req.proposal_id, req.voter_secret_tag).as_bytes(),
    );
    let prop = g
        .launchpad
        .cast_shielded_vote(&req.token_id, req.proposal_id, nf, req.voting_power, req.support)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(prop))
}

async fn handle_launch_execute(
    State(st): State<PqHttpState>,
    Json(req): Json<LaunchExecuteRequest>,
) -> std::result::Result<Json<TokenProposal>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let prop = g
        .launchpad
        .execute_proposal(&req.token_id, req.proposal_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if let Some((sym, quote)) = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .map(|t| (t.symbol.clone(), t.quote_asset.clone()))
    {
        push_tape(
            &mut g,
            "gov",
            &sym,
            &quote,
            format!("Executed #{} · {}", prop.id, prop.title),
            Some(req.token_id),
        );
    }
    Ok(Json(prop))
}

#[derive(Debug, serde::Deserialize)]
struct MarketBuyRequest {
    listing_id: String,
    #[serde(default)]
    buyer_label: Option<String>,
    #[serde(default)]
    buyer_pq_addr: Option<String>,
    #[serde(default)]
    escrow_id_hex: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct MarketConfirmRequest {
    order_id: String,
    #[serde(default)]
    escrow_id_hex: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct MarketDisputeRequest {
    order_id: String,
    reason: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct MarketProposeSplitRequest {
    order_id: String,
    proposer: Option<String>,
    buyer_bps: u16,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct MarketAcceptSplitRequest {
    order_id: String,
    acceptor: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct MarketOrderIdRequest {
    order_id: String,
}

#[derive(Debug, serde::Deserialize)]
struct MarketEvidenceRequest {
    order_id: String,
    submitter: Option<String>,
    summary: String,
}

#[derive(Debug, serde::Deserialize)]
struct MarketJurorRegisterRequest {
    handle: String,
    #[serde(default)]
    subcourts: Vec<String>,
    stake_um_micro: u64,
    #[serde(default)]
    is_validator_desk: bool,
}

#[derive(Debug, serde::Deserialize)]
struct MarketJurorCommitRequest {
    order_id: String,
    juror_id: String,
    commit_hash: String,
}

#[derive(Debug, serde::Deserialize)]
struct MarketJurorRevealRequest {
    order_id: String,
    juror_id: String,
    ruling_code: u8,
    salt: String,
    #[serde(default)]
    justification: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct MarketAppealFundRequest {
    order_id: String,
    side: String,
    funder: Option<String>,
    amount_um_micro: u64,
}

#[derive(Debug, serde::Deserialize)]
struct MarketReviewRequest {
    order_id: String,
    review_token: String,
    stars: u8,
    comment: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
struct MarketListResponse {
    listings: Vec<EncryptedListing>,
    orders: Vec<MarketOrder>,
    vendors: Vec<VendorProfile>,
    subcourts: Vec<SubcourtInfo>,
    jurors: Vec<JurorProfile>,
    guilds: Vec<SyndicateGuild>,
    governance_config: EscrowGovernanceConfig,
    float_metrics: EscrowFloatMetrics,
    zoda_vss_k: usize,
    zoda_vss_n: usize,
}

async fn handle_market_listings(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<MarketListResponse>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let vcfg = g.marketplace.vss_config();
    Ok(Json(MarketListResponse {
        listings: g.marketplace.list_public(),
        orders: g.marketplace.list_orders(),
        vendors: g.marketplace.list_vendors(),
        subcourts: g.marketplace.list_subcourts(),
        jurors: g.marketplace.list_jurors(),
        guilds: g.marketplace.list_guilds(),
        governance_config: g.marketplace.governance_config(),
        float_metrics: g.marketplace.float_metrics(),
        zoda_vss_k: vcfg.k,
        zoda_vss_n: vcfg.n,
    }))
}

async fn handle_market_guilds(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    Ok(Json(serde_json::json!({
        "guilds": g.marketplace.list_guilds(),
        "governance_config": g.marketplace.governance_config(),
        "float_metrics": g.marketplace.float_metrics(),
    })))
}

async fn handle_market_guild_register(
    State(st): State<PqHttpState>,
    Json(mut req): Json<RegisterGuildParams>,
) -> std::result::Result<Json<SyndicateGuild>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if req.syndicate_token_id.is_none() {
        req.syndicate_token_id = g
            .launchpad
            .tokens
            .values()
            .find(|t| t.symbol.eq_ignore_ascii_case(req.syndicate_symbol.trim()))
            .map(|t| t.token_id.clone());
    }
    let guild = g
        .marketplace
        .register_guild(req, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    push_tape(
        &mut g,
        "guild",
        &guild.syndicate_symbol,
        "UM",
        format!(
            "Registered Collective Guild '{}' (${} · {} members · {:.0} UM bonded)",
            guild.guild_name,
            guild.syndicate_symbol,
            guild.members.len(),
            (guild.vendor_bond_um_micro + guild.juror_stake_um_micro) as f64 / 1_000_000.0
        ),
        guild.syndicate_token_id.clone(),
    );
    Ok(Json(guild))
}

#[cfg(feature = "poker-escrow")]
#[derive(Debug, serde::Deserialize)]
struct ProvePokerEscrowRequest {
    escrow_id_hex: String,
    spec: PokerHandSpec,
}

async fn handle_pq_escrows(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let active: Vec<serde_json::Value> = g
        .pool
        .active_escrows
        .values()
        .map(|e| {
            serde_json::json!({
                "escrow_id": hex::encode(e.escrow_id),
                "asset_id": hex::encode(e.asset_id),
                "amount": e.amount,
                "party_a_pk": hex::encode(e.party_a_pk),
                "party_b_pk": hex::encode(e.party_b_pk),
                "program_id": hex::encode(e.program_id),
                "initial_state_hash": hex::encode(e.initial_state_hash),
                "deadline_height": e.deadline_height,
                "escrow_nft_id": hex::encode(e.escrow_nft_id),
                "zkvm_verdict_verified": g.pool.verified_zkvm_verdicts.contains_key(&e.escrow_id),
            })
        })
        .collect();
    #[cfg(feature = "poker-escrow")]
    let poker_pvm_program_id_hex = Some(hex::encode(poker_pvm_program_id()));
    #[cfg(not(feature = "poker-escrow"))]
    let poker_pvm_program_id_hex: Option<String> = None;
    Ok(Json(serde_json::json!({
        "poker_pvm_program_id": poker_pvm_program_id_hex,
        "active_escrows": active,
        "settled_escrow_count": g.pool.settled_escrows.len(),
        "verified_zkvm_verdicts": g.pool.verified_zkvm_verdicts.len(),
    })))
}

#[cfg(feature = "poker-escrow")]
async fn handle_zkvm_prove_poker(
    Json(req): Json<ProvePokerEscrowRequest>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let id_bytes = hex::decode(req.escrow_id_hex.trim())
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid escrow_id_hex: {e}")))?;
    if id_bytes.len() != 32 {
        return Err((
            StatusCode::BAD_REQUEST,
            "escrow_id_hex must be 32 bytes (64 hex chars)".to_string(),
        ));
    }
    let mut escrow_id = [0u8; 32];
    escrow_id.copy_from_slice(&id_bytes);
    let initial_state_hash = commit_poker_initial_state(&req.spec);
    let proof = prove_poker_pvm_escrow(escrow_id, &req.spec)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(serde_json::json!({
        "initial_state_hash": hex::encode(initial_state_hash),
        "program_id": hex::encode(proof.program_id),
        "winner_seat": proof.winner_seat,
        "party_a_payout": proof.party_a_payout,
        "party_b_payout": proof.party_b_payout,
        "steps_executed": proof.steps_executed,
        "prove_ms": proof.prove_ms,
        "proof_bytes_len": proof.ligerito_proof_bytes.len(),
        "verdict_proof_hash": hex::encode(proof.verdict_proof_hash),
        "proof": proof,
    })))
}

#[cfg(feature = "poker-escrow")]
async fn handle_zkvm_verify_poker(
    State(st): State<PqHttpState>,
    Json(proof): Json<ZkVmPokerProof>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let t0 = std::time::Instant::now();
    let verdict = verify_poker_pvm_escrow(&proof)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let verify_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let registered_for_active_escrow = if let Some(rec) = g.pool.active_escrows.get(&verdict.escrow_id) {
        if rec.program_id != verdict.program_id || rec.initial_state_hash != verdict.initial_state_hash {
            return Err((
                StatusCode::BAD_REQUEST,
                "zkVM proof program_id or initial_state_hash does not match on-chain EscrowOpen".to_string(),
            ));
        }
        g.pool.register_verified_zkvm_verdict(verdict.clone());
        true
    } else {
        false
    };

    Ok(Json(serde_json::json!({
        "verified": true,
        "verify_ms": verify_ms,
        "registered_for_active_escrow": registered_for_active_escrow,
        "escrow_id": hex::encode(verdict.escrow_id),
        "program_id": hex::encode(verdict.program_id),
        "execution_trace_hash": hex::encode(verdict.execution_trace_hash),
        "verdict_proof_hash": hex::encode(verdict.verdict_proof_hash),
        "party_a_payout": verdict.party_a_payout,
        "party_b_payout": verdict.party_b_payout,
    })))
}

async fn handle_market_gov_config(
    State(st): State<PqHttpState>,
    Json(req): Json<EscrowGovernanceConfig>,
) -> std::result::Result<Json<EscrowGovernanceConfig>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let updated = g
        .marketplace
        .update_governance_config(req)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(updated))
}

async fn handle_market_court(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let active_disputes: Vec<MarketOrder> = g
        .marketplace
        .list_orders()
        .into_iter()
        .filter(|o| o.dispute.is_some())
        .collect();
    Ok(Json(serde_json::json!({
        "subcourts": g.marketplace.list_subcourts(),
        "jurors": g.marketplace.list_jurors(),
        "active_disputes": active_disputes,
        "fee_schedule": {
            "p2p_cooperative_bps": SETTLEMENT_FEE_BPS,
            "deterministic_auto_bps": 0,
            "rounds": [
                { "round": 1, "name": "Fast Panel", "jurors": R1_JURORS, "fee_bps": R1_FEE_BPS, "min_um": 5 },
                { "round": 2, "name": "Appeals Panel", "jurors": R2_JURORS, "fee_bps": R2_FEE_BPS, "min_um": 25 },
                { "round": 3, "name": "Grand Jury (Final)", "jurors": R3_JURORS, "fee_bps": R3_FEE_BPS, "min_um": 100 }
            ],
            "juror_share_bps": 7000,
            "burn_share_bps": 3000,
            "appeal_multipliers": { "winner": 1, "loser": 2 }
        }
    })))
}

async fn handle_market_juror_register(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketJurorRegisterRequest>,
) -> std::result::Result<Json<JurorProfile>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let jp = g
        .marketplace
        .register_juror(
            req.handle,
            req.subcourts,
            req.stake_um_micro,
            req.is_validator_desk,
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(jp))
}

async fn handle_market_propose_split(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketProposeSplitRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .propose_p2p_split(
            &req.order_id,
            req.proposer.unwrap_or_else(|| "buyer".to_string()),
            req.buyer_bps,
            req.note.unwrap_or_default(),
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(ord))
}

async fn handle_market_accept_split(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketAcceptSplitRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .accept_p2p_split(
            &req.order_id,
            req.acceptor.unwrap_or_else(|| "seller".to_string()),
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    push_tape(
        &mut g,
        "market",
        &ord.nft_asset_id,
        &ord.quote_asset,
        format!(
            "P2P mutual split {} ({}% buyer / {}% seller · 0% fee)",
            ord.order_id,
            ord.buyer_payout_bps.unwrap_or(0) / 100,
            (10_000 - ord.buyer_payout_bps.unwrap_or(0)) / 100
        ),
        ord.syndicate_token_id.clone(),
    );
    Ok(Json(ord))
}

async fn handle_market_auto_settle(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketOrderIdRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .auto_settle_expired(&req.order_id, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(ord))
}

async fn handle_market_evidence(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketEvidenceRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .submit_evidence(
            &req.order_id,
            req.submitter.unwrap_or_else(|| "party".to_string()),
            req.summary,
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(ord))
}

async fn handle_market_escalate(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketOrderIdRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .escalate_to_court(&req.order_id, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    push_tape(
        &mut g,
        "court",
        &ord.nft_asset_id,
        "UM",
        format!(
            "Escalated {} -> R1 Fast Panel ({} subcourt · 3% fee)",
            ord.order_id, ord.subcourt_id
        ),
        None,
    );
    Ok(Json(ord))
}

async fn handle_market_juror_commit(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketJurorCommitRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .juror_commit_vote(&req.order_id, &req.juror_id, req.commit_hash)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(ord))
}

async fn handle_market_juror_reveal(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketJurorRevealRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .juror_reveal_vote(
            &req.order_id,
            &req.juror_id,
            req.ruling_code,
            req.salt,
            req.justification.unwrap_or_default(),
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(ord))
}

async fn handle_market_court_tally(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketOrderIdRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .tally_court_round(&req.order_id, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(ord))
}

async fn handle_market_appeal_fund(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketAppealFundRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .fund_appeal(
            &req.order_id,
            &req.side,
            req.funder.unwrap_or_else(|| "crowdfunder".to_string()),
            req.amount_um_micro,
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(ord))
}

async fn handle_market_court_finalize(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketOrderIdRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let ord = g
        .marketplace
        .finalize_verdict(&req.order_id, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    push_tape(
        &mut g,
        "court",
        &ord.nft_asset_id,
        "UM",
        format!(
            "Court finalized {} -> {} ({:.2} UM fee, {:.2} UM burned)",
            ord.order_id,
            ord.status.as_str(),
            ord.court_fee_um_micro as f64 / 1_000_000.0,
            ord.fee_burned_um_micro as f64 / 1_000_000.0
        ),
        None,
    );
    Ok(Json(ord))
}

async fn handle_market_vendors(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<Vec<VendorProfile>>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    Ok(Json(g.marketplace.list_vendors()))
}

fn persist_marketplace(g: &PqBridgeState) {
    if let Ok(bytes) = postcard::to_allocvec(&g.marketplace) {
        let tmp = g.market_state_path.with_extension("postcard.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &g.market_state_path);
        }
    }
}

async fn handle_market_review(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketReviewRequest>,
) -> std::result::Result<Json<VendorProfile>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let vp = g
        .marketplace
        .submit_review(
            &req.order_id,
            &req.review_token,
            req.stars,
            req.comment.unwrap_or_default(),
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    Ok(Json(vp))
}

async fn handle_market_create(
    State(st): State<PqHttpState>,
    Json(req): Json<CreateListingParams>,
) -> std::result::Result<Json<EncryptedListing>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let listing = g
        .marketplace
        .create_listing(req, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    push_tape(
        &mut g,
        "market",
        &listing.nft_asset_id,
        &listing.quote_asset,
        format!(
            "Listed '{}' ({:.2} {} · {}/{} shares)",
            listing.title,
            listing.price_micro as f64 / 1_000_000.0,
            listing.quote_asset,
            listing.vss_threshold_k,
            listing.vss_total_n
        ),
        None,
    );
    Ok(Json(listing))
}

fn canonical_market_denom(symbol: &str) -> &str {
    match symbol.trim() {
        "UM" | "um" | "upenumbra" => "upenumbra",
        other => other,
    }
}

fn decode_hex_32(s: &str) -> std::result::Result<[u8; 32], String> {
    let raw = hex::decode(s.trim()).map_err(|e| format!("invalid 32-byte hex: {e}"))?;
    if raw.len() != 32 {
        return Err(format!("expected 32 bytes, got {}", raw.len()));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&raw);
    Ok(out)
}

async fn handle_market_buy(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketBuyRequest>,
) -> std::result::Result<Json<BuyListingReceipt>, (StatusCode, String)> {
    let escrow_hex = req.escrow_id_hex.as_deref().map(str::trim).unwrap_or("");
    if escrow_hex.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Purchase must be funded by a real on-chain shielded EscrowOpen PqTransaction via Zafu."
                .to_string(),
        ));
    }
    let escrow_id = decode_hex_32(escrow_hex).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;

    if g.linked_escrows.contains(&escrow_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "On-chain escrow_id is already linked to an existing marketplace order.".to_string(),
        ));
    }
    let listing = g
        .marketplace
        .list_public()
        .into_iter()
        .find(|l| l.listing_id == req.listing_id)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Listing not found".to_string()))?;
    let expected_asset = asset_id_from_denom(canonical_market_denom(&listing.quote_asset));
    let onchain = g.pool.active_escrows.get(&escrow_id).cloned().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "On-chain shielded escrow not found in active_escrows; submit EscrowOpen PqTransaction first."
                .to_string(),
        )
    })?;
    if onchain.asset_id != expected_asset {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "Escrow asset mismatch: listing requires {} ({}), escrow locked a different asset.",
                listing.quote_asset,
                canonical_market_denom(&listing.quote_asset)
            ),
        ));
    }
    if onchain.amount < listing.price_micro {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "Escrow underfunded: locked {} base units, listing requires {}.",
                onchain.amount, listing.price_micro
            ),
        ));
    }

    let buyer_label = req
        .buyer_label
        .or_else(|| {
            req.buyer_pq_addr
                .as_deref()
                .map(|a| a.chars().take(18).collect::<String>())
        })
        .unwrap_or_else(|| "shielded-buyer".to_string());
    let receipt = g
        .marketplace
        .buy_listing(&req.listing_id, buyer_label, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    g.order_escrows
        .insert(receipt.order.order_id.clone(), escrow_id);
    g.linked_escrows.insert(escrow_id);
    persist_marketplace(&g);
    let total_n = g.marketplace.vss_config().n;
    push_tape(
        &mut g,
        "market",
        &receipt.order.nft_asset_id,
        &receipt.order.quote_asset,
        format!(
            "Shielded escrow {} locked on-chain -> order {} ({}/{} shares) '{}'",
            hex::encode(&escrow_id[..6]),
            receipt.order.order_id,
            receipt.order.vss_shards_released,
            total_n,
            receipt.order.listing_title
        ),
        None,
    );
    Ok(Json(receipt))
}

async fn handle_market_confirm(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketConfirmRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if let Some(escrow_id) = g.order_escrows.get(&req.order_id).copied() {
        if !g.pool.settled_escrows.contains(&escrow_id) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "On-chain escrow {} is not settled yet; submit EscrowRelease PqTransaction via Zafu first.",
                    hex::encode(&escrow_id[..8])
                ),
            ));
        }
    } else if let Some(ref hex_str) = req.escrow_id_hex {
        if !hex_str.trim().is_empty() {
            let escrow_id = decode_hex_32(hex_str).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            if !g.pool.settled_escrows.contains(&escrow_id) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Provided on-chain escrow_id is not settled yet.".to_string(),
                ));
            }
        }
    }
    let order = g
        .marketplace
        .confirm_delivery(&req.order_id, now_unix_ms())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    // If this storefront listing belongs to a Syndicate, route 99% net proceeds straight into
    // that Syndicate's Permanent Keyless Treasury!
    if let Some(ref tid) = order.syndicate_token_id {
        let net_in_order_asset = order
            .price_micro
            .saturating_sub(order.price_micro.saturating_mul(SETTLEMENT_FEE_BPS) / 10_000);
        if let Some(target_quote) = g
            .launchpad
            .tokens
            .get(tid)
            .map(|t| t.quote_asset.clone())
        {
            let net_quote = swap_asset_to_quote(net_in_order_asset, &order.quote_asset, &target_quote);
            if let Some((sym, quote)) = g.launchpad.credit_storefront_revenue(tid, net_quote) {
                push_tape(
                    &mut g,
                    "revenue",
                    &sym,
                    &quote,
                    format!(
                        "Storefront sale '{}' -> +{:.2} {} to ${} keyless treasury",
                        order.listing_title,
                        net_quote as f64 / 1_000_000.0,
                        quote,
                        sym
                    ),
                    Some(tid.clone()),
                );
            }
        }
    }
    persist_marketplace(&g);
    push_tape(
        &mut g,
        "market",
        &order.nft_asset_id,
        &order.quote_asset,
        format!("Escrow released {} -> {}", order.order_id, order.seller_label),
        order.syndicate_token_id.clone(),
    );
    Ok(Json(order))
}

async fn handle_perps_markets(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<PerpSnapshot>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(g.perps.snapshot()))
}

async fn handle_perps_open(
    State(st): State<PqHttpState>,
    Json(req): Json<PerpOpenRequest>,
) -> std::result::Result<Json<PerpSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let height = g.height;
    let (pos, syndicate_fee) = g
        .perps
        .open_position(
            &req.market_id,
            req.is_long,
            req.margin_micro,
            req.leverage_x,
            height,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if let Some((ref tid, fee_share)) = syndicate_fee {
        if fee_share > 0 {
            let _ = g.launchpad.credit_storefront_revenue(tid, fee_share);
        }
    }
    let side = if pos.is_long { "LONG" } else { "SHORT" };
    push_tape(
        &mut g,
        "perp",
        &pos.market_id,
        "USDC",
        format!(
            "Opened {:.1}x {} #{} ({:.2} margin · settled in {:.1}ms)",
            pos.leverage_x,
            side,
            pos.id,
            pos.margin_micro as f64 / 1_000_000.0,
            pos.prove_ms
        ),
        syndicate_fee.map(|(tid, _)| tid),
    );
    Ok(Json(g.perps.snapshot()))
}

async fn handle_perps_margin(
    State(st): State<PqHttpState>,
    Json(req): Json<PerpAddMarginRequest>,
) -> std::result::Result<Json<PerpSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let pos = g
        .perps
        .add_margin(req.position_id, req.added_margin_micro)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    push_tape(
        &mut g,
        "perp",
        &pos.market_id,
        "USDC",
        format!(
            "Added +{:.2} isolated margin to #{} · updated ({:.1}ms)",
            req.added_margin_micro as f64 / 1_000_000.0,
            pos.id,
            pos.prove_ms
        ),
        None,
    );
    Ok(Json(g.perps.snapshot()))
}

async fn handle_perps_close(
    State(st): State<PqHttpState>,
    Json(req): Json<PerpCloseRequest>,
) -> std::result::Result<Json<PerpSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let pos = g
        .perps
        .close_position(req.position_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    push_tape(
        &mut g,
        "perp",
        &pos.market_id,
        "USDC",
        format!(
            "Closed perp #{} ({}) PnL {:+.2} USDC · payout {:.2}",
            pos.id,
            pos.status,
            pos.realized_pnl_micro as f64 / 1_000_000.0,
            pos.payout_micro as f64 / 1_000_000.0
        ),
        None,
    );
    Ok(Json(g.perps.snapshot()))
}

async fn handle_perps_mark(
    State(st): State<PqHttpState>,
    Json(req): Json<PerpMarkUpdateRequest>,
) -> std::result::Result<Json<PerpSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let liqs = g
        .perps
        .update_mark_and_sweep(&req.market_id, req.mark_price_micro)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if !liqs.is_empty() {
        push_tape(
            &mut g,
            "perp",
            &req.market_id,
            "USDC",
            format!("Auto-liquidated {} anonymous bucket(s) at mark {:.5}", liqs.len(), req.mark_price_micro as f64 / 1_000_000.0),
            None,
        );
    }
    Ok(Json(g.perps.snapshot()))
}

#[derive(serde::Deserialize)]
struct MarginOfferRequest {
    market_id: String,
    #[serde(default)]
    lender_label: String,
    lend_asset: String,
    amount_micro: u64,
    min_apr_bps: u32,
    max_leverage_x: f64,
    #[serde(default)]
    term_days: u32,
    #[serde(default)]
    offer_id_hex: Option<String>,
}

#[derive(serde::Deserialize)]
struct MarginCancelOfferRequest {
    offer_id: u64,
    #[serde(default)]
    offer_id_hex: Option<String>,
}

#[derive(serde::Deserialize)]
struct MarginOpenRequest {
    market_id: String,
    is_long: bool,
    margin_micro: u64,
    leverage_x: f64,
    #[serde(default = "default_max_apr_bps")]
    max_apr_bps: u32,
    #[serde(default)]
    owner_label: String,
    #[serde(default)]
    position_id_hex: Option<String>,
}

fn default_max_apr_bps() -> u32 {
    2_500 // 25% APR cap default
}

#[derive(serde::Deserialize)]
struct MarginAddCollateralRequest {
    position_id: u64,
    added_quote_micro: u64,
}

#[derive(serde::Deserialize)]
struct MarginCloseRequest {
    position_id: u64,
    #[serde(default)]
    position_id_hex: Option<String>,
}

#[derive(serde::Deserialize)]
struct TournamentVoteRequest {
    #[serde(default)]
    voter_label: String,
    asset_symbol: String,
    voting_power: u64,
    #[serde(default)]
    note_commitment_tag: String,
}

#[derive(serde::Deserialize)]
struct TournamentRecordLpRequest {
    lp_label: String,
    asset_symbol: String,
    #[serde(default)]
    is_validator: bool,
    volume_micro: u64,
    fees_micro: u64,
    #[serde(default)]
    depth_delta_micro: u64,
}

async fn handle_margin_markets(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<MarginSnapshot>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(g.margin.snapshot()))
}

async fn handle_pq_solvency(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let offer_id_by_hash: BTreeMap<[u8; 32], u64> = g
        .margin_offer_links
        .iter()
        .map(|(&k, &v)| (v, k))
        .collect();
    let pos_id_by_hash: BTreeMap<[u8; 32], u64> = g
        .margin_pos_links
        .iter()
        .map(|(&k, &v)| (v, k))
        .collect();
    let loan_offers: Vec<serde_json::Value> = g
        .pool
        .active_loan_offers
        .values()
        .map(|o| {
            serde_json::json!({
                "offer_id_hex": hex::encode(o.offer_id),
                "margin_offer_id": offer_id_by_hash.get(&o.offer_id).copied(),
                "asset_id": hex::encode(o.asset_id),
                "principal_locked": o.principal_locked,
                "principal_borrowed": o.principal_borrowed,
                "available": o.available(),
                "apr_bps": o.apr_bps,
                "max_leverage_bps": o.max_leverage_bps,
            })
        })
        .collect();
    let margin_positions: Vec<serde_json::Value> = g
        .pool
        .active_margin_positions
        .values()
        .map(|p| {
            serde_json::json!({
                "position_id_hex": hex::encode(p.position_id),
                "margin_position_id": pos_id_by_hash.get(&p.position_id).copied(),
                "offer_id_hex": hex::encode(p.offer_id),
                "collateral_amount": p.collateral_amount,
                "borrow_amount": p.borrow_amount,
            })
        })
        .collect();
    let treasuries: Vec<serde_json::Value> = g
        .pool
        .syndicate_treasuries
        .iter()
        .map(|((tid_h, asset_id), &bal)| {
            serde_json::json!({
                "token_id_hash": hex::encode(tid_h),
                "quote_asset_id": hex::encode(asset_id),
                "treasury_balance": bal,
                "shares_minted": g.pool.syndicate_shares_minted.get(tid_h).copied().unwrap_or(0),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "height": g.height,
        "note_count": g.pool.state_tree.len(),
        "active_escrows": g.pool.active_escrows.len(),
        "settled_escrows": g.pool.settled_escrows.len(),
        "verified_zkvm_verdicts": g.pool.verified_zkvm_verdicts.len(),
        "active_loan_offers": loan_offers,
        "active_margin_positions": margin_positions,
        "syndicate_treasuries": treasuries,
    })))
}

async fn handle_margin_post_offer(
    State(st): State<PqHttpState>,
    Json(req): Json<MarginOfferRequest>,
) -> std::result::Result<Json<MarginSnapshot>, (StatusCode, String)> {
    let offer_hex = req.offer_id_hex.as_deref().map(str::trim).unwrap_or("");
    if offer_hex.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Lending offer must be funded by a real on-chain LoanOfferOpen PqTransaction via Zafu."
                .to_string(),
        ));
    }
    let onchain_offer_id = decode_hex_32(offer_hex).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if g.linked_loan_offers.contains(&onchain_offer_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "On-chain offer_id_hex is already linked to an active lending offer.".to_string(),
        ));
    }
    let expected_asset = asset_id_from_denom(canonical_market_denom(&req.lend_asset));
    let onchain = g
        .pool
        .active_loan_offers
        .get(&onchain_offer_id)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "On-chain loan offer not found in active_loan_offers; submit LoanOfferOpen PqTransaction first."
                    .to_string(),
            )
        })?;
    if onchain.asset_id != expected_asset || onchain.principal_locked < req.amount_micro {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "On-chain LoanOfferOpen mismatch: locked {} units, requested {}.",
                onchain.principal_locked, req.amount_micro
            ),
        ));
    }

    let height = g.height;
    let offer = g
        .margin
        .post_offer(
            &req.market_id,
            req.lender_label,
            req.lend_asset,
            req.amount_micro,
            req.min_apr_bps,
            req.max_leverage_x,
            req.term_days,
            height,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    g.margin_offer_links.insert(offer.offer_id, onchain_offer_id);
    g.linked_loan_offers.insert(onchain_offer_id);
    push_tape(
        &mut g,
        "lending",
        &offer.market_id,
        &offer.lend_asset,
        format!(
            "Shielded LoanOffer {} · @{} locked {:.2} {} at {:.2}% APR (max {:.1}x)",
            hex::encode(&onchain_offer_id[..6]),
            offer.lender_label,
            offer.available_micro as f64 / 1_000_000.0,
            offer.lend_asset,
            offer.min_apr_bps as f64 / 100.0,
            offer.max_leverage_x,
        ),
        None,
    );
    Ok(Json(g.margin.snapshot()))
}

async fn handle_margin_cancel_offer(
    State(st): State<PqHttpState>,
    Json(req): Json<MarginCancelOfferRequest>,
) -> std::result::Result<Json<MarginSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if let Some(onchain_id) = g.margin_offer_links.get(&req.offer_id).copied() {
        if !g.pool.cancelled_loan_offers.contains(&onchain_id) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "On-chain loan offer {} must be cancelled via LoanOfferCancel PqTransaction in Zafu first.",
                    hex::encode(&onchain_id[..8])
                ),
            ));
        }
    } else if let Some(ref h) = req.offer_id_hex {
        if !h.trim().is_empty() {
            let parsed = decode_hex_32(h).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            if !g.pool.cancelled_loan_offers.contains(&parsed) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Provided on-chain offer_id_hex is not cancelled yet.".to_string(),
                ));
            }
        }
    }
    let _ = g
        .margin
        .cancel_offer(req.offer_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(g.margin.snapshot()))
}

async fn handle_margin_open(
    State(st): State<PqHttpState>,
    Json(req): Json<MarginOpenRequest>,
) -> std::result::Result<Json<MarginSnapshot>, (StatusCode, String)> {
    let pos_hex = req.position_id_hex.as_deref().map(str::trim).unwrap_or("");
    if pos_hex.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Margin position must be backed by a real on-chain MarginPositionOpen PqTransaction via Zafu."
                .to_string(),
        ));
    }
    let onchain_pos_id = decode_hex_32(pos_hex).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if g.linked_margin_positions.contains(&onchain_pos_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "On-chain position_id_hex is already linked to a margin position.".to_string(),
        ));
    }
    let onchain = g
        .pool
        .active_margin_positions
        .get(&onchain_pos_id)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "On-chain margin position not found in active_margin_positions; submit MarginPositionOpen PqTransaction first."
                    .to_string(),
            )
        })?;
    if onchain.collateral_amount < req.margin_micro {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "On-chain collateral underfunded: locked {}, requested {}.",
                onchain.collateral_amount, req.margin_micro
            ),
        ));
    }

    let height = g.height;
    let (pos, syn_fee) = g
        .margin
        .open_margin(
            &req.market_id,
            req.is_long,
            req.margin_micro,
            req.leverage_x,
            req.max_apr_bps,
            req.owner_label,
            height,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    g.margin_pos_links.insert(pos.id, onchain_pos_id);
    g.linked_margin_positions.insert(onchain_pos_id);
    if let Some((ref tid, fee_share)) = syn_fee {
        if fee_share > 0 {
            let _ = g.launchpad.credit_storefront_revenue(tid, fee_share);
        }
    }
    let label = if pos.is_loop_stake {
        "LOOP-STAKE"
    } else if pos.is_long {
        "LONG"
    } else {
        "SHORT"
    };
    push_tape(
        &mut g,
        "margin",
        &pos.market_id,
        &pos.debt_asset,
        format!(
            "Shielded {:.1}x {} #{} [{}] ({:.2} collateral, {:.2}% APR, {} lender(s))",
            pos.leverage_x,
            label,
            pos.id,
            hex::encode(&onchain_pos_id[..6]),
            pos.margin_micro as f64 / 1_000_000.0,
            pos.blended_apr_bps as f64 / 100.0,
            pos.matched_loans.len(),
        ),
        syn_fee.map(|(tid, _)| tid),
    );
    Ok(Json(g.margin.snapshot()))
}

async fn handle_margin_add_collateral(
    State(st): State<PqHttpState>,
    Json(req): Json<MarginAddCollateralRequest>,
) -> std::result::Result<Json<MarginSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let _ = g
        .margin
        .add_collateral(req.position_id, req.added_quote_micro)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(g.margin.snapshot()))
}

async fn handle_margin_close(
    State(st): State<PqHttpState>,
    Json(req): Json<MarginCloseRequest>,
) -> std::result::Result<Json<MarginSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    if let Some(onchain_id) = g.margin_pos_links.get(&req.position_id).copied() {
        if !g.pool.closed_margin_positions.contains(&onchain_id) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "On-chain margin position {} must be closed via MarginPositionClose PqTransaction in Zafu first.",
                    hex::encode(&onchain_id[..8])
                ),
            ));
        }
    } else if let Some(ref h) = req.position_id_hex {
        if !h.trim().is_empty() {
            let parsed = decode_hex_32(h).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            if !g.pool.closed_margin_positions.contains(&parsed) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Provided on-chain position_id_hex is not closed yet.".to_string(),
                ));
            }
        }
    }
    let height = g.height;
    let closed = g
        .margin
        .close_margin(req.position_id, height)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    push_tape(
        &mut g,
        "margin",
        &closed.market_id,
        &closed.debt_asset,
        format!(
            "Closed shielded vault #{} PnL {:+.2} · lenders repaid principal + interest",
            closed.id,
            closed.realized_pnl_micro as f64 / 1_000_000.0,
        ),
        None,
    );
    Ok(Json(g.margin.snapshot()))
}

async fn handle_tournament_status(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<LqtSnapshot>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(g.tournament.snapshot(&g.margin)))
}

async fn handle_tournament_vote(
    State(_st): State<PqHttpState>,
    Json(_req): Json<TournamentVoteRequest>,
) -> std::result::Result<Json<LqtSnapshot>, (StatusCode, String)> {
    Err((
        StatusCode::BAD_REQUEST,
        "LQT votes must be proved in zero-knowledge and submitted on-chain via Zafu (ExternalValueFlow::LqtVote PqTransaction)."
            .to_string(),
    ))
}

async fn handle_tournament_record_lp(
    State(st): State<PqHttpState>,
    Json(req): Json<TournamentRecordLpRequest>,
) -> std::result::Result<Json<LqtSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    g.tournament.record_lp_execution(
        &req.lp_label,
        &req.asset_symbol,
        req.is_validator,
        req.volume_micro,
        req.fees_micro,
        req.depth_delta_micro,
    );
    Ok(Json(g.tournament.snapshot(&g.margin)))
}

async fn handle_chat_messages(
    State(st): State<PqHttpState>,
    Query(q): Query<ChatQueryParams>,
) -> std::result::Result<Json<ChannelSnapshot>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(g.chat.view_channel(&q.token_id, q.viewer_bps, q.mute_below_bps)))
}

async fn handle_chat_send(
    State(st): State<PqHttpState>,
    Json(req): Json<ChatSendRequest>,
) -> std::result::Result<Json<ChannelSnapshot>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let _ = g
        .chat
        .send_message(
            &req.token_id,
            req.sender_label.unwrap_or_else(|| "member".to_string()),
            req.sender_bps,
            req.min_read_bps,
            req.body,
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(g.chat.view_channel(&req.token_id, req.sender_bps, 0)))
}

async fn handle_chat_verify(
    State(st): State<PqHttpState>,
    Json(req): Json<ChatVerifyRequest>,
) -> std::result::Result<Json<OwnershipTierProof>, (StatusCode, String)> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let total_supply = g
        .launchpad
        .tokens
        .get(&req.token_id)
        .map(|t| t.total_supply)
        .unwrap_or(1_000_000);
    let proof = g
        .chat
        .prove_ownership_tier(&req.token_id, req.held_shares, total_supply)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(proof))
}

async fn handle_market_dispute(
    State(st): State<PqHttpState>,
    Json(req): Json<MarketDisputeRequest>,
) -> std::result::Result<Json<MarketOrder>, (StatusCode, String)> {
    let mut g = st
        .bridge
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
    let order = g
        .marketplace
        .open_dispute(
            &req.order_id,
            req.reason.unwrap_or_default(),
            req.evidence.unwrap_or_default(),
            now_unix_ms(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    persist_marketplace(&g);
    push_tape(
        &mut g,
        "market",
        &order.nft_asset_id,
        "UM",
        format!(
            "Dispute opened {} (24h P2P negotiation @ 0% fee before R1 court)",
            order.order_id,
        ),
        None,
    );
    Ok(Json(order))
}

#[derive(Debug, serde::Deserialize)]
struct FreezeLegacyRequest {
    frozen: bool,
}

#[derive(Debug, serde::Deserialize)]
struct IbcV1RelayRequest {
    messages: Vec<serde_json::Value>,
    #[serde(default)]
    pq_fee_tx_hex: Option<String>,
}

async fn handle_ibc_v1_status(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let latest_sh = g.tm_bridge.signed_header_dto(None);
    Ok(Json(serde_json::json!({
        "consensus": "simplex-bft-with-07-tendermint-cosign",
        "ibc_v1_in_pq_pool": true,
        "legacy_v1_frozen": g.pool.legacy_v1_frozen,
        "turnstile_breaker_tripped": g.pool.turnstile_breaker_tripped,
        "turnstile_window_bps": g.pool.turnstile_window_bps,
        "height": g.height,
        "epoch": g.pool.nullifiers.current_epoch,
        "validators_hash": hex::encode(g.tm_bridge.validators_hash().as_bytes()),
        "latest_signed_height": latest_sh.as_ref().map(|s| s.height),
        "latest_block_hash": latest_sh.as_ref().map(|s| s.block_hash.clone()),
        "latest_app_hash": latest_sh.as_ref().map(|s| s.app_hash.clone()),
        "outbound_packets_count": g.pool.pending_ibcv1_packets.len(),
        "received_packets_count": g.pool.ibcv1_received_packets.len(),
        "refunded_packets_count": g.pool.ibcv1_refunded_packets.len(),
        "relayed_messages_count": g.ibc_relayed_msgs,
        "channels": [
            { "channel_id": "channel-0", "counterparty": "osmosis-1", "client_type": "07-tendermint" },
            { "channel_id": "channel-2", "counterparty": "noble-1", "client_type": "07-tendermint" },
            { "channel_id": "channel-4", "counterparty": "celestia", "client_type": "07-tendermint" },
            { "channel_id": "channel-6", "counterparty": "hydration", "client_type": "08-wasm-simplex" }
        ]
    })))
}

async fn handle_ibc_v1_reset_breaker(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (snapshot, path) = {
        let mut g = st
            .bridge
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
        g.pool.reset_turnstile_breaker();
        (postcard::to_allocvec(&g.pool).ok(), g.pq_state_path.clone())
    };
    if let Some(bytes) = snapshot {
        persist_pq_pool_fsync(&path, &bytes);
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "turnstile_breaker_tripped": false,
    })))
}

async fn handle_ibc_v1_signed_header(
    State(st): State<PqHttpState>,
    Query(params): Query<HashMap<String, String>>,
) -> std::result::Result<Json<SimplexSignedHeaderDto>, StatusCode> {
    let height = params.get("height").and_then(|s| s.parse::<u64>().ok());
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let dto = g
        .tm_bridge
        .signed_header_dto(height)
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(dto))
}

async fn handle_ibc_v1_packets(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let packets: Vec<serde_json::Value> = g
        .pool
        .pending_ibcv1_packets
        .iter()
        .map(|p| {
            serde_json::json!({
                "channel_id": p.channel_id,
                "sequence": p.sequence,
                "denom": p.denom,
                "asset_id": hex::encode(p.asset_id),
                "amount": p.amount.to_string(),
                "destination_address": p.destination_address,
                "return_address": p.return_address,
                "timeout_height": p.timeout_height,
                "timeout_timestamp": p.timeout_timestamp,
                "commitment_key": String::from_utf8_lossy(&p.commitment_key()),
                "commitment_hash": hex::encode(p.ics20_commitment_hash()),
                "ics20_json": String::from_utf8_lossy(&p.ics20_json_bytes()),
                "tx_effect_hash": hex::encode(p.tx_effect_hash),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "height": g.height,
        "count": packets.len(),
        "packets": packets,
    })))
}

async fn handle_ibc_v1_freeze_legacy(
    State(st): State<PqHttpState>,
    Json(req): Json<FreezeLegacyRequest>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (snapshot, path) = {
        let mut g = st
            .bridge
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
        g.pool.set_legacy_v1_frozen(req.frozen);
        (postcard::to_allocvec(&g.pool).ok(), g.pq_state_path.clone())
    };
    if let Some(bytes) = snapshot {
        persist_pq_pool_fsync(&path, &bytes);
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "legacy_v1_frozen": req.frozen,
        "ibc_v1_in_pq_pool": true,
    })))
}

async fn handle_ibc_v1_relay(
    State(st): State<PqHttpState>,
    Json(req): Json<IbcV1RelayRequest>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    if req.messages.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty IBC relay batch".to_string()));
    }
    if req.messages.len() > 64 {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "IBC relay batch exceeds max 64 messages".to_string(),
        ));
    }
    // Optional PQ Ligerito fee tx verification via the live Simplex PQ submit channel
    if let Some(fee_hex) = &req.pq_fee_tx_hex {
        let tx_bytes = hex::decode(fee_hex.trim())
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid pq_fee_tx_hex: {e}")))?;
        if tx_bytes.len() > 512 * 1024 {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "PQ fee tx exceeds 512 KB cap".to_string()));
        }
        let (tx_reply, rx_reply) = oneshot::channel();
        st.pq_submit
            .send(PendingPqTx {
                tx_bytes,
                encrypted_memos: Vec::new(),
                reply: tx_reply,
            })
            .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "simplex driver offline".to_string()))?;
        let res = tokio::time::timeout(Duration::from_secs(15), rx_reply)
            .await
            .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "PQ fee tx timed out".to_string()))?
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "driver dropped reply".to_string()))?;
        if !res.ok {
            return Err((
                StatusCode::BAD_REQUEST,
                res.error.unwrap_or_else(|| "PQ fee tx rejected".to_string()),
            ));
        }
    }

    // Parse raw protobuf Any messages `(type_url, value_bytes)` and execute through real Penumbra IBC!
    let mut raw_actions = Vec::with_capacity(req.messages.len());
    for msg in &req.messages {
        let type_url = msg
            .get("type_url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| (StatusCode::BAD_REQUEST, "missing type_url in IBC relay message".to_string()))?;
        let value_hex = msg
            .get("value_hex")
            .and_then(|v| v.as_str())
            .ok_or_else(|| (StatusCode::BAD_REQUEST, "missing value_hex in IBC relay message".to_string()))?;
        let value_bytes = hex::decode(value_hex.trim())
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid value_hex: {e}")))?;
        raw_actions.push((type_url.to_string(), value_bytes));
    }

    let (relay_reply, relay_rx) = oneshot::channel();
    st.ibc_relay_submit
        .send(PendingIbcRelay {
            raw_actions,
            reply: relay_reply,
        })
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "simplex driver offline".to_string()))?;
    let (height, tx_hash, events) = tokio::time::timeout(Duration::from_secs(15), relay_rx)
        .await
        .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "IBC relay execution timed out".to_string()))?
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "driver dropped IBC relay reply".to_string()))?
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let total_relayed = {
        let mut g = st
            .bridge
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".to_string()))?;
        g.ibc_relayed_msgs = g.ibc_relayed_msgs.saturating_add(req.messages.len() as u64);
        g.ibc_relayed_msgs
    };
    Ok(Json(serde_json::json!({
        "ok": true,
        "accepted_messages": req.messages.len(),
        "events_emitted": events.len(),
        "height": height,
        "tx_hash": tx_hash,
        "events": events,
        "total_relayed": total_relayed,
        "fee_mode": if req.pq_fee_tx_hex.is_some() { "ligerito-pq" } else { "relayer-pq-direct" },
    })))
}

#[derive(Debug, serde::Deserialize)]
struct TmJsonRpcRequest {
    #[serde(default)]
    id: serde_json::Value,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

fn decode_tm_tx_param(raw: &str) -> anyhow::Result<Vec<u8>> {
    use base64::Engine as _;
    let trimmed = raw.trim().trim_matches('"');
    if let Some(hex_part) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        return hex::decode(hex_part).map_err(|e| anyhow!("invalid hex tx: {e}"));
    }
    if let Ok(b) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
        return Ok(b);
    }
    hex::decode(trimmed).map_err(|e| anyhow!("invalid tx encoding (expected 0x-hex or base64): {e}"))
}

async fn handle_tm_broadcast(
    st: &PqHttpState,
    method: &str,
    tx_param: &str,
) -> anyhow::Result<serde_json::Value> {
    let tx_bytes = decode_tm_tx_param(tx_param)?;
    let hash_hex = hex::encode_upper(Sha256::digest(&tx_bytes));
    if method == "broadcast_tx_async" {
        st.v1_submit
            .send((tx_bytes, None))
            .map_err(|_| anyhow!("simplex mempool closed"))?;
        return Ok(serde_json::json!({
            "code": 0,
            "data": "",
            "log": "",
            "codespace": "",
            "hash": hash_hex,
        }));
    }
    let (tx, rx) = oneshot::channel();
    st.v1_submit
        .send((tx_bytes, Some(tx)))
        .map_err(|_| anyhow!("simplex mempool closed"))?;
    match tokio::time::timeout(Duration::from_secs(15), rx).await {
        Ok(Ok(Ok(()))) => Ok(serde_json::json!({
            "code": 0,
            "data": "",
            "log": "",
            "codespace": "",
            "hash": hash_hex,
        })),
        Ok(Ok(Err(e))) => Ok(serde_json::json!({
            "code": 1,
            "data": "",
            "log": e,
            "codespace": "penumbra",
            "hash": hash_hex,
        })),
        _ => Err(anyhow!("timed out waiting for Simplex block inclusion")),
    }
}

async fn handle_tm_jsonrpc_post(
    State(st): State<PqHttpState>,
    Json(req): Json<TmJsonRpcRequest>,
) -> Json<serde_json::Value> {
    let id = if req.id.is_null() {
        serde_json::json!(1)
    } else {
        req.id
    };
    let result = if req.method == "broadcast_tx_sync" || req.method == "broadcast_tx_async" {
        let tx_str = req
            .params
            .get("tx")
            .and_then(|v| v.as_str())
            .or_else(|| req.params.get(0).and_then(|v| v.as_str()))
            .unwrap_or("");
        handle_tm_broadcast(&st, &req.method, tx_str).await
    } else {
        match st.bridge.lock() {
            Ok(g) => g.tm_bridge.dispatch_tm_rpc(&req.method, &req.params),
            Err(_) => Err(anyhow!("bridge lock poisoned")),
        }
    };
    match result {
        Ok(res) => Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": res,
        })),
        Err(e) => Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": e.to_string(),
            }
        })),
    }
}

async fn handle_tm_jsonrpc_get(
    State(st): State<PqHttpState>,
    axum::extract::Path(method): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let result = if method == "broadcast_tx_sync" || method == "broadcast_tx_async" {
        let tx_str = params.get("tx").map(String::as_str).unwrap_or("");
        handle_tm_broadcast(&st, &method, tx_str).await
    } else {
        let params_val = serde_json::to_value(params).unwrap_or_else(|_| serde_json::json!({}));
        match st.bridge.lock() {
            Ok(g) => g.tm_bridge.dispatch_tm_rpc(&method, &params_val),
            Err(_) => Err(anyhow!("bridge lock poisoned")),
        }
    };
    match result {
        Ok(res) => Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": -1,
            "result": res,
        })),
        Err(e) => Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": -1,
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": e.to_string(),
            }
        })),
    }
}

async fn handle_pq_zoda_verify_latest(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let da = g.da_blocks.last().ok_or(StatusCode::NOT_FOUND)?;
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

#[derive(serde::Deserialize)]
struct DaBlobUploadRequest {
    blob_hash: String,
    payload_hex: String,
}

/// Global on-disk quota for stored encrypted ZODA DA pin blobs (256 MiB).
/// Prevents unbounded disk exhaustion even under coordinated max-bucket pinning.
const MAX_DA_PINS_BYTES: u64 = 256 * 1024 * 1024;

/// `GET /da/pins` — public ZODA DA pinning buckets, locked deposit solvency, and active anonymous pins.
async fn handle_da_pins(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let pins: Vec<serde_json::Value> = g
        .pool
        .da_pins
        .active
        .values()
        .map(|rec| {
            let hash_hex = hex::encode(rec.blob_hash);
            let stored = g.da_pins_dir.join(format!("{hash_hex}.bin")).exists();
            serde_json::json!({
                "blob_hash": hash_hex,
                "bucket": rec.bucket.label(),
                "max_bytes": rec.bucket.max_bytes(),
                "deposit_uum": rec.deposit_uum,
                "pinned_epoch": rec.pinned_epoch,
                "zoda_root": rec.zoda_root.map(hex::encode),
                "blob_stored": stored,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "active_count": pins.len(),
        "total_locked_deposit_uum": g.pool.da_pins.total_locked_deposit_uum,
        "stored_bytes": g.da_stored_bytes,
        "max_stored_bytes": MAX_DA_PINS_BYTES,
        "buckets": [
            { "name": "Small4Kb", "label": "4KB", "max_bytes": 4096, "deposit_uum": 1_000_000 },
            { "name": "Medium64Kb", "label": "64KB", "max_bytes": 65536, "deposit_uum": 10_000_000 },
            { "name": "Large1Mb", "label": "1MB", "max_bytes": 1_048_576, "deposit_uum": 100_000_000 },
        ],
        "pins": pins,
    })))
}

/// `POST /da/blob` — upload encrypted padded ciphertext for an ALREADY-PINNED `blob_hash`.
/// Rejects unpinned blobs (`403`), already-stored pins (`409`, anti-reupload CPU/fsync DoS),
/// oversized blobs (`413`), global disk cap overflow (`507`), and hash mismatches (`400`);
/// ZODA-encodes and persists once per pin.
async fn handle_da_blob_upload(
    State(st): State<PqHttpState>,
    Json(req): Json<DaBlobUploadRequest>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let raw_hash = hex::decode(req.blob_hash.trim())
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid blob_hash hex".into()))?;
    let blob_hash: [u8; 32] = raw_hash
        .as_slice()
        .try_into()
        .map_err(|_| (StatusCode::BAD_REQUEST, "blob_hash must be 32 bytes".into()))?;
    let hash_hex = hex::encode(blob_hash);

    // Gate BEFORE hex-decoding or ZODA-encoding: must have an active on-chain pin,
    // must NOT already be uploaded (prevents infinite re-upload CPU/disk DoS), and
    // hex length must fit within the paid bucket.
    let (max_bytes, zoda_cfg, da_dir) = {
        let g = st
            .bridge
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".into()))?;
        let rec = g.pool.da_pins.active.get(&blob_hash).ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                "blob_hash has no active shielded PinReceipt on-chain".into(),
            )
        })?;
        let blob_path = g.da_pins_dir.join(format!("{hash_hex}.bin"));
        if rec.zoda_root.is_some() || blob_path.exists() {
            return Err((
                StatusCode::CONFLICT,
                "blob already stored and ZODA-encoded for this pin".into(),
            ));
        }
        (rec.bucket.max_bytes(), g.zoda_cfg, g.da_pins_dir.clone())
    };

    let payload_hex = req.payload_hex.trim();
    if payload_hex.is_empty() || payload_hex.len() > max_bytes.saturating_mul(2) {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "payload hex length {} exceeds bucket max {} bytes",
                payload_hex.len(),
                max_bytes
            ),
        ));
    }
    let payload = hex::decode(payload_hex)
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid payload_hex".into()))?;

    if payload.is_empty() || payload.len() > max_bytes {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("payload {} bytes exceeds bucket max {max_bytes}", payload.len()),
        ));
    }
    let domain_h = blake3_hash(b"penumbra2-da-blob-v1", &payload);
    if domain_h != blob_hash {
        return Err((
            StatusCode::BAD_REQUEST,
            "payload BLAKE3('penumbra2-da-blob-v1', payload) does not match blob_hash".into(),
        ));
    }

    // Pre-check global disk quota before burning CPU on ZODA RS encoding.
    {
        let g = st
            .bridge
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".into()))?;
        if g.da_stored_bytes.saturating_add(payload.len() as u64) > MAX_DA_PINS_BYTES {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "DA pin disk quota exceeded ({} + {} > {} bytes)",
                    g.da_stored_bytes,
                    payload.len(),
                    MAX_DA_PINS_BYTES
                ),
            ));
        }
    }

    let encoded = encode_block_da(&payload, zoda_cfg)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("ZODA encode failed: {e}")))?;
    let blob_path = da_dir.join(format!("{hash_hex}.bin"));

    // Re-check pin status, duplicate guard, and disk quota under lock to close TOCTOU races.
    {
        let mut g = st
            .bridge
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned".into()))?;
        let Some(rec) = g.pool.da_pins.active.get(&blob_hash) else {
            return Err((
                StatusCode::FORBIDDEN,
                "blob_hash pin was removed before upload completed".into(),
            ));
        };
        if rec.zoda_root.is_some() || blob_path.exists() {
            return Err((
                StatusCode::CONFLICT,
                "blob already stored and ZODA-encoded for this pin".into(),
            ));
        }
        if g.da_stored_bytes.saturating_add(payload.len() as u64) > MAX_DA_PINS_BYTES {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "DA pin disk quota exceeded ({} + {} > {} bytes)",
                    g.da_stored_bytes,
                    payload.len(),
                    MAX_DA_PINS_BYTES
                ),
            ));
        }
        persist_pq_pool_fsync(&blob_path, &payload);
        if let Some(rec) = g.pool.da_pins.active.get_mut(&blob_hash) {
            rec.zoda_root = Some(encoded.zoda_root);
        }
        g.da_stored_bytes = g.da_stored_bytes.saturating_add(payload.len() as u64);
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "blob_hash": hash_hex,
        "bytes": payload.len(),
        "zoda_root": hex::encode(encoded.zoda_root),
    })))
}

/// `GET /da/blob/:hash` — fetch an actively pinned encrypted ZODA DA blob.
async fn handle_da_blob_get(
    State(st): State<PqHttpState>,
    Path(hash_hex): Path<String>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let raw_hash = hex::decode(hash_hex.trim()).map_err(|_| StatusCode::BAD_REQUEST)?;
    let blob_hash: [u8; 32] = raw_hash
        .as_slice()
        .try_into()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let (bucket_label, zoda_root, blob_path) = {
        let g = st
            .bridge
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let rec = g
            .pool
            .da_pins
            .active
            .get(&blob_hash)
            .ok_or(StatusCode::NOT_FOUND)?;
        let path = g
            .da_pins_dir
            .join(format!("{}.bin", hex::encode(blob_hash)));
        (rec.bucket.label(), rec.zoda_root, path)
    };
    let payload = std::fs::read(&blob_path).map_err(|_| StatusCode::NOT_FOUND)?;
    Ok(Json(serde_json::json!({
        "blob_hash": hex::encode(blob_hash),
        "bucket": bucket_label,
        "bytes": payload.len(),
        "zoda_root": zoda_root.map(hex::encode),
        "payload_hex": hex::encode(payload),
    })))
}

/// `GET /consensus/faults` — verified slashable Simplex equivocation faults (`DoubleNotarize`, `NullifyAndFinalize`).
async fn handle_consensus_faults(
    State(st): State<PqHttpState>,
) -> std::result::Result<Json<serde_json::Value>, StatusCode> {
    let g = st
        .bridge
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "count": g.consensus_faults.len(),
        "faults": g.consensus_faults,
    })))
}

/// Start the FULL Penumbra node (`penumbra_sdk_app::App` + gRPC/gRPC-Web `:8080` + DEX + `penumbra-2`
/// PQ shielded pool) driven directly by Commonware-style Simplex BFT + ZODA DA (no CometBFT!).
///
/// When `p2p_opts` is `Some(...)`, runs as ONE isolated-secret validator in a multi-process
/// X25519+ML-KEM-768 TCP P2P Simplex BFT + ZODA cluster replicating BOTH v1 `App` AND v2 PQ pool!
#[allow(clippy::too_many_arguments)]
pub async fn run_simplex_node(
    home: Option<PathBuf>,
    chain_id: String,
    grpc_bind: SocketAddr,
    pq_rpc_bind: SocketAddr,
    slot_ms: u64,
    validators: usize,
    seed_dex: bool,
    p2p_opts: Option<SimplexP2pOptions>,
) -> Result<()> {
    let data_dir = match home {
        Some(h) => h,
        None => std::env::temp_dir().join(format!("penumbra2-simplex-{}", now_unix_ms())),
    };
    let rocksdb_dir = data_dir.join("rocksdb");
    std::fs::create_dir_all(&rocksdb_dir)
        .with_context(|| format!("failed to create {}", rocksdb_dir.display()))?;

    let mainnet_mode = is_mainnet_mode(&chain_id);

    // Resolve validator set & keys BEFORE genesis so multi-process P2P validators derive a
    // bit-for-bit identical v1+v2 genesis JMT root without sharing any private keys.
    let (validators, mut simplex_nodes, mut identities, zoda_cfg, p2p_loaded) =
        if let Some(ref opts) = p2p_opts {
            let n = opts.peers.len();
            let validator_seed = match opts.validator_seed_file.as_deref() {
                Some(p) => Some(crate::pq::load_validator_seed_file(p, mainnet_mode)?),
                None => None,
            };
            let (validator_identities, validator_bonsai_pks) =
                match opts.validators_public_file.as_deref() {
                    Some(p) => {
                        let (ids, pks) = crate::pq::load_validators_public_bundle(p)?;
                        (Some(ids), pks)
                    }
                    None => (None, None),
                };
            let pub_ids: Vec<ValidatorIdentity> = if let Some(ref ids) = validator_identities {
                ids.clone()
            } else {
                (0..n)
                    .map(|i| {
                        SimplexValidatorNode::new(
                            i,
                            [0x10u8.wrapping_add(i as u8); 32],
                            0,
                            EPOCH_UPPER_DEPTH,
                        )
                        .public_identity()
                    })
                    .collect()
            };
            let zoda = ZodaConfig {
                k: opts.zoda_k.clamp(1, n),
                n,
            };
            // ZERO other validators' private signers in memory in P2P mode!
            (
                n,
                Vec::new(),
                pub_ids,
                zoda,
                Some((
                    opts.clone(),
                    validator_seed,
                    validator_identities,
                    validator_bonsai_pks,
                )),
            )
        } else {
            let nodes: Vec<SimplexValidatorNode> = (0..validators)
                .map(|i| SimplexValidatorNode::new(i, [0x10u8 + i as u8; 32], 0, 4))
                .collect();
            let ids: Vec<ValidatorIdentity> =
                nodes.iter().map(|n| n.public_identity()).collect();
            let zoda = ZodaConfig {
                k: 3.min(validators),
                n: validators,
            };
            (validators, nodes, ids, zoda, None)
        };

    let storage = Storage::load(rocksdb_dir, SUBSTORE_PREFIXES.to_vec())
        .await
        .context("failed to initialize cnidarium storage")?;

    let mut app = App::new(storage.latest_snapshot());
    let existing_height = storage.latest_snapshot().get_block_height().await.ok();
    let mut current_height = existing_height.unwrap_or(0);
    let mut last_app_hash = storage
        .latest_snapshot()
        .root_hash()
        .await
        .map(|r| r.0)
        .unwrap_or([0u8; 32]);
    if existing_height.is_some() && !App::is_ready(storage.latest_snapshot()).await {
        anyhow::bail!(
            "chain is HALTED for governance upgrade at height={} app_hash={} — run `pd migrate simplex-upgrade --home {}` before restarting",
            current_height,
            hex::encode(last_app_hash),
            data_dir.display()
        );
    }

    let v1_validators = if p2p_loaded.is_some() {
        load_deterministic_v1_validators(&chain_id, &identities)?
    } else {
        load_v1_validators(&data_dir, validators, existing_height.is_none())?
    };
    let v1_commit_votes = v1_commit_votes(&v1_validators);
    if existing_height.is_none() {
        let mut genesis = GenesisContent::default();
        genesis.chain_id = chain_id.clone();
        for v in &v1_validators {
            let delegation = penumbra_sdk_stake::DelegationToken::from(&v.validator.identity_key).denom();
            genesis.shielded_pool_content.allocations.push(penumbra_sdk_shielded_pool::genesis::Allocation {
                raw_amount: V1_VALIDATOR_STAKE.into(),
                raw_denom: delegation.to_string(),
                address: v.address.clone(),
            });
            genesis.shielded_pool_content.allocations.push(penumbra_sdk_shielded_pool::genesis::Allocation {
                raw_amount: V1_VALIDATOR_FEE_UM.into(),
                raw_denom: "upenumbra".to_string(),
                address: v.address.clone(),
            });
            genesis.stake_content.validators.push(v.validator.clone().into());
        }
        tracing::info!(n = v1_validators.len(), dir = %v1_validator_dir(&data_dir).display(), "penumbra-1 genesis validators");
        // genesis-only override of the governance voting period (blocks), for test networks
        if let Some(b) = std::env::var("PENUMBRA_SIMPLEX_PROPOSAL_VOTING_BLOCKS").ok().and_then(|v| v.parse::<u64>().ok()) {
            genesis.governance_content.governance_params.proposal_voting_blocks = b;
        }
        // Ensure USDC is a fixed DEX routing candidate alongside UM!
        if let Some(usdc) = REGISTRY.parse_denom(NOBLE_USDC_DENOM) {
            genesis.dex_content.dex_params.fixed_candidates.push(usdc.id());
        }
        if let Some(pzec) = REGISTRY.parse_denom("opZEC") {
            genesis.dex_content.dex_params.fixed_candidates.push(pzec.id());
        }
        if let Some(pbtc) = REGISTRY.parse_denom("pBTC") {
            genesis.dex_content.dex_params.fixed_candidates.push(pbtc.id());
        }
        app.init_chain(&AppState::Content(genesis)).await;
        if seed_dex {
            seed_initial_dex_liquidity(&mut app, &chain_id, p2p_loaded.is_some()).await?;
        }
        let root = app.commit(storage.clone()).await;
        last_app_hash = root.0;
        tracing::info!(
            %chain_id,
            app_hash = %hex::encode(last_app_hash),
            data_dir = %data_dir.display(),
            replicated_p2p = p2p_loaded.is_some(),
            "initialized full Penumbra App genesis for Simplex BFT"
        );
    }

    // Spawn the real multi-process replicated Simplex BFT + ZODA P2P driver if configured.
    let mut replicated_driver = if let Some((
        opts,
        validator_seed,
        validator_identities,
        validator_bonsai_pks,
    )) = p2p_loaded
    {
        let (handle, rx) = spawn_replicated_simplex_driver(ReplicatedP2pConfig {
            validator_index: opts.validator_index,
            p2p_bind: opts.p2p_bind,
            peers: opts.peers,
            zoda_k: opts.zoda_k,
            slot_ms,
            genesis_unix_ms: opts.genesis_unix_ms,
            nullify_timeout_ms: opts.nullify_timeout_ms,
            validator_seed,
            validator_identities,
            validator_bonsai_pks,
            epoch_upper_depth: opts.epoch_upper_depth,
            data_dir: Some(data_dir.clone()),
            mainnet_mode,
            initial_height: current_height,
            initial_app_hash: last_app_hash,
        })
        .await
        .map_err(|e| anyhow!("start replicated Simplex P2P driver: {e}"))?;
        Some((handle, rx))
    } else {
        None
    };

    let custody_info =
        CustodyEpochInfo::for_validators(0, identities.iter().map(|v| v.validator_id).collect());

    let default_stakes: Vec<u64> = if validators == 7 {
        vec![30_000, 22_000, 16_000, 12_000, 10_000, 6_000, 4_000]
    } else {
        (0..validators)
            .map(|i| ((validators - i) as u64) * 10_000)
            .collect()
    };
    let stake_pairs: Vec<(usize, u64)> = default_stakes
        .iter()
        .enumerate()
        .map(|(i, &s)| (i, s))
        .collect();
    let stake_allocation = StakeWeightedAllocation::from_stakes(&stake_pairs, 100)
        .map_err(|e| anyhow!("stake allocation: {e}"))?;

    let mut proxy_registry = EscrowProxyRegistry::new();
    let mut proxy_signers = BTreeMap::new();
    for (i, &stake) in default_stakes.iter().enumerate() {
        let root_id = identities[i].validator_id;
        proxy_registry.register_validator_vault(i, root_id, stake);
        let hot_seed = blake3_hash(b"penumbra2-initial-proxy-seed", &(i as u64).to_le_bytes());
        let hot_node = SimplexValidatorNode::new(i, hot_seed, 0, 2);
        proxy_registry
            .mint_operator_nft(
                i,
                EscrowProxyScope::OPERATOR_DEFAULT,
                hot_node.public_identity(),
                0,
                None,
                format!("escrow-box-{i}"),
            )
            .map_err(|e| anyhow!("mint initial EscrowOperatorNFT #{i}: {e}"))?;
        proxy_signers.insert(i, (hot_seed, hot_node));
    }

    tracing::info!(
        validators,
        frost_threshold = stake_allocation.threshold,
        frost_total_shares = stake_allocation.total_shares,
        "running Quantum-Recoverable stake-weighted 67-of-100 DKG (GF(2^32) + Orchard BLAKE2b + BIP-341 TapLeaf)"
    );
    let mut val_roots_buf = Vec::with_capacity(identities.len() * 16);
    for id in &identities {
        val_roots_buf.extend_from_slice(&id.epoch_root);
    }
    let validator_pq_root = blake3_hash(b"penumbra2-validator-pq-epoch-root", &val_roots_buf);
    let custody_rpc_url = std::env::var("PENUMBRA_CUSTODY_RPC_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let allow_devnet_custody = std::env::var("PENUMBRA_ALLOW_DEVNET_CUSTODY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let external_custody_only =
        (mainnet_mode || replicated_driver.is_some()) && !allow_devnet_custody;

    let (zcash_vault, zcash_frost) = if external_custody_only {
        tracing::info!(
            mainnet_mode,
            replicated_p2p = replicated_driver.is_some(),
            custody_rpc_url = custody_rpc_url.as_deref().unwrap_or("unconfigured"),
            "single-process Zcash Orchard sk custody DISABLED (external threshold custody mode)"
        );
        let zf = ZcashFrostCommittee::run_quantum_recoverable_dkg(0, stake_allocation.clone())
            .map_err(|e| anyhow!("zcash QR frost public committee init: {e}"))?;
        (None, zf)
    } else {
        let zcash_network_env =
            std::env::var("ZCASH_NETWORK").unwrap_or_else(|_| "test".to_string());
        let default_zidecar_url = if zcash_network_env.eq_ignore_ascii_case("main")
            || zcash_network_env.eq_ignore_ascii_case("mainnet")
        {
            "http://10.7.0.201:50051".to_string()
        } else {
            "http://10.7.0.202:50051".to_string()
        };
        let zcash_zidecar_url =
            std::env::var("ZCASH_ZIDECAR_URL").unwrap_or(default_zidecar_url);
        let zcash_vault_rt = crate::zcash_scanner::ZcashVaultRuntime::load_or_create(
            &data_dir,
            &zcash_network_env,
            zcash_zidecar_url.clone(),
        )
        .map_err(|e| anyhow!("init persisted Zcash Orchard vault: {e}"))?;
        tracing::info!(
            zcash_network = %zcash_vault_rt.network_label,
            zcash_ua = %zcash_vault_rt.default_ua,
            zidecar_url = %zcash_vault_rt.zidecar_url,
            routes = zcash_vault_rt.routes.len(),
            "loaded persisted Zcash Orchard devnet custody vault"
        );
        let zf = ZcashFrostCommittee::from_orchard_sk(
            0,
            stake_allocation.clone(),
            zcash_vault_rt.sk,
        )
        .map_err(|e| anyhow!("zcash QR frost DKG: {e}"))?;
        (Some(Arc::new(Mutex::new(zcash_vault_rt))), zf)
    };
    let bitcoin_frost = BitcoinTaprootCommittee::run_quantum_recoverable_dkg(
        0,
        stake_allocation.clone(),
        validator_pq_root,
    )
    .map_err(|e| anyhow!("bitcoin QR frost DKG: {e}"))?;

    let pq_state_path = data_dir.join("pq_pool_state.postcard");
    let migration_mints_path = data_dir.join("pq_migration_mints.json");
    let restored_migration_mints: Vec<MigrationMintDto> = std::fs::read(&migration_mints_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let compute_state_path = data_dir.join("compute_market.postcard");
    // P0-C Atomic Recovery: prefer Cnidarium's JMT-committed `pq_pool/snapshot` + `pq_pool/compute_snapshot`
    // (written inside the exact same RocksDB WriteBatch as `Header.app_hash` & `pq_pool/state_root`)
    // and cryptographically verify `state_commitment() == pq_pool/state_root`. Fall back to legacy
    // sidecar postcard files ONLY when upgrading an older data_dir that has no JMT snapshot yet.
    use cnidarium::StateRead as _;
    let jmt_snap = storage.latest_snapshot();
    let jmt_pool_bytes = match jmt_snap.nonverifiable_get_raw(b"pq_pool/snapshot").await.ok().flatten() {
        Some(b) => Some(b),
        None => jmt_snap.get_raw("pq_pool/snapshot").await.ok().flatten(),
    };
    let jmt_root_bytes = jmt_snap.get_raw("pq_pool/state_root").await.ok().flatten();
    let jmt_compute_bytes = match jmt_snap.nonverifiable_get_raw(b"pq_pool/compute_snapshot").await.ok().flatten() {
        Some(b) => Some(b),
        None => jmt_snap.get_raw("pq_pool/compute_snapshot").await.ok().flatten(),
    };
    let jmt_da_pins_bytes = match jmt_snap.nonverifiable_get_raw(b"pq_pool/da_pins_snapshot").await.ok().flatten() {
        Some(b) => Some(b),
        None => jmt_snap.get_raw("pq_pool/da_pins_snapshot").await.ok().flatten(),
    };
    let mut pq_pool = if let Some(bytes) = jmt_pool_bytes {
        let restored = PqShieldedPool::from_postcard_compat(&bytes)
            .ok_or_else(|| anyhow!("corrupt Cnidarium pq_pool/snapshot"))?;
        if let Some(expected_root) = jmt_root_bytes.as_deref() {
            let actual_root = restored.state_commitment();
            if expected_root != actual_root.as_slice() {
                anyhow::bail!(
                    "Cnidarium pq_pool/snapshot state_commitment mismatch: expected {}, got {}",
                    hex::encode(expected_root),
                    hex::encode(actual_root),
                );
            }
        }
        tracing::info!(
            notes = restored.state_tree.len(),
            epoch = restored.nullifiers.current_epoch,
            "restored atomic penumbra-2 PqShieldedPool state from Cnidarium JMT"
        );
        restored
    } else {
        match std::fs::read(&pq_state_path)
            .ok()
            .and_then(|bytes| PqShieldedPool::from_postcard_compat(&bytes))
        {
            Some(restored) => {
                tracing::info!(
                    path = %pq_state_path.display(),
                    notes = restored.state_tree.len(),
                    epoch = restored.nullifiers.current_epoch,
                    "restored persisted penumbra-2 PqShieldedPool state from legacy disk file"
                );
                restored
            }
            None => PqShieldedPool::new(),
        }
    };
    if let Some(bytes) = jmt_compute_bytes {
        match postcard::from_bytes::<penumbra_pq_pool::ComputeMarket>(&bytes) {
            Ok(m) => pq_pool.compute = m,
            Err(e) => anyhow::bail!("cannot decode Cnidarium pq_pool/compute_snapshot: {e}"),
        }
    } else if let Ok(bytes) = std::fs::read(&compute_state_path) {
        match postcard::from_bytes::<penumbra_pq_pool::ComputeMarket>(&bytes) {
            Ok(m) => pq_pool.compute = m,
            // never start an empty market over a file we could not read: credits would lose backing
            Err(e) => anyhow::bail!("cannot decode {}: {e}", compute_state_path.display()),
        }
    }
    if let Some(bytes) = jmt_da_pins_bytes {
        match postcard::from_bytes::<penumbra_pq_pool::DaPinRegistry>(&bytes) {
            Ok(pins) => pq_pool.da_pins = pins,
            Err(e) => anyhow::bail!("cannot decode Cnidarium pq_pool/da_pins_snapshot: {e}"),
        }
    }
    let da_pins_dir = data_dir.join("da_pins");
    let _ = std::fs::create_dir_all(&da_pins_dir);
    let initial_da_stored_bytes: u64 = std::fs::read_dir(&da_pins_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("bin"))
        .filter_map(|e| e.metadata().ok().map(|m| m.len()))
        .fold(0u64, u64::saturating_add);
    if mainnet_mode {
        pq_pool.min_security_profile = penumbra_pq_pool::SecurityProfile::Qrom128;
        if pq_pool.turnstile_window_bps == 0 {
            pq_pool.turnstile_window_bps = 1000; // 10% rolling window circuit breaker
        }
        tracing::warn!(
            chain_id = %chain_id,
            "PENUMBRA MAINNET LOCKDOWN ACTIVE: Qrom128 mandatory, public privileged mints blocked, devnet routes disabled, 10% turnstile breaker enabled"
        );
    }
    for &(_, denom, cap) in TURNSTILE_ASSETS {
        pq_pool.set_turnstile_cap(asset_id_from_denom(denom), cap);
    }

    let (v1_tx_sender, mut v1_tx_rx) =
        mpsc::unbounded_channel::<(Vec<u8>, Option<oneshot::Sender<Result<(), String>>>)>();
    let v1_tx_sender_http = v1_tx_sender.clone();
    let (pq_tx_sender, mut pq_tx_rx) = mpsc::unbounded_channel::<PendingPqTx>();
    let (faucet_sender, mut faucet_rx) = mpsc::unbounded_channel::<PendingFaucetMint>();
    let (ibc_relay_sender, mut ibc_relay_rx) = mpsc::unbounded_channel::<PendingIbcRelay>();

    let proxy_state = Arc::new(RwLock::new(SharedProxyState {
        chain_id: chain_id.clone(),
        latest_height: current_height,
        blocks: BTreeMap::new(),
        tx_index: HashMap::new(),
    }));
    let simplex_proxy = SimplexProxy {
        inner: proxy_state.clone(),
        tx_submit: v1_tx_sender,
    };

    let total_vp: u64 = default_stakes.iter().sum();
    let security_budget = EscrowSecurityBudget::default_devnet(total_vp.saturating_mul(100));

    // Seed unified On-Chain Asset Registry (Canonical core assets + TokenFactory launches)!
    let mut registry = OnChainRegistry::with_canonical_genesis(&chain_id);

    // Seed 3 live sniper-proof fair-launch tokens with realistic multi-candle OHLCV slot history!
    let mut launchpad = TokenLaunchpad::new();
    let boot_ms = now_unix_ms();
    let boot_sec = (boot_ms / 1000).max(1_700_000_000);

    // Helper: replay a sequence of buys/sells spaced 60s apart ending right before `boot_sec`
    let seed_candles = |lp: &mut TokenLaunchpad, token_id: &str, script: &[(bool, u64)]| {
        let len = script.len() as u64;
        for (idx, &(is_buy, amt)) in script.iter().enumerate() {
            let ts = boot_sec.saturating_sub((len - idx as u64) * 60);
            let _ = lp.execute_uniform_slot_batch_at(
                token_id,
                &[BatchOrder {
                    trader: if is_buy {
                        format!("shielded_buyer_{idx}")
                    } else {
                        format!("shielded_seller_{idx}")
                    },
                    is_buy,
                    amount_in: amt,
                }],
                (idx + 1) as u64,
                ts,
            );
        }
    };

    // Flagship 1602 VOC Permanent-Capital Joint-Stock Charter:
    // Permanent non-redeemable treasury + freely transferable shares + continuous secondary market
    // (Forwards / Covered Options / Isolated-Margin Shorts) + strict Limited Liability!
    if let Ok(voc) = launchpad.launch_token(
        TokenLaunchParams {
            name: "East Indies Trading Co.".to_string(),
            symbol: "VOC".to_string(),
            quote_asset: "USDC".to_string(),
            total_supply: 1_000_000,
            start_price_micro: 1_000, // 0.001 USDC/share
            end_price_micro: 6_000,   // 0.006 USDC/share
            curve: CurveType::Exponential,
            num_positions: 24,
            fee_bps: 50,
            charter_mode: CharterMode::PermanentCapital,
            subscription_target_quote: Some(250_000_000), // 250 USDC open subscription target
            permanent_treasury_bps: Some(7_000),          // 70% permanent treasury, 30% burned secondary LP
        },
        boot_ms.saturating_sub(24 * 60_000),
    ) {
        let _ = registry.register_token_factory_asset(
            &voc.token_id,
            &voc.asset_id,
            &voc.symbol,
            &voc.name,
            "Permanent-capital joint-stock company with transferable shares, dividends, and limited-liability secondary derivatives.",
            None,
            None,
            1,
        );
        // Initial 1602 public subscription allocations (leaves room for users to subscribe live too!)
        let _ = launchpad.subscribe_voc_ipo(&voc.token_id, "amsterdam_chamber".to_string(), 90_000_000, 1);
        let _ = launchpad.subscribe_voc_ipo(&voc.token_id, "zeeland_guild".to_string(), 55_000_000, 2);
        let _ = launchpad.subscribe_voc_ipo(&voc.token_id, "rotterdam_merchants".to_string(), 30_000_000, 3);
        // Active continuous secondary market candles
        seed_candles(
            &mut launchpad,
            &voc.token_id,
            &[
                (true, 18_000_000),
                (true, 24_000_000),
                (false, 8_000),
                (true, 32_000_000),
                (false, 12_000),
                (true, 41_000_000),
                (true, 29_000_000),
                (false, 9_500),
                (true, 38_000_000),
                (true, 45_000_000),
            ],
        );
        let voc_spot = launchpad
            .tokens
            .get(&voc.token_id)
            .map(|t| t.spot_price_micro)
            .unwrap_or(1_200);
        // Seed live 1609 secondary-market derivatives (strictly isolated collateral / limited liability)
        let _ = launchpad.open_derivative(
            &voc.token_id,
            DerivativeKind::CoveredCall,
            "amsterdam_desk".to_string(),
            15_000,
            (voc_spot.saturating_mul(110) / 100).max(1),
            15_000u64.saturating_mul((voc_spot.saturating_mul(110) / 100).max(1)),
            600,
            10,
        );
        let _ = launchpad.open_derivative(
            &voc.token_id,
            DerivativeKind::ShortSale,
            "le_maire_syndicate".to_string(),
            12_000,
            voc_spot,
            12_000u64.saturating_mul(voc_spot).saturating_mul(3) / 2,
            450,
            11,
        );
        let _ = launchpad.open_derivative(
            &voc.token_id,
            DerivativeKind::ForwardLong,
            "batavia_traders".to_string(),
            20_000,
            voc_spot,
            20_000u64.saturating_mul(voc_spot) / 2,
            500,
            12,
        );
        // Seed a governance Dividend Declaration proposal (keeps principal capital permanently in treasury!)
        let _ = launchpad.create_proposal(
            &voc.token_id,
            "Declare Q1 Voyage Profit Dividend (25 USDC)".to_string(),
            "Distribute 25 USDC trading profits pro-rata across transferable shares while keeping permanent capital principal untouched.".to_string(),
            GovernanceAction::DeclareDividend {
                quote_amount: 25_000_000,
            },
        );
        // Allocate portion of $VOC permanent treasury into co-owned hard assets (Bitcoin, Gold, S&P 500)
        let _ = launchpad.allocate_treasury_asset(&voc.token_id, "pBTC", 40_000_000);
        let _ = launchpad.allocate_treasury_asset(&voc.token_id, "tGOLD", 25_000_000);
        let _ = launchpad.allocate_treasury_asset(&voc.token_id, "tSPY", 20_000_000);
        // Pre-attach a Delaware DAO LLC statutory wrapper onto flagship $VOC so users see a wrapped Syndicate
        let _ = launchpad.attest_legal_entity(
            &voc.token_id,
            "Delaware DAO LLC (§ 18-1101)".to_string(),
            "East Indies Trading Co. LLC".to_string(),
            "DE-7492018".to_string(),
            "wilmington-dao-agents".to_string(),
            None,
            1,
        );
    }

    // Co-Ownership Hard Asset & Equity Syndicate ($HARD): pools capital to co-own Bitcoin, NVDA, S&P 500 & Gold
    if let Ok(hard) = launchpad.launch_token(
        TokenLaunchParams {
            name: "Hard Asset & Equity Syndicate".to_string(),
            symbol: "HARD".to_string(),
            quote_asset: "USDC".to_string(),
            total_supply: 1_000_000,
            start_price_micro: 1_000,
            end_price_micro: 5_000,
            curve: CurveType::Exponential,
            num_positions: 24,
            fee_bps: 40,
            charter_mode: CharterMode::PermanentCapital,
            subscription_target_quote: Some(400_000_000), // 400 USDC target
            permanent_treasury_bps: Some(8_000),          // 80% permanent asset treasury, 20% secondary LP
        },
        boot_ms.saturating_sub(23 * 60_000),
    ) {
        let _ = registry.register_token_factory_asset(
            &hard.token_id,
            &hard.asset_id,
            &hard.symbol,
            &hard.name,
            "Co-owned permanent-capital portfolio holding Bitcoin, tokenized NVIDIA, S&P 500, and Gold.",
            None,
            None,
            1,
        );
        let _ = launchpad.subscribe_voc_ipo(&hard.token_id, "zurich_desk".to_string(), 180_000_000, 1);
        let _ = launchpad.subscribe_voc_ipo(&hard.token_id, "singapore_coop".to_string(), 140_000_000, 2);
        let _ = launchpad.allocate_treasury_asset(&hard.token_id, "pBTC", 100_000_000);
        let _ = launchpad.allocate_treasury_asset(&hard.token_id, "tNVDA", 65_000_000);
        let _ = launchpad.allocate_treasury_asset(&hard.token_id, "tSPY", 45_000_000);
        let _ = launchpad.allocate_treasury_asset(&hard.token_id, "tGOLD", 25_000_000);
        seed_candles(
            &mut launchpad,
            &hard.token_id,
            &[
                (true, 16_000_000),
                (true, 22_000_000),
                (false, 6_000),
                (true, 28_000_000),
                (true, 34_000_000),
                (false, 8_000),
                (true, 39_000_000),
            ],
        );
        let _ = launchpad.create_proposal(
            &hard.token_id,
            "Acquire +15 USDC of Tokenized Apple (tAAPL)".to_string(),
            "Diversify co-owned treasury portfolio into tokenized Apple equity from cash reserve.".to_string(),
            GovernanceAction::AllocateTreasuryAsset {
                asset_symbol: "tAAPL".to_string(),
                quote_amount: 15_000_000,
            },
        );
    }

    // Second flagship Syndicate: Open Prover Cooperative ($COMPUTE) — permanent-capital compute syndicate
    if let Ok(comp) = launchpad.launch_token(
        TokenLaunchParams {
            name: "Open Prover Cooperative".to_string(),
            symbol: "COMPUTE".to_string(),
            quote_asset: "USDC".to_string(),
            total_supply: 2_000_000,
            start_price_micro: 500, // 0.0005 USDC/share
            end_price_micro: 3_000, // 0.0030 USDC/share
            curve: CurveType::Linear,
            num_positions: 24,
            fee_bps: 50,
            charter_mode: CharterMode::PermanentCapital,
            subscription_target_quote: Some(150_000_000), // 150 USDC target
            permanent_treasury_bps: Some(7_500),          // 75% permanent treasury, 25% secondary LP
        },
        boot_ms.saturating_sub(22 * 60_000),
    ) {
        let _ = registry.register_token_factory_asset(
            &comp.token_id,
            &comp.asset_id,
            &comp.symbol,
            &comp.name,
            "Co-operatively owned GPU proving syndicate sharing API revenue via dividends.",
            None,
            None,
            1,
        );
        let _ = launchpad.subscribe_voc_ipo(&comp.token_id, "helsinki_datacenter".to_string(), 65_000_000, 2);
        let _ = launchpad.subscribe_voc_ipo(&comp.token_id, "bangkok_operators".to_string(), 45_000_000, 3);
        let _ = launchpad.allocate_treasury_asset(&comp.token_id, "tNVDA", 35_000_000);
        let _ = launchpad.allocate_treasury_asset(&comp.token_id, "pBTC", 20_000_000);
        seed_candles(
            &mut launchpad,
            &comp.token_id,
            &[
                (true, 12_000_000),
                (true, 16_000_000),
                (false, 9_000),
                (true, 22_000_000),
                (true, 19_000_000),
                (false, 7_000),
                (true, 27_000_000),
            ],
        );
        let comp_spot = launchpad
            .tokens
            .get(&comp.token_id)
            .map(|t| t.spot_price_micro)
            .unwrap_or(650);
        let _ = launchpad.open_derivative(
            &comp.token_id,
            DerivativeKind::CashSecuredPut,
            "nordic_desk".to_string(),
            20_000,
            (comp_spot.saturating_mul(92) / 100).max(1),
            20_000u64.saturating_mul((comp_spot.saturating_mul(92) / 100).max(1)),
            500,
            12,
        );
        let _ = launchpad.create_proposal(
            &comp.token_id,
            "Expand Bangkok GPU Rack #2 (Escrow Milestone)".to_string(),
            "Fund hardware operator via 2-of-3 validator-arbitrated milestone escrow.".to_string(),
            GovernanceAction::FundNestedEscrowMilestone {
                recipient_label: "bkk-gpu-rack-operator".to_string(),
                quote_amount: 15_000_000,
            },
        );
    }

    if let Ok(zpoker) = launchpad.launch_token(
        TokenLaunchParams {
            name: "Poker Guild".to_string(),
            symbol: "POKER".to_string(),
            quote_asset: "opZEC".to_string(),
            total_supply: 1_000_000,
            start_price_micro: 100,
            end_price_micro: 1_200,
            curve: CurveType::Exponential,
            num_positions: 24,
            fee_bps: 100,
            charter_mode: CharterMode::BondingCurve,
            subscription_target_quote: None,
            permanent_treasury_bps: None,
        },
        boot_ms.saturating_sub(20 * 60_000),
    ) {
        let _ = registry.register_token_factory_asset(
            &zpoker.token_id,
            &zpoker.asset_id,
            &zpoker.symbol,
            &zpoker.name,
            "Mental poker guild backed by Penumbra 2-of-3 nested Zcash escrow.",
            None,
            None,
            1,
        );
        seed_candles(
            &mut launchpad,
            &zpoker.token_id,
            &[
                (true, 6_000_000),
                (true, 9_500_000),
                (false, 22_000),
                (true, 14_000_000),
                (true, 11_000_000),
                (false, 30_000),
                (true, 18_000_000),
                (true, 8_000_000),
                (false, 25_000),
                (true, 22_000_000),
                (true, 15_000_000),
                (false, 20_000),
                (true, 26_000_000),
                (true, 19_000_000),
                (false, 18_000),
                (true, 31_000_000),
            ],
        );
        let _ = launchpad.create_proposal(
            &zpoker.token_id,
            "Fund zk.poker Tournament Escrow Prize Pool".to_string(),
            "Allocate 0.10 opZEC from keyless treasury into a 2-of-3 Penumbra nested escrow prize pool.".to_string(),
            GovernanceAction::FundNestedEscrowMilestone {
                recipient_label: "zk.poker Sunday Main Event".to_string(),
                quote_amount: 100_000,
            },
        );
    }
    if let Ok(shield) = launchpad.launch_token(
        TokenLaunchParams {
            name: "Autonomous Agents".to_string(),
            symbol: "AGENT".to_string(),
            quote_asset: "UM".to_string(),
            total_supply: 5_000_000,
            start_price_micro: 50,
            end_price_micro: 500,
            curve: CurveType::Linear,
            num_positions: 24,
            fee_bps: 100,
            charter_mode: CharterMode::BondingCurve,
            subscription_target_quote: None,
            permanent_treasury_bps: None,
        },
        boot_ms.saturating_sub(18 * 60_000),
    ) {
        let _ = registry.register_token_factory_asset(
            &shield.token_id,
            &shield.asset_id,
            &shield.symbol,
            &shield.name,
            "Autonomous agents funded by a programmatic shareholder-governed treasury.",
            None,
            None,
            1,
        );
        seed_candles(
            &mut launchpad,
            &shield.token_id,
            &[
                (true, 15_000_000),
                (true, 22_000_000),
                (true, 18_000_000),
                (false, 120_000),
                (true, 35_000_000),
                (false, 95_000),
                (true, 40_000_000),
                (true, 28_000_000),
                (false, 110_000),
                (true, 45_000_000),
                (true, 50_000_000),
                (false, 80_000),
                (true, 62_000_000),
                (true, 55_000_000),
            ],
        );
    }
    if let Ok(fomo) = launchpad.launch_token(
        TokenLaunchParams {
            name: "FOMO Family".to_string(),
            symbol: "FOMO".to_string(),
            quote_asset: "pBTC".to_string(),
            total_supply: 1_000_000,
            start_price_micro: 20,
            end_price_micro: 300,
            curve: CurveType::Exponential,
            num_positions: 24,
            fee_bps: 100,
            charter_mode: CharterMode::BondingCurve,
            subscription_target_quote: None,
            permanent_treasury_bps: None,
        },
        boot_ms.saturating_sub(16 * 60_000),
    ) {
        let _ = registry.register_token_factory_asset(
            &fomo.token_id,
            &fomo.asset_id,
            &fomo.symbol,
            &fomo.name,
            "Zero-sniper Bitcoin-backed fair-launch community coin on Penumbra v2.",
            None,
            None,
            1,
        );
        seed_candles(
            &mut launchpad,
            &fomo.token_id,
            &[
                (true, 1_500_000),
                (true, 2_200_000),
                (false, 35_000),
                (true, 3_400_000),
                (true, 4_100_000),
                (false, 40_000),
                (true, 5_500_000),
                (true, 6_800_000),
                (false, 30_000),
                (true, 8_200_000),
                (true, 9_500_000),
                (true, 11_000_000),
            ],
        );
    }

    // Seed 1 organic DEX market-maker bid LP right below spot on each coin to demonstrate
    // that DEX market-making coexists with burned bonding-curve LPs from block 0!
    let mm_seeds: Vec<(String, u64)> = launchpad
        .tokens
        .values()
        .map(|t| (t.token_id.clone(), t.spot_price_micro))
        .collect();
    for (tid, spot) in mm_seeds {
        let mm_bid_price = (spot.saturating_mul(95) / 100).max(1);
        let _ = launchpad.add_market_maker_lp(&tid, "rotko-mm-lp".to_string(), mm_bid_price, 0, 8_000_000);
    }

    // Seed initial chain tape from the live seeded coins so the tape shows real on-chain history immediately!
    let mut initial_tape = Vec::new();
    let mut next_tape_id = 0u64;
    for tok in launchpad.tokens.values() {
        if let Some(last) = tok.recent_fills.first() {
            next_tape_id += 1;
            initial_tape.push(ChainTapeEvent {
                id: next_tape_id,
                height: last.slot_height,
                timestamp_sec: last.timestamp_sec,
                kind: if last.is_buy { "buy" } else { "sell" }.to_string(),
                symbol: tok.symbol.clone(),
                quote_asset: tok.quote_asset.clone(),
                summary: format!(
                    "{:.2} {} -> {} ${}",
                    last.amount_in as f64 / 1_000_000.0,
                    tok.quote_asset,
                    last.amount_out,
                    tok.symbol
                ),
                token_id: Some(tok.token_id.clone()),
            });
        }
    }

    let evm_qmdb_dir = std::env::temp_dir().join(format!("penumbra2-evm-qmdb-{}", now_unix_ms()));
    let evm_qmdb = penumbra_consensus_simplex::QmdbStore::open(&evm_qmdb_dir)
        .map_err(|e| anyhow!("open evm qmdb: {e}"))?;

    // Restore or seed stake-weighted 67-of-100 ZODA-VSS Encrypted Marketplace!
    let market_state_path = data_dir.join("marketplace_state.postcard");
    let market_vss_cfg = ZodaConfig {
        k: stake_allocation.threshold as usize,
        n: stake_allocation.total_shares as usize,
    };
    let marketplace = match std::fs::read(&market_state_path)
        .ok()
        .and_then(|bytes| postcard::from_bytes::<EncryptedMarketplace>(&bytes).ok())
    {
        Some(restored) => {
            tracing::info!(
                path = %market_state_path.display(),
                listings = restored.list_public().len(),
                "restored persisted stake-weighted 67-of-100 marketplace state from disk"
            );
            restored
        }
        None => {
            let voc_tid = launchpad
                .tokens
                .values()
                .find(|t| t.symbol == "VOC")
                .map(|t| t.token_id.clone());
            let compute_tid = launchpad
                .tokens
                .values()
                .find(|t| t.symbol == "COMPUTE")
                .map(|t| t.token_id.clone());
            let zpoker_tid = launchpad
                .tokens
                .values()
                .find(|t| t.symbol == "POKER")
                .map(|t| t.token_id.clone());
            let mut m = EncryptedMarketplace::new(market_vss_cfg);
            if let Some(ref tid) = voc_tid {
                m.bind_guild_syndicate_token("VOC", tid.clone());
            }
            if let Some(ref tid) = compute_tid {
                m.bind_guild_syndicate_token("COMPUTE", tid.clone());
            }
            let _ = m.create_listing(
                CreateListingParams {
                    title: "Delaware DAO LLC Formation + 1-Yr Registered Agent".to_string(),
                    description: "Wilmington, DE registered agent & filing specialist. Forms a Delaware LLC under § 18-1101 referencing your Penumbra Launchpad coin, keyless treasury vault, and shielded shareholder votes. Includes Certificate of Formation + EIN filing packet.".to_string(),
                    category: "Legal / Entity Formation".to_string(),
                    seller_label: "wilmington-dao-agents".to_string(),
                    price_micro: 490_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 600_000_000, // auto-swapped to 1,200 UM slashable bond!
                    bond_asset: Some("USDC".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(72),
                    expected_payload_hash: None,
                    syndicate_token_id: None,
                    quantity_total: 100,
                    secret_payload: "DE-AGENT=Wilmington DAO Agents LLC (1209 Orange St, Wilmington, DE 19801) | INTAKE_TOKEN=DE-181101-8842 | SIGNAL=https://intake.wilmingtondao.example/de8842 | FILE_EST=24h".to_string(),
                },
                boot_ms.saturating_sub(18 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "Delaware Corporate Counsel — § 18-1101 DAO Operating Agreement".to_string(),
                    description: "Licensed Delaware corporate attorney offering fixed-fee drafting & review of a custom DAO LLC Operating Agreement binding permanent capital, non-redeemable treasury rules, and limited-liability share transfers.".to_string(),
                    category: "Legal / Entity Formation".to_string(),
                    seller_label: "brandywine-counsel-de".to_string(),
                    price_micro: 350_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 500_000_000,
                    bond_asset: Some("USDC".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(72),
                    expected_payload_hash: None,
                    syndicate_token_id: None,
                    quantity_total: 50,
                    secret_payload: "COUNSEL=Brandywine Corporate Counsel (DE Bar #64102) | ENGAGEMENT_KEY=DE-OA-3921 | MATRIX=@counsel:brandywine.example".to_string(),
                },
                boot_ms.saturating_sub(17 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "Wyoming DUNA / DAO LLC Filing + Registered Agent".to_string(),
                    description: "Cheyenne, WY statutory specialist for Wyoming DUNA (W.S. § 17-32) and DAO LLC (W.S. § 17-31) wrappers with member limited liability and federal tax-clarity filing.".to_string(),
                    category: "Legal / Entity Formation".to_string(),
                    seller_label: "cheyenne-duna-desk".to_string(),
                    price_micro: 390_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 500_000_000,
                    bond_asset: Some("USDC".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(72),
                    expected_payload_hash: None,
                    syndicate_token_id: None,
                    quantity_total: 75,
                    secret_payload: "WY-AGENT=Cheyenne DUNA Desk (1712 Pioneer Ave, Cheyenne, WY) | DUNA_INTAKE=WY-1732-5519 | CONTACT=https://desk.wyoduna.example/5519".to_string(),
                },
                boot_ms.saturating_sub(16 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "Marshall Islands DAO LLC (MIDAO) Formation & Agent".to_string(),
                    description: "Borderless non-profit or for-profit DAO LLC under Marshall Islands statute with explicit recognition of on-chain governance and zero US nexus required.".to_string(),
                    category: "Legal / Entity Formation".to_string(),
                    seller_label: "majuro-midao-agents".to_string(),
                    price_micro: 650_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 750_000_000,
                    bond_asset: Some("USDC".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(72),
                    expected_payload_hash: None,
                    syndicate_token_id: None,
                    quantity_total: 40,
                    secret_payload: "MH-AGENT=Majuro MIDAO Filing Desk | REF=MIDAO-2026-4410 | PORTAL=https://midao-intake.example/4410".to_string(),
                },
                boot_ms.saturating_sub(15 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "GPU Prover Cluster · 30-Day API Pass".to_string(),
                    description: "Dedicated high-speed proving endpoint and API credentials delivered instantly upon purchase. 100% P2P net revenue flows to $COMPUTE syndicate treasury (0% escrow fee).".to_string(),
                    category: "Software / Keys".to_string(),
                    seller_label: "open-prover-coop".to_string(),
                    price_micro: 45_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 100_000_000,
                    bond_asset: Some("USDC".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(24),
                    expected_payload_hash: None,
                    syndicate_token_id: compute_tid,
                    quantity_total: 25,
                    secret_payload: "DEMO-API-KEY=pk_demo_9f8a44c1d2e7 | QUOTA=50000_proofs (sample encrypted payload)".to_string(),
                },
                boot_ms.saturating_sub(15 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "East Indies Trade Route & Liquidity Intelligence · Q1".to_string(),
                    description: "Encrypted maritime & cross-chain arbitrage intelligence report published by $VOC. 100% P2P net proceeds flow straight into $VOC permanent treasury.".to_string(),
                    category: "Research / Data".to_string(),
                    seller_label: "voc-research-chamber".to_string(),
                    price_micro: 35_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 120_000_000,
                    bond_asset: Some("USDC".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(24),
                    expected_payload_hash: None,
                    syndicate_token_id: voc_tid.clone(),
                    quantity_total: 40,
                    secret_payload: "VOC-Q1-DISPATCH=https://archive.syndicate.org/q1-alpha | KEY=batavia-1602-spice-991a".to_string(),
                },
                boot_ms.saturating_sub(14 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "Batavia Sovereign Hardware Key Voucher".to_string(),
                    description: "Redeemable encrypted shipping voucher for air-gapped signing hardware. Bisq-style double bond returned 100% on P2P confirmation; proceeds compound inside $VOC treasury.".to_string(),
                    category: "Hardware / Vouchers".to_string(),
                    seller_label: "voc-logistics".to_string(),
                    price_micro: 85_000_000,
                    quote_asset: "USDC".to_string(),
                    seller_bond_micro: 150_000_000,
                    bond_asset: Some("USDC".to_string()),
                    buyer_bond_micro: 15_000_000,
                    inspection_hours: Some(336),
                    expected_payload_hash: None,
                    syndicate_token_id: voc_tid,
                    quantity_total: 15,
                    secret_payload: "VOUCHER=VOC-HW-7741-BKK | FULFILLMENT_TOKEN=sh_9c841f02a3b8".to_string(),
                },
                boot_ms.saturating_sub(12 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "ZK Poker Sunday High-Roller Table Invite".to_string(),
                    description: "Private seat voucher and room invite for the Sunday high-roller tournament.".to_string(),
                    category: "Access / Tickets".to_string(),
                    seller_label: "zk-poker-guild".to_string(),
                    price_micro: 1_500_000,
                    quote_asset: "opZEC".to_string(),
                    seller_bond_micro: 5_000_000,
                    bond_asset: Some("opZEC".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(24),
                    expected_payload_hash: None,
                    syndicate_token_id: zpoker_tid,
                    quantity_total: 12,
                    secret_payload: "ROOM=zkpoker-sunday-042 | SEAT_TICKET=ZKP-9921-ALPHA | RELAY=wss://relay.zafu.pro/room/zkp042".to_string(),
                },
                boot_ms.saturating_sub(10 * 60_000),
            );
            let _ = m.create_listing(
                CreateListingParams {
                    title: "DEX Market-Making & Liquidity Dataset".to_string(),
                    description: "Quantitative research report and historical batch-auction spread models.".to_string(),
                    category: "Research / Data".to_string(),
                    seller_label: "shielded-quant".to_string(),
                    price_micro: 120_000_000,
                    quote_asset: "UM".to_string(),
                    seller_bond_micro: 250_000_000,
                    bond_asset: Some("UM".to_string()),
                    buyer_bond_micro: 0,
                    inspection_hours: Some(24),
                    expected_payload_hash: None,
                    syndicate_token_id: None,
                    quantity_total: 50,
                    secret_payload: "REPORT_URI=ipfs://bafybeigpenumbra2quant2026 | DECRYPT_PASS=alpha-7741 | CHECKSUM=sha256:8c3f91a".to_string(),
                },
                boot_ms.saturating_sub(5 * 60_000),
            );
            m
        }
    };

    // Seed Ligerito-verified Shielded Isolated-Margin Perpetuals engine (core DEX + Syndicate coins)
    let mut perps = ShieldedPerpEngine::new();
    for tok in launchpad.tokens.values() {
        if tok.charter_mode == CharterMode::PermanentCapital {
            let mid = format!("{}-{}", tok.symbol, tok.quote_asset);
            perps.register_market(
                &mid,
                &tok.symbol,
                &tok.quote_asset,
                tok.spot_price_micro,
                5,
                Some(tok.token_id.clone()),
            );
        }
    }

    // Register 100% Solvent Lending Orderbook + Spot Margin markets & Validator Loop-Staking gauges.
    // ZERO hardcoded fake lender offers or phantom LP depth — liquidity comes ONLY from real users!
    let mut margin = LendingMarginEngine::new();
    for tok in launchpad.tokens.values() {
        if tok.charter_mode == CharterMode::PermanentCapital {
            let mid = format!("{}-{}", tok.symbol, tok.quote_asset);
            margin.register_spot_market(
                &mid,
                &tok.symbol,
                &tok.quote_asset,
                tok.spot_price_micro,
                3.0,
                Some(tok.token_id.clone()),
            );
        }
    }

    // Register 5 Active Validators for Per-Validator Loop-Staking (`delUM_v / UM`) with 0 fake exit LP.
    let validator_specs: &[(&str, &str, u64, u32, u32, u32)] = &[
        ("rotko", "Rotko Networks", 1_064_000, 300, 800, 9_995),
        ("radiant", "Radiant Commons", 1_058_000, 400, 1_000, 9_990),
        ("zurich", "Zurich Relay", 1_052_000, 500, 1_000, 9_980),
        ("nordic", "Nordic Provers", 1_049_000, 450, 900, 9_985),
        ("tokyo", "Tokyo Liquidity", 1_044_000, 600, 1_000, 9_970),
    ];
    let mut tournament = PqLiquidityTournamentEngine::new();
    for &(slug, vname, rate, comm, cap, uptime) in validator_specs {
        margin.register_validator_loop_market(slug, vname, rate, 1_120, comm, cap, uptime, 0);
        let del_sym = format!("delUM_{slug}");
        tournament.register_gauge(&del_sym, &format!("{vname} ({del_sym}/UM)"), true, Some(slug.to_string()));
    }
    // Zero fake seeded LQT votes or fake LP providers — tournament tallies ONLY real on-chain
    // PqTransaction LqtVote proofs and real DexPositionOpen fills!

    // Seed tiered ownership-encrypted channels for flagship Syndicates ($VOC & $COMPUTE)
    let mut chat = TieredSyndicateChat::new();
    if let Some(voc_id) = launchpad
        .tokens
        .values()
        .find(|t| t.symbol == "VOC")
        .map(|t| t.token_id.clone())
    {
        let _ = chat.send_message(
            &voc_id,
            "visitor_desk".to_string(),
            0,
            0,
            "Welcome to #VOC — open subscription is live at 0.001 USDC/share. Anyone can read public posts; verify stake to unlock higher tiers in this same room.".to_string(),
            boot_ms.saturating_sub(12 * 60_000),
        );
        let _ = chat.send_message(
            &voc_id,
            "zeeland_holder".to_string(),
            10,
            1,
            "Subscribed 20 USDC into the charter. Tight spread on the secondary book right now.".to_string(),
            boot_ms.saturating_sub(9 * 60_000),
        );
        let _ = chat.send_message(
            &voc_id,
            "amsterdam_desk".to_string(),
            10,
            10,
            "[Members ≥ 0.1%] Q1 storefront hardware voucher batch is 60% filled — net proceeds already compounding in the permanent treasury.".to_string(),
            boot_ms.saturating_sub(6 * 60_000),
        );
        let _ = chat.send_message(
            &voc_id,
            "rotterdam_council".to_string(),
            100,
            100,
            "[Council ≥ 1%] Proposing a 25 USDC quarterly profit dividend after Delaware § 18-1101 annual filing completes. Principal remains untouched.".to_string(),
            boot_ms.saturating_sub(3 * 60_000),
        );
        let _ = chat.send_message(
            &voc_id,
            "batavia_anchor".to_string(),
            500,
            500,
            "[Anchor ≥ 5%] Negotiating dedicated liquidity desk terms and cross-venue market-making mandate for Q2 expansion.".to_string(),
            boot_ms.saturating_sub(60_000),
        );
    }
    if let Some(comp_id) = launchpad
        .tokens
        .values()
        .find(|t| t.symbol == "COMPUTE")
        .map(|t| t.token_id.clone())
    {
        let _ = chat.send_message(
            &comp_id,
            "ops_public".to_string(),
            0,
            0,
            "Welcome to #COMPUTE — Open Prover Cooperative. GPU Prover API passes are live in the Storefront tab.".to_string(),
            boot_ms.saturating_sub(8 * 60_000),
        );
        let _ = chat.send_message(
            &comp_id,
            "bangkok_rack".to_string(),
            10,
            10,
            "[Members ≥ 0.1%] Bangkok Rack #2 quotes locked at 14.8k USDC; milestone escrow proposal is open for vote.".to_string(),
            boot_ms.saturating_sub(4 * 60_000),
        );
        let _ = chat.send_message(
            &comp_id,
            "helsinki_anchor".to_string(),
            100,
            100,
            "[Council ≥ 1%] Ready to hire Wilmington Delaware agent from the Legal tab once Rack #2 vote clears.".to_string(),
            boot_ms.saturating_sub(2 * 60_000),
        );
    }

    let tm_checkpoint_path = data_dir.join("simplex_ibc_checkpoint.json");
    let mut tm_bridge = if let Ok(key_file) = std::env::var("PENUMBRA_VALIDATOR_KEYS_FILE") {
        let raw = std::fs::read_to_string(&key_file)
            .with_context(|| format!("read PENUMBRA_VALIDATOR_KEYS_FILE {key_file}"))?;
        #[derive(serde::Deserialize)]
        struct ValKeySpec {
            #[serde(default)]
            seed_hex: Option<String>,
            #[serde(default)]
            kms_url: Option<String>,
            #[serde(default)]
            pubkey_hex: Option<String>,
            voting_power: u64,
            name: String,
        }
        let kms_auth_token = std::env::var("PENUMBRA_KMS_RPC_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let specs: Vec<ValKeySpec> = serde_json::from_str(&raw)
            .with_context(|| format!("parse PENUMBRA_VALIDATOR_KEYS_FILE {key_file}"))?;
        let mut parsed_specs = Vec::with_capacity(specs.len());
        for s in specs {
            if let Some(kms_url) = s.kms_url.filter(|u| !u.trim().is_empty()) {
                let pk_hex = s.pubkey_hex.ok_or_else(|| {
                    anyhow!("validator {} specifies kms_url without pubkey_hex", s.name)
                })?;
                let b = hex::decode(pk_hex.trim())
                    .with_context(|| format!("decode pubkey_hex for {}", s.name))?;
                let pubkey_bytes: [u8; 32] = b
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow!("validator pubkey_hex must be 32 bytes for {}", s.name))?;
                parsed_specs.push(ValidatorKeySpec::RemoteKms {
                    pubkey_bytes,
                    kms_url,
                    auth_token: kms_auth_token.clone(),
                    voting_power: s.voting_power,
                    name: s.name,
                });
            } else if let Some(seed_hex) = s.seed_hex {
                let b = hex::decode(seed_hex.trim())
                    .with_context(|| format!("decode seed_hex for {}", s.name))?;
                let seed: [u8; 32] = b
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow!("validator seed_hex must be 32 bytes for {}", s.name))?;
                parsed_specs.push(ValidatorKeySpec::LocalSeed {
                    seed,
                    voting_power: s.voting_power,
                    name: s.name,
                });
            } else {
                anyhow::bail!(
                    "validator {} must specify either seed_hex or (kms_url + pubkey_hex)",
                    s.name
                );
            }
        }
        SimplexTendermintBridge::from_validator_specs(&chain_id, parsed_specs)?
    } else if mainnet_mode && std::env::var("PENUMBRA_ALLOW_DEVNET_KEYS").ok().as_deref() != Some("1") {
        anyhow::bail!(
            "PENUMBRA_MAINNET_MODE is active for chain_id={chain_id} but PENUMBRA_VALIDATOR_KEYS_FILE is not set; refusing to boot with deterministic devnet validator keys (set PENUMBRA_VALIDATOR_KEYS_FILE, or PENUMBRA_ALLOW_DEVNET_KEYS=1 for local rehearsals only)"
        );
    } else {
        SimplexTendermintBridge::new(&chain_id, validators)?
    };
    if let Ok(true) = tm_bridge.load_checkpoint(&tm_checkpoint_path) {
        tracing::info!(path = %tm_checkpoint_path.display(), "restored 07-tendermint IBC continuity checkpoint");
    }
    let encrypted_notes_path = data_dir.join("pq_encrypted_notes.json");
    let restored_encrypted_notes: Vec<PqEncryptedNoteEntry> = std::fs::read_to_string(&encrypted_notes_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let init_snap = storage.latest_snapshot();
    let initial_app_version = crate::migrate::simplex_upgrade::read_app_version(&init_snap).await;
    let initial_next_upgrade_height =
        crate::migrate::simplex_upgrade::read_next_upgrade_height(&init_snap).await;
    let pq_bridge = Arc::new(Mutex::new(PqBridgeState {
        pool: pq_pool,
        zcash_frost,
        bitcoin_frost,
        stake_allocation,
        security_budget,
        proxy_registry,
        proxy_signers,
        proxy_view: 0,
        zec_rooms: BTreeMap::new(),
        btc_rooms: BTreeMap::new(),
        room_records: BTreeMap::new(),
        seen_escrow_deposits: std::collections::HashSet::new(),
        deposits: Vec::new(),
        withdrawals: Vec::new(),
        evm_qmdb,
        seen_evm_deposits: std::collections::HashSet::new(),
        evm_deposits: Vec::new(),
        evm_withdrawals: Vec::new(),
        evm_next_seq: 0,
        migration_receipts: Vec::new(),
        migration_seq: 0,
        migration_mints: restored_migration_mints,
        launchpad,
        perps,
        margin,
        tournament,
        chat,
        market_state_path,
        marketplace,
        order_escrows: BTreeMap::new(),
        linked_escrows: std::collections::HashSet::new(),
        margin_offer_links: BTreeMap::new(),
        linked_loan_offers: std::collections::HashSet::new(),
        margin_pos_links: BTreeMap::new(),
        linked_margin_positions: std::collections::HashSet::new(),
        syndicate_treasury_accounted: BTreeMap::new(),
        registry,
        chain_tape: initial_tape,
        next_tape_id,
        custody_info,
        zoda_cfg,
        height: current_height,
        view: 0,
        slot_ms,
        nullified_slots: 0,
        last_app_hash,
        last_block_time_ms: now_unix_ms(),
        last_block_tx_count: 0,
        last_zoda_root: [0u8; 32],
        last_notarize_bytes: 0,
        last_finalize_bytes: 0,
        last_block_ms: 0.0,
        da_blocks: Vec::new(),
        tm_bridge,
        pq_state_path: pq_state_path.clone(),
        da_pins_dir: da_pins_dir.clone(),
        da_stored_bytes: initial_da_stored_bytes,
        consensus_faults: Vec::new(),
        ibc_relayed_msgs: 0,
        encrypted_notes: restored_encrypted_notes,
        app_version: initial_app_version,
        chain_halted: false,
        next_upgrade_height: initial_next_upgrade_height,
    }));

    // Spawn the Simplex BFT + ZODA driver executing BOTH real App + penumbra-2 PQ pool!
    let preverify_cache = Arc::new(Mutex::new(PreverifyCache::new(PREVERIFY_CACHE_CAP)));
    let preverify_cache_for_http = preverify_cache.clone();
    let driver_preverify_cache = preverify_cache;
    // Dedicated FIFO background writer for legacy sidecar postcard snapshots (removes fsync from block reply path).
    let (sidecar_tx, mut sidecar_rx) =
        mpsc::unbounded_channel::<(Option<Vec<u8>>, Option<Vec<u8>>)>();
    let sidecar_compute_path = compute_state_path.clone();
    let sidecar_pq_path = pq_state_path.clone();
    std::thread::Builder::new()
        .name("pq-sidecar-persist".into())
        .spawn(move || {
            while let Some((compute_bytes, pool_bytes)) = sidecar_rx.blocking_recv() {
                // compute market first: a crash between writes leaves the market at least as new as the pool
                if let Some(bytes) = compute_bytes {
                    persist_pq_pool_fsync(&sidecar_compute_path, &bytes);
                }
                if let Some(bytes) = pool_bytes {
                    persist_pq_pool_fsync(&sidecar_pq_path, &bytes);
                }
            }
        })
        .expect("spawn pq-sidecar-persist thread");
    let replicated_handle_for_http = replicated_driver.as_ref().map(|(h, _)| h.clone());
    let driver_storage = storage.clone();
    let driver_proxy = proxy_state.clone();
    let driver_bridge = pq_bridge.clone();
    let driver_chain_id = chain_id.clone();
    tokio::spawn(async move {
        let kms_http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let mut view: u64 = 0;
        let mut last_header_digest = [0u8; 32];
        let mut last_slot_time_ms: u64 = 0;
        let mut tick = tokio::time::interval(Duration::from_millis(slot_ms.max(200)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pq_overflow: VecDeque<PendingPqTx> = VecDeque::new();
        let mut p2p_v1_waiters: HashMap<Hash32, Vec<oneshot::Sender<Result<(), String>>>> =
            HashMap::new();
        let mut p2p_pq_waiters: HashMap<
            Hash32,
            Vec<(Vec<String>, oneshot::Sender<PqSubmitTxResponse>)>,
        > = HashMap::new();

        loop {
            let (
                next_height,
                block_view,
                slot_time_ms,
                header_app_hash,
                v1_batch,
                pq_batch,
                faucet_batch,
                ibc_relay_batch,
                p2p_finalized,
            ): (
                u64,
                u64,
                u64,
                Hash32,
                Vec<(Vec<u8>, Option<oneshot::Sender<Result<(), String>>>)>,
                Vec<(Vec<u8>, Vec<String>, Option<oneshot::Sender<PqSubmitTxResponse>>)>,
                Vec<PendingFaucetMint>,
                Vec<PendingIbcRelay>,
                Option<(
                    Hash32,
                    Hash32,
                    usize,
                    usize,
                    u64,
                    Vec<ConsensusFaultEvidence>,
                    oneshot::Sender<Hash32>,
                )>,
            ) = if let Some((ref p2p_handle, ref mut p2p_block_rx)) = replicated_driver {
                let blk = loop {
                    tokio::select! {
                        Some((tx_bytes, reply)) = v1_tx_rx.recv() => {
                            let k = blake3_hash(b"penumbra2-p2p-v1-waiter", &tx_bytes);
                            if let Some(r) = reply {
                                p2p_v1_waiters.entry(k).or_default().push(r);
                            }
                            p2p_handle.gossip_v1_tx(tx_bytes);
                        }
                        Some(item) = pq_tx_rx.recv() => {
                            let k = blake3_hash(b"penumbra2-p2p-pq-waiter", &item.tx_bytes);
                            p2p_pq_waiters
                                .entry(k)
                                .or_default()
                                .push((item.encrypted_memos, item.reply));
                            p2p_handle.gossip_pq_tx(item.tx_bytes);
                        }
                        Some(item) = faucet_rx.recv() => {
                            let _ = item.reply.send(Err(
                                "local faucet mint disabled in replicated multi-process P2P consensus mode".to_string()
                            ));
                        }
                        Some(item) = ibc_relay_rx.recv() => {
                            let _ = item.reply.send(Err(
                                "local-only ibc relay disabled in replicated multi-process P2P consensus mode".to_string()
                            ));
                        }
                        maybe_blk = p2p_block_rx.recv() => {
                            match maybe_blk {
                                Some(b) => break b,
                                None => return,
                            }
                        }
                    }
                };
                let mut v1_items = Vec::with_capacity(blk.v1_txs.len());
                for tx_bytes in blk.v1_txs {
                    let k = blake3_hash(b"penumbra2-p2p-v1-waiter", &tx_bytes);
                    let reply = p2p_v1_waiters
                        .get_mut(&k)
                        .and_then(|v| if v.is_empty() { None } else { Some(v.remove(0)) });
                    if p2p_v1_waiters.get(&k).map(|v| v.is_empty()).unwrap_or(false) {
                        p2p_v1_waiters.remove(&k);
                    }
                    v1_items.push((tx_bytes, reply));
                }
                let mut pq_items = Vec::with_capacity(blk.pq_txs.len());
                for tx_bytes in blk.pq_txs {
                    let k = blake3_hash(b"penumbra2-p2p-pq-waiter", &tx_bytes);
                    let (memos, reply) = match p2p_pq_waiters
                        .get_mut(&k)
                        .and_then(|v| if v.is_empty() { None } else { Some(v.remove(0)) })
                    {
                        Some((m, r)) => (m, Some(r)),
                        None => (Vec::new(), None),
                    };
                    if p2p_pq_waiters.get(&k).map(|v| v.is_empty()).unwrap_or(false) {
                        p2p_pq_waiters.remove(&k);
                    }
                    pq_items.push((tx_bytes, memos, reply));
                }
                last_slot_time_ms = blk.slot_time_ms;
                (
                    blk.height,
                    blk.view,
                    blk.slot_time_ms,
                    blk.prev_app_hash,
                    v1_items,
                    pq_items,
                    Vec::new(),
                    Vec::new(),
                    Some((
                        blk.header_digest,
                        blk.zoda_root,
                        blk.notarize_bytes,
                        blk.finalize_bytes,
                        blk.nullified_slots,
                        blk.faults,
                        blk.commit_ack,
                    )),
                )
            } else {
                tick.tick().await;
                let next_height = current_height + 1;
                // Enforce strictly monotonic block timestamps for 07-tendermint light client safety
                let slot_time_ms = now_unix_ms().max(last_slot_time_ms.saturating_add(1));
                last_slot_time_ms = slot_time_ms;
                // Capture pre-commit JMT root (JMT(H-1)): CometBFT ABCI embeds JMT(H-1) in Header(H).app_hash
                // so Header(H+1).app_hash == JMT(H), matching Penumbra IBC proof_height = H + 1!
                let header_app_hash = last_app_hash;

                // Drain all queued v1 gRPC txs & penumbra-2 PQ txs into this 3s JAM slot batch!
                let mut v1_batch = Vec::new();
                while let Ok(item) = v1_tx_rx.try_recv() {
                    v1_batch.push(item);
                }
                let max_pq_txs = effective_max_block_pq_txs();
                let max_pq_bytes = effective_max_block_pq_bytes();
                let mut pq_batch = Vec::new();
                let mut pq_batch_bytes = 0usize;
                while pq_batch.len() < max_pq_txs {
                    let next_item = match pq_overflow.pop_front() {
                        Some(item) => item,
                        None => match pq_tx_rx.try_recv() {
                            Ok(item) => item,
                            Err(_) => break,
                        },
                    };
                    if !pq_batch.is_empty()
                        && pq_batch_bytes.saturating_add(next_item.tx_bytes.len()) > max_pq_bytes
                    {
                        pq_overflow.push_front(next_item);
                        break;
                    }
                    pq_batch_bytes = pq_batch_bytes.saturating_add(next_item.tx_bytes.len());
                    pq_batch.push((next_item.tx_bytes, next_item.encrypted_memos, Some(next_item.reply)));
                }
                let mut faucet_batch = Vec::new();
                while let Ok(item) = faucet_rx.try_recv() {
                    faucet_batch.push(item);
                }
                let mut ibc_relay_batch = Vec::new();
                while let Ok(item) = ibc_relay_rx.try_recv() {
                    ibc_relay_batch.push(item);
                }
                (
                    next_height,
                    view,
                    slot_time_ms,
                    header_app_hash,
                    v1_batch,
                    pq_batch,
                    faucet_batch,
                    ibc_relay_batch,
                    None,
                )
            };
            view = block_view;
            let t0 = Instant::now();

            let begin_req = match make_begin_block(&driver_chain_id, next_height, slot_time_ms, header_app_hash, &v1_commit_votes) {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!(?e, "failed to construct BeginBlock");
                    continue;
                }
            };
            let mut block_ibc_events: Vec<tendermint::abci::Event> = Vec::new();
            let begin_events = app.begin_block(&begin_req).await;
            block_ibc_events.extend(begin_events);

            // 0. Mint real old-pool (penumbra-1) testnet faucet shielded notes into this block!
            let mut faucet_results: Vec<(
                oneshot::Sender<Result<FaucetResponse, String>>,
                Result<FaucetResponse, String>,
            )> = Vec::with_capacity(faucet_batch.len());
            for item in faucet_batch {
                let mut minted = Vec::with_capacity(item.notes.len());
                let mut mint_err: Option<String> = None;
                for (symbol, meta, amt, display_amount) in &item.notes {
                    app.register_asset_denom(meta).await;
                    let val = SdkValue {
                        amount: Amount::from(*amt as u128),
                        asset_id: meta.id(),
                    };
                    match app.mint_testnet_note(val, &item.address).await {
                        Ok(()) => {
                            minted.push(FaucetMintedItem {
                                symbol: symbol.clone(),
                                denom: meta.base_denom().denom.clone(),
                                amount_base: *amt,
                                display_amount: display_amount.clone(),
                            });
                        }
                        Err(e) => {
                            mint_err = Some(format!("mint {symbol}: {e}"));
                            break;
                        }
                    }
                }
                match mint_err {
                    None => {
                        if let Ok(mut bg) = driver_bridge.lock() {
                            let short_addr: String = item.address_str.chars().take(18).collect();
                            let summary_items: Vec<String> =
                                minted.iter().map(|m| m.display_amount.clone()).collect();
                            push_tape(
                                &mut bg,
                                "faucet",
                                "UM",
                                "penumbra-1",
                                format!("Minted {} -> {}...", summary_items.join(" + "), short_addr),
                                None,
                            );
                        }
                        faucet_results.push((
                            item.reply,
                            Ok(FaucetResponse {
                                ok: true,
                                address: item.address_str,
                                height: next_height,
                                minted,
                            }),
                        ));
                    }
                    Some(e) => {
                        faucet_results.push((item.reply, Err(e)));
                    }
                }
            }

            let mut included_tx_blobs: Vec<Vec<u8>> = Vec::new();

            // 1. Execute standard Penumbra transactions against real App
            for (tx_bytes, reply) in v1_batch {
                let res = app.deliver_tx_bytes(&tx_bytes).await;
                match res {
                    Ok(events) => {
                        block_ibc_events.extend(events);
                        included_tx_blobs.push(tx_bytes);
                        if let Some(r) = reply {
                            let _ = r.send(Ok(()));
                        }
                    }
                    Err(e) => {
                        // full cause chain: the outer context alone ("failed to deliver
                        // transaction") does not say which check refused it
                        let msg = format!("{e:#}");
                        tracing::warn!(error = %msg, "penumbra-1 transaction rejected");
                        if let Some(r) = reply {
                            let _ = r.send(Err(msg));
                        }
                    }
                }
            }

            // Governance switch (shieldedPoolParams.pqPublicBridgeMintsFrozen): refuse public
            // bridge/IBC mint flows on every network. Consensus-verified deposit mints are unaffected.
            let public_bridge_mints_frozen = {
                use penumbra_sdk_shielded_pool::component::StateReadExt as _;
                driver_storage
                    .latest_snapshot()
                    .get_shielded_pool_params()
                    .await
                    .map(|p| p.pq_public_bridge_mints_frozen)
                    .unwrap_or(false)
            };
            // 2. Execute penumbra-2 PQ transactions (CheckTx preverify cache + parallel verify for misses)
            let n_pq_batch = pq_batch.len();
            let t_verify_par = Instant::now();
            let mut verify_cache_hits = 0usize;
            let preverified: Vec<Result<(PqTransaction, penumbra_pq_pool::TxVerifyMetrics), String>> =
                if n_pq_batch == 0 {
                    Vec::new()
                } else {
                    let (snap_anchors, snap_min_profile) = match driver_bridge.lock() {
                        Ok(g) => (g.pool.valid_anchors.clone(), g.pool.min_security_profile),
                        Err(_) => (std::collections::BTreeSet::new(), penumbra_pq_pool::SecurityProfile::Classical100),
                    };
                    let mut slots: Vec<Option<Result<(PqTransaction, penumbra_pq_pool::TxVerifyMetrics), String>>> =
                        (0..n_pq_batch).map(|_| None).collect();
                    let mut misses: Vec<(usize, Vec<u8>)> = Vec::new();
                    {
                        let mut cache_guard = driver_preverify_cache.lock().ok();
                        for (idx, (bytes, _, _)) in pq_batch.iter().enumerate() {
                            let key = blake3_hash(b"penumbra2-pq-preverify", bytes);
                            let hit = cache_guard
                                .as_mut()
                                .and_then(|c| c.take_if_valid(&key, &snap_anchors, snap_min_profile));
                            if let Some(val) = hit {
                                verify_cache_hits += 1;
                                slots[idx] = Some(Ok(val));
                            } else {
                                misses.push((idx, bytes.clone()));
                            }
                        }
                    }
                    if !misses.is_empty() {
                        let n_workers = std::thread::available_parallelism()
                            .map(|n| n.get())
                            .unwrap_or(4)
                            .min(misses.len())
                            .max(1);
                        let miss_results: Vec<(usize, Result<(PqTransaction, penumbra_pq_pool::TxVerifyMetrics), String>)> =
                            tokio::task::spawn_blocking(move || {
                                let chunk_size = (misses.len() + n_workers - 1) / n_workers;
                                let mut out = Vec::with_capacity(misses.len());
                                std::thread::scope(|s| {
                                    let mut handles = Vec::with_capacity(n_workers);
                                    for chunk in misses.chunks(chunk_size) {
                                        let anchors = &snap_anchors;
                                        handles.push(s.spawn(move || {
                                            chunk
                                                .iter()
                                                .map(|(idx, bytes)| {
                                                    let res = if bytes.len() > 512 * 1024 {
                                                        Err("PQ transaction exceeds 512 KB byte cap".to_string())
                                                    } else {
                                                        match postcard::from_bytes::<PqTransaction>(bytes) {
                                                            Ok(tx) => penumbra_pq_pool::verify_tx_independent_with_min_profile(
                                                                &tx,
                                                                anchors,
                                                                snap_min_profile,
                                                                |_| false,
                                                            )
                                                            .map(|metrics| (tx, metrics))
                                                            .map_err(|e| e.to_string()),
                                                            Err(e) => Err(format!("decode PqTransaction: {e:?}")),
                                                        }
                                                    };
                                                    (*idx, res)
                                                })
                                                .collect::<Vec<_>>()
                                        }));
                                    }
                                    for h in handles {
                                        if let Ok(part) = h.join() {
                                            out.extend(part);
                                        }
                                    }
                                });
                                out
                            })
                            .await
                            .unwrap_or_else(|e| {
                                (0..n_pq_batch)
                                    .map(|i| (i, Err(format!("parallel verify join error: {e}"))))
                                    .collect()
                            });
                        for (idx, res) in miss_results {
                            if idx < slots.len() {
                                slots[idx] = Some(res);
                            }
                        }
                    }
                    slots
                        .into_iter()
                        .map(|s| s.unwrap_or_else(|| Err("missing preverify slot".to_string())))
                        .collect()
                };
            let verify_par_ms = if n_pq_batch > 0 {
                t_verify_par.elapsed().as_secs_f64() * 1000.0
            } else {
                0.0
            };
            let mut commit_ms = 0.0f64;
            let mut dex_ms = 0.0f64;
            let batch_tree_start = driver_bridge
                .lock()
                .map(|g| g.pool.state_tree.len())
                .unwrap_or(0);
            let mut batch_any_committed = false;
            let mut encrypted_notes_dirty = false;
            let mut pq_results: Vec<(
                Option<oneshot::Sender<PqSubmitTxResponse>>,
                Result<(u64, usize), String>,
            )> = Vec::with_capacity(n_pq_batch);
            for ((pq_tx_bytes, pq_encrypted_memos, pq_reply), pre_res) in
                pq_batch.into_iter().zip(preverified.into_iter())
            {
                let mut dex_swaps_to_route = Vec::new();
                let mut dex_positions_to_open = Vec::new();
                let mut ibc_packets_to_commit: Vec<(String, u64, [u8; 32], String, u64, u64, u64, String, u64)> =
                    Vec::new();
                let t_commit = Instant::now();
                let apply_res = match pre_res {
                    Err(e) => Err(e),
                    Ok((pq_tx, verify_metrics)) => {
                        match driver_bridge.lock() {
                            Ok(mut g) => {
                                let first_pos = g.pool.state_tree.len();
                                let prev_ibc_len = g.pool.pending_ibcv1_packets.len();
                                let out_count = pq_tx.body.output_commitments.len();
                                let mut apply_policy = if mainnet_mode {
                                    penumbra_pq_pool::TxApplyPolicy::mainnet()
                                } else {
                                    penumbra_pq_pool::TxApplyPolicy::devnet()
                                };
                                if public_bridge_mints_frozen {
                                    apply_policy.allow_privileged_mints = false;
                                }
                                g.pool.compute.height = next_height;
                                match g.pool.apply_tx_preverified_deferred(&pq_tx, apply_policy, verify_metrics) {
                                    Ok(_) => {
                                            batch_any_committed = true;
                                            if !pq_encrypted_memos.is_empty() {
                                                for (idx, cm) in pq_tx
                                                    .body
                                                    .output_commitments
                                                    .iter()
                                                    .enumerate()
                                                {
                                                    if let Some(memo_hex) =
                                                        pq_encrypted_memos.get(idx)
                                                    {
                                                        if !memo_hex.trim().is_empty() {
                                                            g.encrypted_notes.push(
                                                                PqEncryptedNoteEntry {
                                                                    position: first_pos
                                                                        .saturating_add(idx as u64),
                                                                    height: next_height,
                                                                    commitment_hex: hex::encode(cm),
                                                                    memo_hex: memo_hex
                                                                        .trim()
                                                                        .to_string(),
                                                                },
                                                            );
                                                            encrypted_notes_dirty = true;
                                                        }
                                                    }
                                                }
                                            }
                                            for pkt in &g.pool.pending_ibcv1_packets[prev_ibc_len..] {
                                                let ics20_json =
                                                    String::from_utf8_lossy(&pkt.ics20_json_bytes())
                                                        .into_owned();
                                                ibc_packets_to_commit.push((
                                                    pkt.channel_id.clone(),
                                                    pkt.sequence,
                                                    pkt.ics20_commitment_hash(),
                                                    ics20_json,
                                                    pkt.timeout_revision_number,
                                                    pkt.timeout_height,
                                                    pkt.timeout_timestamp,
                                                    pkt.denom.clone(),
                                                    pkt.amount,
                                                ));
                                            }
                                            for sw in &pq_tx.body.swaps {
                                                if let (Some(a1), Some(a2)) = (
                                                    map_pq_asset_to_sdk_id(&sw.asset_1),
                                                    map_pq_asset_to_sdk_id(&sw.asset_2),
                                                ) {
                                                    if a1 != a2 {
                                                        dex_swaps_to_route.push((
                                                            a1,
                                                            a2,
                                                            sw.delta_1_i,
                                                            sw.delta_2_i,
                                                        ));
                                                    }
                                                }
                                            }
                                            for flow in &pq_tx.body.external_flows {
                                                match flow {
                                                    ExternalValueFlow::DexPositionOpen {
                                                        asset_1,
                                                        asset_2,
                                                        r1,
                                                        r2,
                                                        p,
                                                        q,
                                                        fee_bps,
                                                        nonce,
                                                        ..
                                                    } => {
                                                        if let (Some(a1), Some(a2)) = (
                                                            map_pq_asset_to_sdk_id(asset_1),
                                                            map_pq_asset_to_sdk_id(asset_2),
                                                        ) {
                                                            if a1 != a2 {
                                                                dex_positions_to_open.push((
                                                                    a1, a2, *r1, *r2, *p, *q, *fee_bps,
                                                                ));
                                                                let gauge_sym = g
                                                                    .tournament
                                                                    .gauges
                                                                    .keys()
                                                                    .find(|sym| {
                                                                        let aid = asset_id_from_denom(sym);
                                                                        aid == *asset_1 || aid == *asset_2
                                                                    })
                                                                    .cloned()
                                                                    .unwrap_or_else(|| "USDC".to_string());
                                                                let lp_tag = format!("lp_{}", hex::encode(&nonce[..4]));
                                                                let depth = r1.saturating_add(*r2);
                                                                g.tournament.record_lp_execution(
                                                                    &lp_tag,
                                                                    &gauge_sym,
                                                                    false,
                                                                    depth,
                                                                    depth.saturating_mul(*fee_bps as u64) / 10_000,
                                                                    depth,
                                                                );
                                                            }
                                                        }
                                                    }
                                                    ExternalValueFlow::LqtVote {
                                                        incentivized_asset,
                                                        voting_power,
                                                        vote_nullifier,
                                                        ..
                                                    } => {
                                                        let gauge_sym = g
                                                            .tournament
                                                            .gauges
                                                            .keys()
                                                            .find(|sym| {
                                                                asset_id_from_denom(sym) == *incentivized_asset
                                                            })
                                                            .cloned()
                                                            .unwrap_or_else(|| "USDC".to_string());
                                                        let nf_hex = hex::encode(&vote_nullifier[..8]);
                                                        if let Ok(entry) = g.tournament.cast_vote(
                                                            format!("pq_{nf_hex}"),
                                                            &gauge_sym,
                                                            *voting_power,
                                                            &nf_hex,
                                                        ) {
                                                            push_tape(
                                                                &mut g,
                                                                "tournament",
                                                                &entry.voted_asset,
                                                                "UM",
                                                                format!(
                                                                    "ZK LQT epoch #{} vote: {} power -> {}",
                                                                    entry.epoch, entry.voting_power, entry.voted_asset
                                                                ),
                                                                None,
                                                            );
                                                        }
                                                    }
                                                    ExternalValueFlow::EscrowOpen {
                                                        escrow_id,
                                                        amount,
                                                        ..
                                                    } => {
                                                        push_tape(
                                                            &mut g,
                                                            "escrow",
                                                            &hex::encode(&escrow_id[..6]),
                                                            "PQ",
                                                            format!(
                                                                "Shielded EscrowOpen {} ({} base units locked on-chain)",
                                                                hex::encode(&escrow_id[..6]),
                                                                amount
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    ExternalValueFlow::DaPin {
                                                        blob_hash,
                                                        bucket,
                                                        ..
                                                    } => {
                                                        push_tape(
                                                            &mut g,
                                                            "da",
                                                            &hex::encode(&blob_hash[..6]),
                                                            "UM",
                                                            format!(
                                                                "Shielded ZODA DA Pin {} ({} bucket, {} uUM refundable deposit)",
                                                                hex::encode(&blob_hash[..6]),
                                                                bucket.label(),
                                                                bucket.deposit_uum()
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    ExternalValueFlow::DaUnpin {
                                                        blob_hash,
                                                        bucket,
                                                        ..
                                                    } => {
                                                        let blob_path = g
                                                            .da_pins_dir
                                                            .join(format!("{}.bin", hex::encode(blob_hash)));
                                                        let removed_bytes = std::fs::metadata(&blob_path)
                                                            .map(|m| m.len())
                                                            .unwrap_or(0);
                                                        if std::fs::remove_file(&blob_path).is_ok() {
                                                            g.da_stored_bytes = g
                                                                .da_stored_bytes
                                                                .saturating_sub(removed_bytes);
                                                        }
                                                        push_tape(
                                                            &mut g,
                                                            "da",
                                                            &hex::encode(&blob_hash[..6]),
                                                            "UM",
                                                            format!(
                                                                "Shielded ZODA DA Unpin {} ({} GC'd, {} uUM deposit refunded)",
                                                                hex::encode(&blob_hash[..6]),
                                                                bucket.label(),
                                                                bucket.deposit_uum()
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    ExternalValueFlow::EscrowRelease {
                                                        escrow_id,
                                                        party_a_payout,
                                                        party_b_payout,
                                                        ..
                                                    } => {
                                                        push_tape(
                                                            &mut g,
                                                            "escrow",
                                                            &hex::encode(&escrow_id[..6]),
                                                            "PQ",
                                                            format!(
                                                                "Shielded EscrowRelease {} (0% P2P: A={}, B={})",
                                                                hex::encode(&escrow_id[..6]),
                                                                party_a_payout,
                                                                party_b_payout
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    ExternalValueFlow::EscrowZkSettle {
                                                        escrow_id,
                                                        party_a_payout,
                                                        party_b_payout,
                                                        ..
                                                    } => {
                                                        push_tape(
                                                            &mut g,
                                                            "escrow",
                                                            &hex::encode(&escrow_id[..6]),
                                                            "zkVM",
                                                            format!(
                                                                "PolkaVM+Ligerito EscrowZkSettle {} (A={}, B={})",
                                                                hex::encode(&escrow_id[..6]),
                                                                party_a_payout,
                                                                party_b_payout
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    ExternalValueFlow::LoanOfferOpen {
                                                        offer_id,
                                                        amount,
                                                        apr_bps,
                                                        ..
                                                    } => {
                                                        push_tape(
                                                            &mut g,
                                                            "lending",
                                                            &hex::encode(&offer_id[..6]),
                                                            "PQ",
                                                            format!(
                                                                "On-chain LoanOfferOpen {} ({} locked @ {:.2}% APR)",
                                                                hex::encode(&offer_id[..6]),
                                                                amount,
                                                                *apr_bps as f64 / 100.0
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    ExternalValueFlow::MarginPositionOpen {
                                                        position_id,
                                                        collateral_amount,
                                                        borrow_amount,
                                                        ..
                                                    } => {
                                                        push_tape(
                                                            &mut g,
                                                            "margin",
                                                            &hex::encode(&position_id[..6]),
                                                            "PQ",
                                                            format!(
                                                                "On-chain MarginPositionOpen {} (col={}, borrow={})",
                                                                hex::encode(&position_id[..6]),
                                                                collateral_amount,
                                                                borrow_amount
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    ExternalValueFlow::SyndicateSubscribe {
                                                        token_id_hash,
                                                        quote_amount,
                                                        share_amount,
                                                        ..
                                                    } => {
                                                        push_tape(
                                                            &mut g,
                                                            "syndicate",
                                                            &hex::encode(&token_id_hash[..6]),
                                                            "PQ",
                                                            format!(
                                                                "On-chain SyndicateSubscribe {} (quote={}, shares={})",
                                                                hex::encode(&token_id_hash[..6]),
                                                                quote_amount,
                                                                share_amount
                                                            ),
                                                            None,
                                                        );
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            included_tx_blobs.push(pq_tx_bytes);
                                            Ok((first_pos, out_count))
                                        }
                                        Err(e) => Err(e.to_string()),
                                    }
                                }
                                Err(_) => Err("pq bridge lock poisoned".to_string()),
                            }
                        }
                    };
                commit_ms += t_commit.elapsed().as_secs_f64() * 1000.0;
                let t_dex = Instant::now();
                // Open any single-proof PQ market-making LP positions directly on penumbra_sdk_dex!
                for (a1, a2, r1, r2, p, q, fee_bps) in dex_positions_to_open {
                    let pair = DirectedTradingPair::new(a1, a2);
                    let pos = Position::new(
                        OsRng,
                        pair,
                        fee_bps,
                        Amount::from(p as u128),
                        Amount::from(q as u128),
                        Reserves {
                            r1: Amount::from(r1 as u128),
                            r2: Amount::from(r2 as u128),
                        },
                    );
                    if let Err(e) = app.seed_dex_position(pos).await {
                        tracing::warn!(?e, "PQ LP position open warning");
                    }
                }
                // Route any verified PQ swaps directly through Penumbra's real DEX batch auction!
                for (a1, a2, d1, d2) in dex_swaps_to_route {
                    let tp = TradingPair::new(a1, a2);
                    let (f1, f2) = if tp.asset_1() == a1 {
                        (Amount::from(d1 as u128), Amount::from(d2 as u128))
                    } else {
                        (Amount::from(d2 as u128), Amount::from(d1 as u128))
                    };
                    if let Err(e) = app.execute_pq_dex_swap(tp, f1, f2).await {
                        tracing::warn!(?e, "PQ swap DEX routing warning");
                    }
                }
                dex_ms += t_dex.elapsed().as_secs_f64() * 1000.0;
                // Commit any PQ IBC v1 outbound packet commitments straight into Cnidarium JMT
                // and emit real `send_packet` ABCI events so Hermes picks them up natively!
                for (ch, seq, commit_hash, ics20_json, rev, th, ts, denom_str, amt) in
                    ibc_packets_to_commit
                {
                    match app
                        .commit_pq_ibc_v1_packet(
                            &ch,
                            seq,
                            commit_hash,
                            &ics20_json,
                            rev,
                            th,
                            ts,
                            &denom_str,
                            amt,
                        )
                        .await
                    {
                        Ok((_assigned_seq, send_ev)) => {
                            block_ibc_events.push(send_ev);
                        }
                        Err(e) => {
                            tracing::warn!(?e, channel = %ch, sequence = seq, "PQ IBCv1 Cnidarium commit warning");
                        }
                    }
                }
                pq_results.push((pq_reply, apply_res));
            }
            let t_tree_flush = Instant::now();
            if batch_any_committed || encrypted_notes_dirty {
                if let Ok(mut g) = driver_bridge.lock() {
                    if batch_any_committed {
                        g.pool.flush_deferred_state_tree(batch_tree_start);
                    }
                    if encrypted_notes_dirty {
                        if let Ok(json) = serde_json::to_vec(&g.encrypted_notes) {
                            let tmp = encrypted_notes_path.with_extension("tmp");
                            if std::fs::write(&tmp, &json).is_ok() {
                                let _ = std::fs::rename(&tmp, &encrypted_notes_path);
                            }
                        }
                    }
                }
            }
            let tree_flush_ms = if batch_any_committed {
                t_tree_flush.elapsed().as_secs_f64() * 1000.0
            } else {
                0.0
            };
            if n_pq_batch > 0 {
                tracing::info!(
                    height = next_height,
                    txs = n_pq_batch,
                    verify_par_ms,
                    commit_ms,
                    tree_flush_ms,
                    dex_ms,
                    "PQ batch block breakdown"
                );
            }

            // 2b. Execute any queued Hermes PQ-direct `IbcRelay` batches against real Penumbra IBC!
            let mut relayed_tx_records: Vec<(String, Vec<tendermint::abci::Event>)> = Vec::new();
            let mut ibc_relay_results: Vec<(
                oneshot::Sender<Result<(u64, String, Vec<tendermint::abci::Event>), String>>,
                Result<(u64, String, Vec<tendermint::abci::Event>), String>,
            )> = Vec::with_capacity(ibc_relay_batch.len());
            for (idx, item) in ibc_relay_batch.into_iter().enumerate() {
                match app.deliver_pq_ibc_relay(item.raw_actions).await {
                    Ok(events) => {
                        let tx_hash = hex::encode(blake3_hash(
                            b"penumbra2-pq-ibc-relay-txhash",
                            format!("{next_height}:{idx}:{}", events.len()).as_bytes(),
                        ))
                        .to_uppercase();
                        block_ibc_events.extend(events.clone());
                        relayed_tx_records.push((tx_hash.clone(), events.clone()));
                        ibc_relay_results.push((item.reply, Ok((next_height, tx_hash, events))));
                    }
                    Err(e) => {
                        ibc_relay_results.push((item.reply, Err(e.to_string())));
                    }
                }
            }

            // 2c. Drain inbound ICS-20 PQ mints/refunds queued by `transfer.rs` (`pq_pool/ibc_v1_mints/*`)
            // and directly insert the shielded PQ notes into `PqShieldedPool.state_tree`!
            let mut drained_ibc_mints = 0usize;
            let mut migration_mints_dirty = false;
            let mut requeue: Vec<serde_json::Value> = Vec::new();
            if let Ok(queued_mints) = app.drain_pq_ibc_v1_mints().await {
                if !queued_mints.is_empty() {
                    if let Ok(mut bg) = driver_bridge.lock() {
                        for q in queued_mints {
                            let ch = q.get("channel_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                            let seq = q.get("packet_seq").and_then(|v| v.as_u64()).unwrap_or(0);
                            let denom = q.get("denom").and_then(|v| v.as_str()).unwrap_or("");
                            let amt = q
                                .get("amount")
                                .and_then(|v| v.as_str())
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or(0);
                            let recv = q.get("receiver").and_then(|v| v.as_str()).unwrap_or("");
                            let is_refund = q.get("is_refund").and_then(|v| v.as_bool()).unwrap_or(false);
                            let is_migration = ch == penumbra_pq_pool::pool::PQ_MIGRATION_CHANNEL;
                            let minted = amt > 0
                                && match penumbra_pq_pool::PqAddress::from_penumbra2_string(recv) {
                                    Some(pq_addr) => {
                                        let note = penumbra_pq_pool::pool::ibc_mint_note(
                                            &ch, seq, is_refund, denom, amt, pq_addr,
                                        );
                                        match bg.pool.consensus_mint_ibc_note(&ch, seq, note.commitment(), is_refund) {
                                            Ok(position) => {
                                                if is_migration {
                                                    bg.migration_mints.insert(
                                                        0,
                                                        MigrationMintDto {
                                                            channel: ch.clone(),
                                                            seq,
                                                            denom: denom.to_string(),
                                                            amount: amt.to_string(),
                                                            receiver: recv.to_string(),
                                                            position,
                                                            height: next_height,
                                                        },
                                                    );
                                                    migration_mints_dirty = true;
                                                }
                                                true
                                            }
                                            Err(_) => false,
                                        }
                                    }
                                    None => false,
                                };
                            if minted {
                                drained_ibc_mints += 1;
                            } else if is_migration {
                                // v1 value is already burned: never drop a migration mint
                                tracing::error!(channel = %ch, seq, "penumbra-1 migration mint failed; requeued");
                                requeue.push(q);
                            }
                        }
                    }
                }
            }
            if migration_mints_dirty {
                if let Ok(bg) = driver_bridge.lock() {
                    // lookup index for wallets (seq, position); not consensus state
                    if let Ok(bytes) = serde_json::to_vec(&bg.migration_mints) {
                        persist_pq_pool_fsync(&migration_mints_path, &bytes);
                    }
                }
            }
            for q in &requeue {
                if let Err(e) = app.requeue_pq_ibc_v1_mint(q) {
                    tracing::error!(?e, "failed to requeue penumbra-1 migration mint");
                }
            }

            // 3. EndBlock (runs real DEX batch auction clearing + compact block construction!)
            //    + Roll Tachyon epoch BEFORE committing so `pq_pool/state_root`, `pq_pool/epoch`,
            //      `pq_pool/snapshot`, and `pq_pool/compute_snapshot` land in the EXACT SAME
            //      Cnidarium RocksDB WriteBatch as `Header.app_hash`!
            let t_end_block = Instant::now();
            let end_events = app
                .end_block(&request::EndBlock {
                    height: next_height as i64,
                })
                .await;
            let end_block_ms = t_end_block.elapsed().as_secs_f64() * 1000.0;
            block_ibc_events.extend(end_events);
            // Capture dynamic on-chain Penumbra staking validator updates BEFORE app.commit()
            // resets the inter-block StateDelta!
            let staking_val_updates = app.cometbft_validator_updates();
            let t_snapshot = Instant::now();
            let mut pq_state_snapshot: Option<Vec<u8>> = None;
            let mut compute_snapshot: Option<Vec<u8>> = None;
            let mut da_pins_snapshot: Option<Vec<u8>> = None;
            if let Ok(mut bg) = driver_bridge.lock() {
                let mut pq_mutated = !pq_results.is_empty() || drained_ibc_mints > 0;
                let pq_epoch_blocks = effective_pq_epoch_blocks();
                if next_height % pq_epoch_blocks == 0 {
                    bg.pool.advance_epoch();
                    pq_mutated = true;
                }
                if pq_mutated || next_height == 1 {
                    pq_state_snapshot = postcard::to_allocvec(&bg.pool).ok();
                    compute_snapshot = postcard::to_allocvec(&bg.pool.compute).ok();
                    da_pins_snapshot = postcard::to_allocvec(&bg.pool.da_pins).ok();
                }
                let pq_root = bg.pool.state_commitment();
                let pq_notes = bg.pool.state_tree.len();
                let pq_ep = bg.pool.nullifiers.current_epoch;
                if let Err(e) = app.commit_pq_pool_state_root(
                    pq_root,
                    pq_notes,
                    pq_ep,
                    pq_state_snapshot.clone(),
                    compute_snapshot.clone(),
                    da_pins_snapshot,
                ) {
                    tracing::warn!(?e, "failed to commit pq_pool state into Cnidarium JMT");
                }
            }
            let snapshot_ms = t_snapshot.elapsed().as_secs_f64() * 1000.0;
            let t_jmt_commit = Instant::now();
            let jmt_root = app.commit(driver_storage.clone()).await;
            let jmt_commit_ms = t_jmt_commit.elapsed().as_secs_f64() * 1000.0;
            last_app_hash = jmt_root.0;
            current_height = next_height;

            // Check Penumbra governance UpgradePlan halt bit + version state after every block!
            let (post_app_version, post_chain_halted, post_next_upgrade_height) = {
                use penumbra_sdk_governance::StateReadExt as _;
                let post_snap = driver_storage.latest_snapshot();
                let v = crate::migrate::simplex_upgrade::read_app_version(&post_snap).await;
                let halted = post_snap.is_chain_halted().await;
                let next_up =
                    crate::migrate::simplex_upgrade::read_next_upgrade_height(&post_snap).await;
                (v, halted, next_up)
            };
            if let Ok(mut bg) = driver_bridge.lock() {
                bg.app_version = post_app_version;
                bg.chain_halted = post_chain_halted;
                bg.next_upgrade_height = post_next_upgrade_height;
                if !staking_val_updates.is_empty() {
                    let (_applied, power_deltas) =
                        bg.tm_bridge.apply_validator_updates(&staking_val_updates);
                    if !power_deltas.is_empty() {
                        for &(v_idx, new_p) in &power_deltas {
                            if let Some(vault) = bg.proxy_registry.vaults.get_mut(&v_idx) {
                                vault.voting_power = new_p;
                            }
                        }
                        if let Some((ref p2p_handle, _)) = replicated_driver {
                            p2p_handle.update_voting_powers(power_deltas);
                        }
                    }
                }
            }

            // 4. Finality certificate: in replicated multi-process P2P mode, consensus + ZODA DA
            //    was ALREADY finalized by >= 2f+1 remote validators; ACK the new JMT root back!
            let t_zoda_bft = Instant::now();
            let (
                final_zoda_root,
                notarize_bytes,
                finalize_bytes,
                block_nullified_slots,
                block_faults,
                local_encoded_da,
            ) = if let Some((
                p2p_header_digest,
                p2p_zoda_root,
                p2p_notarize_bytes,
                p2p_finalize_bytes,
                p2p_nullified,
                p2p_faults,
                commit_ack,
            )) = p2p_finalized
            {
                last_header_digest = p2p_header_digest;
                let _ = commit_ack.send(last_app_hash);
                (
                    p2p_zoda_root,
                    p2p_notarize_bytes,
                    p2p_finalize_bytes,
                    p2p_nullified,
                    p2p_faults,
                    None,
                )
            } else {
                    let da_payload = postcard::to_allocvec(&included_tx_blobs).unwrap_or_default();
                    let encoded_da = match encode_block_da(&da_payload, zoda_cfg) {
                        Ok(da) => da,
                        Err(e) => {
                            tracing::error!(?e, "ZODA DA encode failed");
                            continue;
                        }
                    };
                    let header = SimplexBlockHeader {
                        height: current_height,
                        view,
                        parent_hash: last_header_digest,
                        app_state_root: last_app_hash,
                        zoda_root: encoded_da.zoda_root,
                        da_payload_bytes: da_payload.len() as u64,
                        tx_count: included_tx_blobs.len() as u32,
                    };

                    // Rotate EpochTree cleanly every 512 views (16 subtrees * 32 views) so devnet runs indefinitely!
                    if view > 0 && view % 512 == 0 {
                        let epoch_idx = view / 512;
                        for (i, node) in simplex_nodes.iter_mut().enumerate() {
                            let seed = blake3_hash(
                                b"penumbra2-simplex-epoch-seed",
                                format!("{i}:{epoch_idx}").as_bytes(),
                            );
                            *node = SimplexValidatorNode::new(i, seed, view, 4);
                        }
                    }

                    let mut notarizations = Vec::with_capacity(simplex_nodes.len());
                    let mut finalizations = Vec::with_capacity(simplex_nodes.len());
                    for (i, node) in simplex_nodes.iter_mut().enumerate() {
                        if let Ok(nvote) = node.verify_da_and_notarize(&header, &encoded_da.shards[i]) {
                            notarizations.push((i, nvote));
                        }
                        let (fvote, _) = node.sign_finalize_fast(&header);
                        finalizations.push((i, fvote));
                        identities[i] = node.public_identity();
                    }
                    let cert = SimplexFinalityCert {
                        header: header.clone(),
                        notarizations,
                        finalizations,
                        notarize_verify_ms: 0.0,
                        finalize_verify_ms: 0.0,
                    };
                    if let Err(e) = verify_finality_cert(&cert, &identities) {
                        tracing::error!(?e, "PQ Simplex finality cert failed");
                        continue;
                    }
                    last_header_digest = header.digest();
                    let zroot = encoded_da.zoda_root;
                    let nb = cert.notarize_wire_bytes();
                    let fb = cert.finalize_wire_bytes();
                    (zroot, nb, fb, 0u64, Vec::new(), Some(encoded_da))
                };
            let zoda_bft_ms = t_zoda_bft.elapsed().as_secs_f64() * 1000.0;
            let block_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if n_pq_batch > 0 {
                tracing::info!(
                    height = current_height,
                    txs = n_pq_batch,
                    verify_cache_hits,
                    verify_par_ms,
                    commit_ms,
                    tree_flush_ms,
                    dex_ms,
                    end_block_ms,
                    snapshot_ms,
                    jmt_commit_ms,
                    zoda_bft_ms,
                    block_ms,
                    "PQ block full timing"
                );
            }

            // Update TendermintProxy state for gRPC/Veil/Zafu
            if let Ok(mut pg) = driver_proxy.write() {
                for blob in &included_tx_blobs {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(&Sha256::digest(blob));
                    pg.tx_index.insert(h, (current_height, blob.clone()));
                }
                pg.latest_height = current_height;
                pg.blocks.insert(
                    current_height,
                    BlockRecord {
                        height: current_height,
                        block_hash: last_header_digest,
                        app_hash: last_app_hash,
                        timestamp_ms: slot_time_ms,
                        txs: included_tx_blobs.clone(),
                    },
                );
                if pg.blocks.len() > 4096 {
                    let cutoff = current_height.saturating_sub(4096);
                    pg.blocks.retain(|&h, _| h > cutoff);
                }
            }

            // Update PQ bridge metadata & 07-tendermint co-signing (epoch rollover + JMT snapshot
            // already committed atomically above before `app.commit`).
            let mut pq_epoch = 0u64;
            let prepared_tm = if let Ok(mut bg) = driver_bridge.lock() {
                pq_epoch = bg.pool.nullifiers.current_epoch;
                bg.height = current_height;
                bg.view = view;
                bg.nullified_slots = block_nullified_slots;
                bg.last_app_hash = last_app_hash;
                bg.last_block_time_ms = slot_time_ms;
                bg.last_block_tx_count = included_tx_blobs.len();
                bg.last_zoda_root = final_zoda_root;
                bg.last_notarize_bytes = notarize_bytes;
                bg.last_finalize_bytes = finalize_bytes;
                bg.last_block_ms = block_ms;
                for fault in block_faults {
                    let (fview, fvidx, fkind) = fault.dedup_key();
                    push_tape(
                        &mut bg,
                        "slash",
                        &format!("val-{fvidx}"),
                        "SIMP",
                        format!(
                            "Verified slashable consensus equivocation (kind={fkind}) at view {fview}"
                        ),
                        None,
                    );
                    bg.consensus_faults.push(fault);
                }
                let prepared_tm = bg.tm_bridge.prepare_finalized_block(
                    current_height,
                    slot_time_ms,
                    header_app_hash,
                );
                if !block_ibc_events.is_empty() {
                    bg.tm_bridge.record_block_events(current_height, block_ibc_events);
                }
                for (tx_hash, evs) in relayed_tx_records {
                    bg.tm_bridge.record_tx_events(tx_hash, current_height, evs);
                }
                if let Some(encoded_da) = local_encoded_da {
                    bg.da_blocks.push(encoded_da);
                    if bg.da_blocks.len() > 16 {
                        bg.da_blocks.remove(0);
                    }
                }
                prepared_tm
            } else {
                Err(anyhow!("pq_bridge mutex poisoned"))
            };
            // Sign 07-tendermint CanonicalVote OUTSIDE `driver_bridge.lock()` so remote KMS HTTP calls never block RPCs.
            match prepared_tm {
                Ok(prep) => {
                    match SimplexTendermintBridge::sign_prepared_block(&prep, &kms_http_client).await {
                        Ok(sigs) => {
                            if let Ok(mut bg) = driver_bridge.lock() {
                                if let Err(e) = bg.tm_bridge.commit_signed_block(prep, sigs, last_app_hash) {
                                    tracing::error!(?e, height = current_height, "07-tendermint header commit failed");
                                } else if let Err(e) = bg.tm_bridge.save_checkpoint(&tm_checkpoint_path) {
                                    tracing::warn!(?e, "failed to save simplex_ibc_checkpoint.json");
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(?e, height = current_height, "07-tendermint CanonicalVote signing failed; advancing deterministic header chain without storing SignedHeader");
                            if let Ok(mut bg) = driver_bridge.lock() {
                                bg.tm_bridge
                                    .advance_header_chain_without_commit(prep, last_app_hash);
                                if let Err(ce) = bg.tm_bridge.save_checkpoint(&tm_checkpoint_path) {
                                    tracing::warn!(?ce, "failed to save simplex_ibc_checkpoint.json");
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(?e, height = current_height, "07-tendermint header prepare failed");
                }
            }
            for (reply, res) in faucet_results {
                let _ = reply.send(res);
            }
            for (reply, res) in ibc_relay_results {
                let _ = reply.send(res);
            }

            for (reply, res) in pq_results {
                let Some(reply) = reply else { continue };
                let resp = match res {
                    Ok((first_output_pos, output_count)) => PqSubmitTxResponse {
                        ok: true,
                        height: current_height,
                        view,
                        epoch: pq_epoch,
                        first_output_pos,
                        output_count,
                        block_ms,
                        zoda_root: hex::encode(final_zoda_root),
                        notarize_bytes,
                        finalize_bytes,
                        error: None,
                    },
                    Err(e) => PqSubmitTxResponse {
                        ok: false,
                        height: current_height,
                        view,
                        epoch: pq_epoch,
                        first_output_pos: 0,
                        output_count: 0,
                        block_ms,
                        zoda_root: String::new(),
                        notarize_bytes: 0,
                        finalize_bytes: 0,
                        error: Some(e),
                    },
                };
                let _ = reply.send(resp);
            }
            if compute_snapshot.is_some() || pq_state_snapshot.is_some() {
                let _ = sidecar_tx.send((compute_snapshot, pq_state_snapshot));
            }

            if !included_tx_blobs.is_empty() || current_height <= 3 || current_height % 10 == 0 {
                tracing::info!(
                    height = current_height,
                    view,
                    txs = included_tx_blobs.len(),
                    block_ms,
                    app_hash = %hex::encode(last_app_hash),
                    "finalized full Penumbra App + PQ Simplex + ZODA block"
                );
            }
            if post_chain_halted {
                tracing::warn!(
                    height = current_height,
                    app_version = post_app_version,
                    app_hash = %hex::encode(last_app_hash),
                    "GOVERNANCE UPGRADE HALT REACHED: stopping Simplex consensus cleanly; run `pd migrate simplex-upgrade --home <data_dir>` and restart upgraded pd"
                );
                if let Some((ref p2p_handle, _)) = replicated_driver {
                    p2p_handle.shutdown();
                }
                break;
            }
            view += 1;
        }
    });

    // Build full Penumbra gRPC + gRPC-Web router (`DexService`, `SimulationService`, `CompactBlock`, etc.)
    let grpc_routes = penumbra_sdk_app::rpc::routes(&storage, simplex_proxy, true)?
        .into_axum_router()
        .layer(CorsLayer::permissive());

    if let Some(scanner_vault) = zcash_vault.clone() {
        let scanner_bridge = pq_bridge.clone();
        let scanner_pq_path = data_dir.join("pq_pool_state.postcard");
        tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            let (zidecar_url, last_scanned, ivk_ext, network_label) = match scanner_vault.lock() {
                Ok(zv) => (
                    zv.zidecar_url.clone(),
                    zv.last_scanned_height,
                    zv.ivk_ext.clone(),
                    zv.network_label.clone(),
                ),
                Err(_) => break,
            };
            let tip = match crate::zcash_scanner::zidecar_get_tip(&zidecar_url).await {
                Ok((h, _)) => h,
                Err(e) => {
                    if let Ok(mut zv) = scanner_vault.lock() {
                        zv.scanner_connected = false;
                        zv.last_error = Some(e);
                    }
                    continue;
                }
            };
            // On first boot of a fresh vault, start scanning near the current tip (last 20 blocks).
            let start = if last_scanned == 0 {
                tip.saturating_sub(20).max(1)
            } else {
                last_scanned.saturating_add(1)
            };
            if let Ok(mut zv) = scanner_vault.lock() {
                zv.tip_height = tip;
                zv.scanner_connected = true;
                zv.last_error = None;
                if last_scanned == 0 {
                    zv.last_scanned_height = start.saturating_sub(1);
                    let _ = zv.save();
                }
            }
            if start > tip {
                continue;
            }
            let end = start.saturating_add(199).min(tip);
            let blocks =
                match crate::zcash_scanner::zidecar_get_compact_blocks(&zidecar_url, start, end)
                    .await
                {
                    Ok(b) => b,
                    Err(e) => {
                        if let Ok(mut zv) = scanner_vault.lock() {
                            zv.last_error = Some(e);
                        }
                        continue;
                    }
                };

            let mut decrypted = Vec::new();
            for blk in &blocks {
                for act in &blk.actions {
                    if let Some(d) = crate::zcash_scanner::decrypt_compact_action(
                        &ivk_ext, act, blk.height, false,
                    ) {
                        decrypted.push(d);
                    }
                }
                for act in &blk.ironwood_actions {
                    if let Some(d) = crate::zcash_scanner::decrypt_compact_action(
                        &ivk_ext, act, blk.height, true,
                    ) {
                        decrypted.push(d);
                    }
                }
            }

            let mut minted_any = false;
            for dep in decrypted {
                let nf_hex = hex::encode(dep.nullifier);
                let recipient_pq_addr = match scanner_vault.lock() {
                    Ok(zv) => {
                        if zv.seen_nullifiers.contains(&nf_hex) {
                            continue;
                        }
                        match zv.routes.get(&dep.recipient_raw) {
                            Some(addr) => addr.clone(),
                            None => continue,
                        }
                    }
                    Err(_) => break,
                };
                let Some(pq_addr) =
                    penumbra_pq_pool::PqAddress::from_penumbra2_string(&recipient_pq_addr)
                else {
                    tracing::warn!(
                        recipient = %recipient_pq_addr,
                        "zcash scanner: skipping deposit for invalid Penumbra PQ address"
                    );
                    continue;
                };
                let rseed = blake3_hash(b"penumbra2-zcash-deposit-rseed-v1", &dep.nullifier);
                let note = penumbra_pq_pool::PqNote::new(
                    asset_id_from_denom("opZEC"),
                    dep.value_zat,
                    pq_addr,
                    rseed,
                );
                let cm = note.commitment();

                let mint_outcome: Result<(u64, EscrowDepositReceipt), String> = (|| {
                    let mut g = scanner_bridge
                        .lock()
                        .map_err(|_| "bridge lock poisoned".to_string())?;
                    let chain_tag = "zcash-orchard".to_string();
                    let replay_key = (chain_tag.clone(), nf_hex.clone());
                    if g.seen_escrow_deposits.contains(&replay_key) {
                        return Err("already minted".to_string());
                    }
                    let att = DepositAttestation {
                        chain_tag: chain_tag.clone(),
                        genesis_hash: if network_label == "main" {
                            "00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08"
                                .to_string()
                        } else {
                            "05a60a92d99d85997cce3b87616c089f6124d7342af37106edc76126334a2c38"
                                .to_string()
                        },
                        branch_id: dep.pool.to_string(),
                        block_hash: hex::encode(dep.cmx),
                        confirmations: tip.saturating_sub(dep.block_height).saturating_add(1) as i64,
                        txid: nf_hex.clone(),
                        amount: dep.value_zat,
                        recipient_pq_addr: recipient_pq_addr.clone(),
                    };
                    let digest = att.digest();
                    let epoch = g.pool.nullifiers.current_epoch;
                    let total_power: u64 = g
                        .proxy_registry
                        .vaults
                        .values()
                        .map(|v| v.voting_power)
                        .fold(0u64, |a, b| a.saturating_add(b));
                    let authorized_indices: Vec<usize> = g
                        .proxy_registry
                        .vaults
                        .keys()
                        .copied()
                        .filter(|&i| {
                            g.proxy_registry
                                .is_authorized(i, EscrowProxyScope::DEPOSIT_WATCH, epoch)
                        })
                        .collect();
                    let (view, sigs, signed_power) =
                        sign_proxy_quorum_monotonic(&mut g, &authorized_indices, &digest);
                    let cert = DepositQuorumCert {
                        attestation: att,
                        view,
                        signatures: sigs,
                    };
                    verify_deposit_quorum_via_proxy(&cert, &g.proxy_registry, epoch)
                        .map_err(|e| format!("proxy quorum failed: {e}"))?;
                    g.security_budget
                        .check_and_record_mint(false, dep.value_zat)
                        .map_err(|e| e.to_string())?;
                    let pos = g
                        .pool
                        .insert_bridge_note_commitment(cm)
                        .map_err(|e| format!("pq pool insert failed: {e}"))?;
                    g.seen_escrow_deposits.insert(replay_key);
                    let receipt = EscrowDepositReceipt {
                        chain: chain_tag,
                        l1_txid: nf_hex.clone(),
                        amount: dep.value_zat,
                        recipient_pq_addr: recipient_pq_addr.clone(),
                        attestation_digest: hex::encode(digest),
                        quorum_voting_power: signed_power,
                        total_voting_power: total_power,
                        verified_via_proxy_nft: true,
                        timestamp_ms: now_unix_ms(),
                    };
                    g.deposits.insert(0, receipt.clone());
                    g.deposits.truncate(50);
                    if let Ok(bytes) = postcard::to_allocvec(&g.pool) {
                        let tmp = scanner_pq_path.with_extension("postcard.tmp");
                        if std::fs::write(&tmp, &bytes).is_ok() {
                            let _ = std::fs::rename(&tmp, &scanner_pq_path);
                        }
                    }
                    Ok((pos, receipt))
                })();

                match mint_outcome {
                    Ok((pos, _)) => {
                        minted_any = true;
                        tracing::info!(
                            zcash_height = dep.block_height,
                            pool = dep.pool,
                            value_zat = dep.value_zat,
                            pq_position = pos,
                            recipient = %recipient_pq_addr,
                            "minted real shielded opZEC note from live Zcash transaction"
                        );
                        if let Ok(mut zv) = scanner_vault.lock() {
                            let znet = zv.network_label.clone();
                            zv.seen_nullifiers.insert(nf_hex.clone());
                            zv.minted_notes
                                .push(crate::zcash_scanner::ZcashMintedNoteRecord {
                                    recipient_pq_addr,
                                    zcash_network: znet,
                                    zcash_pool: dep.pool.to_string(),
                                    zcash_block_height: dep.block_height,
                                    zcash_nullifier_hex: nf_hex,
                                    zcash_cmx_hex: hex::encode(dep.cmx),
                                    value_zat: dep.value_zat,
                                    asset: "opZEC".to_string(),
                                    pq_position: pos,
                                    pq_commitment_hex: hex::encode(cm),
                                    pq_rseed_hex: hex::encode(rseed),
                                    pq_note_hex: postcard::to_allocvec(&note)
                                        .map(hex::encode)
                                        .unwrap_or_default(),
                                    minted_at_ms: now_unix_ms(),
                                });
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            zcash_height = dep.block_height,
                            error = %e,
                            "zcash scanner: skipped deposit mint"
                        );
                    }
                }
            }

            if let Ok(mut zv) = scanner_vault.lock() {
                if end > zv.last_scanned_height {
                    zv.last_scanned_height = end;
                    if minted_any || end % 20 == 0 || end == tip {
                        let _ = zv.save();
                    }
                }
            }
        }
    });
    }

    let custody_rpc_token = std::env::var("PENUMBRA_CUSTODY_RPC_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let faucet_limiter = Arc::new(SlidingWindowLimiter::new(
        env_usize_or("PENUMBRA_FAUCET_RPM", DEFAULT_FAUCET_RPM),
        Duration::from_secs(60),
    ));
    let submit_tx_limiter = Arc::new(SlidingWindowLimiter::new(
        env_usize_or("PENUMBRA_SUBMIT_RPS", DEFAULT_SUBMIT_TX_RPS),
        Duration::from_secs(1),
    ));
    let pq_http_state = PqHttpState {
        bridge: pq_bridge,
        preverify_cache: preverify_cache_for_http,
        faucet_limiter,
        submit_tx_limiter,
        zcash_vault,
        custody_rpc_url,
        custody_rpc_token,
        replicated_handle: replicated_handle_for_http,
        pq_submit: pq_tx_sender,
        v1_submit: v1_tx_sender_http,
        faucet_submit: faucet_sender,
        ibc_relay_submit: ibc_relay_sender,
    };
    let tm_http_state = pq_http_state.clone();
    let mut pq_router = Router::new()
        .route("/status", get(handle_pq_status))
        .route("/upgrade/status", get(handle_upgrade_status))
        .route("/consensus/validators", get(handle_consensus_validators))
        .route("/consensus/faults", get(handle_consensus_faults))
        .route("/compute/market", get(handle_compute_market))
        .route("/compute/models", get(handle_compute_models))
        .route("/witness/:pos", get(handle_pq_witness))
        .route("/submit_tx", post(handle_pq_submit_tx))
        .route("/zoda_verify_latest", get(handle_pq_zoda_verify_latest))
        .route("/da/pins", get(handle_da_pins))
        .route("/da/blob", post(handle_da_blob_upload))
        .route("/da/blob/:hash", get(handle_da_blob_get))
        .route("/escrow/info", get(handle_escrow_info))
        .route("/escrow/zcash-address", get(handle_escrow_zcash_address))
        .route("/evm/info", get(handle_evm_info))
        .route("/migrate/info", get(handle_migrate_info))
        .route("/launch/tokens", get(handle_launch_tokens))
        .route("/margin/markets", get(handle_margin_markets))
        .route("/tournament/status", get(handle_tournament_status))
        .route("/chat/messages", get(handle_chat_messages))
        .route("/chat/verify", post(handle_chat_verify))
        .route("/market/listings", get(handle_market_listings))
        .route("/market/vendors", get(handle_market_vendors))
        .route("/market/court", get(handle_market_court))
        .route("/market/guilds", get(handle_market_guilds))
        .route("/pq/escrows", get(handle_pq_escrows))
        .route("/pq/solvency", get(handle_pq_solvency))
        .route("/pq/notes", get(handle_pq_notes))
        .route("/chain/tape", get(handle_chain_tape))
        .route("/gov/tallies", get(handle_gov_tallies))
        .route("/stake/delegations", get(handle_stake_delegations))
        .route("/auctions", get(handle_active_auctions))
        .route("/ibc/v1/status", get(handle_ibc_v1_status))
        .route("/ibc/v1/signed_header", get(handle_ibc_v1_signed_header))
        .route("/ibc/v1/packets", get(handle_ibc_v1_packets))
        .route("/ibc/v1/relay", post(handle_ibc_v1_relay))
        .route("/registry.json", get(handle_registry_json))
        .route("/icon/:hash", get(handle_icon_blob));

    #[cfg(feature = "poker-escrow")]
    {
        pq_router = pq_router.route("/pq/escrow/zkvm/verify-poker", post(handle_zkvm_verify_poker));
    }

    // Gate 3 Production Lockdown: devnet/admin mutation routes are ONLY mounted off mainnet!
    if !mainnet_mode {
        pq_router = pq_router
            .route("/faucet", post(handle_testnet_faucet))
            .route("/sign_withdrawal", post(handle_pq_sign_withdrawal))
            .route("/escrow/deposit", post(handle_escrow_deposit))
            .route("/escrow/withdraw", post(handle_escrow_withdraw))
            .route("/escrow/room/open", post(handle_escrow_room_open))
            .route("/escrow/room/settle", post(handle_escrow_room_settle))
            .route("/escrow/proxy/rotate", post(handle_escrow_proxy_rotate))
            .route("/escrow/proxy/slash", post(handle_escrow_proxy_slash))
            .route("/escrow/quantum-recovery", post(handle_escrow_quantum_recovery))
            .route("/evm/deposit", post(handle_evm_deposit))
            .route("/evm/withdraw", post(handle_evm_withdraw))
            .route("/migrate/pool", post(handle_migrate_pool))
            .route("/launch/create", post(handle_launch_create))
            .route("/launch/trade", post(handle_launch_trade))
            .route("/launch/propose", post(handle_launch_propose))
            .route("/launch/vote", post(handle_launch_vote))
            .route("/launch/execute", post(handle_launch_execute))
            .route("/launch/lp", post(handle_launch_add_lp))
            .route("/launch/subscribe", post(handle_launch_subscribe))
            .route("/launch/finalize", post(handle_launch_finalize))
            .route("/launch/derivative/open", post(handle_launch_derivative_open))
            .route("/launch/derivative/settle", post(handle_launch_derivative_settle))
            .route("/launch/legal", post(handle_launch_attach_legal))
            .route("/launch/treasury/allocate", post(handle_launch_treasury_allocate))
            .route("/perps/markets", get(handle_perps_markets))
            .route("/perps/open", post(handle_perps_open))
            .route("/perps/margin", post(handle_perps_margin))
            .route("/perps/close", post(handle_perps_close))
            .route("/perps/mark", post(handle_perps_mark))
            .route("/margin/offer", post(handle_margin_post_offer))
            .route("/margin/offer/cancel", post(handle_margin_cancel_offer))
            .route("/margin/open", post(handle_margin_open))
            .route("/margin/collateral", post(handle_margin_add_collateral))
            .route("/margin/close", post(handle_margin_close))
            .route("/tournament/vote", post(handle_tournament_vote))
            .route("/tournament/record-lp", post(handle_tournament_record_lp))
            .route("/chat/send", post(handle_chat_send))
            .route("/market/guild/register", post(handle_market_guild_register))
            .route("/market/governance/config", post(handle_market_gov_config))
            .route("/market/juror/register", post(handle_market_juror_register))
            .route("/market/create", post(handle_market_create))
            .route("/market/buy", post(handle_market_buy))
            .route("/market/confirm", post(handle_market_confirm))
            .route("/market/propose-split", post(handle_market_propose_split))
            .route("/market/accept-split", post(handle_market_accept_split))
            .route("/market/auto-settle", post(handle_market_auto_settle))
            .route("/market/dispute", post(handle_market_dispute))
            .route("/market/open-dispute", post(handle_market_dispute))
            .route("/market/evidence", post(handle_market_evidence))
            .route("/market/escalate", post(handle_market_escalate))
            .route("/market/juror/commit", post(handle_market_juror_commit))
            .route("/market/juror/reveal", post(handle_market_juror_reveal))
            .route("/market/court/tally", post(handle_market_court_tally))
            .route("/market/appeal/fund", post(handle_market_appeal_fund))
            .route("/market/court/finalize", post(handle_market_court_finalize))
            .route("/market/review", post(handle_market_review))
            .route("/ibc/v1/freeze_legacy", post(handle_ibc_v1_freeze_legacy))
            .route("/ibc/v1/reset_breaker", post(handle_ibc_v1_reset_breaker));

        #[cfg(feature = "poker-escrow")]
        {
            pq_router =
                pq_router.route("/pq/escrow/zkvm/prove-poker", post(handle_zkvm_prove_poker));
        }
    }

    let pq_router = pq_router
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .layer(CorsLayer::permissive())
        .with_state(pq_http_state);

    let tm_rpc_bind = SocketAddr::new(pq_rpc_bind.ip(), pq_rpc_bind.port().saturating_add(1));
    let tm_router = Router::new()
        .route("/", post(handle_tm_jsonrpc_post))
        .route("/:method", get(handle_tm_jsonrpc_get))
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .layer(CorsLayer::permissive())
        .with_state(tm_http_state);

    let pq_listener = tokio::net::TcpListener::bind(pq_rpc_bind)
        .await
        .with_context(|| format!("failed to bind PQ RPC on {pq_rpc_bind}"))?;
    let tm_listener = tokio::net::TcpListener::bind(tm_rpc_bind)
        .await
        .with_context(|| format!("failed to bind CometBFT JSON-RPC shim on {tm_rpc_bind}"))?;

    tracing::info!(
        %grpc_bind,
        %pq_rpc_bind,
        %tm_rpc_bind,
        %chain_id,
        slot_ms,
        validators,
        seed_dex,
        "pd simplex-start READY (Penumbra gRPC + PQ Simplex RPC + CometBFT 07-tendermint JSON-RPC shim!)"
    );

    let grpc_task = tokio::spawn(
        axum_server::bind(grpc_bind).serve(grpc_routes.into_make_service()),
    );
    let pq_task = tokio::spawn(async move { axum::serve(pq_listener, pq_router).await });
    let tm_task = tokio::spawn(async move { axum::serve(tm_listener, tm_router).await });

    tokio::select! {
        r = grpc_task => { r??; }
        r = pq_task => { r??; }
        r = tm_task => { r??; }
    }
    Ok(())
}
