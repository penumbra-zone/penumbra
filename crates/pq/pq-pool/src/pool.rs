//! `penumbra-2` coexisting shielded pool state machine:
//! - Maintains `PqStateTree` (`pq-tct`), `TachyonNullifierAccumulator`, and `BatchSwapOutputAccumulator`
//! - Enforces `PoolMigrate` turnstile caps against frozen `penumbra-1`
//! - Records `pZEC`/`pBTC` validator FROST custody withdrawal orders bound to finalized blocks

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::keys::{blake3_hash, AssetId, Hash32, Nullifier};
use crate::tree::{
    BatchSwapOutputAccumulator, BatchSwapOutputData, PqStateTree, TachyonNullifierAccumulator,
    MAX_TREE_LEAVES,
};
use crate::tx::{
    verify_tx_independent_with_min_profile, ExternalValueFlow, PqPoolError, PqTransaction,
    SecurityProfile, TxVerifyMetrics,
};

/// Maximum historical anchor roots retained in memory to prevent unbounded anchor growth.
pub const MAX_VALID_ANCHORS: usize = 256;

/// `EscrowZkSettle` is enabled ONLY for verdicts backed by a verified Vision-4 R1CS
/// execution proof (`VerifiedZkVmVerdict::sound_r1cs_verified == true`) from a
/// consensus-registered R1CS zkVM escrow verifier. Legacy or unverified verdicts
/// (opening prover-chosen words with no circuit constraints) are unconditionally rejected.
pub const ESCROW_ZK_SETTLE_ENABLED: bool = true;

/// Finalized withdrawal instruction queued for the validator set's `pd custody-signer` FROST session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFrostWithdrawal {
    pub chain_tag: String,
    pub asset_id: AssetId,
    pub amount: u64,
    pub destination_addr_hash: Hash32,
    pub tx_effect_hash: Hash32,
}

/// Outbound IBC v2 EVM packet committed into QMDB (`ibcv2/packets/{evm_chain_id}/{sequence}`)
/// for trustless BLAKE3 MMR inclusion verification on Ethereum / Base / Arbitrum / BNB Chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIbcV2Packet {
    pub sequence: u64,
    pub evm_chain_id: u64,
    pub token_contract: [u8; 20],
    pub asset_id: AssetId,
    pub amount: u64,
    pub recipient_evm_addr: [u8; 20],
    pub tx_effect_hash: Hash32,
}

impl PendingIbcV2Packet {
    pub fn qmdb_key(&self) -> Vec<u8> {
        format!("ibcv2/packets/{}/{}", self.evm_chain_id, self.sequence).into_bytes()
    }
}

/// Outbound ICS-20 IBC v1 packet emitted directly from `penumbra-2` PQ notes
/// so existing channels (`channel-0`, `channel-2`, ...) and `hermes` relay without v1 Groth16.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIbcV1Packet {
    pub channel_id: String,
    pub sequence: u64,
    pub denom: String,
    pub asset_id: AssetId,
    pub amount: u64,
    pub destination_address: String,
    pub return_address: String,
    #[serde(default)]
    pub timeout_revision_number: u64,
    pub timeout_height: u64,
    pub timeout_timestamp: u64,
    #[serde(default)]
    pub memo: String,
    pub tx_effect_hash: Hash32,
}

#[derive(Serialize)]
struct Ics20PacketJson<'a> {
    denom: &'a str,
    amount: String,
    sender: &'a str,
    receiver: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    memo: &'a str,
}

impl PendingIbcV1Packet {
    /// Standard ICS-20 IBC v1 packet commitment path in Cnidarium / ICS-23 store.
    pub fn commitment_key(&self) -> Vec<u8> {
        format!("commitments/ports/transfer/channels/{}/sequences/{}", self.channel_id, self.sequence)
            .into_bytes()
    }

    /// Standard ICS-20 JSON packet payload matching `ibc-go` exact field ordering & `omitempty` memo.
    pub fn ics20_json_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&Ics20PacketJson {
            denom: &self.denom,
            amount: self.amount.to_string(),
            sender: &self.return_address,
            receiver: &self.destination_address,
            memo: &self.memo,
        })
        .unwrap_or_default()
    }

    /// Standard ICS-04 / `ibc-go` SHA-256 packet commitment:
    /// `SHA256(timeout_ts_be || timeout_rev_be || timeout_height_be || SHA256(ics20_json_bytes))`
    pub fn ics20_commitment_hash(&self) -> Hash32 {
        let data_hash = Sha256::digest(self.ics20_json_bytes());
        let mut h = Sha256::new();
        h.update(self.timeout_timestamp.to_be_bytes());
        h.update(self.timeout_revision_number.to_be_bytes());
        h.update(self.timeout_height.to_be_bytes());
        h.update(data_hash);
        let digest = h.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }
}

/// Live private governance tally for a proposal in `penumbra-2`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovTally {
    pub yes: u128,
    pub no: u128,
    pub abstain: u128,
}

/// Active Dutch auction record in `penumbra-2`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DutchAuctionRecord {
    pub auction_id: Hash32,
    pub input_asset: AssetId,
    pub output_asset: AssetId,
    pub input_amount: u64,
    pub min_output: u64,
    pub max_output: u64,
    pub start_height: u64,
    pub end_height: u64,
}

/// Active real shielded escrow locked inside `penumbra-2`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShieldedEscrowRecord {
    pub escrow_id: Hash32,
    pub asset_id: AssetId,
    pub amount: u64,
    pub party_a_pk: Hash32,
    pub party_b_pk: Hash32,
    pub program_id: Hash32,
    pub initial_state_hash: Hash32,
    pub deadline_height: u64,
    pub escrow_nft_id: AssetId,
}

/// Cryptographically verified PolkaVM + Ligerito zkVM execution verdict authorizing
/// deterministic `EscrowZkSettle` payout with zero counterparty cooperation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedZkVmVerdict {
    pub escrow_id: Hash32,
    pub program_id: Hash32,
    pub initial_state_hash: Hash32,
    pub execution_trace_hash: Hash32,
    pub verdict_proof_hash: Hash32,
    pub party_a_payout: u64,
    pub party_b_payout: u64,
    /// Must be `true` iff the verdict was produced by verifying a sound R1CS execution proof.
    /// Defaults to `false` for legacy payloads.
    #[serde(default)]
    pub sound_r1cs_verified: bool,
}

/// Active real shielded P2P lending offer locked inside `penumbra-2`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShieldedLoanOfferRecord {
    pub offer_id: Hash32,
    pub asset_id: AssetId,
    pub principal_locked: u64,
    pub principal_borrowed: u64,
    pub apr_bps: u32,
    pub max_leverage_bps: u32,
    pub loan_offer_nft_id: AssetId,
}

impl ShieldedLoanOfferRecord {
    pub fn available(&self) -> u64 {
        self.principal_locked.saturating_sub(self.principal_borrowed)
    }
}

/// Active real shielded isolated margin position backed by real collateral + lender reserve.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShieldedMarginPositionRecord {
    pub position_id: Hash32,
    pub offer_id: Hash32,
    pub collateral_asset_id: AssetId,
    pub collateral_amount: u64,
    pub borrow_asset_id: AssetId,
    pub borrow_amount: u64,
    pub position_nft_id: AssetId,
}

/// An active ZODA DA pin backed by a locked 100% refundable UM deposit and a shielded `PinReceipt` NFT.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaPinRecord {
    pub blob_hash: Hash32,
    pub bucket: crate::tx::DaPinBucket,
    pub deposit_uum: u64,
    pub receipt_nft_id: AssetId,
    pub pinned_epoch: u64,
    #[serde(default)]
    pub zoda_root: Option<Hash32>,
}

/// Active ZODA DA pin registry (persisted atomically alongside `PqShieldedPool` in Cnidarium JMT
/// `pq_pool/da_pins_snapshot`, preserving backwards compatibility with existing pool snapshots).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaPinRegistry {
    pub active: BTreeMap<Hash32, DaPinRecord>,
    pub total_locked_deposit_uum: u64,
}

