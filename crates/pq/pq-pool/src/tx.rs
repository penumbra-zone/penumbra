//! Unified `penumbra-2` transaction prover & zero-trust independent verifier:
//! - ONE Ligerito HVZK proof per transaction (Spends + Outputs + Swaps + Balance + Bridge/Migrate)
//! - Zero Pedersen commitments and zero RedJubjub binding signatures (balance checked in-tx!)
//! - Per-note 272 B BLAKE3 WOTS+C spend authorization (`ligerito-wots`)

use std::collections::{BTreeMap, BTreeSet, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

struct PerfTimer {
    #[cfg(not(target_arch = "wasm32"))]
    start: Instant,
}

impl PerfTimer {
    #[inline]
    fn start() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            start: Instant::now(),
        }
    }

    #[inline]
    fn elapsed_ms(&self) -> f64 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.start.elapsed().as_secs_f64() * 1000.0
        }
        #[cfg(target_arch = "wasm32")]
        {
            0.0
        }
    }
}

use ligerito::{ProverConfig, VerifierConfig};
use ligerito_binary_fields::{BinaryElem128, BinaryElem32};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::r1cs::Cs;
use crate::r1cs_proof::{self, R1csProof};
use crate::tx_circuit::{synthesize, PublicItem, SpendWitness, TxPublic, TxWitness, VotePublic, STATEMENT};
use crate::keys::{
    blake3_hash, AssetId, Hash32, NoteCommitment, NoteWotsAuth, Nullifier, PqNote, PqSpendKey,
};
use crate::tree::{MerklePath, PqStateTree};


/// Hard upper bound on serialized Ligerito HVZK proof bytes to prevent deserialization DoS.
pub const MAX_LIGERITO_PROOF_BYTES: usize = 2 * 1024 * 1024;
/// Hard cardinality bounds on transaction vectors to prevent deserialization / memory DoS.
pub const MAX_TX_SPENDS: usize = 64;
pub const MAX_TX_OUTPUTS: usize = 64;
pub const MAX_TX_SWAPS: usize = 32;
pub const MAX_TX_EXTERNAL_FLOWS: usize = 64;

#[derive(Debug, Error)]
pub enum PqPoolError {
    #[error("value balance mismatch for asset")]
    BalanceMismatch,
    #[error("missing note witness at position {0}")]
    MissingWitness(u64),
    #[error("merkle witness invalid for spend #{0}")]
    InvalidMerkleWitness(usize),
    #[error("spend note does not belong to spend key")]
    WrongSpendKey,
    #[error("duplicate nullifier in transaction")]
    DuplicateNullifier,
    #[error("nullifier already spent")]
    NullifierAlreadySpent,
    #[error("unknown anchor root")]
    UnknownAnchor,
    #[error("invalid WOTS+C spend authorization signature at spend #{0}")]
    InvalidWotsAuth(usize),
    #[error("Ligerito HVZK proof failed: {0}")]
    LigeritoError(String),
    #[error("PoolMigrate turnstile cap exceeded")]
    TurnstileCapExceeded,
    #[error("PoolMigrate turnstile velocity circuit breaker tripped — awaiting governance review")]
    TurnstileBreakerTripped,
    #[error("legacy penumbra-1 pool is frozen by governance (use PQ seed-recovery)")]
    LegacyPoolFrozen,
    #[error("IBC v1 packet already processed or refunded")]
    DuplicateIbcPacket,
    #[error("unknown IBC v1 outbound packet for timeout refund")]
    UnknownIbcPacket,
    #[error("transaction epoch mismatch: expected active epoch {expected}, got {got}")]
    InvalidEpoch { expected: u64, got: u64 },
    #[error("external bridge/migrate flow must have non-zero amount")]
    ZeroAmountFlow,
    #[error("duplicate bridge deposit replay detected")]
    DuplicateBridgeDeposit,
    #[error("invalid swap body (identical assets or zero input deltas)")]
    InvalidSwap,
    #[error("state commitment tree capacity (2^24) exceeded")]
    TreeFull,
    #[error("Ligerito proof too large: {got} bytes > max {max} bytes")]
    ProofTooLarge { got: usize, max: usize },
    #[error("binary-field R1CS constraint system unsatisfied: {0}")]
    ConstraintUnsatisfied(String),
    #[error("IBC v1 denom does not match asset_id or missing timeout")]
    InvalidIbcFlow,
    #[error("transaction security profile below consensus minimum")]
    SecurityProfileTooLow,
    #[error("transaction exceeds cardinality limit")]
    TxCardinalityExceeded,
    #[error("privileged mint flow rejected on public submit_tx (consensus-only)")]
    UnauthorizedPrivilegedMint,
    #[error("unbonding claim not yet mature: start_epoch={start_epoch}, current_epoch={current_epoch}, required_delay={required_delay}")]
    UnbondingNotMature {
        start_epoch: u64,
        current_epoch: u64,
        required_delay: u64,
    },
    #[error("DexSwapClaim references an unrecorded batch swap output")]
    UnknownSwapOutput,
    #[error("{0}")]
    ComputeRejected(String),
}

/// Public swap input matching live `penumbra-1` `Swap::Body` (`delta_1_i`, `delta_2_i`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqSwapBody {
    pub asset_1: AssetId,
    pub asset_2: AssetId,
    pub delta_1_i: u64,
    pub delta_2_i: u64,
    pub swap_commitment: Hash32,
}

/// Transparent bridge / turnstile delta (fees, `PoolMigrate` from `penumbra-1`, or `pZEC`/`pBTC` FROST bridge).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExternalValueFlow {
    /// One-way turnstile migration burning a `penumbra-1` Groth16 note into `penumbra-2`.
    PoolMigrateIn {
        asset_id: AssetId,
        amount: u64,
        penumbra1_nullifier: Hash32,
    },
    /// Validator FROST bridge deposit (`pZEC` Orchard / `pBTC` Taproot) minting directly into `penumbra-2`.
    FrostBridgeMint {
        chain_tag: String, // "zcash-orchard" or "bitcoin-taproot"
        asset_id: AssetId,
        amount: u64,
        source_txid: Hash32,
    },
    /// Validator FROST bridge withdrawal burning `penumbra-2` notes to an external ZEC/BTC address.
    FrostBridgeBurn {
        chain_tag: String,
        asset_id: AssetId,
        amount: u64,
        destination_addr_hash: Hash32,
    },
    /// IBC v2 EVM deposit (Ethereum=1, Base=8453, Arbitrum=42161, BNB=56) verified via EVM light client
    /// state proof, minting shielded ERC-20 / ETH directly into `penumbra-2` (zero Cosmos IBC v1!).
    IbcV2EvmMint {
        evm_chain_id: u64,
        token_contract: [u8; 20],
        asset_id: AssetId,
        amount: u64,
        packet_seq: u64,
        evm_state_proof_hash: Hash32,
    },
    /// IBC v2 EVM withdrawal burning `penumbra-2` notes and committing an outbound packet into
    /// QMDB (`ibcv2/packets/{evm_chain_id}/{seq}`) proven via BLAKE3 MMR inclusion proof.
    IbcV2EvmBurn {
        evm_chain_id: u64,
        token_contract: [u8; 20],
        asset_id: AssetId,
        amount: u64,
        recipient_evm_addr: [u8; 20],
    },
    /// Inbound ICS-20 IBC v1 transfer packet (from Osmosis, Noble, Celestia, Injective, etc.)
    /// minting directly into the `penumbra-2` PQ shielded pool (zero v1 Groth16 touched!).
    IbcV1Mint {
        channel_id: String,
        packet_seq: u64,
        denom: String,
        asset_id: AssetId,
        amount: u64,
        sender: String,
    },
    /// Outbound ICS-20 IBC v1 withdrawal burning `penumbra-2` PQ notes and committing a standard
    /// IBC v1 packet on an existing channel (`channel-0`, `channel-2`, ...) for Hermes relaying.
    IbcV1Withdrawal {
        channel_id: String,
        denom: String,
        asset_id: AssetId,
        amount: u64,
        destination_address: String,
        return_address: String,
        #[serde(default)]
        timeout_revision_number: u64,
        timeout_height: u64,
        timeout_timestamp: u64,
        #[serde(default)]
        memo: String,
    },
    /// ICS-20 IBC v1 timeout refund re-minting an unacknowledged outbound withdrawal back into
    /// the sender's `penumbra-2` PQ shielded wallet.
    IbcV1TimeoutRefund {
        channel_id: String,
        packet_seq: u64,
        asset_id: AssetId,
        amount: u64,
    },
    /// Open a real Penumbra DEX liquidity position funded directly from `penumbra-2` PQ notes.
    /// Market makers can pack N positions (e.g. 10-30 quote levels) into ONE ~20ms Ligerito proof!
    DexPositionOpen {
        asset_1: AssetId,
        asset_2: AssetId,
        r1: u64,
        r2: u64,
        p: u64,
        q: u64,
        fee_bps: u32,
        nonce: [u8; 32],
    },
    /// Claim batch-cleared DEX swap output (`lambda_1_i`, `lambda_2_i`) into shielded PQ notes.
    DexSwapClaim {
        swap_commitment: Hash32,
        asset_1: AssetId,
        asset_2: AssetId,
        lambda_1_i: u64,
        lambda_2_i: u64,
    },
    /// Close an open DEX LP position by burning its `lpnft_opened` note and minting `lpnft_closed`.
    DexPositionClose {
        position_id: Hash32,
        opened_lpnft_id: AssetId,
        closed_lpnft_id: AssetId,
    },
    /// Withdraw reserves `(r1, r2)` from a closed DEX LP position into shielded PQ notes.
    DexPositionWithdraw {
        position_id: Hash32,
        closed_lpnft_id: AssetId,
        withdrawn_lpnft_id: AssetId,
        asset_1: AssetId,
        asset_2: AssetId,
        r1: u64,
        r2: u64,
    },
    /// Delegate liquid UM to a validator, minting shielded `udelegation_<validator>` notes.
    StakeDelegate {
        validator_id: Hash32,
        um_asset_id: AssetId,
        delegation_asset_id: AssetId,
        unbonded_amount: u64,
        delegation_amount: u64,
    },
    /// Begin unbonding staked `udelegation_<validator>` notes into `unbonding_<validator>_<epoch>`.
    StakeUndelegate {
        validator_id: Hash32,
        delegation_asset_id: AssetId,
        unbonding_asset_id: AssetId,
        delegation_amount: u64,
        unbonding_amount: u64,
        start_epoch: u64,
    },
    /// Claim unbonded UM after the unbonding period, proving exact slashing penalty math in R1CS.
    StakeUndelegateClaim {
        validator_id: Hash32,
        unbonding_asset_id: AssetId,
        um_asset_id: AssetId,
        unbonding_amount: u64,
        penalty_bps: u32,
        claimed_um: u64,
    },
    /// Zero-knowledge shielded governance vote (`0=Abstain, 1=Yes, 2=No`) proving ownership of a
    /// staked delegation note at `anchor_root` WITHOUT spending it (proposal-scoped nullifier!).
    GovernanceDelegatorVote {
        proposal_id: u64,
        vote_choice: u8,
        validator_id: Hash32,
        voting_power: u64,
        vote_nullifier: Hash32,
    },
    /// Zero-knowledge non-spending Liquidity Tournament v2 vote proving ownership of a staked
    /// delegation note at `anchor_root` with an epoch-scoped nullifier (zero unbonding needed!).
    LqtVote {
        epoch_index: u64,
        incentivized_asset: AssetId,
        validator_id: Hash32,
        voting_power: u64,
        vote_nullifier: Hash32,
    },
    /// Schedule a private Dutch auction locking `input_amount` behind a shielded `auctionnft` UTXO.
    DutchAuctionSchedule {
        auction_id: Hash32,
        input_asset: AssetId,
        output_asset: AssetId,
        input_amount: u64,
        min_output: u64,
        max_output: u64,
        start_height: u64,
        end_height: u64,
        auction_nft_id: AssetId,
    },
    /// Withdraw settled output + any unfilled refund from a Dutch auction by burning its NFT.
    DutchAuctionWithdraw {
        auction_id: Hash32,
        auction_nft_id: AssetId,
        output_asset: AssetId,
        output_amount: u64,
        refunded_input_asset: AssetId,
        refunded_input_amount: u64,
    },
    /// Real shielded escrow lock: spends `amount` of `asset_id` from real PQ notes and mints
    /// a shielded `EscrowNFT` (`escrow_nft_id`). Optionally pins a deterministic PolkaVM/zkVM
    /// `program_id` + `initial_state_hash` (e.g. `poker-pvm`) for zero-human ZK settlement!
    EscrowOpen {
        escrow_id: Hash32,
        asset_id: AssetId,
        amount: u64,
        party_a_pk: Hash32,
        party_b_pk: Hash32,
        program_id: Hash32,
        initial_state_hash: Hash32,
        deadline_height: u64,
        escrow_nft_id: AssetId,
    },
    /// Real Tier-0 P2P cooperative release or mutual split (0% fee): burns `EscrowNFT` and
    /// mints real shielded notes (`party_a_payout + party_b_payout == escrow.amount`).
    EscrowRelease {
        escrow_id: Hash32,
        escrow_nft_id: AssetId,
        asset_id: AssetId,
        party_a_payout: u64,
        party_b_payout: u64,
    },
    /// Real Tier-1 PolkaVM + Ligerito zkVM deterministic settlement (0% fee, zero counterparty
    /// cooperation required): settles `escrow_id` strictly against a cryptographically verified
    /// Ligerito execution proof (`verdict_proof_hash`) and mints real shielded payout notes!
    EscrowZkSettle {
        escrow_id: Hash32,
        asset_id: AssetId,
        program_id: Hash32,
        initial_state_hash: Hash32,
        execution_trace_hash: Hash32,
        verdict_proof_hash: Hash32,
        party_a_payout: u64,
        party_b_payout: u64,
    },
    /// Real shielded P2P lending offer: spends `amount` of `asset_id` into on-chain lending
    /// reserves and mints a shielded `LoanOfferNFT` (`loan_offer_nft_id`) to the lender.
    LoanOfferOpen {
        offer_id: Hash32,
        asset_id: AssetId,
        amount: u64,
        apr_bps: u32,
        max_leverage_bps: u32,
        loan_offer_nft_id: AssetId,
    },
    /// Cancel an unborrowed P2P lending offer: burns `LoanOfferNFT` and returns locked principal.
    LoanOfferCancel {
        offer_id: Hash32,
        loan_offer_nft_id: AssetId,
        asset_id: AssetId,
        refund_amount: u64,
    },
    /// Open an isolated spot margin position backed by real shielded collateral + real lender
    /// reserve (`offer_id`), minting a shielded `MarginPosNFT` (`position_nft_id`).
    MarginPositionOpen {
        position_id: Hash32,
        offer_id: Hash32,
        collateral_asset_id: AssetId,
        collateral_amount: u64,
        borrow_asset_id: AssetId,
        borrow_amount: u64,
        position_nft_id: AssetId,
    },
    /// Close an isolated spot margin position: burns `MarginPosNFT`, releases lender borrow
    /// reserve, and mints verified `payout_amount` (`<= locked collateral`) back to borrower.
    MarginPositionClose {
        position_id: Hash32,
        position_nft_id: AssetId,
        payout_asset_id: AssetId,
        payout_amount: u64,
    },
    /// Subscribe to a Syndicate permanent-capital treasury: spends real `quote_amount` of
    /// `quote_asset_id` into the on-chain keyless treasury and mints real shielded `share_asset_id`.
    SyndicateSubscribe {
        token_id_hash: Hash32,
        quote_asset_id: AssetId,
        quote_amount: u64,
        share_asset_id: AssetId,
        share_amount: u64,
    },
    /// Redeem Syndicate shares against real on-chain keyless treasury reserves (`quote <= treasury`).
    SyndicateRedeem {
        token_id_hash: Hash32,
        share_asset_id: AssetId,
        share_amount: u64,
        quote_asset_id: AssetId,
        quote_amount: u64,
    },
    /// Explicit transaction fee paid in public visible balance.
    Fee { asset_id: AssetId, amount: u64 },
    // ---- compute credits (`compute.rs`); appended so earlier variant indices stay stable ----
    /// Register a compute provider: bond UM, receive provider NFT seq 0.
    ComputeProviderRegister { provider_id: Hash32, um_asset_id: AssetId, bond_um: u64, provider_nft_id: AssetId },
    /// Register a SKU (provider x open-source model x fixed price): provider NFT seq n -> n+1.
    ComputeSkuRegister {
        provider_id: Hash32,
        provider_nft_in: AssetId,
        provider_nft_out: AssetId,
        sku_id: Hash32,
        model_id: Hash32,
        credit_asset_id: AssetId,
        ai_tokens_per_credit: u64,
        price_um: u64,
        capacity_per_epoch: u64,
    },
    /// Mint credits at the SKU's fixed price (UM stays in the pool as backing).
    ComputeCreditMint { sku_id: Hash32, um_asset_id: AssetId, credit_asset_id: AssetId, credits: u64, um_paid: u64 },
    /// Refund credits for their backing UM at the same fixed price.
    ComputeCreditRefund { sku_id: Hash32, credit_asset_id: AssetId, um_asset_id: AssetId, credits: u64, um_out: u64 },
    /// Lock credits in a PayWord channel to the SKU's provider; mints the channel NFT.
    ComputeChannelOpen {
        channel_id: Hash32,
        sku_id: Hash32,
        credit_asset_id: AssetId,
        credits: u64,
        hash_root: Hash32,
        expiry_height: u64,
        channel_nft_id: AssetId,
    },
    /// Provider settles a channel with the deepest revealed preimage and is paid `units * price` UM.
    ComputeChannelSettle {
        channel_id: Hash32,
        provider_id: Hash32,
        provider_nft_in: AssetId,
        provider_nft_out: AssetId,
        preimage: Hash32,
        units: u64,
        um_asset_id: AssetId,
        um_out: u64,
    },
    /// Channel NFT holder takes back the unsettled credits (after settlement or expiry).
    ComputeChannelClose { channel_id: Hash32, channel_nft_id: AssetId, credit_asset_id: AssetId, credits_back: u64 },
    /// Provider with no outstanding credits burns its NFT for an exit ticket; the bond unlocks
    /// `PROVIDER_EXIT_DELAY_BLOCKS` later.
    ComputeProviderExit { provider_id: Hash32, provider_nft_in: AssetId, exit_ticket_id: AssetId },
    /// Publish an open-source model to the hub registry: `model_id` = BLAKE3 of its file manifest
    /// (`hub.rs`). Burns `fee_um` against spam. Entries are immutable; a new version is a new model.
    ComputeModelPublish {
        model_id: Hash32,
        name: String,
        license: String,
        format: String,
        total_bytes: u64,
        /// Base model this one derives from (fine-tune, quantization); all zero for none.
        parent_model_id: Hash32,
        um_asset_id: AssetId,
        fee_um: u64,
    },
    /// Provider announces (or changes) the HTTPS endpoint its SKUs are served at: NFT seq n -> n+1.
    ComputeProviderEndpoint { provider_id: Hash32, provider_nft_in: AssetId, provider_nft_out: AssetId, endpoint: String },
    /// Exit ticket holder takes the bond back once the exit delay has passed.
    ComputeProviderClaimBond { provider_id: Hash32, exit_ticket_id: AssetId, um_asset_id: AssetId, bond_um: u64 },
    /// Pin an encrypted, bucket-padded blob to ZODA DA by locking a flat 100% refundable UM deposit
    /// and minting a shielded `PinReceipt` NFT (`da_pin_receipt_asset_id(blob_hash, bucket)`).
    DaPin {
        blob_hash: Hash32,
        bucket: DaPinBucket,
        um_asset_id: AssetId,
        receipt_nft_id: AssetId,
    },
    /// Unpin a ZODA DA blob by burning its shielded `PinReceipt` NFT in-circuit, releasing the blob
    /// for ZODA garbage collection and refunding 100% of the UM deposit into a fresh shielded note.
    DaUnpin {
        blob_hash: Hash32,
        bucket: DaPinBucket,
        um_asset_id: AssetId,
        receipt_nft_id: AssetId,
    },
}

/// Fixed-size encrypted ZODA DA pinning buckets with flat 100% refundable UM deposits.
/// Fixed buckets eliminate blob-size and refund-amount fingerprinting on-chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DaPinBucket {
    /// Up to 4 KiB padded ciphertext — 1 UM (`1_000_000` uUM) refundable deposit.
    Small4Kb,
    /// Up to 64 KiB padded ciphertext — 10 UM (`10_000_000` uUM) refundable deposit.
    Medium64Kb,
    /// Up to 1 MiB padded ciphertext — 100 UM (`100_000_000` uUM) refundable deposit.
    Large1Mb,
}

impl DaPinBucket {
    pub const fn tag(self) -> u8 {
        match self {
            Self::Small4Kb => 1,
            Self::Medium64Kb => 2,
            Self::Large1Mb => 3,
        }
    }

    pub const fn max_bytes(self) -> usize {
        match self {
            Self::Small4Kb => 4 * 1024,
            Self::Medium64Kb => 64 * 1024,
            Self::Large1Mb => 1024 * 1024,
        }
    }

    /// Flat 100% refundable UM deposit in base `upenumbra` units (`1 UM = 1_000_000 uUM`).
    pub const fn deposit_uum(self) -> u64 {
        match self {
            Self::Small4Kb => 1_000_000,
            Self::Medium64Kb => 10_000_000,
            Self::Large1Mb => 100_000_000,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Small4Kb => "4KB",
            Self::Medium64Kb => "64KB",
            Self::Large1Mb => "1MB",
        }
    }
}

/// Private witness for a non-spending zero-knowledge `GovernanceDelegatorVote` action.
#[derive(Clone, Debug)]
pub struct GovVoteWitness {
    pub proposal_id: u64,
    pub vote_choice: u8,
    pub validator_id: Hash32,
    pub delegation_note: PqNote,
    pub path: MerklePath,
}

/// Private spend input in a `PqTransactionPlan`.
#[derive(Clone, Debug)]
pub struct SpendPlan {
    pub note: PqNote,
    pub position: u64,
}

/// Complete client-side transaction plan before proving.
#[derive(Clone, Debug)]
pub struct PqTransactionPlan {
    pub epoch: u64,
    pub spends: Vec<SpendPlan>,
    pub outputs: Vec<PqNote>,
    pub swaps: Vec<PqSwapBody>,
    pub external_flows: Vec<ExternalValueFlow>,
}

/// Soundness security profile for `penumbra-2` Ligerito HVZK proofs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SecurityProfile {
    /// 100-bit classical UDR row-test soundness (`num_queries = 121`, narrow rate `1/8`, ~91 KB proof;
    /// total union-bounded UDR soundness `99.4 bits` at `log 17`).
    Classical100,
    /// Hardened mainnet profile (`num_queries = 155`, narrow rate `1/8`, ~111 KB proof):
    /// `128.6-bit` row-test query soundness (`(9/16)^155 < 2^{-128}`), `110.6-bit` total classical
    /// UDR soundness over `GF(2^128)` (bounded by the `k·n / 2^128` proximity-gap term).
    /// Note: variant name retained for wire/serde compatibility; formal QROM BCS proof over
    /// `GF(2^128)` remains an open external-audit deliverable.
    Qrom128,
}

impl Default for SecurityProfile {
    fn default() -> Self {
        Self::Classical100
    }
}

/// Default Binary-Jolt-style per-phase Fiat-Shamir query grinding difficulty for new proofs.
pub const DEFAULT_GRIND_BITS: u32 = 12;