/// Live `penumbra-2` post-quantum shielded pool state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqShieldedPool {
    pub state_tree: PqStateTree,
    pub nullifiers: TachyonNullifierAccumulator,
    pub swap_outputs: BatchSwapOutputAccumulator,
    pub valid_anchors: BTreeSet<Hash32>,
    /// Publicly audited per-asset `penumbra-1 -> penumbra-2` turnstile caps (prevents silent
    /// `penumbra-1` discrete-log inflation from overflowing into `penumbra-2`).
    pub turnstile_caps: BTreeMap<AssetId, u64>,
    pub turnstile_migrated: BTreeMap<AssetId, u64>,
    pub penumbra1_spent_nfs: BTreeSet<Hash32>,
    /// Replay-protection set for inbound FROST custody deposits `(chain_tag, source_txid)`.
    #[serde(default)]
    pub frost_received_deposits: BTreeSet<(String, Hash32)>,
    pub pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
    /// Replay-protection set for inbound IBC v2 EVM deposits `(evm_chain_id, packet_seq)`.
    pub ibcv2_received_packets: BTreeSet<(u64, u64)>,
    /// Outbound IBC v2 EVM withdrawal packets (committed into QMDB for MMR inclusion proofs).
    pub pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
    pub next_ibcv2_sequence: u64,
    /// Replay-protection set for claimed DEX swap commitments.
    #[serde(default)]
    pub claimed_swaps: BTreeSet<Hash32>,
    /// Closed & withdrawn DEX LP position IDs (prevents double close/withdraw).
    #[serde(default)]
    pub closed_positions: BTreeSet<Hash32>,
    #[serde(default)]
    pub withdrawn_positions: BTreeSet<Hash32>,
    /// Proposal-scoped nullifiers & tallies for private zero-knowledge governance voting.
    #[serde(default)]
    pub used_vote_nullifiers: BTreeSet<Hash32>,
    #[serde(default)]
    pub gov_tallies: BTreeMap<u64, GovTally>,
    /// Net delegated voting power tracked per validator.
    #[serde(default)]
    pub delegated_by_validator: BTreeMap<Hash32, u128>,
    /// Active & withdrawn Dutch auctions.
    #[serde(default)]
    pub active_auctions: BTreeMap<Hash32, DutchAuctionRecord>,
    #[serde(default)]
    pub withdrawn_auctions: BTreeSet<Hash32>,
    /// Active & settled real shielded escrows (backed by real spent PQ notes!).
    #[serde(default)]
    pub active_escrows: BTreeMap<Hash32, ShieldedEscrowRecord>,
    #[serde(default)]
    pub settled_escrows: BTreeSet<Hash32>,
    /// Verified PolkaVM + Ligerito zkVM execution verdicts registered ONLY after proof verification.
    #[serde(default)]
    pub verified_zkvm_verdicts: BTreeMap<Hash32, VerifiedZkVmVerdict>,
    /// Active & cancelled real shielded P2P lending offers (100% funded by real spent PQ notes!).
    #[serde(default)]
    pub active_loan_offers: BTreeMap<Hash32, ShieldedLoanOfferRecord>,
    #[serde(default)]
    pub cancelled_loan_offers: BTreeSet<Hash32>,
    /// Active & closed real shielded isolated margin positions.
    #[serde(default)]
    pub active_margin_positions: BTreeMap<Hash32, ShieldedMarginPositionRecord>,
    #[serde(default)]
    pub closed_margin_positions: BTreeSet<Hash32>,
    /// Real keyless on-chain Syndicate treasury reserves `(token_id_hash, quote_asset_id) -> balance`.
    #[serde(default)]
    pub syndicate_treasuries: BTreeMap<(Hash32, AssetId), u128>,
    /// Real total shielded Syndicate shares minted per `token_id_hash`.
    #[serde(default)]
    pub syndicate_shares_minted: BTreeMap<Hash32, u128>,
    /// Native ICS-20 IBC v1 support directly inside the PQ shielded pool (zero v1 Groth16 needed!).
    #[serde(default)]
    pub ibcv1_received_packets: BTreeSet<(String, u64)>,
    #[serde(default)]
    pub ibcv1_refunded_packets: BTreeSet<(String, u64)>,
    #[serde(default)]
    pub pending_ibcv1_packets: Vec<PendingIbcV1Packet>,
    #[serde(default)]
    pub next_ibcv1_sequence: BTreeMap<String, u64>,
    /// Rapid-governance kill switch: freezes legacy `penumbra-1` Groth16 `PoolMigrateIn` while
    /// keeping `penumbra-2` PQ pool & IBC v1 transfers 100% live!
    #[serde(default)]
    pub legacy_v1_frozen: bool,
    /// Automatic per-epoch turnstile velocity cap in basis points of `turnstile_caps[asset]`
    /// (0 = disabled; e.g. 1000 = 10% per epoch auto-pauses turnstile against silent Groth16 drain!).
    #[serde(default)]
    pub turnstile_window_bps: u32,
    #[serde(default)]
    pub turnstile_window_migrated: BTreeMap<AssetId, u64>,
    #[serde(default)]
    pub turnstile_breaker_tripped: bool,
    /// Permanent canonical nullifier set (NOT pruned on Tachyon epoch rollover!) preventing
    /// cross-epoch double-spends until full recursive cross-epoch non-membership proofs are active.
    #[serde(default)]
    pub spent_canonical_nullifiers: BTreeSet<Nullifier>,
    /// FIFO sliding window of valid anchor roots (bounded to `MAX_VALID_ANCHORS`).
    #[serde(default)]
    pub anchor_history: VecDeque<Hash32>,
    /// Minimum required Ligerito soundness profile (`Classical100` on devnet, `Qrom128` on mainnet).
    #[serde(default)]
    pub min_security_profile: SecurityProfile,
    /// Compute-credit market (`compute.rs`). Not in this postcard layout: pd persists it in its own
    /// file, so adding it does not break decoding of existing pool state.
    #[serde(skip)]
    pub compute: crate::compute::ComputeMarket,
    /// Shielded `PinReceipt` ZODA DA pin registry (persisted atomically in Cnidarium JMT under
    /// `pq_pool/da_pins_snapshot` so existing `PqShieldedPool` postcard decoding stays compatible).
    #[serde(skip)]
    pub da_pins: DaPinRegistry,
}

impl Default for PqShieldedPool {
    fn default() -> Self {
        Self::new()
    }
}

/// Consensus execution policy governing public `PqTransaction` admission into `PqShieldedPool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxApplyPolicy {
    /// Whether public transactions may carry privileged mint external flows (`PoolMigrateIn`,
    /// `FrostBridgeMint`, `IbcV1Mint`, `IbcV1TimeoutRefund`, `IbcV2EvmMint`).
    /// MUST be `false` on mainnet `/submit_tx` (mints enter strictly via consensus hooks!).
    pub allow_privileged_mints: bool,
    /// Minimum epochs that must elapse between `StakeUndelegate` (`start_epoch`) and `StakeUndelegateClaim`.
    pub min_unbonding_epochs: u64,
    /// Require `DexSwapClaim` to match a recorded `BatchSwapOutputData` height/pair on-chain.
    pub require_recorded_swap_output: bool,
    /// Whether public transactions may carry `PoolMigrateIn`. `false` on every real network:
    /// migration value enters only through the consensus mint queued by a penumbra-1
    /// `Ics20Withdrawal` on `PQ_MIGRATION_CHANNEL`, whose spends penumbra-1 has verified. A public
    /// `PoolMigrateIn` proves nothing about penumbra-1 funds. Only test fixtures enable it.
    pub allow_public_migration: bool,
}

impl TxApplyPolicy {
    /// Fail-closed Penumbra Mainnet admission policy.
    pub const fn mainnet() -> Self {
        Self {
            allow_privileged_mints: false,
            min_unbonding_epochs: 2,
            require_recorded_swap_output: true,
            allow_public_migration: false,
        }
    }

    /// Permissive devnet/testnet admission policy (keeps existing tests & faucet/migrate UX intact).
    pub const fn devnet() -> Self {
        Self {
            allow_privileged_mints: true,
            min_unbonding_epochs: 0,
            require_recorded_swap_output: false,
            allow_public_migration: false,
        }
    }

    /// Devnet policy that also accepts public `PoolMigrateIn`, for funding wallets in tests only.
    pub const fn test_fixtures() -> Self {
        Self {
            allow_privileged_mints: true,
            min_unbonding_epochs: 0,
            require_recorded_swap_output: false,
            allow_public_migration: true,
        }
    }
}

/// Exact overflow-free 256-bit unsigned product `(hi, lo)` of `a * b`.
fn mul_u128_wide(a: u128, b: u128) -> (u128, u128) {
    const MASK64: u128 = u64::MAX as u128;
    let al = a & MASK64;
    let ah = a >> 64;
    let bl = b & MASK64;
    let bh = b >> 64;
    let p0 = al * bl;
    let p1 = al * bh;
    let p2 = ah * bl;
    let p3 = ah * bh;
    let mid = (p0 >> 64) + (p1 & MASK64) + (p2 & MASK64);
    let lo = (p0 & MASK64) | (mid << 64);
    let hi = p3 + (p1 >> 64) + (p2 >> 64) + (mid >> 64);
    (hi, lo)
}

/// Exact overflow-free check `a * b <= c * d` over `u128`.
pub(crate) fn mul_le_mul_u128(a: u128, b: u128, c: u128, d: u128) -> bool {
    mul_u128_wide(a, b) <= mul_u128_wide(c, d)
}

/// Returns `true` iff `tx` contains any privileged mint flow that must ONLY be created by
/// consensus-verified hooks on mainnet (never by arbitrary untrusted `/submit_tx` callers).
/// The note `pd`'s block driver mints for a queued penumbra-1 → penumbra-2 transfer (IBC mint or
/// migration). Its `rseed` is public so the recipient can rebuild the note. Single source of truth
/// for the driver, `pq-wasm` and tests.
pub fn ibc_mint_note(
    channel: &str,
    seq: u64,
    is_refund: bool,
    denom: &str,
    amount: u64,
    receiver: crate::keys::PqAddress,
) -> crate::keys::PqNote {
    let rseed = crate::keys::blake3_hash(
        b"penumbra2-ibc-mint-rseed",
        format!("{channel}:{seq}:{is_refund}:{amount}").as_bytes(),
    );
    crate::keys::PqNote::new(crate::keys::asset_id_from_denom(denom), amount, receiver, rseed)
}

/// The note minted for penumbra-1 migration `seq` (raw v1 base denom is the v2 asset name).
pub fn migration_note(seq: u64, denom: &str, amount: u64, receiver: crate::keys::PqAddress) -> crate::keys::PqNote {
    ibc_mint_note(PQ_MIGRATION_CHANNEL, seq, false, denom, amount, receiver)
}

/// Must equal `penumbra_sdk_shielded_pool::component::transfer::PQ_MIGRATION_CHANNEL`.
pub const PQ_MIGRATION_CHANNEL: &str = "channel-18446744073709551615";

pub fn tx_contains_privileged_mint(tx: &PqTransaction) -> bool {
    tx.body.external_flows.iter().any(|f| {
        matches!(
            f,
            ExternalValueFlow::PoolMigrateIn { .. }
                | ExternalValueFlow::FrostBridgeMint { .. }
                | ExternalValueFlow::IbcV1Mint { .. }
                | ExternalValueFlow::IbcV1TimeoutRefund { .. }
                | ExternalValueFlow::IbcV2EvmMint { .. }
        )
    })
}

impl PqShieldedPool {
    pub fn new() -> Self {
        let state_tree = PqStateTree::new();
        let root = state_tree.root();
        let mut valid_anchors = BTreeSet::new();
        valid_anchors.insert(root);
        let mut anchor_history = VecDeque::with_capacity(MAX_VALID_ANCHORS);
        anchor_history.push_back(root);
        Self {
            state_tree,
            nullifiers: TachyonNullifierAccumulator::new(),
            swap_outputs: BatchSwapOutputAccumulator::new(),
            valid_anchors,
            turnstile_caps: BTreeMap::new(),
            turnstile_migrated: BTreeMap::new(),
            penumbra1_spent_nfs: BTreeSet::new(),
            frost_received_deposits: BTreeSet::new(),
            pending_frost_withdrawals: Vec::new(),
            ibcv2_received_packets: BTreeSet::new(),
            pending_ibcv2_packets: Vec::new(),
            next_ibcv2_sequence: 0,
            claimed_swaps: BTreeSet::new(),
            closed_positions: BTreeSet::new(),
            withdrawn_positions: BTreeSet::new(),
            used_vote_nullifiers: BTreeSet::new(),
            gov_tallies: BTreeMap::new(),
            delegated_by_validator: BTreeMap::new(),
            active_auctions: BTreeMap::new(),
            withdrawn_auctions: BTreeSet::new(),
            active_escrows: BTreeMap::new(),
            settled_escrows: BTreeSet::new(),
            verified_zkvm_verdicts: BTreeMap::new(),
            active_loan_offers: BTreeMap::new(),
            cancelled_loan_offers: BTreeSet::new(),
            active_margin_positions: BTreeMap::new(),
            closed_margin_positions: BTreeSet::new(),
            syndicate_treasuries: BTreeMap::new(),
            syndicate_shares_minted: BTreeMap::new(),
            ibcv1_received_packets: BTreeSet::new(),
            ibcv1_refunded_packets: BTreeSet::new(),
            pending_ibcv1_packets: Vec::new(),
            next_ibcv1_sequence: BTreeMap::new(),
            legacy_v1_frozen: false,
            turnstile_window_bps: 0,
            turnstile_window_migrated: BTreeMap::new(),
            turnstile_breaker_tripped: false,
            spent_canonical_nullifiers: BTreeSet::new(),
            anchor_history,
            min_security_profile: SecurityProfile::Classical100,
            compute: Default::default(),
            da_pins: Default::default(),
        }
    }