impl SecurityProfile {
    /// Minimum Ligerito query count at rate `1/8` (`log_inv_rate = 3`) in the proven unique-decoding regime.
    pub const fn num_queries(self) -> usize {
        match self {
            Self::Classical100 => 121,
            Self::Qrom128 => 155,
        }
    }

    /// Certified verifier admission policy corresponding to this profile.
    pub const fn admission_policy(self) -> ligerito::AdmissionPolicy {
        match self {
            Self::Classical100 => ligerito::AdmissionPolicy::Release100,
            Self::Qrom128 => ligerito::AdmissionPolicy::Release128,
        }
    }

    /// Minimum Ligerito query count at rate `1/8` with `grind_bits` of per-phase query grinding.
    /// Returns the legacy `num_queries()` verbatim when `grind_bits == 0`.
    pub fn num_queries_with_grind(self, grind_bits: u32) -> usize {
        if grind_bits == 0 {
            return self.num_queries();
        }
        let target = match self {
            Self::Classical100 => 101.0,
            Self::Qrom128 => 128.0,
        };
        let mut q = ligerito::queries_for_bits_udr_grinded(3, target, grind_bits)
            .unwrap_or_else(|| self.num_queries());
        let policy = self.admission_policy();
        for _ in 0..8 {
            let ok_16 = ligerito::admit(&ligerito::verifier_config_narrow_r8(16, q), grind_bits, policy).is_ok();
            let ok_20 = ligerito::admit(&ligerito::verifier_config_narrow_r8(20, q), grind_bits, policy).is_ok();
            if ok_16 && ok_20 {
                break;
            }
            q += 1;
        }
        q
    }

    /// Per-level auditable soundness accounting report for this profile at `log_size`.
    pub fn security_report(self, log_size: u32) -> ligerito::security::SecurityReport {
        ligerito::verifier_config_narrow_r8(log_size, self.num_queries()).security_report()
    }

    pub fn prover_config_16(self) -> ProverConfig<BinaryElem32, BinaryElem128> {
        ligerito::prover_config_narrow_r8(16, self.num_queries())
    }

    pub fn verifier_config_16(self) -> VerifierConfig {
        ligerito::verifier_config_narrow_r8(16, self.num_queries())
    }
}

/// Public body of a `penumbra-2` transaction (committed via `tx_effect_hash`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqTransactionBody {
    pub profile: SecurityProfile,
    pub anchor_root: Hash32,
    pub epoch: u64,
    pub nullifiers: Vec<Nullifier>,
    pub output_commitments: Vec<NoteCommitment>,
    pub swaps: Vec<PqSwapBody>,
    pub external_flows: Vec<ExternalValueFlow>,
    /// Public net value balance per asset (`Σ external_in - Σ external_out`), signed i128.
    pub visible_balance: Vec<(AssetId, i128)>,
    /// Number of asset slots in the in-circuit balance check (distinct assets moved).
    pub balance_slots: u32,
}

impl PqTransactionBody {
    /// Canonical 32-byte BLAKE3 effect hash bound into BOTH the Ligerito HVZK proof AND every
    /// per-note 272 B WOTS+C signature (prevents mempool redirection).
    pub fn effect_hash(&self) -> Hash32 {
        let bytes = postcard::to_allocvec(self).expect("serialize tx body");
        blake3_hash(b"penumbra2-tx-effect-hash-v1", &bytes)
    }
}

/// Complete `penumbra-2` transaction (body + per-note WOTS+C spend auth + binary-field R1CS
/// `GF(2^128)` Zero-Check Sumcheck + Ligerito HVZK PCS proof).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqTransaction {
    pub body: PqTransactionBody,
    pub spend_auths: Vec<NoteWotsAuth>,
    /// v2 transaction proof: R1CS over GF(2^128) for the statement in `tx_circuit`, with the
    /// witness committed by Ligerito. Bound to `body.effect_hash()`.
    pub proof: R1csProof,
}

#[derive(Clone, Debug)]
pub struct TxProveMetrics {
    pub prove_ms: f64,
    pub wots_ms: f64,
    pub proof_bytes: usize,
    pub wots_bytes: usize,
    pub r1cs_constraints: u32,
}

#[derive(Clone, Debug)]
pub struct TxVerifyMetrics {
    pub verify_ms: f64,
    pub ligerito_ok: bool,
    pub r1cs_ok: bool,
    pub wots_ok: bool,
    pub balance_ok: bool,
}

/// Compute net signed balance per asset across all spends, outputs, swaps, and external flows.
/// Must equal 0 for every asset for the transaction to be value-conserving!
fn compute_and_check_balance(
    spends: &[SpendPlan],
    outputs: &[PqNote],
    swaps: &[PqSwapBody],
    external_flows: &[ExternalValueFlow],
) -> Result<Vec<(AssetId, i128)>, PqPoolError> {
    let mut internal: BTreeMap<AssetId, i128> = BTreeMap::new();
    for s in spends {
        let entry = internal.entry(s.note.asset_id).or_default();
        *entry = entry
            .checked_add(s.note.amount as i128)
            .ok_or(PqPoolError::BalanceMismatch)?;
    }
    for o in outputs {
        let entry = internal.entry(o.asset_id).or_default();
        *entry = entry
            .checked_sub(o.amount as i128)
            .ok_or(PqPoolError::BalanceMismatch)?;
    }
    for sw in swaps {
        if sw.asset_1 == sw.asset_2 || (sw.delta_1_i == 0 && sw.delta_2_i == 0) {
            return Err(PqPoolError::InvalidSwap);
        }
        let e1 = internal.entry(sw.asset_1).or_default();
        *e1 = e1
            .checked_sub(sw.delta_1_i as i128)
            .ok_or(PqPoolError::BalanceMismatch)?;
        let e2 = internal.entry(sw.asset_2).or_default();
        *e2 = e2
            .checked_sub(sw.delta_2_i as i128)
            .ok_or(PqPoolError::BalanceMismatch)?;
    }

    let mut visible: BTreeMap<AssetId, i128> = BTreeMap::new();
    for flow in external_flows {
        match flow {
            ExternalValueFlow::IbcV1Mint {
                denom,
                asset_id,
                amount,
                ..
            } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                if crate::keys::asset_id_from_denom(denom) != *asset_id {
                    return Err(PqPoolError::InvalidIbcFlow);
                }
                let entry = visible.entry(*asset_id).or_default();
                *entry = entry
                    .checked_add(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::PoolMigrateIn { asset_id, amount, .. }
            | ExternalValueFlow::FrostBridgeMint { asset_id, amount, .. }
            | ExternalValueFlow::IbcV2EvmMint { asset_id, amount, .. }
            | ExternalValueFlow::IbcV1TimeoutRefund { asset_id, amount, .. } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let entry = visible.entry(*asset_id).or_default();
                *entry = entry
                    .checked_add(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::IbcV1Withdrawal {
                channel_id,
                denom,
                asset_id,
                amount,
                destination_address,
                timeout_height,
                timeout_timestamp,
                ..
            } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                if channel_id.trim().is_empty()
                    || destination_address.trim().is_empty()
                    || (*timeout_height == 0 && *timeout_timestamp == 0)
                    || crate::keys::asset_id_from_denom(denom) != *asset_id
                {
                    return Err(PqPoolError::InvalidIbcFlow);
                }
                let entry = visible.entry(*asset_id).or_default();
                *entry = entry
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::FrostBridgeBurn { asset_id, amount, .. }
            | ExternalValueFlow::IbcV2EvmBurn { asset_id, amount, .. } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let entry = visible.entry(*asset_id).or_default();
                *entry = entry
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DexPositionOpen {
                asset_1,
                asset_2,
                r1,
                r2,
                p,
                q,
                fee_bps,
                ..
            } => {
                if asset_1 == asset_2 || (*r1 == 0 && *r2 == 0) || *p == 0 || *q == 0 || *fee_bps > 5000 {
                    return Err(PqPoolError::InvalidSwap);
                }
                if *r1 > 0 {
                    let entry = visible.entry(*asset_1).or_default();
                    *entry = entry
                        .checked_sub(*r1 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *r2 > 0 {
                    let entry = visible.entry(*asset_2).or_default();
                    *entry = entry
                        .checked_sub(*r2 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::DexSwapClaim {
                asset_1,
                asset_2,
                lambda_1_i,
                lambda_2_i,
                ..
            } => {
                if asset_1 == asset_2 || (*lambda_1_i == 0 && *lambda_2_i == 0) {
                    return Err(PqPoolError::InvalidSwap);
                }
                if *lambda_1_i > 0 {
                    let entry = visible.entry(*asset_1).or_default();
                    *entry = entry
                        .checked_add(*lambda_1_i as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *lambda_2_i > 0 {
                    let entry = visible.entry(*asset_2).or_default();
                    *entry = entry
                        .checked_add(*lambda_2_i as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::DexPositionClose {
                opened_lpnft_id,
                closed_lpnft_id,
                ..
            } => {
                if opened_lpnft_id == closed_lpnft_id {
                    return Err(PqPoolError::InvalidSwap);
                }
                let e_open = visible.entry(*opened_lpnft_id).or_default();
                *e_open = e_open.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_closed = visible.entry(*closed_lpnft_id).or_default();
                *e_closed = e_closed.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DexPositionWithdraw {
                closed_lpnft_id,
                withdrawn_lpnft_id,
                asset_1,
                asset_2,
                r1,
                r2,
                ..
            } => {
                if closed_lpnft_id == withdrawn_lpnft_id || asset_1 == asset_2 {
                    return Err(PqPoolError::InvalidSwap);
                }
                let e_closed = visible.entry(*closed_lpnft_id).or_default();
                *e_closed = e_closed.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_wd = visible.entry(*withdrawn_lpnft_id).or_default();
                *e_wd = e_wd.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
                if *r1 > 0 {
                    let e1 = visible.entry(*asset_1).or_default();
                    *e1 = e1
                        .checked_add(*r1 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *r2 > 0 {
                    let e2 = visible.entry(*asset_2).or_default();
                    *e2 = e2
                        .checked_add(*r2 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::StakeDelegate {
                um_asset_id,
                delegation_asset_id,
                unbonded_amount,
                delegation_amount,
                ..
            } => {
                if um_asset_id == delegation_asset_id
                    || *unbonded_amount == 0
                    || *delegation_amount == 0
                {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let e_um = visible.entry(*um_asset_id).or_default();
                *e_um = e_um
                    .checked_sub(*unbonded_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_del = visible.entry(*delegation_asset_id).or_default();
                *e_del = e_del
                    .checked_add(*delegation_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::StakeUndelegate {
                delegation_asset_id,
                unbonding_asset_id,
                delegation_amount,
                unbonding_amount,
                ..
            } => {
                if delegation_asset_id == unbonding_asset_id
                    || *delegation_amount == 0
                    || *unbonding_amount == 0
                {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let e_del = visible.entry(*delegation_asset_id).or_default();
                *e_del = e_del
                    .checked_sub(*delegation_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_unb = visible.entry(*unbonding_asset_id).or_default();
                *e_unb = e_unb
                    .checked_add(*unbonding_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::StakeUndelegateClaim {
                unbonding_asset_id,
                um_asset_id,
                unbonding_amount,
                penalty_bps,
                claimed_um,
                ..
            } => {
                if unbonding_asset_id == um_asset_id
                    || *unbonding_amount == 0
                    || *penalty_bps > 10_000
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid undelegate claim parameters".into(),
                    ));
                }
                let expected_um = ((*unbonding_amount as u128)
                    * ((10_000u32 - *penalty_bps) as u128)
                    / 10_000u128) as u64;
                if *claimed_um != expected_um {
                    return Err(PqPoolError::BalanceMismatch);
                }
                let e_unb = visible.entry(*unbonding_asset_id).or_default();
                *e_unb = e_unb
                    .checked_sub(*unbonding_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                if *claimed_um > 0 {
                    let e_um = visible.entry(*um_asset_id).or_default();
                    *e_um = e_um
                        .checked_add(*claimed_um as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::GovernanceDelegatorVote {
                vote_choice,
                voting_power,
                ..
            } => {
                if *vote_choice > 2 || *voting_power == 0 {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid governance vote choice or zero voting power".into(),
                    ));
                }
            }
            ExternalValueFlow::LqtVote { voting_power, .. } => {
                if *voting_power == 0 {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "zero LQT voting power".into(),
                    ));
                }
            }
            ExternalValueFlow::DutchAuctionSchedule {
                input_asset,
                output_asset,
                input_amount,
                min_output,
                max_output,
                start_height,
                end_height,
                auction_nft_id,
                ..
            } => {
                if input_asset == output_asset
                    || *input_amount == 0
                    || *max_output < *min_output
                    || *end_height <= *start_height
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid Dutch auction schedule parameters".into(),
                    ));
                }
                let e_in = visible.entry(*input_asset).or_default();
                *e_in = e_in
                    .checked_sub(*input_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = visible.entry(*auction_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DutchAuctionWithdraw {
                auction_nft_id,
                output_asset,
                output_amount,
                refunded_input_asset,
                refunded_input_amount,
                ..
            } => {
                if *output_amount == 0 && *refunded_input_amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let e_nft = visible.entry(*auction_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                if *output_amount > 0 {
                    let e_out = visible.entry(*output_asset).or_default();
                    *e_out = e_out
                        .checked_add(*output_amount as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *refunded_input_amount > 0 {
                    let e_ref = visible.entry(*refunded_input_asset).or_default();
                    *e_ref = e_ref
                        .checked_add(*refunded_input_amount as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::EscrowOpen {
                escrow_id,
                asset_id,
                amount,
                escrow_nft_id,
                ..
            } => {
                if *amount == 0 || *escrow_nft_id != crate::keys::escrow_nft_asset_id(escrow_id) {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid EscrowOpen amount or nft id".into(),
                    ));
                }
                let e_in = visible.entry(*asset_id).or_default();
                *e_in = e_in
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = visible.entry(*escrow_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DaPin {
                blob_hash,
                bucket,
                um_asset_id,
                receipt_nft_id,
            } => {
                let expected_um = crate::keys::asset_id_from_denom("upenumbra");
                let expected_nft = crate::keys::da_pin_receipt_asset_id(blob_hash, bucket.tag());
                if *blob_hash == [0u8; 32]
                    || *um_asset_id != expected_um
                    || *receipt_nft_id != expected_nft
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid DaPin blob_hash, um_asset_id, or receipt_nft_id".into(),
                    ));
                }
                let e_um = visible.entry(*um_asset_id).or_default();
                *e_um = e_um
                    .checked_sub(bucket.deposit_uum() as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = visible.entry(*receipt_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DaUnpin {
                blob_hash,
                bucket,
                um_asset_id,
                receipt_nft_id,
            } => {
                let expected_um = crate::keys::asset_id_from_denom("upenumbra");
                let expected_nft = crate::keys::da_pin_receipt_asset_id(blob_hash, bucket.tag());
                if *blob_hash == [0u8; 32]
                    || *um_asset_id != expected_um
                    || *receipt_nft_id != expected_nft
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid DaUnpin blob_hash, um_asset_id, or receipt_nft_id".into(),
                    ));
                }
                let e_nft = visible.entry(*receipt_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_um = visible.entry(*um_asset_id).or_default();
                *e_um = e_um
                    .checked_add(bucket.deposit_uum() as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::EscrowRelease {
                escrow_id,
                escrow_nft_id,
                asset_id,
                party_a_payout,
                party_b_payout,
            } => {
                let total = party_a_payout
                    .checked_add(*party_b_payout)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                if total == 0 || *escrow_nft_id != crate::keys::escrow_nft_asset_id(escrow_id) {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid EscrowRelease payout or nft id".into(),
                    ));
                }
                let e_nft = visible.entry(*escrow_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_out = visible.entry(*asset_id).or_default();
                *e_out = e_out
                    .checked_add(total as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::EscrowZkSettle {
                asset_id,
                program_id,
                party_a_payout,
                party_b_payout,
                ..
            } => {
                let total = party_a_payout
                    .checked_add(*party_b_payout)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                if total == 0 || *program_id == [0u8; 32] {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid EscrowZkSettle program_id or zero payout".into(),
                    ));
                }
                let e_out = visible.entry(*asset_id).or_default();
                *e_out = e_out
                    .checked_add(total as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::LoanOfferOpen {
                offer_id,
                asset_id,
                amount,
                loan_offer_nft_id,
                ..
            } => {
                if *amount == 0
                    || *loan_offer_nft_id != crate::keys::loan_offer_nft_asset_id(offer_id)
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid LoanOfferOpen amount or nft id".into(),
                    ));
                }
                let e_in = visible.entry(*asset_id).or_default();
                *e_in = e_in
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = visible.entry(*loan_offer_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::LoanOfferCancel {
                offer_id,
                loan_offer_nft_id,
                asset_id,
                refund_amount,
            } => {
                if *refund_amount == 0
                    || *loan_offer_nft_id != crate::keys::loan_offer_nft_asset_id(offer_id)
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid LoanOfferCancel amount or nft id".into(),
                    ));
                }
                let e_nft = visible.entry(*loan_offer_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_out = visible.entry(*asset_id).or_default();
                *e_out = e_out
                    .checked_add(*refund_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::MarginPositionOpen {
                position_id,
                collateral_asset_id,
                collateral_amount,
                borrow_amount,
                position_nft_id,
                ..
            } => {
                if *collateral_amount == 0
                    || *borrow_amount == 0
                    || *position_nft_id != crate::keys::margin_position_nft_asset_id(position_id)
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid MarginPositionOpen amounts or nft id".into(),
                    ));
                }
                let e_col = visible.entry(*collateral_asset_id).or_default();
                *e_col = e_col
                    .checked_sub(*collateral_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = visible.entry(*position_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::MarginPositionClose {
                position_id,
                position_nft_id,
                payout_asset_id,
                payout_amount,
            } => {
                if *position_nft_id != crate::keys::margin_position_nft_asset_id(position_id) {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid MarginPositionClose nft id".into(),
                    ));
                }
                let e_nft = visible.entry(*position_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                if *payout_amount > 0 {
                    let e_out = visible.entry(*payout_asset_id).or_default();
                    *e_out = e_out
                        .checked_add(*payout_amount as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::SyndicateSubscribe {
                quote_asset_id,
                quote_amount,
                share_asset_id,
                share_amount,
                ..
            } => {
                if *quote_amount == 0 || *share_amount == 0 || quote_asset_id == share_asset_id {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid SyndicateSubscribe amounts or assets".into(),
                    ));
                }
                let e_q = visible.entry(*quote_asset_id).or_default();
                *e_q = e_q
                    .checked_sub(*quote_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_s = visible.entry(*share_asset_id).or_default();
                *e_s = e_s
                    .checked_add(*share_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::SyndicateRedeem {
                share_asset_id,
                share_amount,
                quote_asset_id,
                quote_amount,
                ..
            } => {
                if *share_amount == 0 || *quote_amount == 0 || quote_asset_id == share_asset_id {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid SyndicateRedeem amounts or assets".into(),
                    ));
                }
                let e_s = visible.entry(*share_asset_id).or_default();
                *e_s = e_s
                    .checked_sub(*share_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_q = visible.entry(*quote_asset_id).or_default();
                *e_q = e_q
                    .checked_add(*quote_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::Fee { asset_id, amount } => {
                let entry = visible.entry(*asset_id).or_default();
                *entry = entry
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            f @ (ExternalValueFlow::ComputeProviderRegister { .. }
            | ExternalValueFlow::ComputeSkuRegister { .. }
            | ExternalValueFlow::ComputeCreditMint { .. }
            | ExternalValueFlow::ComputeCreditRefund { .. }
            | ExternalValueFlow::ComputeChannelOpen { .. }
            | ExternalValueFlow::ComputeChannelSettle { .. }
            | ExternalValueFlow::ComputeChannelClose { .. }
            | ExternalValueFlow::ComputeProviderExit { .. }
            | ExternalValueFlow::ComputeModelPublish { .. }
            | ExternalValueFlow::ComputeProviderEndpoint { .. }
            | ExternalValueFlow::ComputeProviderClaimBond { .. }) => {
                if !crate::compute::compute_flow_static_ok(f) {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                for (asset, amount, inflow) in crate::compute::compute_flow_items(f).unwrap_or_default() {
                    if amount == 0 {
                        return Err(PqPoolError::ZeroAmountFlow);
                    }
                    let entry = visible.entry(asset).or_default();
                    *entry = if inflow { entry.checked_add(amount as i128) } else { entry.checked_sub(amount as i128) }
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
        }
    }

    // Enforce Σ internal_net + Σ visible_net == 0 for EVERY asset!
    let mut all_assets: HashSet<AssetId> = HashSet::new();
    all_assets.extend(internal.keys().copied());
    all_assets.extend(visible.keys().copied());
    for a in all_assets {
        let net = internal
            .get(&a)
            .copied()
            .unwrap_or(0)
            .checked_add(visible.get(&a).copied().unwrap_or(0))
            .ok_or(PqPoolError::BalanceMismatch)?;
        if net != 0 {
            return Err(PqPoolError::BalanceMismatch);
        }
    }

    Ok(visible.into_iter().filter(|(_, v)| *v != 0).collect())
}

/// Reusable client-side `penumbra-2` Ligerito HVZK transaction prover (zero trusted setup!).
pub struct PqTxProver {
    profile: SecurityProfile,
    pub grind_bits: u32,
    vcfg16: VerifierConfig,
}

impl Default for PqTxProver {
    fn default() -> Self {
        Self::new()
    }
}

impl PqTxProver {
    pub fn new() -> Self {
        Self::with_profile(SecurityProfile::Classical100)
    }

    pub fn with_profile(profile: SecurityProfile) -> Self {
        Self::with_profile_and_grind(profile, DEFAULT_GRIND_BITS)
    }

    pub fn with_profile_and_grind(profile: SecurityProfile, grind_bits: u32) -> Self {
        let vcfg16 = ligerito::verifier_config_narrow_r8(16, profile.num_queries_with_grind(grind_bits));
        Self {
            profile,
            grind_bits,
            vcfg16,
        }
    }

    pub fn profile(&self) -> SecurityProfile {
        self.profile
    }

    /// Prove a transaction when the caller holds the full local `PqStateTree`.
    pub fn prove_tx(
        &self,
        plan: &PqTransactionPlan,
        tree: &PqStateTree,
        spend_key: &PqSpendKey,
    ) -> Result<(PqTransaction, TxProveMetrics), PqPoolError> {
        let anchor_root = tree.root();
        let mut witnesses = Vec::with_capacity(plan.spends.len());
        for sp in &plan.spends {
            let path = tree
                .witness(sp.position)
                .ok_or(PqPoolError::MissingWitness(sp.position))?;
            witnesses.push(path);
        }
        self.prove_tx_with_witnesses(plan, anchor_root, &witnesses, spend_key)
    }

    /// Prove a complete multi-action `penumbra-2` transaction from RPC-fetched Merkle witnesses
    /// (used by lightweight `pcli` wallets without holding the full state tree!).
    pub fn prove_tx_with_witnesses(
        &self,
        plan: &PqTransactionPlan,
        anchor_root: Hash32,
        witnesses: &[MerklePath],
        spend_key: &PqSpendKey,
    ) -> Result<(PqTransaction, TxProveMetrics), PqPoolError> {
        self.prove_tx_with_votes(plan, anchor_root, witnesses, &[], spend_key)
    }

    /// Prove a complete multi-action `penumbra-2` transaction including optional non-spending
    /// zero-knowledge `GovernanceDelegatorVote` witnesses (matching Penumbra v1 `DelegatorVoteProof`!).
    pub fn prove_tx_with_votes(
        &self,
        plan: &PqTransactionPlan,
        anchor_root: Hash32,
        witnesses: &[MerklePath],
        gov_votes: &[GovVoteWitness],
        spend_key: &PqSpendKey,
    ) -> Result<(PqTransaction, TxProveMetrics), PqPoolError> {
        if witnesses.len() != plan.spends.len() {
            return Err(PqPoolError::InvalidMerkleWitness(0));
        }

        // 1. Verify value balance across all spends, outputs, swaps, and external flows
        let visible_balance = compute_and_check_balance(
            &plan.spends,
            &plan.outputs,
            &plan.swaps,
            &plan.external_flows,
        )?;

        // 2. Verify Merkle membership & diversified key ownership for every spend
        let mut nullifiers = Vec::with_capacity(plan.spends.len());
        let mut spend_kps = Vec::with_capacity(plan.spends.len());
        let mut rng = rand::thread_rng();

        for (i, (sp, path)) in plan.spends.iter().zip(witnesses.iter()).enumerate() {
            if !spend_key.owns_address(&sp.note.address) {
                return Err(PqPoolError::WrongSpendKey);
            }
            let cm = sp.note.commitment();
            if !path.verify(&cm, &anchor_root) {
                return Err(PqPoolError::InvalidMerkleWitness(i));
            }
            let nf = spend_key.derive_nullifier(plan.epoch, &cm);
            nullifiers.push(nf);
            // Fresh per-attempt CSPRNG nonce eliminates same-epoch WOTS+C key reuse on tx retries!
            let mut auth_nonce = [0u8; 16];
            rng.fill_bytes(&mut auth_nonce);
            spend_kps.push(spend_key.derive_note_wots_with_nonce(&cm, plan.epoch, &auth_nonce));
        }

        let output_commitments: Vec<NoteCommitment> =
            plan.outputs.iter().map(|n| n.commitment()).collect();

        let nf_set: HashSet<_> = nullifiers.iter().copied().collect();
        if nf_set.len() != nullifiers.len() {
            return Err(PqPoolError::DuplicateNullifier);
        }

        // asset slots for the balance check: every distinct asset moved by the transaction
        let mut slot_assets: Vec<AssetId> = Vec::new();
        for a in plan
            .spends
            .iter()
            .map(|s| s.note.asset_id)
            .chain(plan.outputs.iter().map(|n| n.asset_id))
            .chain(public_flow_items(&plan.swaps, &plan.external_flows).into_iter().filter(|it| it.1 > 0).map(|it| it.0))
        {
            if !slot_assets.contains(&a) {
                slot_assets.push(a);
            }
        }

        let body = PqTransactionBody {
            balance_slots: slot_assets.len() as u32,
            profile: self.profile,
            anchor_root,
            epoch: plan.epoch,
            nullifiers,
            output_commitments,
            swaps: plan.swaps.clone(),
            external_flows: plan.external_flows.clone(),
            visible_balance,
        };
        let effect_hash = body.effect_hash();

        // 2b. Prove the v2 statement (tx_circuit): spends, votes, outputs, value balance.
        let tx_public = tx_statement(&body)?;
        let secrets = spend_key.v2_secrets();
        let to_path = |p: &MerklePath| -> Vec<crate::vision::Digest> {
            p.siblings.iter().map(crate::vision::digest_from_bytes).collect()
        };
        let tx_witness = TxWitness {
            spends: plan
                .spends
                .iter()
                .zip(witnesses.iter())
                .map(|(sp, path)| SpendWitness {
                    note: sp.note.to_v2(),
                    secrets,
                    position: path.position,
                    siblings: to_path(path),
                })
                .collect(),
            votes: gov_votes
                .iter()
                .map(|gv| SpendWitness {
                    note: gv.delegation_note.to_v2(),
                    secrets,
                    position: gv.path.position,
                    siblings: to_path(&gv.path),
                })
                .collect(),
            outputs: plan.outputs.iter().map(|n| n.to_v2()).collect(),
            slot_assets: slot_assets.iter().map(crate::vision::digest_from_bytes).collect(),
        };
        if tx_witness.votes.len() != tx_public.votes.len() {
            return Err(PqPoolError::ConstraintUnsatisfied("vote witnesses do not match vote flows".into()));
        }
        let mut cs = Cs::new_prover();
        synthesize(&mut cs, &tx_public, Some(&tx_witness));
        let r1cs_constraints = cs.constraints.len() as u32;
        let t_prove = PerfTimer::start();
        let q = self.profile.num_queries_with_grind(self.grind_bits);
        let proof = r1cs_proof::prove_grinded(&cs, STATEMENT, &effect_hash, q, self.grind_bits).map_err(|e| match e {
            r1cs_proof::R1csError::Unsatisfied(i) => {
                PqPoolError::ConstraintUnsatisfied(format!("transaction statement not satisfied (constraint {i})"))
            }
            other => PqPoolError::LigeritoError(format!("{other:?}")),
        })?;
        let prove_ms = t_prove.elapsed_ms();

        // 4. Sign effect_hash with each spent note's unique 272 B WOTS+C keypair
        let t_wots = PerfTimer::start();
        let spend_auths: Vec<NoteWotsAuth> = spend_kps
            .iter()
            .map(|kp| NoteWotsAuth::sign(kp, &effect_hash))
            .collect();
        let wots_ms = t_wots.elapsed_ms();
        let wots_bytes: usize = spend_auths.iter().map(|a| a.sig_bytes.len() + 16 + 24).sum();

        let tx = PqTransaction { body, spend_auths, proof };
        let metrics = TxProveMetrics {
            prove_ms,
            wots_ms,
            proof_bytes: tx.proof.byte_size(),
            wots_bytes,
            r1cs_constraints,
        };
        Ok((tx, metrics))
    }

    pub fn verifier_config(&self) -> &VerifierConfig {
        &self.vcfg16
    }
}

/// Standalone zero-trust `penumbra-2` transaction verifier (ZERO access to `ProverConfig` or witness!).
pub fn verify_tx_independent(
    tx: &PqTransaction,
    valid_anchors: &BTreeSet<Hash32>,
    is_nullifier_spent: impl Fn(&Nullifier) -> bool,
) -> Result<TxVerifyMetrics, PqPoolError> {
    verify_tx_independent_with_min_profile(
        tx,
        valid_anchors,
        SecurityProfile::Classical100,
        is_nullifier_spent,
    )
}

/// Standalone zero-trust verifier enforcing a minimum consensus `SecurityProfile` (e.g. `Qrom128` on mainnet).
pub fn verify_tx_independent_with_min_profile(
    tx: &PqTransaction,
    valid_anchors: &BTreeSet<Hash32>,
    min_profile: SecurityProfile,
    is_nullifier_spent: impl Fn(&Nullifier) -> bool,
) -> Result<TxVerifyMetrics, PqPoolError> {
    let t0 = PerfTimer::start();

    if tx.body.profile < min_profile {
        return Err(PqPoolError::SecurityProfileTooLow);
    }

    if tx.body.nullifiers.len() > MAX_TX_SPENDS
        || tx.body.output_commitments.len() > MAX_TX_OUTPUTS
        || tx.body.swaps.len() > MAX_TX_SWAPS
        || tx.body.external_flows.len() > MAX_TX_EXTERNAL_FLOWS
    {
        return Err(PqPoolError::TxCardinalityExceeded);
    }

    if tx.proof.pcs.len() > MAX_LIGERITO_PROOF_BYTES {
        return Err(PqPoolError::ProofTooLarge {
            got: tx.proof.pcs.len(),
            max: MAX_LIGERITO_PROOF_BYTES,
        });
    }

    if !valid_anchors.contains(&tx.body.anchor_root) {
        return Err(PqPoolError::UnknownAnchor);
    }

    // Validate swap bodies (distinct assets, non-zero input)
    for sw in &tx.body.swaps {
        if sw.asset_1 == sw.asset_2 || (sw.delta_1_i == 0 && sw.delta_2_i == 0) {
            return Err(PqPoolError::InvalidSwap);
        }
    }

    // Check unique & unspent nullifiers
    let mut seen = HashSet::with_capacity(tx.body.nullifiers.len());
    for nf in &tx.body.nullifiers {
        if !seen.insert(*nf) {
            return Err(PqPoolError::DuplicateNullifier);
        }
        if is_nullifier_spent(nf) {
            return Err(PqPoolError::NullifierAlreadySpent);
        }
    }

    if tx.spend_auths.len() != tx.body.nullifiers.len() {
        return Err(PqPoolError::InvalidWotsAuth(0));
    }

    // Check visible_balance matches external_flows deterministically (overflow-safe + non-zero flows)
    let mut expected_vis: BTreeMap<AssetId, i128> = BTreeMap::new();
    for flow in &tx.body.external_flows {
        match flow {
            ExternalValueFlow::IbcV1Mint {
                denom,
                asset_id,
                amount,
                ..
            } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                if crate::keys::asset_id_from_denom(denom) != *asset_id {
                    return Err(PqPoolError::InvalidIbcFlow);
                }
                let entry = expected_vis.entry(*asset_id).or_default();
                *entry = entry
                    .checked_add(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::PoolMigrateIn { asset_id, amount, .. }
            | ExternalValueFlow::FrostBridgeMint { asset_id, amount, .. }
            | ExternalValueFlow::IbcV2EvmMint { asset_id, amount, .. }
            | ExternalValueFlow::IbcV1TimeoutRefund { asset_id, amount, .. } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let entry = expected_vis.entry(*asset_id).or_default();
                *entry = entry
                    .checked_add(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::IbcV1Withdrawal {
                channel_id,
                denom,
                asset_id,
                amount,
                destination_address,
                timeout_height,
                timeout_timestamp,
                ..
            } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                if channel_id.trim().is_empty()
                    || destination_address.trim().is_empty()
                    || (*timeout_height == 0 && *timeout_timestamp == 0)
                    || crate::keys::asset_id_from_denom(denom) != *asset_id
                {
                    return Err(PqPoolError::InvalidIbcFlow);
                }
                let entry = expected_vis.entry(*asset_id).or_default();
                *entry = entry
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::FrostBridgeBurn { asset_id, amount, .. }
            | ExternalValueFlow::IbcV2EvmBurn { asset_id, amount, .. } => {
                if *amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let entry = expected_vis.entry(*asset_id).or_default();
                *entry = entry
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DexPositionOpen {
                asset_1,
                asset_2,
                r1,
                r2,
                p,
                q,
                fee_bps,
                ..
            } => {
                if asset_1 == asset_2 || (*r1 == 0 && *r2 == 0) || *p == 0 || *q == 0 || *fee_bps > 5000 {
                    return Err(PqPoolError::InvalidSwap);
                }
                if *r1 > 0 {
                    let entry = expected_vis.entry(*asset_1).or_default();
                    *entry = entry
                        .checked_sub(*r1 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *r2 > 0 {
                    let entry = expected_vis.entry(*asset_2).or_default();
                    *entry = entry
                        .checked_sub(*r2 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::DexSwapClaim {
                asset_1,
                asset_2,
                lambda_1_i,
                lambda_2_i,
                ..
            } => {
                if asset_1 == asset_2 || (*lambda_1_i == 0 && *lambda_2_i == 0) {
                    return Err(PqPoolError::InvalidSwap);
                }
                if *lambda_1_i > 0 {
                    let entry = expected_vis.entry(*asset_1).or_default();
                    *entry = entry
                        .checked_add(*lambda_1_i as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *lambda_2_i > 0 {
                    let entry = expected_vis.entry(*asset_2).or_default();
                    *entry = entry
                        .checked_add(*lambda_2_i as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::DexPositionClose {
                opened_lpnft_id,
                closed_lpnft_id,
                ..
            } => {
                if opened_lpnft_id == closed_lpnft_id {
                    return Err(PqPoolError::InvalidSwap);
                }
                let e_open = expected_vis.entry(*opened_lpnft_id).or_default();
                *e_open = e_open.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_closed = expected_vis.entry(*closed_lpnft_id).or_default();
                *e_closed = e_closed.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DexPositionWithdraw {
                closed_lpnft_id,
                withdrawn_lpnft_id,
                asset_1,
                asset_2,
                r1,
                r2,
                ..
            } => {
                if closed_lpnft_id == withdrawn_lpnft_id || asset_1 == asset_2 {
                    return Err(PqPoolError::InvalidSwap);
                }
                let e_closed = expected_vis.entry(*closed_lpnft_id).or_default();
                *e_closed = e_closed.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_wd = expected_vis.entry(*withdrawn_lpnft_id).or_default();
                *e_wd = e_wd.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
                if *r1 > 0 {
                    let e1 = expected_vis.entry(*asset_1).or_default();
                    *e1 = e1
                        .checked_add(*r1 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *r2 > 0 {
                    let e2 = expected_vis.entry(*asset_2).or_default();
                    *e2 = e2
                        .checked_add(*r2 as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::StakeDelegate {
                um_asset_id,
                delegation_asset_id,
                unbonded_amount,
                delegation_amount,
                ..
            } => {
                if um_asset_id == delegation_asset_id
                    || *unbonded_amount == 0
                    || *delegation_amount == 0
                {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let e_um = expected_vis.entry(*um_asset_id).or_default();
                *e_um = e_um
                    .checked_sub(*unbonded_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_del = expected_vis.entry(*delegation_asset_id).or_default();
                *e_del = e_del
                    .checked_add(*delegation_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::StakeUndelegate {
                delegation_asset_id,
                unbonding_asset_id,
                delegation_amount,
                unbonding_amount,
                ..
            } => {
                if delegation_asset_id == unbonding_asset_id
                    || *delegation_amount == 0
                    || *unbonding_amount == 0
                {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let e_del = expected_vis.entry(*delegation_asset_id).or_default();
                *e_del = e_del
                    .checked_sub(*delegation_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_unb = expected_vis.entry(*unbonding_asset_id).or_default();
                *e_unb = e_unb
                    .checked_add(*unbonding_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::StakeUndelegateClaim {
                unbonding_asset_id,
                um_asset_id,
                unbonding_amount,
                penalty_bps,
                claimed_um,
                ..
            } => {
                if unbonding_asset_id == um_asset_id
                    || *unbonding_amount == 0
                    || *penalty_bps > 10_000
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid undelegate claim parameters".into(),
                    ));
                }
                let expected_um = ((*unbonding_amount as u128)
                    * ((10_000u32 - *penalty_bps) as u128)
                    / 10_000u128) as u64;
                if *claimed_um != expected_um {
                    return Err(PqPoolError::BalanceMismatch);
                }
                let e_unb = expected_vis.entry(*unbonding_asset_id).or_default();
                *e_unb = e_unb
                    .checked_sub(*unbonding_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                if *claimed_um > 0 {
                    let e_um = expected_vis.entry(*um_asset_id).or_default();
                    *e_um = e_um
                        .checked_add(*claimed_um as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::GovernanceDelegatorVote {
                vote_choice,
                voting_power,
                ..
            } => {
                if *vote_choice > 2 || *voting_power == 0 {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid governance vote choice or zero voting power".into(),
                    ));
                }
            }
            ExternalValueFlow::LqtVote { voting_power, .. } => {
                if *voting_power == 0 {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "zero LQT voting power".into(),
                    ));
                }
            }
            ExternalValueFlow::DutchAuctionSchedule {
                input_asset,
                output_asset,
                input_amount,
                min_output,
                max_output,
                start_height,
                end_height,
                auction_nft_id,
                ..
            } => {
                if input_asset == output_asset
                    || *input_amount == 0
                    || *max_output < *min_output
                    || *end_height <= *start_height
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid Dutch auction schedule parameters".into(),
                    ));
                }
                let e_in = expected_vis.entry(*input_asset).or_default();
                *e_in = e_in
                    .checked_sub(*input_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = expected_vis.entry(*auction_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DutchAuctionWithdraw {
                auction_nft_id,
                output_asset,
                output_amount,
                refunded_input_asset,
                refunded_input_amount,
                ..
            } => {
                if *output_amount == 0 && *refunded_input_amount == 0 {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                let e_nft = expected_vis.entry(*auction_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                if *output_amount > 0 {
                    let e_out = expected_vis.entry(*output_asset).or_default();
                    *e_out = e_out
                        .checked_add(*output_amount as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
                if *refunded_input_amount > 0 {
                    let e_ref = expected_vis.entry(*refunded_input_asset).or_default();
                    *e_ref = e_ref
                        .checked_add(*refunded_input_amount as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::EscrowOpen {
                escrow_id,
                asset_id,
                amount,
                escrow_nft_id,
                ..
            } => {
                if *amount == 0 || *escrow_nft_id != crate::keys::escrow_nft_asset_id(escrow_id) {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid EscrowOpen amount or nft id".into(),
                    ));
                }
                let e_in = expected_vis.entry(*asset_id).or_default();
                *e_in = e_in
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = expected_vis.entry(*escrow_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DaPin {
                blob_hash,
                bucket,
                um_asset_id,
                receipt_nft_id,
            } => {
                let expected_um = crate::keys::asset_id_from_denom("upenumbra");
                let expected_nft = crate::keys::da_pin_receipt_asset_id(blob_hash, bucket.tag());
                if *blob_hash == [0u8; 32]
                    || *um_asset_id != expected_um
                    || *receipt_nft_id != expected_nft
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid DaPin blob_hash, um_asset_id, or receipt_nft_id".into(),
                    ));
                }
                let e_um = expected_vis.entry(*um_asset_id).or_default();
                *e_um = e_um
                    .checked_sub(bucket.deposit_uum() as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = expected_vis.entry(*receipt_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::DaUnpin {
                blob_hash,
                bucket,
                um_asset_id,
                receipt_nft_id,
            } => {
                let expected_um = crate::keys::asset_id_from_denom("upenumbra");
                let expected_nft = crate::keys::da_pin_receipt_asset_id(blob_hash, bucket.tag());
                if *blob_hash == [0u8; 32]
                    || *um_asset_id != expected_um
                    || *receipt_nft_id != expected_nft
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid DaUnpin blob_hash, um_asset_id, or receipt_nft_id".into(),
                    ));
                }
                let e_nft = expected_vis.entry(*receipt_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_um = expected_vis.entry(*um_asset_id).or_default();
                *e_um = e_um
                    .checked_add(bucket.deposit_uum() as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::EscrowRelease {
                escrow_id,
                escrow_nft_id,
                asset_id,
                party_a_payout,
                party_b_payout,
            } => {
                let total = party_a_payout
                    .checked_add(*party_b_payout)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                if total == 0 || *escrow_nft_id != crate::keys::escrow_nft_asset_id(escrow_id) {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid EscrowRelease payout or nft id".into(),
                    ));
                }
                let e_nft = expected_vis.entry(*escrow_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_out = expected_vis.entry(*asset_id).or_default();
                *e_out = e_out
                    .checked_add(total as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::EscrowZkSettle {
                asset_id,
                program_id,
                party_a_payout,
                party_b_payout,
                ..
            } => {
                let total = party_a_payout
                    .checked_add(*party_b_payout)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                if total == 0 || *program_id == [0u8; 32] {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid EscrowZkSettle program_id or zero payout".into(),
                    ));
                }
                let e_out = expected_vis.entry(*asset_id).or_default();
                *e_out = e_out
                    .checked_add(total as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::LoanOfferOpen {
                offer_id,
                asset_id,
                amount,
                loan_offer_nft_id,
                ..
            } => {
                if *amount == 0
                    || *loan_offer_nft_id != crate::keys::loan_offer_nft_asset_id(offer_id)
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid LoanOfferOpen amount or nft id".into(),
                    ));
                }
                let e_in = expected_vis.entry(*asset_id).or_default();
                *e_in = e_in
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = expected_vis.entry(*loan_offer_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::LoanOfferCancel {
                offer_id,
                loan_offer_nft_id,
                asset_id,
                refund_amount,
            } => {
                if *refund_amount == 0
                    || *loan_offer_nft_id != crate::keys::loan_offer_nft_asset_id(offer_id)
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid LoanOfferCancel amount or nft id".into(),
                    ));
                }
                let e_nft = expected_vis.entry(*loan_offer_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                let e_out = expected_vis.entry(*asset_id).or_default();
                *e_out = e_out
                    .checked_add(*refund_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::MarginPositionOpen {
                position_id,
                collateral_asset_id,
                collateral_amount,
                borrow_amount,
                position_nft_id,
                ..
            } => {
                if *collateral_amount == 0
                    || *borrow_amount == 0
                    || *position_nft_id != crate::keys::margin_position_nft_asset_id(position_id)
                {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid MarginPositionOpen amounts or nft id".into(),
                    ));
                }
                let e_col = expected_vis.entry(*collateral_asset_id).or_default();
                *e_col = e_col
                    .checked_sub(*collateral_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_nft = expected_vis.entry(*position_nft_id).or_default();
                *e_nft = e_nft.checked_add(1).ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::MarginPositionClose {
                position_id,
                position_nft_id,
                payout_asset_id,
                payout_amount,
            } => {
                if *position_nft_id != crate::keys::margin_position_nft_asset_id(position_id) {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid MarginPositionClose nft id".into(),
                    ));
                }
                let e_nft = expected_vis.entry(*position_nft_id).or_default();
                *e_nft = e_nft.checked_sub(1).ok_or(PqPoolError::BalanceMismatch)?;
                if *payout_amount > 0 {
                    let e_out = expected_vis.entry(*payout_asset_id).or_default();
                    *e_out = e_out
                        .checked_add(*payout_amount as i128)
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
            ExternalValueFlow::SyndicateSubscribe {
                quote_asset_id,
                quote_amount,
                share_asset_id,
                share_amount,
                ..
            } => {
                if *quote_amount == 0 || *share_amount == 0 || quote_asset_id == share_asset_id {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid SyndicateSubscribe amounts or assets".into(),
                    ));
                }
                let e_q = expected_vis.entry(*quote_asset_id).or_default();
                *e_q = e_q
                    .checked_sub(*quote_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_s = expected_vis.entry(*share_asset_id).or_default();
                *e_s = e_s
                    .checked_add(*share_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::SyndicateRedeem {
                share_asset_id,
                share_amount,
                quote_asset_id,
                quote_amount,
                ..
            } => {
                if *share_amount == 0 || *quote_amount == 0 || quote_asset_id == share_asset_id {
                    return Err(PqPoolError::ConstraintUnsatisfied(
                        "invalid SyndicateRedeem amounts or assets".into(),
                    ));
                }
                let e_s = expected_vis.entry(*share_asset_id).or_default();
                *e_s = e_s
                    .checked_sub(*share_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
                let e_q = expected_vis.entry(*quote_asset_id).or_default();
                *e_q = e_q
                    .checked_add(*quote_amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            ExternalValueFlow::Fee { asset_id, amount } => {
                let entry = expected_vis.entry(*asset_id).or_default();
                *entry = entry
                    .checked_sub(*amount as i128)
                    .ok_or(PqPoolError::BalanceMismatch)?;
            }
            f @ (ExternalValueFlow::ComputeProviderRegister { .. }
            | ExternalValueFlow::ComputeSkuRegister { .. }
            | ExternalValueFlow::ComputeCreditMint { .. }
            | ExternalValueFlow::ComputeCreditRefund { .. }
            | ExternalValueFlow::ComputeChannelOpen { .. }
            | ExternalValueFlow::ComputeChannelSettle { .. }
            | ExternalValueFlow::ComputeChannelClose { .. }
            | ExternalValueFlow::ComputeProviderExit { .. }
            | ExternalValueFlow::ComputeModelPublish { .. }
            | ExternalValueFlow::ComputeProviderEndpoint { .. }
            | ExternalValueFlow::ComputeProviderClaimBond { .. }) => {
                if !crate::compute::compute_flow_static_ok(f) {
                    return Err(PqPoolError::ZeroAmountFlow);
                }
                for (asset, amount, inflow) in crate::compute::compute_flow_items(f).unwrap_or_default() {
                    if amount == 0 {
                        return Err(PqPoolError::ZeroAmountFlow);
                    }
                    let entry = expected_vis.entry(asset).or_default();
                    *entry = if inflow { entry.checked_add(amount as i128) } else { entry.checked_sub(amount as i128) }
                        .ok_or(PqPoolError::BalanceMismatch)?;
                }
            }
        }
    }
    let expected_vec: Vec<(AssetId, i128)> = expected_vis.into_iter().filter(|(_, v)| *v != 0).collect();
    let balance_ok = expected_vec == tx.body.visible_balance;
    if !balance_ok {
        return Err(PqPoolError::BalanceMismatch);
    }

    let effect_hash = tx.body.effect_hash();

    // Verify every per-note 272 B BLAKE3 WOTS+C signature over effect_hash AND ensure distinct note keys!
    let mut seen_auth_keys = HashSet::with_capacity(tx.spend_auths.len());
    for (i, auth) in tx.spend_auths.iter().enumerate() {
        if !seen_auth_keys.insert((auth.pk, auth.entity_id)) {
            return Err(PqPoolError::InvalidWotsAuth(i));
        }
        if auth.slot != tx.body.epoch || !auth.verify(&effect_hash) {
            return Err(PqPoolError::InvalidWotsAuth(i));
        }
    }

    // v2 statement: the verifier rebuilds the circuit from the public body alone and checks
    // the proof against it, bound to the effect hash, with at least the profile's query count.
    let tx_public = tx_statement(&tx.body)?;
    let mut cs = Cs::new_verifier();
    synthesize(&mut cs, &tx_public, None);
    if !r1cs_proof::verify_with_policy(&cs, STATEMENT, &effect_hash, &tx.proof, tx.body.profile.admission_policy()) {
        return Err(PqPoolError::ConstraintUnsatisfied("transaction proof does not verify".into()));
    }

    Ok(TxVerifyMetrics {
        verify_ms: t0.elapsed_ms(),
        ligerito_ok: true,
        r1cs_ok: true,
        wots_ok: true,
        balance_ok: true,
    })
}

/// The public statement of a transaction, derived from its body alone (prover and verifier).
pub fn tx_statement(body: &PqTransactionBody) -> Result<TxPublic, PqPoolError> {
    use crate::vision::digest_from_bytes;
    let items: Vec<PublicItem> = public_flow_items(&body.swaps, &body.external_flows)
        .into_iter()
        .filter(|it| it.1 > 0)
        .map(|(asset, amount, inflow)| PublicItem { asset: digest_from_bytes(&asset), amount, inflow })
        .collect();
    let n_items = body.nullifiers.len() + body.output_commitments.len() + items.len();
    let n_slots = body.balance_slots as usize;
    if n_slots > n_items || (n_items > 0 && n_slots == 0) || n_slots > MAX_BALANCE_SLOTS {
        return Err(PqPoolError::ConstraintUnsatisfied("invalid balance slot count".into()));
    }
    let um = crate::keys::asset_id_from_denom("upenumbra");
    let mut votes = Vec::new();
    for flow in &body.external_flows {
        match flow {
            ExternalValueFlow::GovernanceDelegatorVote { proposal_id, validator_id, voting_power, vote_nullifier, .. } => {
                votes.push(VotePublic {
                    scope: *proposal_id,
                    allowed_assets: vec![digest_from_bytes(&crate::keys::delegation_asset_id(validator_id))],
                    power: *voting_power,
                    nullifier: digest_from_bytes(vote_nullifier),
                });
            }
            ExternalValueFlow::LqtVote { epoch_index, validator_id, voting_power, vote_nullifier, .. } => {
                votes.push(VotePublic {
                    scope: LQT_SCOPE_BASE ^ *epoch_index,
                    allowed_assets: vec![
                        digest_from_bytes(&um),
                        digest_from_bytes(&crate::keys::delegation_asset_id(validator_id)),
                    ],
                    power: *voting_power,
                    nullifier: digest_from_bytes(vote_nullifier),
                });
            }
            _ => {}
        }
    }
    Ok(TxPublic {
        anchor: digest_from_bytes(&body.anchor_root),
        nullifiers: body.nullifiers.iter().map(digest_from_bytes).collect(),
        outputs: body.output_commitments.iter().map(digest_from_bytes).collect(),
        items,
        n_slots,
        votes,
    })
}

/// Upper bound on asset slots: verifier work grows with items × slots.
pub const MAX_BALANCE_SLOTS: usize = 16;

/// Vote nullifier scope for LQT round `epoch_index` (matches `pq-wasm`'s `lqt_scope_id`).
pub const LQT_SCOPE_BASE: u64 = 0x4C51_5400_0000_0000;


/// Public value flows of a transaction body as `(asset, amount, inflow)` items for the balance
/// check (`inflow`: value enters the shielded notes, counted with spends). Ported mechanically
/// from the v1 `PqR1csBuilder::enforce_value_balance`.
pub fn public_flow_items(swaps: &[PqSwapBody], external_flows: &[ExternalValueFlow]) -> Vec<(AssetId, u64, bool)> {
    let mut items: Vec<(AssetId, u64, bool)> = Vec::new();
        for sw in swaps {
            if sw.delta_1_i > 0 {
                items.push((sw.asset_1, sw.delta_1_i, false));
            }
            if sw.delta_2_i > 0 {
                items.push((sw.asset_2, sw.delta_2_i, false));
            }
        }
        for flow in external_flows {
            match flow {
                ExternalValueFlow::PoolMigrateIn { asset_id, amount, .. }
                | ExternalValueFlow::FrostBridgeMint { asset_id, amount, .. }
                | ExternalValueFlow::IbcV2EvmMint { asset_id, amount, .. }
                | ExternalValueFlow::IbcV1Mint { asset_id, amount, .. }
                | ExternalValueFlow::IbcV1TimeoutRefund { asset_id, amount, .. } => {
                    items.push((*asset_id, *amount, true));
                }
                ExternalValueFlow::DexPositionOpen {
                    asset_1,
                    asset_2,
                    r1,
                    r2,
                    ..
                } => {
                    if *r1 > 0 {
                        items.push((*asset_1, *r1, false));
                    }
                    if *r2 > 0 {
                        items.push((*asset_2, *r2, false));
                    }
                }
                ExternalValueFlow::DexSwapClaim {
                    asset_1,
                    asset_2,
                    lambda_1_i,
                    lambda_2_i,
                    ..
                } => {
                    if *lambda_1_i > 0 {
                        items.push((*asset_1, *lambda_1_i, true));
                    }
                    if *lambda_2_i > 0 {
                        items.push((*asset_2, *lambda_2_i, true));
                    }
                }
                ExternalValueFlow::DexPositionClose {
                    opened_lpnft_id,
                    closed_lpnft_id,
                    ..
                } => {
                    items.push((*opened_lpnft_id, 1, false));
                    items.push((*closed_lpnft_id, 1, true));
                }
                ExternalValueFlow::DexPositionWithdraw {
                    closed_lpnft_id,
                    withdrawn_lpnft_id,
                    asset_1,
                    asset_2,
                    r1,
                    r2,
                    ..
                } => {
                    items.push((*closed_lpnft_id, 1, false));
                    items.push((*withdrawn_lpnft_id, 1, true));
                    if *r1 > 0 {
                        items.push((*asset_1, *r1, true));
                    }
                    if *r2 > 0 {
                        items.push((*asset_2, *r2, true));
                    }
                }
                ExternalValueFlow::StakeDelegate {
                    um_asset_id,
                    delegation_asset_id,
                    unbonded_amount,
                    delegation_amount,
                    ..
                } => {
                    items.push((*um_asset_id, *unbonded_amount, false));
                    items.push((*delegation_asset_id, *delegation_amount, true));
                }
                ExternalValueFlow::StakeUndelegate {
                    delegation_asset_id,
                    unbonding_asset_id,
                    delegation_amount,
                    unbonding_amount,
                    ..
                } => {
                    items.push((*delegation_asset_id, *delegation_amount, false));
                    items.push((*unbonding_asset_id, *unbonding_amount, true));
                }
                ExternalValueFlow::StakeUndelegateClaim {
                    unbonding_asset_id,
                    um_asset_id,
                    unbonding_amount,
                    claimed_um,
                    ..
                } => {
                    items.push((*unbonding_asset_id, *unbonding_amount, false));
                    if *claimed_um > 0 {
                        items.push((*um_asset_id, *claimed_um, true));
                    }
                }
                ExternalValueFlow::GovernanceDelegatorVote { .. }
                | ExternalValueFlow::LqtVote { .. } => {}
                ExternalValueFlow::DutchAuctionSchedule {
                    input_asset,
                    input_amount,
                    auction_nft_id,
                    ..
                } => {
                    items.push((*input_asset, *input_amount, false));
                    items.push((*auction_nft_id, 1, true));
                }
                ExternalValueFlow::DutchAuctionWithdraw {
                    auction_nft_id,
                    output_asset,
                    output_amount,
                    refunded_input_asset,
                    refunded_input_amount,
                    ..
                } => {
                    items.push((*auction_nft_id, 1, false));
                    if *output_amount > 0 {
                        items.push((*output_asset, *output_amount, true));
                    }
                    if *refunded_input_amount > 0 {
                        items.push((*refunded_input_asset, *refunded_input_amount, true));
                    }
                }
                ExternalValueFlow::EscrowOpen {
                    asset_id,
                    amount,
                    escrow_nft_id,
                    ..
                } => {
                    items.push((*asset_id, *amount, false));
                    items.push((*escrow_nft_id, 1, true));
                }
                ExternalValueFlow::DaPin {
                    bucket,
                    um_asset_id,
                    receipt_nft_id,
                    ..
                } => {
                    items.push((*um_asset_id, bucket.deposit_uum(), false));
                    items.push((*receipt_nft_id, 1, true));
                }
                ExternalValueFlow::DaUnpin {
                    bucket,
                    um_asset_id,
                    receipt_nft_id,
                    ..
                } => {
                    items.push((*receipt_nft_id, 1, false));
                    items.push((*um_asset_id, bucket.deposit_uum(), true));
                }
                ExternalValueFlow::EscrowRelease {
                    escrow_nft_id,
                    asset_id,
                    party_a_payout,
                    party_b_payout,
                    ..
                } => {
                    items.push((*escrow_nft_id, 1, false));
                    let total = party_a_payout.saturating_add(*party_b_payout);
                    if total > 0 {
                        items.push((*asset_id, total, true));
                    }
                }
                ExternalValueFlow::EscrowZkSettle {
                    asset_id,
                    party_a_payout,
                    party_b_payout,
                    ..
                } => {
                    let total = party_a_payout.saturating_add(*party_b_payout);
                    if total > 0 {
                        items.push((*asset_id, total, true));
                    }
                }
                ExternalValueFlow::LoanOfferOpen {
                    asset_id,
                    amount,
                    loan_offer_nft_id,
                    ..
                } => {
                    items.push((*asset_id, *amount, false));
                    items.push((*loan_offer_nft_id, 1, true));
                }
                ExternalValueFlow::LoanOfferCancel {
                    loan_offer_nft_id,
                    asset_id,
                    refund_amount,
                    ..
                } => {
                    items.push((*loan_offer_nft_id, 1, false));
                    items.push((*asset_id, *refund_amount, true));
                }
                ExternalValueFlow::MarginPositionOpen {
                    collateral_asset_id,
                    collateral_amount,
                    position_nft_id,
                    ..
                } => {
                    items.push((*collateral_asset_id, *collateral_amount, false));
                    items.push((*position_nft_id, 1, true));
                }
                ExternalValueFlow::MarginPositionClose {
                    position_nft_id,
                    payout_asset_id,
                    payout_amount,
                    ..
                } => {
                    items.push((*position_nft_id, 1, false));
                    if *payout_amount > 0 {
                        items.push((*payout_asset_id, *payout_amount, true));
                    }
                }
                ExternalValueFlow::SyndicateSubscribe {
                    quote_asset_id,
                    quote_amount,
                    share_asset_id,
                    share_amount,
                    ..
                } => {
                    items.push((*quote_asset_id, *quote_amount, false));
                    items.push((*share_asset_id, *share_amount, true));
                }
                ExternalValueFlow::SyndicateRedeem {
                    share_asset_id,
                    share_amount,
                    quote_asset_id,
                    quote_amount,
                    ..
                } => {
                    items.push((*share_asset_id, *share_amount, false));
                    items.push((*quote_asset_id, *quote_amount, true));
                }
                ExternalValueFlow::FrostBridgeBurn { asset_id, amount, .. }
                | ExternalValueFlow::IbcV2EvmBurn { asset_id, amount, .. }
                | ExternalValueFlow::IbcV1Withdrawal { asset_id, amount, .. }
                | ExternalValueFlow::Fee { asset_id, amount } => {
                    if *amount > 0 {
                        items.push((*asset_id, *amount, false));
                    }
                }
                f => items.extend(crate::compute::compute_flow_items(f).unwrap_or_default()),
            }
        }

    items
}

/// Forgery tests: a cheating prover against the transaction verifier and pool.
#[cfg(test)]
mod forgery_tests {
    use super::*;
    use crate::keys::{asset_id_from_denom, PqNote, PqSpendKey};
    use crate::pool::PqShieldedPool;

    /// A cheating prover: synthesizes the v2 statement for `body` with whatever witness it
    /// likes and forces a proof through without the satisfaction check.
    fn forge_tx(body: PqTransactionBody, w: &TxWitness, queries: usize) -> PqTransaction {
        let public = tx_statement(&body).expect("statement");
        let mut cs = Cs::new_prover();
        synthesize(&mut cs, &public, Some(w));
        let proof = r1cs_proof::prove_core(&cs, STATEMENT, &body.effect_hash(), queries).expect("prove_core");
        PqTransaction { body, spend_auths: vec![], proof }
    }

    /// ATTACK: mint a shielded note of any amount out of nothing (no spends, no inflow).
    #[test]
    fn attack_mint_from_nothing() {
        let um = asset_id_from_denom("upenumbra");
        let mallory = PqSpendKey::from_seed([0x66u8; 32]);
        let mut pool = PqShieldedPool::new();
        let amount = 1_000_000_000_000u64; // 1M UM
        let note = PqNote::new(um, amount, mallory.address(0), [0x77u8; 32]);
        let body = PqTransactionBody {
            profile: SecurityProfile::Classical100,
            anchor_root: pool.state_tree.root(),
            epoch: 0,
            nullifiers: vec![],
            output_commitments: vec![note.commitment()],
            swaps: vec![],
            external_flows: vec![],
            visible_balance: vec![],
            balance_slots: 1,
        };
        let w = TxWitness {
            spends: vec![],
            votes: vec![],
            outputs: vec![note.to_v2()],
            slot_assets: vec![crate::vision::digest_from_bytes(&um)],
        };
        let tx = forge_tx(body, &w, 148);
        let v = verify_tx_independent(&tx, &[pool.state_tree.root()].into_iter().collect(), |_| false);
        eprintln!("forged mint verifies: {}", v.is_ok());
        let applied = pool.apply_tx(&tx);
        eprintln!("pool accepts forged mint of {amount} upenumbra: {}", applied.is_ok());
        assert!(v.is_err() && applied.is_err(), "VULNERABLE: minted {amount} from nothing");
    }

    /// An honest migration proof cannot be re-used with an edited body (output redirected),
    /// nor accepted at a lower query count than the security profile requires.
    #[test]
    fn proof_is_bound_to_body_and_profile() {
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0x41u8; 32]);
        let pool = PqShieldedPool::new();
        let note = PqNote::new(um, 500, alice.address(0), [0x42u8; 32]);
        let plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![],
            outputs: vec![note],
            swaps: vec![],
            external_flows: vec![ExternalValueFlow::PoolMigrateIn { asset_id: um, amount: 500, penumbra1_nullifier: [1u8; 32] }],
        };
        let (tx, _) = PqTxProver::new().prove_tx(&plan, &pool.state_tree, &alice).unwrap();
        let anchors = [pool.state_tree.root()].into_iter().collect();
        assert!(verify_tx_independent(&tx, &anchors, |_| false).is_ok(), "honest migration must verify");

        let mallory = PqSpendKey::from_seed([0x4du8; 32]);
        let mut redirected = tx.clone();
        redirected.body.output_commitments[0] = PqNote::new(um, 500, mallory.address(0), [0x42u8; 32]).commitment();
        assert!(verify_tx_independent(&redirected, &anchors, |_| false).is_err(), "output redirect accepted");

        // the declared query count is below the profile's floor
        let mut weak = tx.clone();
        weak.proof.queries = 40;
        assert!(verify_tx_independent(&weak, &anchors, |_| false).is_err(), "low-query proof accepted");
        // a Qrom128 body cannot be carried by a Classical100-strength proof
        let mut upgraded = tx.clone();
        upgraded.body.profile = SecurityProfile::Qrom128;
        assert!(verify_tx_independent(&upgraded, &anchors, |_| false).is_err(), "profile upgrade accepted");
    }

    #[test]
    fn grinded_tx_proofs_shrink_and_keep_legacy_compat() {
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0x71u8; 32]);
        let bob = PqSpendKey::from_seed([0x72u8; 32]);
        let note = PqNote::new(um, 1000, alice.address(0), [0x11u8; 32]);
        let mut tree = PqStateTree::new();
        let pos = tree.insert(note.commitment());
        let anchors: BTreeSet<Hash32> = [tree.root()].into_iter().collect();
        let plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![SpendPlan { note, position: pos }],
            outputs: vec![
                PqNote::new(um, 700, bob.address(0), [0x22u8; 32]),
                PqNote::new(um, 300, alice.address(1), [0x33u8; 32]),
            ],
            swaps: vec![],
            external_flows: vec![],
        };

        for profile in [SecurityProfile::Classical100, SecurityProfile::Qrom128] {
            let mut prev_bytes = usize::MAX;
            for grind in [0u32, 12u32, 16u32] {
                let prover = PqTxProver::with_profile_and_grind(profile, grind);
                let t0 = std::time::Instant::now();
                let (tx, _m) = prover.prove_tx(&plan, &tree, &alice).expect("prove");
                let prove_ms = t0.elapsed().as_secs_f64() * 1000.0;

                let t1 = std::time::Instant::now();
                let vm = verify_tx_independent(&tx, &anchors, |_| false).expect("verify");
                let verify_ms = t1.elapsed().as_secs_f64() * 1000.0;
                let sz = tx.proof.byte_size();
                eprintln!(
                    "tx [{profile:?} grind={grind:>2} Q={:>3}]: {sz:>6} B | prove={prove_ms:>6.1}ms | verify={verify_ms:>5.1}ms | wots_ok={}",
                    tx.proof.queries, vm.wots_ok
                );
                assert!(sz < prev_bytes, "grinding {grind} must shrink {profile:?} proof");
                prev_bytes = sz;
            }
        }
    }

    /// ATTACK: "upgrade" v1 funds that were never owned: PoolMigrateIn with a made-up
    /// penumbra-1 nullifier, produced by the honest wallet prover.
    /// The sound migration path end to end on the v2 side: the block driver mints the note
    /// queued by a penumbra-1 migration withdrawal (same rseed derivation as `pd`), and the
    /// owner spends it with a v2 proof.
    #[test]
    fn migrated_note_is_spendable_by_its_owner() {
        let alice = PqSpendKey::from_seed([0x51u8; 32]);
        let bob = PqSpendKey::from_seed([0x52u8; 32]);
        let mut pool = PqShieldedPool::new();
        // a UM note and an IBC-USDC note, minted exactly as pd's driver mints them
        for (seq, denom, amt) in [(0u64, "upenumbra", 5_000u64), (1, "transfer/channel-2/uusdc", 7_000)] {
            let note = crate::pool::migration_note(seq, denom, amt, alice.address(0));
            let pos = pool.consensus_mint_migration(seq, note.commitment()).unwrap();
            assert!(pool.consensus_mint_migration(seq, note.commitment()).is_err(), "seq replay");
            // spent with outputs named by the same raw denom (what the wallet stores)
            let asset = asset_id_from_denom(denom);
            let plan = PqTransactionPlan {
                epoch: 0,
                spends: vec![SpendPlan { note, position: pos }],
                outputs: vec![
                    PqNote::new(asset, amt - 1_000, bob.address(0), [1u8; 32]),
                    PqNote::new(asset, 1_000, alice.address(1), [2u8; 32]),
                ],
                swaps: vec![],
                external_flows: vec![],
            };
            let (tx, _) = PqTxProver::new().prove_tx(&plan, &pool.state_tree, &alice).unwrap();
            pool.apply_tx(&tx).expect("owner spends the migrated note");
            assert!(PqTxProver::new().prove_tx(&plan, &pool.state_tree, &bob).is_err());
        }
    }

    /// A public IbcV1Mint naming the migration channel could squat the next migration sequence
    /// number and make the consensus mint fail after the user burned on penumbra-1.
    #[test]
    fn migration_channel_cannot_be_squatted() {
        let um = asset_id_from_denom("upenumbra");
        let mallory = PqSpendKey::from_seed([0x5au8; 32]);
        let mut pool = PqShieldedPool::new();
        let note = PqNote::new(um, 1, mallory.address(0), [3u8; 32]);
        let plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![],
            outputs: vec![note],
            swaps: vec![],
            external_flows: vec![ExternalValueFlow::IbcV1Mint {
                channel_id: crate::pool::PQ_MIGRATION_CHANNEL.to_string(),
                packet_seq: 0,
                denom: "upenumbra".into(),
                asset_id: um,
                amount: 1,
                sender: "mallory".into(),
            }],
        };
        let (tx, _) = PqTxProver::new().prove_tx(&plan, &pool.state_tree, &mallory).unwrap();
        assert!(pool.apply_tx(&tx).is_err(), "public flow squatted the migration channel");
        // the real consensus mint for seq 0 still goes through
        assert!(pool.consensus_mint_migration(0, PqNote::new(um, 5, mallory.address(1), [4u8; 32]).commitment()).is_ok());
    }

    /// Public `PoolMigrateIn` is refused: migration value only enters through the consensus
    /// mint queued by a verified penumbra-1 burn (`Ics20Withdrawal` on the migration channel).
    #[test]
    fn attack_migrate_without_v1_funds() {
        let um = asset_id_from_denom("upenumbra");
        let mallory = PqSpendKey::from_seed([0x67u8; 32]);
        let mut pool = PqShieldedPool::new();
        pool.set_turnstile_cap(um, 1_000_000_000);
        let amount = 500_000_000u64;
        let note = PqNote::new(um, amount, mallory.address(0), [0x78u8; 32]);
        let plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![],
            outputs: vec![note],
            swaps: vec![],
            external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                asset_id: um,
                amount,
                penumbra1_nullifier: [0xEEu8; 32], // never existed on penumbra-1
            }],
        };
        let (tx, _) = PqTxProver::new().prove_tx(&plan, &pool.state_tree, &mallory).unwrap();
        let applied = pool.apply_tx(&tx);
        eprintln!("pool accepts migration backed by a made-up v1 nullifier: {}", applied.is_ok());
        assert!(applied.is_err(), "VULNERABLE: migrated {amount} with no penumbra-1 funds");
    }
}