    pub fn set_min_security_profile(&mut self, profile: SecurityProfile) {
        self.min_security_profile = profile;
    }

    fn record_anchor(&mut self, root: Hash32) {
        if self.valid_anchors.insert(root) {
            self.anchor_history.push_back(root);
            while self.anchor_history.len() > MAX_VALID_ANCHORS {
                if let Some(oldest) = self.anchor_history.pop_front() {
                    self.valid_anchors.remove(&oldest);
                }
            }
        }
    }

    pub fn set_turnstile_cap(&mut self, asset_id: AssetId, max_supply: u64) {
        self.turnstile_caps.insert(asset_id, max_supply);
    }

    /// Configure the per-epoch velocity circuit breaker in bps of `turnstile_caps[asset]` (e.g. 1000 = 10%).
    pub fn set_turnstile_window_bps(&mut self, bps: u32) {
        self.turnstile_window_bps = bps.min(10_000);
    }

    /// Governance recovery hook after verifying an anomalous turnstile velocity spike.
    pub fn reset_turnstile_breaker(&mut self) {
        self.turnstile_breaker_tripped = false;
        self.turnstile_window_migrated.clear();
    }

    /// Rapid-governance kill switch for the legacy `penumbra-1` Groth16 pool.
    pub fn set_legacy_v1_frozen(&mut self, frozen: bool) {
        self.legacy_v1_frozen = frozen;
    }

    /// Deserialize `PqShieldedPool` from postcard bytes, falling back seamlessly to older
    /// snapshot layouts so live testnet notes are never lost across upgrades.
    pub fn from_postcard_compat(bytes: &[u8]) -> Option<Self> {
        if let Ok(v6) = postcard::from_bytes::<Self>(bytes) {
            return Some(v6);
        }
        #[derive(Deserialize)]
        struct PqShieldedPoolV5 {
            state_tree: PqStateTree,
            nullifiers: TachyonNullifierAccumulator,
            swap_outputs: BatchSwapOutputAccumulator,
            valid_anchors: BTreeSet<Hash32>,
            turnstile_caps: BTreeMap<AssetId, u64>,
            turnstile_migrated: BTreeMap<AssetId, u64>,
            penumbra1_spent_nfs: BTreeSet<Hash32>,
            frost_received_deposits: BTreeSet<(String, Hash32)>,
            pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
            ibcv2_received_packets: BTreeSet<(u64, u64)>,
            pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
            next_ibcv2_sequence: u64,
            claimed_swaps: BTreeSet<Hash32>,
            closed_positions: BTreeSet<Hash32>,
            withdrawn_positions: BTreeSet<Hash32>,
            used_vote_nullifiers: BTreeSet<Hash32>,
            gov_tallies: BTreeMap<u64, GovTally>,
            delegated_by_validator: BTreeMap<Hash32, u128>,
            active_auctions: BTreeMap<Hash32, DutchAuctionRecord>,
            withdrawn_auctions: BTreeSet<Hash32>,
            active_escrows: BTreeMap<Hash32, ShieldedEscrowRecord>,
            settled_escrows: BTreeSet<Hash32>,
            verified_zkvm_verdicts: BTreeMap<Hash32, VerifiedZkVmVerdict>,
            ibcv1_received_packets: BTreeSet<(String, u64)>,
            ibcv1_refunded_packets: BTreeSet<(String, u64)>,
            pending_ibcv1_packets: Vec<PendingIbcV1Packet>,
            next_ibcv1_sequence: BTreeMap<String, u64>,
            legacy_v1_frozen: bool,
            turnstile_window_bps: u32,
            turnstile_window_migrated: BTreeMap<AssetId, u64>,
            turnstile_breaker_tripped: bool,
            spent_canonical_nullifiers: BTreeSet<Nullifier>,
            anchor_history: VecDeque<Hash32>,
            min_security_profile: SecurityProfile,
        }
        if let Ok(v5) = postcard::from_bytes::<PqShieldedPoolV5>(bytes) {
            return Some(Self {
                state_tree: v5.state_tree,
                nullifiers: v5.nullifiers,
                swap_outputs: v5.swap_outputs,
                valid_anchors: v5.valid_anchors,
                turnstile_caps: v5.turnstile_caps,
                turnstile_migrated: v5.turnstile_migrated,
                penumbra1_spent_nfs: v5.penumbra1_spent_nfs,
                frost_received_deposits: v5.frost_received_deposits,
                pending_frost_withdrawals: v5.pending_frost_withdrawals,
                ibcv2_received_packets: v5.ibcv2_received_packets,
                pending_ibcv2_packets: v5.pending_ibcv2_packets,
                next_ibcv2_sequence: v5.next_ibcv2_sequence,
                claimed_swaps: v5.claimed_swaps,
                closed_positions: v5.closed_positions,
                withdrawn_positions: v5.withdrawn_positions,
                used_vote_nullifiers: v5.used_vote_nullifiers,
                gov_tallies: v5.gov_tallies,
                delegated_by_validator: v5.delegated_by_validator,
                active_auctions: v5.active_auctions,
                withdrawn_auctions: v5.withdrawn_auctions,
                active_escrows: v5.active_escrows,
                settled_escrows: v5.settled_escrows,
                verified_zkvm_verdicts: v5.verified_zkvm_verdicts,
                active_loan_offers: BTreeMap::new(),
                cancelled_loan_offers: BTreeSet::new(),
                active_margin_positions: BTreeMap::new(),
                closed_margin_positions: BTreeSet::new(),
                syndicate_treasuries: BTreeMap::new(),
                syndicate_shares_minted: BTreeMap::new(),
                ibcv1_received_packets: v5.ibcv1_received_packets,
                ibcv1_refunded_packets: v5.ibcv1_refunded_packets,
                pending_ibcv1_packets: v5.pending_ibcv1_packets,
                next_ibcv1_sequence: v5.next_ibcv1_sequence,
                legacy_v1_frozen: v5.legacy_v1_frozen,
                turnstile_window_bps: v5.turnstile_window_bps,
                turnstile_window_migrated: v5.turnstile_window_migrated,
                turnstile_breaker_tripped: v5.turnstile_breaker_tripped,
                spent_canonical_nullifiers: v5.spent_canonical_nullifiers,
                anchor_history: v5.anchor_history,
                min_security_profile: v5.min_security_profile,
                compute: Default::default(),
            da_pins: Default::default(),
            });
        }
        #[derive(Deserialize)]
        struct PqShieldedPoolV4 {
            state_tree: PqStateTree,
            nullifiers: TachyonNullifierAccumulator,
            swap_outputs: BatchSwapOutputAccumulator,
            valid_anchors: BTreeSet<Hash32>,
            turnstile_caps: BTreeMap<AssetId, u64>,
            turnstile_migrated: BTreeMap<AssetId, u64>,
            penumbra1_spent_nfs: BTreeSet<Hash32>,
            frost_received_deposits: BTreeSet<(String, Hash32)>,
            pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
            ibcv2_received_packets: BTreeSet<(u64, u64)>,
            pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
            next_ibcv2_sequence: u64,
            claimed_swaps: BTreeSet<Hash32>,
            closed_positions: BTreeSet<Hash32>,
            withdrawn_positions: BTreeSet<Hash32>,
            used_vote_nullifiers: BTreeSet<Hash32>,
            gov_tallies: BTreeMap<u64, GovTally>,
            delegated_by_validator: BTreeMap<Hash32, u128>,
            active_auctions: BTreeMap<Hash32, DutchAuctionRecord>,
            withdrawn_auctions: BTreeSet<Hash32>,
            ibcv1_received_packets: BTreeSet<(String, u64)>,
            ibcv1_refunded_packets: BTreeSet<(String, u64)>,
            pending_ibcv1_packets: Vec<PendingIbcV1Packet>,
            next_ibcv1_sequence: BTreeMap<String, u64>,
            legacy_v1_frozen: bool,
            turnstile_window_bps: u32,
            turnstile_window_migrated: BTreeMap<AssetId, u64>,
            turnstile_breaker_tripped: bool,
            spent_canonical_nullifiers: BTreeSet<Nullifier>,
            anchor_history: VecDeque<Hash32>,
            min_security_profile: SecurityProfile,
        }
        if let Ok(v4) = postcard::from_bytes::<PqShieldedPoolV4>(bytes) {
            return Some(Self {
                state_tree: v4.state_tree,
                nullifiers: v4.nullifiers,
                swap_outputs: v4.swap_outputs,
                valid_anchors: v4.valid_anchors,
                turnstile_caps: v4.turnstile_caps,
                turnstile_migrated: v4.turnstile_migrated,
                penumbra1_spent_nfs: v4.penumbra1_spent_nfs,
                frost_received_deposits: v4.frost_received_deposits,
                pending_frost_withdrawals: v4.pending_frost_withdrawals,
                ibcv2_received_packets: v4.ibcv2_received_packets,
                pending_ibcv2_packets: v4.pending_ibcv2_packets,
                next_ibcv2_sequence: v4.next_ibcv2_sequence,
                claimed_swaps: v4.claimed_swaps,
                closed_positions: v4.closed_positions,
                withdrawn_positions: v4.withdrawn_positions,
                used_vote_nullifiers: v4.used_vote_nullifiers,
                gov_tallies: v4.gov_tallies,
                delegated_by_validator: v4.delegated_by_validator,
                active_auctions: v4.active_auctions,
                withdrawn_auctions: v4.withdrawn_auctions,
                active_escrows: BTreeMap::new(),
                settled_escrows: BTreeSet::new(),
                verified_zkvm_verdicts: BTreeMap::new(),
                active_loan_offers: BTreeMap::new(),
                cancelled_loan_offers: BTreeSet::new(),
                active_margin_positions: BTreeMap::new(),
                closed_margin_positions: BTreeSet::new(),
                syndicate_treasuries: BTreeMap::new(),
                syndicate_shares_minted: BTreeMap::new(),
                ibcv1_received_packets: v4.ibcv1_received_packets,
                ibcv1_refunded_packets: v4.ibcv1_refunded_packets,
                pending_ibcv1_packets: v4.pending_ibcv1_packets,
                next_ibcv1_sequence: v4.next_ibcv1_sequence,
                legacy_v1_frozen: v4.legacy_v1_frozen,
                turnstile_window_bps: v4.turnstile_window_bps,
                turnstile_window_migrated: v4.turnstile_window_migrated,
                turnstile_breaker_tripped: v4.turnstile_breaker_tripped,
                spent_canonical_nullifiers: v4.spent_canonical_nullifiers,
                anchor_history: v4.anchor_history,
                min_security_profile: v4.min_security_profile,
                compute: Default::default(),
            da_pins: Default::default(),
            });
        }
        #[derive(Deserialize)]
        struct PqShieldedPoolV3 {
            state_tree: PqStateTree,
            nullifiers: TachyonNullifierAccumulator,
            swap_outputs: BatchSwapOutputAccumulator,
            valid_anchors: BTreeSet<Hash32>,
            turnstile_caps: BTreeMap<AssetId, u64>,
            turnstile_migrated: BTreeMap<AssetId, u64>,
            penumbra1_spent_nfs: BTreeSet<Hash32>,
            frost_received_deposits: BTreeSet<(String, Hash32)>,
            pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
            ibcv2_received_packets: BTreeSet<(u64, u64)>,
            pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
            next_ibcv2_sequence: u64,
            claimed_swaps: BTreeSet<Hash32>,
            closed_positions: BTreeSet<Hash32>,
            withdrawn_positions: BTreeSet<Hash32>,
            used_vote_nullifiers: BTreeSet<Hash32>,
            gov_tallies: BTreeMap<u64, GovTally>,
            delegated_by_validator: BTreeMap<Hash32, u128>,
            active_auctions: BTreeMap<Hash32, DutchAuctionRecord>,
            withdrawn_auctions: BTreeSet<Hash32>,
            ibcv1_received_packets: BTreeSet<(String, u64)>,
            ibcv1_refunded_packets: BTreeSet<(String, u64)>,
            pending_ibcv1_packets: Vec<PendingIbcV1Packet>,
            next_ibcv1_sequence: BTreeMap<String, u64>,
            legacy_v1_frozen: bool,
        }
        if let Ok(v3) = postcard::from_bytes::<PqShieldedPoolV3>(bytes) {
            return Some(Self {
                state_tree: v3.state_tree,
                nullifiers: v3.nullifiers,
                swap_outputs: v3.swap_outputs,
                valid_anchors: v3.valid_anchors,
                turnstile_caps: v3.turnstile_caps,
                turnstile_migrated: v3.turnstile_migrated,
                penumbra1_spent_nfs: v3.penumbra1_spent_nfs,
                frost_received_deposits: v3.frost_received_deposits,
                pending_frost_withdrawals: v3.pending_frost_withdrawals,
                ibcv2_received_packets: v3.ibcv2_received_packets,
                pending_ibcv2_packets: v3.pending_ibcv2_packets,
                next_ibcv2_sequence: v3.next_ibcv2_sequence,
                claimed_swaps: v3.claimed_swaps,
                closed_positions: v3.closed_positions,
                withdrawn_positions: v3.withdrawn_positions,
                used_vote_nullifiers: v3.used_vote_nullifiers,
                gov_tallies: v3.gov_tallies,
                delegated_by_validator: v3.delegated_by_validator,
                active_auctions: v3.active_auctions,
                withdrawn_auctions: v3.withdrawn_auctions,
                active_escrows: BTreeMap::new(),
                settled_escrows: BTreeSet::new(),
                verified_zkvm_verdicts: BTreeMap::new(),
                active_loan_offers: BTreeMap::new(),
                cancelled_loan_offers: BTreeSet::new(),
                active_margin_positions: BTreeMap::new(),
                closed_margin_positions: BTreeSet::new(),
                syndicate_treasuries: BTreeMap::new(),
                syndicate_shares_minted: BTreeMap::new(),
                ibcv1_received_packets: v3.ibcv1_received_packets,
                ibcv1_refunded_packets: v3.ibcv1_refunded_packets,
                pending_ibcv1_packets: v3.pending_ibcv1_packets,
                next_ibcv1_sequence: v3.next_ibcv1_sequence,
                legacy_v1_frozen: v3.legacy_v1_frozen,
                turnstile_window_bps: 0,
                turnstile_window_migrated: BTreeMap::new(),
                turnstile_breaker_tripped: false,
                spent_canonical_nullifiers: BTreeSet::new(),
                anchor_history: VecDeque::new(),
                min_security_profile: SecurityProfile::Classical100,
                compute: Default::default(),
            da_pins: Default::default(),
            });
        }
        #[derive(Deserialize)]
        struct PqShieldedPoolV2 {
            state_tree: PqStateTree,
            nullifiers: TachyonNullifierAccumulator,
            swap_outputs: BatchSwapOutputAccumulator,
            valid_anchors: BTreeSet<Hash32>,
            turnstile_caps: BTreeMap<AssetId, u64>,
            turnstile_migrated: BTreeMap<AssetId, u64>,
            penumbra1_spent_nfs: BTreeSet<Hash32>,
            frost_received_deposits: BTreeSet<(String, Hash32)>,
            pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
            ibcv2_received_packets: BTreeSet<(u64, u64)>,
            pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
            next_ibcv2_sequence: u64,
            claimed_swaps: BTreeSet<Hash32>,
            closed_positions: BTreeSet<Hash32>,
            withdrawn_positions: BTreeSet<Hash32>,
            used_vote_nullifiers: BTreeSet<Hash32>,
            gov_tallies: BTreeMap<u64, GovTally>,
            delegated_by_validator: BTreeMap<Hash32, u128>,
            active_auctions: BTreeMap<Hash32, DutchAuctionRecord>,
            withdrawn_auctions: BTreeSet<Hash32>,
        }
        if let Ok(v2) = postcard::from_bytes::<PqShieldedPoolV2>(bytes) {
            return Some(Self {
                state_tree: v2.state_tree,
                nullifiers: v2.nullifiers,
                swap_outputs: v2.swap_outputs,
                valid_anchors: v2.valid_anchors,
                turnstile_caps: v2.turnstile_caps,
                turnstile_migrated: v2.turnstile_migrated,
                penumbra1_spent_nfs: v2.penumbra1_spent_nfs,
                frost_received_deposits: v2.frost_received_deposits,
                pending_frost_withdrawals: v2.pending_frost_withdrawals,
                ibcv2_received_packets: v2.ibcv2_received_packets,
                pending_ibcv2_packets: v2.pending_ibcv2_packets,
                next_ibcv2_sequence: v2.next_ibcv2_sequence,
                claimed_swaps: v2.claimed_swaps,
                closed_positions: v2.closed_positions,
                withdrawn_positions: v2.withdrawn_positions,
                used_vote_nullifiers: v2.used_vote_nullifiers,
                gov_tallies: v2.gov_tallies,
                delegated_by_validator: v2.delegated_by_validator,
                active_auctions: v2.active_auctions,
                withdrawn_auctions: v2.withdrawn_auctions,
                active_escrows: BTreeMap::new(),
                settled_escrows: BTreeSet::new(),
                verified_zkvm_verdicts: BTreeMap::new(),
                active_loan_offers: BTreeMap::new(),
                cancelled_loan_offers: BTreeSet::new(),
                active_margin_positions: BTreeMap::new(),
                closed_margin_positions: BTreeSet::new(),
                syndicate_treasuries: BTreeMap::new(),
                syndicate_shares_minted: BTreeMap::new(),
                ibcv1_received_packets: BTreeSet::new(),
                ibcv1_refunded_packets: BTreeSet::new(),
                pending_ibcv1_packets: Vec::new(),
                next_ibcv1_sequence: BTreeMap::new(),
                legacy_v1_frozen: false,
                turnstile_window_bps: 0,
                turnstile_window_migrated: BTreeMap::new(),
                turnstile_breaker_tripped: false,
                spent_canonical_nullifiers: BTreeSet::new(),
                anchor_history: VecDeque::new(),
                min_security_profile: SecurityProfile::Classical100,
                compute: Default::default(),
            da_pins: Default::default(),
            });
        }
        #[derive(Deserialize)]
        struct PqShieldedPoolV1 {
            state_tree: PqStateTree,
            nullifiers: TachyonNullifierAccumulator,
            swap_outputs: BatchSwapOutputAccumulator,
            valid_anchors: BTreeSet<Hash32>,
            turnstile_caps: BTreeMap<AssetId, u64>,
            turnstile_migrated: BTreeMap<AssetId, u64>,
            penumbra1_spent_nfs: BTreeSet<Hash32>,
            frost_received_deposits: BTreeSet<(String, Hash32)>,
            pending_frost_withdrawals: Vec<PendingFrostWithdrawal>,
            ibcv2_received_packets: BTreeSet<(u64, u64)>,
            pending_ibcv2_packets: Vec<PendingIbcV2Packet>,
            next_ibcv2_sequence: u64,
        }
        postcard::from_bytes::<PqShieldedPoolV1>(bytes)
            .ok()
            .map(|v1| Self {
                state_tree: v1.state_tree,
                nullifiers: v1.nullifiers,
                swap_outputs: v1.swap_outputs,
                valid_anchors: v1.valid_anchors,
                turnstile_caps: v1.turnstile_caps,
                turnstile_migrated: v1.turnstile_migrated,
                penumbra1_spent_nfs: v1.penumbra1_spent_nfs,
                frost_received_deposits: v1.frost_received_deposits,
                pending_frost_withdrawals: v1.pending_frost_withdrawals,
                ibcv2_received_packets: v1.ibcv2_received_packets,
                pending_ibcv2_packets: v1.pending_ibcv2_packets,
                next_ibcv2_sequence: v1.next_ibcv2_sequence,
                claimed_swaps: BTreeSet::new(),
                closed_positions: BTreeSet::new(),
                withdrawn_positions: BTreeSet::new(),
                used_vote_nullifiers: BTreeSet::new(),
                gov_tallies: BTreeMap::new(),
                delegated_by_validator: BTreeMap::new(),
                active_auctions: BTreeMap::new(),
                withdrawn_auctions: BTreeSet::new(),
                active_escrows: BTreeMap::new(),
                settled_escrows: BTreeSet::new(),
                verified_zkvm_verdicts: BTreeMap::new(),
                active_loan_offers: BTreeMap::new(),
                cancelled_loan_offers: BTreeSet::new(),
                active_margin_positions: BTreeMap::new(),
                closed_margin_positions: BTreeSet::new(),
                syndicate_treasuries: BTreeMap::new(),
                syndicate_shares_minted: BTreeMap::new(),
                ibcv1_received_packets: BTreeSet::new(),
                ibcv1_refunded_packets: BTreeSet::new(),
                pending_ibcv1_packets: Vec::new(),
                next_ibcv1_sequence: BTreeMap::new(),
                legacy_v1_frozen: false,
                turnstile_window_bps: 0,
                turnstile_window_migrated: BTreeMap::new(),
                turnstile_breaker_tripped: false,
                spent_canonical_nullifiers: BTreeSet::new(),
                anchor_history: VecDeque::new(),
                min_security_profile: SecurityProfile::Classical100,
                compute: Default::default(),
            da_pins: Default::default(),
            })
    }

    /// Canonical 32-byte cryptographic state root of the entire `PqShieldedPool`
    /// committed atomically inside Cnidarium's JMT (`pq_pool/state_root`) every block so
    /// `Header.app_hash` authenticates the PQ shielded pool!
    pub fn state_commitment(&self) -> Hash32 {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&self.state_tree.root());
        buf.extend_from_slice(&self.state_tree.len().to_le_bytes());
        buf.extend_from_slice(&self.nullifiers.current_epoch.to_le_bytes());
        buf.extend_from_slice(&self.nullifiers.historical_accumulator_root);
        buf.extend_from_slice(&(self.spent_canonical_nullifiers.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(self.active_escrows.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(self.active_loan_offers.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(self.active_margin_positions.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(self.syndicate_treasuries.len() as u64).to_le_bytes());
        buf.push(u8::from(self.legacy_v1_frozen));
        buf.push(u8::from(self.turnstile_breaker_tripped));
        if let Some(c) = self.compute.commitment() {
            buf.extend_from_slice(&c);
        }
        crate::keys::blake3_hash(b"penumbra2-pq-pool-state-root-v1", &buf)
    }

    /// Verify and apply a `penumbra-2` transaction atomically under default devnet policy.
    pub fn apply_tx(&mut self, tx: &PqTransaction) -> Result<TxVerifyMetrics, PqPoolError> {
        self.apply_tx_with_policy(tx, TxApplyPolicy::devnet())
    }

    fn check_tx_policy(&self, tx: &PqTransaction, policy: TxApplyPolicy) -> Result<(), PqPoolError> {
        if !policy.allow_privileged_mints && tx_contains_privileged_mint(tx) {
            return Err(PqPoolError::UnauthorizedPrivilegedMint);
        }
        // The migration channel is written only by consensus (v1 burn -> queued mint). A public
        // flow naming it could squat a (channel, seq) slot and make the real mint fail after the
        // user already burned on penumbra-1.
        if tx.body.external_flows.iter().any(|f| match f {
            ExternalValueFlow::IbcV1Mint { channel_id, .. }
            | ExternalValueFlow::IbcV1TimeoutRefund { channel_id, .. }
            | ExternalValueFlow::IbcV1Withdrawal { channel_id, .. } => channel_id == PQ_MIGRATION_CHANNEL,
            _ => false,
        }) {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "the penumbra-2 migration channel is reserved for consensus mints".into(),
            ));
        }
        if !policy.allow_public_migration
            && tx.body.external_flows.iter().any(|f| matches!(f, ExternalValueFlow::PoolMigrateIn { .. }))
        {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "PoolMigrateIn is consensus-only: migrate by burning on penumbra-1 with an Ics20Withdrawal \
                 on the penumbra-2 migration channel"
                    .into(),
            ));
        }
        // Enforce Tachyon active-epoch binding so spends from pruned epochs can NEVER replay!
        if tx.body.epoch != self.nullifiers.current_epoch {
            return Err(PqPoolError::InvalidEpoch {
                expected: self.nullifiers.current_epoch,
                got: tx.body.epoch,
            });
        }
        if policy.min_unbonding_epochs > 0 {
            for flow in &tx.body.external_flows {
                if let ExternalValueFlow::StakeUndelegateClaim {
                    validator_id,
                    unbonding_asset_id,
                    ..
                } = flow
                {
                    let cur = self.nullifiers.current_epoch;
                    let max_mature = cur.checked_sub(policy.min_unbonding_epochs);
                    let is_mature = match max_mature {
                        None => false,
                        Some(m) => (0..=m).any(|e| {
                            crate::keys::unbonding_asset_id(validator_id, e) == *unbonding_asset_id
                        }),
                    };
                    if !is_mature {
                        return Err(PqPoolError::UnbondingNotMature {
                            start_epoch: cur,
                            current_epoch: cur,
                            required_delay: policy.min_unbonding_epochs,
                        });
                    }
                }
            }
        }
        if policy.require_recorded_swap_output {
            for flow in &tx.body.external_flows {
                if let ExternalValueFlow::DexSwapClaim {
                    swap_commitment, ..
                } = flow
                {
                    if self.swap_outputs.is_empty() || *swap_commitment == [0u8; 32] {
                        return Err(PqPoolError::UnknownSwapOutput);
                    }
                }
            }
        }
        Ok(())
    }

    /// Verify and apply a `penumbra-2` transaction atomically under explicit `TxApplyPolicy`
    /// (`TxApplyPolicy::mainnet()` rejects all public privileged mints, enforces unbonding maturity,
    /// and checks recorded DEX batch swap outputs).
    pub fn apply_tx_with_policy(
        &mut self,
        tx: &PqTransaction,
        policy: TxApplyPolicy,
    ) -> Result<TxVerifyMetrics, PqPoolError> {
        self.check_tx_policy(tx, policy)?;
        let metrics = verify_tx_independent_with_min_profile(
            tx,
            &self.valid_anchors,
            self.min_security_profile,
            |nf| self.nullifiers.contains_active(nf) || self.spent_canonical_nullifiers.contains(nf),
        )?;
        self.apply_tx_commit(tx, policy, metrics, false)
    }

    /// Commit a transaction whose cryptographic proof (`verify_tx_independent_with_min_profile`)
    /// was already verified in parallel against a snapshot of `(valid_anchors, min_security_profile)`.
    ///
    /// Re-checks `min_security_profile`, `valid_anchors`, and within-tx + cross-tx nullifier
    /// uniqueness sequentially before mutating any pool state.
    pub fn apply_tx_preverified(
        &mut self,
        tx: &PqTransaction,
        policy: TxApplyPolicy,
        metrics: TxVerifyMetrics,
    ) -> Result<TxVerifyMetrics, PqPoolError> {
        if tx.body.profile < self.min_security_profile {
            return Err(PqPoolError::SecurityProfileTooLow);
        }
        if !self.valid_anchors.contains(&tx.body.anchor_root) {
            return Err(PqPoolError::UnknownAnchor);
        }
        let mut seen_nfs: BTreeSet<Hash32> = BTreeSet::new();
        for nf in &tx.body.nullifiers {
            if !seen_nfs.insert(*nf)
                || self.nullifiers.contains_active(nf)
                || self.spent_canonical_nullifiers.contains(nf)
            {
                return Err(PqPoolError::NullifierAlreadySpent);
            }
        }
        self.apply_tx_commit(tx, policy, metrics, false)
    }

    /// Commit a preverified transaction while deferring `state_tree` internal-node hashing and
    /// `record_anchor` until [`Self::flush_deferred_state_tree`] is called once per block.
    pub fn apply_tx_preverified_deferred(
        &mut self,
        tx: &PqTransaction,
        policy: TxApplyPolicy,
        metrics: TxVerifyMetrics,
    ) -> Result<TxVerifyMetrics, PqPoolError> {
        if tx.body.profile < self.min_security_profile {
            return Err(PqPoolError::SecurityProfileTooLow);
        }
        if !self.valid_anchors.contains(&tx.body.anchor_root) {
            return Err(PqPoolError::UnknownAnchor);
        }
        let mut seen_nfs: BTreeSet<Hash32> = BTreeSet::new();
        for nf in &tx.body.nullifiers {
            if !seen_nfs.insert(*nf)
                || self.nullifiers.contains_active(nf)
                || self.spent_canonical_nullifiers.contains(nf)
            {
                return Err(PqPoolError::NullifierAlreadySpent);
            }
        }
        self.apply_tx_commit(tx, policy, metrics, true)
    }

    /// Recompute deferred `state_tree` internal nodes starting from `start_pos` and record
    /// the resulting end-of-block anchor root once (avoiding intra-block anchor eviction).
    pub fn flush_deferred_state_tree(&mut self, start_pos: u64) {
        self.state_tree.recompute_range(start_pos);
        self.record_anchor(self.state_tree.root());
    }

    fn apply_tx_commit(
        &mut self,
        tx: &PqTransaction,
        policy: TxApplyPolicy,
        metrics: TxVerifyMetrics,
        defer_tree: bool,
    ) -> Result<TxVerifyMetrics, PqPoolError> {
        self.check_tx_policy(tx, policy)?;
        // Guard state commitment tree capacity before mutating anything.
        if self
            .state_tree
            .len()
            .saturating_add(tx.body.output_commitments.len() as u64)
            > MAX_TREE_LEAVES
        {
            return Err(PqPoolError::TreeFull);
        }

        // Atomic pre-commit validation across ALL flows (blocks cross-tx AND within-tx replay/cap bypass!)
        let mut seen_p1_nfs: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_frost_deposits: BTreeSet<(String, Hash32)> = BTreeSet::new();
        let mut seen_ibcv2_packets: BTreeSet<(u64, u64)> = BTreeSet::new();
        let mut seen_ibcv1_packets: BTreeSet<(String, u64)> = BTreeSet::new();
        let mut seen_ibcv1_refunds: BTreeSet<(String, u64)> = BTreeSet::new();
        let mut seen_claimed_swaps: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_closed_pos: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_withdrawn_pos: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_vote_nfs: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_withdrawn_auctions: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_opened_escrows: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_settled_escrows: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_da_pins: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_da_unpins: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_opened_loans: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_cancelled_loans: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_opened_margin: BTreeSet<Hash32> = BTreeSet::new();
        let mut seen_closed_margin: BTreeSet<Hash32> = BTreeSet::new();
        let mut batch_offer_borrows: BTreeMap<Hash32, u64> = BTreeMap::new();
        let mut batch_syn_sub_quote: BTreeMap<(Hash32, AssetId), u128> = BTreeMap::new();
        let mut batch_syn_sub_shares: BTreeMap<Hash32, u128> = BTreeMap::new();
        let mut seen_syn_sub_tokens: BTreeSet<Hash32> = BTreeSet::new();
        let mut batch_syn_redeem_quote: BTreeMap<(Hash32, AssetId), u128> = BTreeMap::new();
        let mut batch_syn_redeem_shares: BTreeMap<Hash32, u128> = BTreeMap::new();
        let mut seen_syn_redeem_tokens: BTreeSet<Hash32> = BTreeSet::new();
        let mut batch_migrated: BTreeMap<AssetId, u128> = BTreeMap::new();

        for flow in &tx.body.external_flows {
            match flow {
                ExternalValueFlow::PoolMigrateIn {
                    asset_id,
                    amount,
                    penumbra1_nullifier,
                } => {
                    if self.legacy_v1_frozen {
                        return Err(PqPoolError::LegacyPoolFrozen);
                    }
                    if self.turnstile_breaker_tripped {
                        return Err(PqPoolError::TurnstileBreakerTripped);
                    }
                    if self.penumbra1_spent_nfs.contains(penumbra1_nullifier)
                        || !seen_p1_nfs.insert(*penumbra1_nullifier)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let acc = batch_migrated.entry(*asset_id).or_default();
                    *acc = acc.saturating_add(*amount as u128);
                    // Fail-closed whenever turnstile caps are configured: unlisted assets are rejected!
                    let cap_opt = if self.turnstile_caps.is_empty() {
                        None
                    } else {
                        Some(
                            *self
                                .turnstile_caps
                                .get(asset_id)
                                .ok_or(PqPoolError::TurnstileCapExceeded)?,
                        )
                    };
                    if let Some(cap) = cap_opt {
                        let cur = self.turnstile_migrated.get(asset_id).copied().unwrap_or(0) as u128;
                        if cur.saturating_add(*acc) > cap as u128 {
                            return Err(PqPoolError::TurnstileCapExceeded);
                        }
                        if self.turnstile_window_bps > 0 {
                            let max_window =
                                ((cap as u128).saturating_mul(self.turnstile_window_bps as u128) / 10_000).max(1);
                            let win_cur = self
                                .turnstile_window_migrated
                                .get(asset_id)
                                .copied()
                                .unwrap_or(0) as u128;
                            if win_cur.saturating_add(*acc) > max_window {
                                // Atomic rejection: never mutate pool state on a rejected tx!
                                return Err(PqPoolError::TurnstileBreakerTripped);
                            }
                        }
                    }
                }
                ExternalValueFlow::FrostBridgeMint {
                    chain_tag,
                    source_txid,
                    ..
                } => {
                    let key = (chain_tag.clone(), *source_txid);
                    if self.frost_received_deposits.contains(&key)
                        || !seen_frost_deposits.insert(key)
                    {
                        return Err(PqPoolError::DuplicateBridgeDeposit);
                    }
                }
                ExternalValueFlow::IbcV2EvmMint {
                    evm_chain_id,
                    packet_seq,
                    ..
                } => {
                    let key = (*evm_chain_id, *packet_seq);
                    if self.ibcv2_received_packets.contains(&key)
                        || !seen_ibcv2_packets.insert(key)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::IbcV1Mint {
                    channel_id,
                    packet_seq,
                    ..
                } => {
                    let key = (channel_id.clone(), *packet_seq);
                    if self.ibcv1_received_packets.contains(&key)
                        || !seen_ibcv1_packets.insert(key)
                    {
                        return Err(PqPoolError::DuplicateIbcPacket);
                    }
                }
                ExternalValueFlow::IbcV1TimeoutRefund {
                    channel_id,
                    packet_seq,
                    asset_id,
                    amount,
                } => {
                    let key = (channel_id.clone(), *packet_seq);
                    if self.ibcv1_refunded_packets.contains(&key)
                        || !seen_ibcv1_refunds.insert(key)
                    {
                        return Err(PqPoolError::DuplicateIbcPacket);
                    }
                    let matches_outbound = self.pending_ibcv1_packets.iter().any(|p| {
                        p.channel_id == *channel_id
                            && p.sequence == *packet_seq
                            && p.asset_id == *asset_id
                            && p.amount == *amount
                    });
                    if !matches_outbound {
                        return Err(PqPoolError::UnknownIbcPacket);
                    }
                }
                ExternalValueFlow::DexSwapClaim { swap_commitment, .. } => {
                    if self.claimed_swaps.contains(swap_commitment)
                        || !seen_claimed_swaps.insert(*swap_commitment)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::DexPositionClose { position_id, .. } => {
                    if self.closed_positions.contains(position_id)
                        || !seen_closed_pos.insert(*position_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::DexPositionWithdraw { position_id, .. } => {
                    if self.withdrawn_positions.contains(position_id)
                        || !seen_withdrawn_pos.insert(*position_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::GovernanceDelegatorVote { vote_nullifier, .. }
                | ExternalValueFlow::LqtVote { vote_nullifier, .. } => {
                    if self.used_vote_nullifiers.contains(vote_nullifier)
                        || !seen_vote_nfs.insert(*vote_nullifier)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::DutchAuctionWithdraw { auction_id, .. } => {
                    if self.withdrawn_auctions.contains(auction_id)
                        || !seen_withdrawn_auctions.insert(*auction_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::EscrowOpen { escrow_id, .. } => {
                    if self.active_escrows.contains_key(escrow_id)
                        || self.settled_escrows.contains(escrow_id)
                        || !seen_opened_escrows.insert(*escrow_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::DaPin { blob_hash, .. } => {
                    if self.da_pins.active.contains_key(blob_hash)
                        || !seen_da_pins.insert(*blob_hash)
                    {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "duplicate active ZODA DA pin for blob_hash".into(),
                        ));
                    }
                }
                ExternalValueFlow::DaUnpin {
                    blob_hash,
                    bucket,
                    receipt_nft_id,
                    ..
                } => {
                    if !seen_da_unpins.insert(*blob_hash) {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let rec = self.da_pins.active.get(blob_hash).ok_or_else(|| {
                        PqPoolError::ConstraintUnsatisfied("unknown active ZODA DA pin".into())
                    })?;
                    if rec.bucket != *bucket || rec.receipt_nft_id != *receipt_nft_id {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "DaUnpin bucket or receipt_nft_id mismatch".into(),
                        ));
                    }
                }
                ExternalValueFlow::EscrowRelease {
                    escrow_id,
                    escrow_nft_id,
                    asset_id,
                    party_a_payout,
                    party_b_payout,
                } => {
                    if self.settled_escrows.contains(escrow_id)
                        || !seen_settled_escrows.insert(*escrow_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let rec = self.active_escrows.get(escrow_id).ok_or_else(|| {
                        PqPoolError::ConstraintUnsatisfied("unknown active escrow_id".into())
                    })?;
                    let total = party_a_payout
                        .checked_add(*party_b_payout)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                    if rec.asset_id != *asset_id
                        || rec.escrow_nft_id != *escrow_nft_id
                        || total != rec.amount
                    {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                }
                ExternalValueFlow::EscrowZkSettle {
                    escrow_id,
                    asset_id,
                    program_id,
                    initial_state_hash,
                    execution_trace_hash,
                    verdict_proof_hash,
                    party_a_payout,
                    party_b_payout,
                } => {
                    if !ESCROW_ZK_SETTLE_ENABLED {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "EscrowZkSettle is disabled: its proof does not bind the payout to a \
                             program execution (see ESCROW_ZK_SETTLE_ENABLED)"
                                .into(),
                        ));
                    }
                    if self.settled_escrows.contains(escrow_id)
                        || !seen_settled_escrows.insert(*escrow_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let rec = self.active_escrows.get(escrow_id).ok_or_else(|| {
                        PqPoolError::ConstraintUnsatisfied("unknown active escrow_id".into())
                    })?;
                    let total = party_a_payout
                        .checked_add(*party_b_payout)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                    if rec.asset_id != *asset_id
                        || rec.program_id != *program_id
                        || rec.initial_state_hash != *initial_state_hash
                        || total != rec.amount
                    {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                    let verdict = self.verified_zkvm_verdicts.get(escrow_id).ok_or_else(|| {
                        PqPoolError::ConstraintUnsatisfied(
                            "missing verified PolkaVM + Ligerito zkVM proof for escrow".into(),
                        )
                    })?;
                    if !verdict.sound_r1cs_verified {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "EscrowZkSettle requires a verified sound R1CS execution proof".into(),
                        ));
                    }
                    if verdict.program_id != *program_id
                        || verdict.initial_state_hash != *initial_state_hash
                        || verdict.execution_trace_hash != *execution_trace_hash
                        || verdict.verdict_proof_hash != *verdict_proof_hash
                        || verdict.party_a_payout != *party_a_payout
                        || verdict.party_b_payout != *party_b_payout
                    {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "EscrowZkSettle payout or hashes do not match verified zkVM proof"
                                .into(),
                        ));
                    }
                }
                ExternalValueFlow::LoanOfferOpen { offer_id, .. } => {
                    if self.active_loan_offers.contains_key(offer_id)
                        || self.cancelled_loan_offers.contains(offer_id)
                        || !seen_opened_loans.insert(*offer_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                }
                ExternalValueFlow::LoanOfferCancel {
                    offer_id,
                    loan_offer_nft_id,
                    asset_id,
                    refund_amount,
                } => {
                    if self.cancelled_loan_offers.contains(offer_id)
                        || !seen_cancelled_loans.insert(*offer_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let rec = self.active_loan_offers.get(offer_id).ok_or_else(|| {
                        PqPoolError::ConstraintUnsatisfied("unknown active loan offer_id".into())
                    })?;
                    if rec.principal_borrowed > 0 {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "cannot cancel loan offer while principal is actively borrowed".into(),
                        ));
                    }
                    if rec.asset_id != *asset_id
                        || rec.loan_offer_nft_id != *loan_offer_nft_id
                        || *refund_amount != rec.principal_locked
                    {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                }
                ExternalValueFlow::MarginPositionOpen {
                    position_id,
                    offer_id,
                    borrow_asset_id,
                    borrow_amount,
                    ..
                } => {
                    if self.active_margin_positions.contains_key(position_id)
                        || self.closed_margin_positions.contains(position_id)
                        || !seen_opened_margin.insert(*position_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let offer = self.active_loan_offers.get(offer_id).ok_or_else(|| {
                        PqPoolError::ConstraintUnsatisfied("unknown active loan offer_id".into())
                    })?;
                    if offer.asset_id != *borrow_asset_id {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                    let acc = batch_offer_borrows.entry(*offer_id).or_default();
                    let next = acc
                        .checked_add(*borrow_amount)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                    if next > offer.available() {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "insufficient available lender principal for margin borrow".into(),
                        ));
                    }
                    *acc = next;
                }
                ExternalValueFlow::MarginPositionClose {
                    position_id,
                    position_nft_id,
                    payout_asset_id,
                    payout_amount,
                } => {
                    if self.closed_margin_positions.contains(position_id)
                        || !seen_closed_margin.insert(*position_id)
                    {
                        return Err(PqPoolError::NullifierAlreadySpent);
                    }
                    let rec = self
                        .active_margin_positions
                        .get(position_id)
                        .ok_or_else(|| {
                            PqPoolError::ConstraintUnsatisfied(
                                "unknown active margin position_id".into(),
                            )
                        })?;
                    if rec.position_nft_id != *position_nft_id
                        || rec.collateral_asset_id != *payout_asset_id
                        || *payout_amount > rec.collateral_amount
                    {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                }
                ExternalValueFlow::SyndicateSubscribe {
                    token_id_hash,
                    quote_asset_id,
                    quote_amount,
                    share_amount,
                    ..
                } => {
                    seen_syn_sub_tokens.insert(*token_id_hash);
                    let key = (*token_id_hash, *quote_asset_id);
                    let cur_q = self.syndicate_treasuries.get(&key).copied().unwrap_or(0);
                    let cur_s = self
                        .syndicate_shares_minted
                        .get(token_id_hash)
                        .copied()
                        .unwrap_or(0);
                    let sub_q = batch_syn_sub_quote.entry(key).or_default();
                    let next_q = sub_q
                        .checked_add(*quote_amount as u128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                    let sub_s = batch_syn_sub_shares.entry(*token_id_hash).or_default();
                    let next_s = sub_s
                        .checked_add(*share_amount as u128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                    if cur_s > 0 {
                        // Prevent multi-asset junk collateral dilution and sub-NAV share dilution.
                        if cur_q == 0 || !mul_le_mul_u128(next_s, cur_q, next_q, cur_s) {
                            return Err(PqPoolError::BalanceMismatch);
                        }
                    }
                    *sub_q = next_q;
                    *sub_s = next_s;
                }
                ExternalValueFlow::SyndicateRedeem {
                    token_id_hash,
                    share_amount,
                    quote_asset_id,
                    quote_amount,
                    ..
                } => {
                    seen_syn_redeem_tokens.insert(*token_id_hash);
                    let key = (*token_id_hash, *quote_asset_id);
                    let cur_q = self.syndicate_treasuries.get(&key).copied().unwrap_or(0);
                    let req_q = batch_syn_redeem_quote.entry(key).or_default();
                    let next_q = req_q
                        .checked_add(*quote_amount as u128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                    if next_q > cur_q {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                    let cur_s = self
                        .syndicate_shares_minted
                        .get(token_id_hash)
                        .copied()
                        .unwrap_or(0);
                    let req_s = batch_syn_redeem_shares.entry(*token_id_hash).or_default();
                    let next_s = req_s
                        .checked_add(*share_amount as u128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                    if next_s > cur_s {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                    // Strict pro-rata NAV bound: `next_q / cur_q <= next_s / cur_s`.
                    if cur_s == 0 || cur_q == 0 || !mul_le_mul_u128(next_q, cur_s, next_s, cur_q) {
                        return Err(PqPoolError::BalanceMismatch);
                    }
                    *req_q = next_q;
                    *req_s = next_s;
                }
                _ => {}
            }
        }
        // Prevent same-tx loan cancellation + borrowing on the same offer_id.
        for offer_id in &seen_cancelled_loans {
            if batch_offer_borrows.contains_key(offer_id) {
                return Err(PqPoolError::ConstraintUnsatisfied(
                    "cannot cancel and borrow from the same loan offer in one transaction".into(),
                ));
            }
        }
        // Prevent same-tx subscribe + redeem arbitrage on the same syndicate token.
        if seen_syn_sub_tokens
            .iter()
            .any(|t| seen_syn_redeem_tokens.contains(t))
        {
            return Err(PqPoolError::BalanceMismatch);
        }
        // compute flows: checked in order against a scratch copy, so one tx can e.g. register a
        // provider and its first SKU; committed below together with the rest of the tx
        let mut compute_next: Option<crate::compute::ComputeMarket> = None;
        if tx.body.external_flows.iter().any(|f| crate::compute::compute_flow_items(f).is_some()) {
            let um = crate::keys::asset_id_from_denom("upenumbra");
            let mut scratch = self.compute.clone();
            for flow in &tx.body.external_flows {
                if crate::compute::compute_flow_items(flow).is_some() {
                    scratch
                        .check(flow, &um)
                        .map_err(|e| PqPoolError::ComputeRejected(e.to_string()))?;
                    scratch.apply(flow);
                }
            }
            compute_next = Some(scratch);
        }

        // Commit nullifiers (both active epoch accumulator AND permanent canonical set), notes, etc.
        let effect_hash = tx.body.effect_hash();
        if let Some(next) = compute_next {
            self.compute = next;
        }
        for &nf in &tx.body.nullifiers {
            self.nullifiers.insert(nf);
            self.spent_canonical_nullifiers.insert(nf);
        }
        for &cm in &tx.body.output_commitments {
            if defer_tree {
                let _ = self.state_tree.push_leaf_deferred(cm);
            } else {
                let _ = self.state_tree.try_insert(cm);
            }
        }
        for flow in &tx.body.external_flows {
            match flow {
                ExternalValueFlow::PoolMigrateIn {
                    asset_id,
                    amount,
                    penumbra1_nullifier,
                } => {
                    self.penumbra1_spent_nfs.insert(*penumbra1_nullifier);
                    let entry = self.turnstile_migrated.entry(*asset_id).or_default();
                    *entry = entry.saturating_add(*amount);
                    let win_entry = self.turnstile_window_migrated.entry(*asset_id).or_default();
                    *win_entry = win_entry.saturating_add(*amount);
                    // Trip circuit breaker only when ACCEPTED cumulative migrations hit the window threshold
                    if self.turnstile_window_bps > 0 {
                        if let Some(&cap) = self.turnstile_caps.get(asset_id) {
                            let max_window =
                                ((cap as u128).saturating_mul(self.turnstile_window_bps as u128) / 10_000).max(1);
                            if (*win_entry as u128) >= max_window {
                                self.turnstile_breaker_tripped = true;
                            }
                        }
                    }
                }
                ExternalValueFlow::FrostBridgeMint {
                    chain_tag,
                    source_txid,
                    ..
                } => {
                    self.frost_received_deposits
                        .insert((chain_tag.clone(), *source_txid));
                }
                ExternalValueFlow::FrostBridgeBurn {
                    chain_tag,
                    asset_id,
                    amount,
                    destination_addr_hash,
                } => {
                    self.pending_frost_withdrawals.push(PendingFrostWithdrawal {
                        chain_tag: chain_tag.clone(),
                        asset_id: *asset_id,
                        amount: *amount,
                        destination_addr_hash: *destination_addr_hash,
                        tx_effect_hash: effect_hash,
                    });
                }
                ExternalValueFlow::IbcV2EvmMint {
                    evm_chain_id,
                    packet_seq,
                    ..
                } => {
                    self.ibcv2_received_packets.insert((*evm_chain_id, *packet_seq));
                }
                ExternalValueFlow::IbcV2EvmBurn {
                    evm_chain_id,
                    token_contract,
                    asset_id,
                    amount,
                    recipient_evm_addr,
                } => {
                    let sequence = self.next_ibcv2_sequence;
                    self.next_ibcv2_sequence = self.next_ibcv2_sequence.saturating_add(1);
                    self.pending_ibcv2_packets.push(PendingIbcV2Packet {
                        sequence,
                        evm_chain_id: *evm_chain_id,
                        token_contract: *token_contract,
                        asset_id: *asset_id,
                        amount: *amount,
                        recipient_evm_addr: *recipient_evm_addr,
                        tx_effect_hash: effect_hash,
                    });
                }
                ExternalValueFlow::IbcV1Mint {
                    channel_id,
                    packet_seq,
                    ..
                } => {
                    self.ibcv1_received_packets
                        .insert((channel_id.clone(), *packet_seq));
                }
                ExternalValueFlow::IbcV1Withdrawal {
                    channel_id,
                    denom,
                    asset_id,
                    amount,
                    destination_address,
                    return_address,
                    timeout_revision_number,
                    timeout_height,
                    timeout_timestamp,
                    memo,
                } => {
                    let seq_entry = self
                        .next_ibcv1_sequence
                        .entry(channel_id.clone())
                        .or_insert(1);
                    let sequence = *seq_entry;
                    *seq_entry = seq_entry.saturating_add(1);
                    self.pending_ibcv1_packets.push(PendingIbcV1Packet {
                        channel_id: channel_id.clone(),
                        sequence,
                        denom: denom.clone(),
                        asset_id: *asset_id,
                        amount: *amount,
                        destination_address: destination_address.clone(),
                        return_address: return_address.clone(),
                        timeout_revision_number: *timeout_revision_number,
                        timeout_height: *timeout_height,
                        timeout_timestamp: *timeout_timestamp,
                        memo: memo.clone(),
                        tx_effect_hash: effect_hash,
                    });
                }
                ExternalValueFlow::IbcV1TimeoutRefund {
                    channel_id,
                    packet_seq,
                    ..
                } => {
                    self.ibcv1_refunded_packets
                        .insert((channel_id.clone(), *packet_seq));
                    self.pending_ibcv1_packets
                        .retain(|p| !(p.channel_id == *channel_id && p.sequence == *packet_seq));
                }
                ExternalValueFlow::DexSwapClaim { swap_commitment, .. } => {
                    self.claimed_swaps.insert(*swap_commitment);
                }
                ExternalValueFlow::DexPositionClose { position_id, .. } => {
                    self.closed_positions.insert(*position_id);
                }
                ExternalValueFlow::DexPositionWithdraw { position_id, .. } => {
                    self.withdrawn_positions.insert(*position_id);
                }
                ExternalValueFlow::StakeDelegate {
                    validator_id,
                    delegation_amount,
                    ..
                } => {
                    let entry = self
                        .delegated_by_validator
                        .entry(*validator_id)
                        .or_default();
                    *entry = entry.saturating_add(*delegation_amount as u128);
                }
                ExternalValueFlow::StakeUndelegate {
                    validator_id,
                    delegation_amount,
                    ..
                } => {
                    let entry = self
                        .delegated_by_validator
                        .entry(*validator_id)
                        .or_default();
                    *entry = entry.saturating_sub(*delegation_amount as u128);
                }
                ExternalValueFlow::GovernanceDelegatorVote {
                    proposal_id,
                    vote_choice,
                    voting_power,
                    vote_nullifier,
                    ..
                } => {
                    self.used_vote_nullifiers.insert(*vote_nullifier);
                    let tally = self.gov_tallies.entry(*proposal_id).or_default();
                    match *vote_choice {
                        0 => tally.abstain = tally.abstain.saturating_add(*voting_power as u128),
                        1 => tally.yes = tally.yes.saturating_add(*voting_power as u128),
                        2 => tally.no = tally.no.saturating_add(*voting_power as u128),
                        _ => {}
                    }
                }
                ExternalValueFlow::LqtVote { vote_nullifier, .. } => {
                    self.used_vote_nullifiers.insert(*vote_nullifier);
                }
                ExternalValueFlow::DutchAuctionSchedule {
                    auction_id,
                    input_asset,
                    output_asset,
                    input_amount,
                    min_output,
                    max_output,
                    start_height,
                    end_height,
                    ..
                } => {
                    self.active_auctions.insert(
                        *auction_id,
                        DutchAuctionRecord {
                            auction_id: *auction_id,
                            input_asset: *input_asset,
                            output_asset: *output_asset,
                            input_amount: *input_amount,
                            min_output: *min_output,
                            max_output: *max_output,
                            start_height: *start_height,
                            end_height: *end_height,
                        },
                    );
                }
                ExternalValueFlow::DutchAuctionWithdraw { auction_id, .. } => {
                    self.active_auctions.remove(auction_id);
                    self.withdrawn_auctions.insert(*auction_id);
                }
                ExternalValueFlow::EscrowOpen {
                    escrow_id,
                    asset_id,
                    amount,
                    party_a_pk,
                    party_b_pk,
                    program_id,
                    initial_state_hash,
                    deadline_height,
                    escrow_nft_id,
                } => {
                    self.active_escrows.insert(
                        *escrow_id,
                        ShieldedEscrowRecord {
                            escrow_id: *escrow_id,
                            asset_id: *asset_id,
                            amount: *amount,
                            party_a_pk: *party_a_pk,
                            party_b_pk: *party_b_pk,
                            program_id: *program_id,
                            initial_state_hash: *initial_state_hash,
                            deadline_height: *deadline_height,
                            escrow_nft_id: *escrow_nft_id,
                        },
                    );
                }
                ExternalValueFlow::EscrowRelease { escrow_id, .. } => {
                    self.active_escrows.remove(escrow_id);
                    self.settled_escrows.insert(*escrow_id);
                }
                ExternalValueFlow::EscrowZkSettle { escrow_id, .. } => {
                    self.active_escrows.remove(escrow_id);
                    self.verified_zkvm_verdicts.remove(escrow_id);
                    self.settled_escrows.insert(*escrow_id);
                }
                ExternalValueFlow::DaPin {
                    blob_hash,
                    bucket,
                    receipt_nft_id,
                    ..
                } => {
                    let deposit_uum = bucket.deposit_uum();
                    self.da_pins.active.insert(
                        *blob_hash,
                        DaPinRecord {
                            blob_hash: *blob_hash,
                            bucket: *bucket,
                            deposit_uum,
                            receipt_nft_id: *receipt_nft_id,
                            pinned_epoch: self.nullifiers.current_epoch,
                            zoda_root: None,
                        },
                    );
                    self.da_pins.total_locked_deposit_uum = self
                        .da_pins
                        .total_locked_deposit_uum
                        .saturating_add(deposit_uum);
                }
                ExternalValueFlow::DaUnpin { blob_hash, .. } => {
                    if let Some(rec) = self.da_pins.active.remove(blob_hash) {
                        self.da_pins.total_locked_deposit_uum = self
                            .da_pins
                            .total_locked_deposit_uum
                            .saturating_sub(rec.deposit_uum);
                    }
                }
                ExternalValueFlow::LoanOfferOpen {
                    offer_id,
                    asset_id,
                    amount,
                    apr_bps,
                    max_leverage_bps,
                    loan_offer_nft_id,
                } => {
                    self.active_loan_offers.insert(
                        *offer_id,
                        ShieldedLoanOfferRecord {
                            offer_id: *offer_id,
                            asset_id: *asset_id,
                            principal_locked: *amount,
                            principal_borrowed: 0,
                            apr_bps: *apr_bps,
                            max_leverage_bps: *max_leverage_bps,
                            loan_offer_nft_id: *loan_offer_nft_id,
                        },
                    );
                }
                ExternalValueFlow::LoanOfferCancel { offer_id, .. } => {
                    self.active_loan_offers.remove(offer_id);
                    self.cancelled_loan_offers.insert(*offer_id);
                }
                ExternalValueFlow::MarginPositionOpen {
                    position_id,
                    offer_id,
                    collateral_asset_id,
                    collateral_amount,
                    borrow_asset_id,
                    borrow_amount,
                    position_nft_id,
                } => {
                    if let Some(offer) = self.active_loan_offers.get_mut(offer_id) {
                        offer.principal_borrowed =
                            offer.principal_borrowed.saturating_add(*borrow_amount);
                    }
                    self.active_margin_positions.insert(
                        *position_id,
                        ShieldedMarginPositionRecord {
                            position_id: *position_id,
                            offer_id: *offer_id,
                            collateral_asset_id: *collateral_asset_id,
                            collateral_amount: *collateral_amount,
                            borrow_asset_id: *borrow_asset_id,
                            borrow_amount: *borrow_amount,
                            position_nft_id: *position_nft_id,
                        },
                    );
                }
                ExternalValueFlow::MarginPositionClose { position_id, .. } => {
                    if let Some(rec) = self.active_margin_positions.remove(position_id) {
                        if let Some(offer) = self.active_loan_offers.get_mut(&rec.offer_id) {
                            offer.principal_borrowed =
                                offer.principal_borrowed.saturating_sub(rec.borrow_amount);
                        }
                    }
                    self.closed_margin_positions.insert(*position_id);
                }
                ExternalValueFlow::SyndicateSubscribe {
                    token_id_hash,
                    quote_asset_id,
                    quote_amount,
                    share_amount,
                    ..
                } => {
                    let e = self
                        .syndicate_treasuries
                        .entry((*token_id_hash, *quote_asset_id))
                        .or_default();
                    *e = e.saturating_add(*quote_amount as u128);
                    let s = self
                        .syndicate_shares_minted
                        .entry(*token_id_hash)
                        .or_default();
                    *s = s.saturating_add(*share_amount as u128);
                }
                ExternalValueFlow::SyndicateRedeem {
                    token_id_hash,
                    share_amount,
                    quote_asset_id,
                    quote_amount,
                    ..
                } => {
                    if let Some(e) = self
                        .syndicate_treasuries
                        .get_mut(&(*token_id_hash, *quote_asset_id))
                    {
                        *e = e.saturating_sub(*quote_amount as u128);
                    }
                    if let Some(s) = self.syndicate_shares_minted.get_mut(token_id_hash) {
                        *s = s.saturating_sub(*share_amount as u128);
                    }
                }
                _ => {}
            }
        }
        if !defer_tree {
            self.record_anchor(self.state_tree.root());
        }
        Ok(metrics)
    }

    /// Register a cryptographically verified PolkaVM + Ligerito zkVM verdict for an active escrow.
    /// Must ONLY be called after `verify_zkvm_escrow_proof` succeeds!
    pub fn register_verified_zkvm_verdict(&mut self, verdict: VerifiedZkVmVerdict) {
        self.verified_zkvm_verdicts
            .insert(verdict.escrow_id, verdict);
    }

    /// Direct consensus-authorized mint of an inbound IBC v1 note drained from Cnidarium
    /// (`pq_pool/ibc_v1_mints/recv/...` or `refund/...`), returning the inserted leaf position.
    /// Consensus mint for a `penumbra-1 → penumbra-2` migration queued by the v1 shielded pool
    /// (`Ics20Withdrawal` on the migration channel); `seq` is the v1 migration sequence number.
    pub fn consensus_mint_migration(&mut self, seq: u64, note_commitment: Hash32) -> Result<u64, PqPoolError> {
        self.consensus_mint_ibc_note(PQ_MIGRATION_CHANNEL, seq, note_commitment, false)
    }

    pub fn consensus_mint_ibc_note(
        &mut self,
        channel_id: &str,
        packet_seq: u64,
        note_commitment: Hash32,
        is_refund: bool,
    ) -> Result<u64, PqPoolError> {
        let key = (channel_id.to_string(), packet_seq);
        if is_refund {
            if self.ibcv1_refunded_packets.contains(&key) {
                return Err(PqPoolError::DuplicateIbcPacket);
            }
        } else if self.ibcv1_received_packets.contains(&key) {
            return Err(PqPoolError::DuplicateIbcPacket);
        }
        let pos = self
            .state_tree
            .try_insert(note_commitment)
            .ok_or(PqPoolError::TreeFull)?;
        if is_refund {
            self.ibcv1_refunded_packets.insert(key);
        } else {
            self.ibcv1_received_packets.insert(key);
        }
        self.record_anchor(self.state_tree.root());
        Ok(pos)
    }

    /// Insert a consensus-verified L1 bridge deposit note commitment (e.g. Zcash Orchard -> opZEC)
    /// into the PQ shielded pool Merkle tree and record the new anchor root.
    pub fn insert_bridge_note_commitment(
        &mut self,
        note_commitment: Hash32,
    ) -> Result<u64, PqPoolError> {
        let pos = self
            .state_tree
            .try_insert(note_commitment)
            .ok_or(PqPoolError::TreeFull)?;
        self.record_anchor(self.state_tree.root());
        Ok(pos)
    }

    pub fn record_batch_swap_output(&mut self, bsod: &BatchSwapOutputData) -> u64 {
        self.swap_outputs.record(bsod)
    }

    /// Tachyon epoch transition: seal and prune active nullifiers into a 32-byte accumulator root.
    pub fn advance_epoch(&mut self) -> (u64, Hash32, u64, Vec<Nullifier>) {
        self.turnstile_window_migrated.clear();
        self.nullifiers.seal_and_prune_epoch()
    }

    /// Compute the 32-byte combined state root of `penumbra-2` (for Simplex consensus headers).
    pub fn state_root(&self) -> Hash32 {
        let mut buf = Vec::with_capacity(104);
        buf.extend_from_slice(&self.state_tree.root());
        buf.extend_from_slice(&self.nullifiers.historical_accumulator_root);
        buf.extend_from_slice(&self.swap_outputs.root());
        buf.extend_from_slice(&self.nullifiers.current_epoch.to_le_bytes());
        blake3_hash(b"penumbra2-pool-state-root", &buf)
    }
}
