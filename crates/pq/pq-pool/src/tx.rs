//! Unified `penumbra-2` transaction prover & zero-trust independent verifier:
//! - ONE Ligerito HVZK proof per transaction (Spends + Outputs + Swaps + Balance + Bridge/Migrate)
//! - Zero Pedersen commitments and zero RedJubjub binding signatures (balance checked in-tx!)
//! - Per-note 272 B BLAKE3 WOTS+C spend authorization (`ligerito-wots`)

use std::collections::{BTreeMap, HashSet};
use std::marker::PhantomData;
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

use ligerito::{
    FiatShamir, FinalizedLigeritoProof, LinearClaim, ProverConfig, Transcript, VerifierConfig,
    ZkLayout, hardcoded_config_16, hardcoded_config_16_verifier, pack_zk_poly, proof_to_bytes,
    prove_with_post_commit_linear_claims, verify_with_post_commit_linear_claims,
};
#[cfg(test)]
use ligerito::{eval_proof::EvalClaim, simulate_zk_with_evaluations, verify_zk_with_evaluations};
use ligerito_binary_fields::{BinaryElem128, BinaryElem32, BinaryFieldElement};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::circuit::{build_eq_table_pub, PqR1csBuilder, R1csZeroCheckProof};
use crate::keys::{
    blake3_hash, AssetId, Hash32, NoteCommitment, NoteWotsAuth, Nullifier, PqNote, PqSpendKey,
};
use crate::tree::{MerklePath, PqStateTree};

/// Public rows reserved in `2^16` HVZK layout (`data_cols = 8` -> `8 * 8 = 64` public u32 slots).
const TX16_PUBLIC_ROWS: usize = 8;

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
    /// 100-bit classical BCS soundness (`num_queries = 148`, rate `1/4`, ~97 KB proof).
    Classical100,
    /// Post-quantum QROM-hardened soundness (`num_queries = 220`, rate `1/4`, ~143 KB proof).
    Qrom128,
}

impl Default for SecurityProfile {
    fn default() -> Self {
        Self::Classical100
    }
}

impl SecurityProfile {
    pub const fn num_queries(self) -> usize {
        match self {
            Self::Classical100 => 148,
            Self::Qrom128 => 220,
        }
    }

    pub fn prover_config_16(self) -> ProverConfig<BinaryElem32, BinaryElem128> {
        let mut cfg =
            hardcoded_config_16(PhantomData::<BinaryElem32>, PhantomData::<BinaryElem128>);
        cfg.num_queries = self.num_queries();
        cfg
    }

    pub fn verifier_config_16(self) -> VerifierConfig {
        let mut cfg = hardcoded_config_16_verifier();
        cfg.num_queries = self.num_queries();
        cfg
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
    /// Algebraic `GF(2^128)` Zero-Check Sumcheck proving Spend + 24-level Merkle + Nullifier +
    /// Output + Swap + 128-bit Binary Full-Adder Value Conservation R1CS gates!
    pub r1cs_zerocheck: R1csZeroCheckProof,
    /// Ephemeral serialized `FinalizedLigeritoProof<BinaryElem32, BinaryElem128>` (lives on ZODA DA).
    pub ligerito_hvzk_proof: Vec<u8>,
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

fn build_tx_public_words(
    body: &PqTransactionBody,
    effect_hash: &Hash32,
    num_constraints: u32,
    num_vars: u8,
) -> Vec<BinaryElem32> {
    let mut words = Vec::with_capacity(48);
    // 8 words: effect_hash (256-bit binding of all public tx fields)
    for c in effect_hash.chunks_exact(4) {
        words.push(BinaryElem32::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])));
    }
    // 8 words: anchor_root
    for c in body.anchor_root.chunks_exact(4) {
        words.push(BinaryElem32::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])));
    }
    // 2 words: epoch
    words.push(BinaryElem32::from(body.epoch as u32));
    words.push(BinaryElem32::from((body.epoch >> 32) as u32));
    // Counts
    words.push(BinaryElem32::from(body.nullifiers.len() as u32));
    words.push(BinaryElem32::from(body.output_commitments.len() as u32));
    words.push(BinaryElem32::from(body.swaps.len() as u32));
    words.push(BinaryElem32::from(body.external_flows.len() as u32));
    // Digest of nullifiers + outputs
    let nf_digest = blake3_hash(
        b"penumbra2-pub-nfs",
        &postcard::to_allocvec(&body.nullifiers).unwrap_or_default(),
    );
    for c in nf_digest.chunks_exact(4) {
        words.push(BinaryElem32::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])));
    }
    let out_digest = blake3_hash(
        b"penumbra2-pub-outs",
        &postcard::to_allocvec(&body.output_commitments).unwrap_or_default(),
    );
    for c in out_digest.chunks_exact(4) {
        words.push(BinaryElem32::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])));
    }
    // Bind R1CS circuit dimensions into the committed public region!
    words.push(BinaryElem32::from(num_constraints));
    words.push(BinaryElem32::from(num_vars as u32));
    words
}

/// Build the combined Ligerito PCS `LinearClaim`s binding:
/// 1. Every committed public word `P[public_index(slot)] == pub_words[slot]`
/// 2. The three post-commit R1CS multilinear evaluations directly against `cm0_root`:
///    - `Ã(r) = Σ_x eq(r, x) · P[private_index(x)] == final_eval_a`
///    - `B̃(r) = Σ_x eq(r, x) · P[private_index(M + x)] == final_eval_b`
///    - `C̃(r) = Σ_x eq(r, x) · P[private_index(2*M + x)] == final_eval_c`
fn build_tx_bound_linear_claims(
    layout: &ZkLayout,
    pub_words: &[BinaryElem32],
    r_challenges: &[BinaryElem128],
    zerocheck: &R1csZeroCheckProof,
) -> Option<Vec<LinearClaim<BinaryElem128>>> {
    let m = 1usize.checked_shl(zerocheck.num_vars as u32)?;
    if m.checked_mul(3)? > layout.private_capacity() {
        return None;
    }
    let eq_r = build_eq_table_pub(r_challenges);
    if eq_r.len() != m {
        return None;
    }

    let mut claims = Vec::with_capacity(pub_words.len() + 3);
    for (slot, &val) in pub_words.iter().enumerate() {
        claims.push(LinearClaim {
            weights: vec![(layout.public_index(slot), BinaryElem128::one())],
            value: BinaryElem128::from(val),
        });
    }

    let mut w_a = Vec::with_capacity(m);
    let mut w_b = Vec::with_capacity(m);
    let mut w_c = Vec::with_capacity(m);
    for (x, &eq_x) in eq_r.iter().enumerate() {
        w_a.push((layout.private_index(x), eq_x));
        w_b.push((layout.private_index(m + x), eq_x));
        w_c.push((layout.private_index(2 * m + x), eq_x));
    }
    claims.push(LinearClaim {
        weights: w_a,
        value: BinaryElem128::from(zerocheck.final_eval_a),
    });
    claims.push(LinearClaim {
        weights: w_b,
        value: BinaryElem128::from(zerocheck.final_eval_b),
    });
    claims.push(LinearClaim {
        weights: w_c,
        value: BinaryElem128::from(zerocheck.final_eval_c),
    });
    Some(claims)
}

/// Reusable client-side `penumbra-2` Ligerito HVZK transaction prover (zero trusted setup!).
pub struct PqTxProver {
    profile: SecurityProfile,
    cfg16: ProverConfig<BinaryElem32, BinaryElem128>,
    vcfg16: VerifierConfig,
    layout16: ZkLayout,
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
        let cfg16 = profile.prover_config_16();
        let vcfg16 = profile.verifier_config_16();
        let layout16 = ZkLayout::for_config(&vcfg16, TX16_PUBLIC_ROWS).expect("valid 2^16 zk layout");
        Self {
            profile,
            cfg16,
            vcfg16,
            layout16,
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

        let body = PqTransactionBody {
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

        // 2b. Synthesize & prove the Penumbra v2 Binary-Field R1CS Constraint System
        //     (Spend + 24-level Merkle + Nullifier + Output + Swap + 128-bit Binary Full-Adder Balance)!
        let mut r1cs = PqR1csBuilder::new();
        for (i, (sp, path)) in plan.spends.iter().zip(witnesses.iter()).enumerate() {
            r1cs.enforce_spend(
                sp,
                path,
                spend_key,
                plan.epoch,
                &anchor_root,
                &body.nullifiers[i],
            )
            .map_err(|e| match e {
                PqPoolError::InvalidMerkleWitness(_) => PqPoolError::InvalidMerkleWitness(i),
                other => other,
            })?;
        }
        for (o, cm) in plan.outputs.iter().zip(body.output_commitments.iter()) {
            r1cs.enforce_output(o, cm);
        }
        for sw in &plan.swaps {
            r1cs.enforce_swap(sw)?;
        }
        for gv in gov_votes {
            let expected_vote_nf =
                spend_key.derive_gov_vote_nullifier(gv.proposal_id, &gv.delegation_note.commitment());
            r1cs.enforce_delegator_vote(
                gv,
                spend_key,
                &anchor_root,
                &expected_vote_nf,
            )?;
        }
        r1cs.enforce_external_actions(&plan.external_flows)?;
        r1cs.enforce_value_balance(
            &plan.spends,
            &plan.outputs,
            &plan.swaps,
            &plan.external_flows,
        )?;
        // Append 4 random blinding gates (128-bit entropy in A, B, C) so Ã(r), B̃(r), C̃(r) stay blind!
        r1cs.append_zk_blinding_gates(&mut rng);
        let r1cs_constraints = r1cs.len() as u32;
        let (m, abc_tables) = r1cs.padded_abc_tables();
        let num_vars = m.trailing_zeros() as u8;
        if abc_tables.len() > self.layout16.private_capacity() {
            return Err(PqPoolError::ConstraintUnsatisfied(format!(
                "R1CS trace ({} elements) exceeds 2^16 HVZK capacity ({})",
                abc_tables.len(),
                self.layout16.private_capacity()
            )));
        }

        let pub_words = build_tx_public_words(&body, &effect_hash, r1cs_constraints, num_vars);

        // 3. COMMIT-THEN-SUMCHECK-THEN-OPEN:
        //    Commit HVZK-blinded `[pub_words | A[0..M] | B[0..M] | C[0..M]]` FIRST -> absorb `cm0_root` ->
        //    derive R1CS ZeroCheck bound to `cm0_root` -> open `(Ã(r), B̃(r), C̃(r))` directly against `cm0_root`!
        let t_prove = PerfTimer::start();
        let poly = pack_zk_poly(&self.layout16, &pub_words, &abc_tables, &mut rng)
            .map_err(|e| PqPoolError::LigeritoError(format!("pack_zk_poly: {e:?}")))?;
        let mut fs = FiatShamir::new_blake3();
        fs.absorb_bytes(b"penumbra2-tx-hvzk-v2-bound", &effect_hash);
        let (proof, r1cs_zerocheck) = prove_with_post_commit_linear_claims(
            &self.cfg16,
            &poly,
            fs,
            |_tr, cm0_root| {
                let (zc, r_challenges) = r1cs
                    .prove_zerocheck_bound(&effect_hash, cm0_root)
                    .map_err(|_| ligerito::LigeritoError::InvalidProof)?;
                let claims = build_tx_bound_linear_claims(
                    &self.layout16,
                    &pub_words,
                    &r_challenges,
                    &zc,
                )
                .ok_or(ligerito::LigeritoError::InvalidProof)?;
                Ok((claims, zc))
            },
        )
        .map_err(|e| PqPoolError::LigeritoError(format!("{e:?}")))?;
        let prove_ms = t_prove.elapsed_ms();

        let proof_bytes = proof_to_bytes(&proof)
            .map_err(|e| PqPoolError::LigeritoError(format!("serialize: {e:?}")))?;

        // 4. Sign effect_hash with each spent note's unique 272 B WOTS+C keypair
        let t_wots = PerfTimer::start();
        let spend_auths: Vec<NoteWotsAuth> = spend_kps
            .iter()
            .map(|kp| NoteWotsAuth::sign(kp, &effect_hash))
            .collect();
        let wots_ms = t_wots.elapsed_ms();
        let wots_bytes: usize = spend_auths.iter().map(|a| a.sig_bytes.len() + 16 + 24).sum();

        let tx = PqTransaction {
            body,
            spend_auths,
            r1cs_zerocheck,
            ligerito_hvzk_proof: proof_bytes,
        };
        let metrics = TxProveMetrics {
            prove_ms,
            wots_ms,
            proof_bytes: tx.ligerito_hvzk_proof.len(),
            wots_bytes,
            r1cs_constraints,
        };
        Ok((tx, metrics))
    }

    /// Generate a zero-witness simulated HVZK proof for any public `(PqTransactionBody, R1csZeroCheckProof)`
    /// (test-only helper verifying zero-knowledge indistinguishability of the Ligerito PCS layer).
    #[cfg(test)]
    pub fn simulate_tx_hvzk(
        &self,
        body: &PqTransactionBody,
        r1cs_zerocheck: &R1csZeroCheckProof,
    ) -> Result<Vec<u8>, PqPoolError> {
        let effect_hash = body.effect_hash();
        let pub_words = build_tx_public_words(
            body,
            &effect_hash,
            r1cs_zerocheck.num_constraints,
            r1cs_zerocheck.num_vars,
        );
        let claims: Vec<EvalClaim<BinaryElem32>> = pub_words
            .iter()
            .enumerate()
            .map(|(slot, &value)| EvalClaim {
                index: self.layout16.public_index(slot),
                value,
            })
            .collect();
        let mut fs = FiatShamir::new_blake3();
        fs.absorb_bytes(b"penumbra2-tx-hvzk-v2-bound", &effect_hash);
        let mut rng = rand::thread_rng();
        let sim = simulate_zk_with_evaluations(
            &self.cfg16,
            &self.layout16,
            &pub_words,
            &claims,
            fs,
            &mut rng,
        )
        .map_err(|e| PqPoolError::LigeritoError(format!("simulate: {e:?}")))?;
        proof_to_bytes(&sim).map_err(|e| PqPoolError::LigeritoError(format!("serialize: {e:?}")))
    }

    pub fn verifier_config(&self) -> &VerifierConfig {
        &self.vcfg16
    }
}

/// Standalone zero-trust `penumbra-2` transaction verifier (ZERO access to `ProverConfig` or witness!).
pub fn verify_tx_independent(
    tx: &PqTransaction,
    valid_anchors: &HashSet<Hash32>,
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
    valid_anchors: &HashSet<Hash32>,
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

    if tx.ligerito_hvzk_proof.len() > MAX_LIGERITO_PROOF_BYTES {
        return Err(PqPoolError::ProofTooLarge {
            got: tx.ligerito_hvzk_proof.len(),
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

    // Deserialize Ligerito HVZK proof and verify COMMIT-THEN-SUMCHECK-THEN-OPEN binding:
    //   1. Absorb `proof.initial_ligero_cm.root` (`cm0_root`) into Fiat-Shamir.
    //   2. Independently verify `tx.r1cs_zerocheck` bound to `(effect_hash, cm0_root)` and recover `r`.
    //   3. Verify Ligerito PCS `LinearClaim` openings for ALL public words AND `(Ã(r), B̃(r), C̃(r))`!
    let proof: FinalizedLigeritoProof<BinaryElem32, BinaryElem128> =
        postcard::from_bytes(&tx.ligerito_hvzk_proof)
            .map_err(|_| PqPoolError::LigeritoError("proof deserialize failed".into()))?;
    let vcfg = tx.body.profile.verifier_config_16();
    let layout = ZkLayout::for_config(&vcfg, TX16_PUBLIC_ROWS)
        .map_err(|e| PqPoolError::LigeritoError(format!("layout: {e:?}")))?;
    let pub_words = build_tx_public_words(
        &tx.body,
        &effect_hash,
        tx.r1cs_zerocheck.num_constraints,
        tx.r1cs_zerocheck.num_vars,
    );
    let mut r1cs_err: Option<PqPoolError> = None;
    let mut vfs = FiatShamir::new_blake3();
    vfs.absorb_bytes(b"penumbra2-tx-hvzk-v2-bound", &effect_hash);
    let ligerito_ok = verify_with_post_commit_linear_claims(&vcfg, &proof, vfs, |_tr, cm0_root| {
        match tx
            .r1cs_zerocheck
            .verify_bound_and_challenges(&tx.body, &effect_hash, cm0_root)
        {
            Ok(r_challenges) => build_tx_bound_linear_claims(
                &layout,
                &pub_words,
                &r_challenges,
                &tx.r1cs_zerocheck,
            ),
            Err(e) => {
                r1cs_err = Some(e);
                None
            }
        }
    })
    .map_err(|e| PqPoolError::LigeritoError(format!("{e:?}")))?;
    if let Some(e) = r1cs_err {
        return Err(e);
    }
    if !ligerito_ok {
        return Err(PqPoolError::LigeritoError("verification returned false".into()));
    }

    Ok(TxVerifyMetrics {
        verify_ms: t0.elapsed_ms(),
        ligerito_ok: true,
        r1cs_ok: true,
        wots_ok: true,
        balance_ok: true,
    })
}

#[cfg(test)]
mod hvzk_tests {
    use super::*;
    use crate::keys::{asset_id_from_denom, PqNote, PqSpendKey};
    use crate::tree::PqStateTree;

    #[test]
    fn test_hvzk_simulator_zero_knowledge_and_unlinkability_classical_and_qrom128() {
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0x77u8; 32]);
        let bob = PqSpendKey::from_seed([0x88u8; 32]);

        let mut tree = PqStateTree::new();
        let spend_note = PqNote::new(um, 50_000_000, alice.address(0), [0x11u8; 32]);
        let pos = tree.try_insert(spend_note.commitment()).unwrap();

        let plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![SpendPlan {
                note: spend_note,
                position: pos,
            }],
            outputs: vec![
                PqNote::new(um, 30_000_000, bob.address(0), [0x22u8; 32]),
                PqNote::new(um, 20_000_000, alice.address(1), [0x33u8; 32]),
            ],
            swaps: vec![],
            external_flows: vec![],
        };

        for profile in [SecurityProfile::Classical100, SecurityProfile::Qrom128] {
            let prover = PqTxProver::with_profile(profile);

            // 1. Two independent real proofs of the exact same tx MUST produce distinct blinded
            //    Ligerito HVZK transcripts (zero witness linkability!) and both verify cleanly.
            let (tx_real_1, m1) = prover.prove_tx(&plan, &tree, &alice).unwrap();
            let (tx_real_2, m2) = prover.prove_tx(&plan, &tree, &alice).unwrap();
            assert_ne!(
                tx_real_1.ligerito_hvzk_proof, tx_real_2.ligerito_hvzk_proof,
                "HVZK blinding must randomize proof transcripts for identical witness"
            );

            let mut anchors = HashSet::new();
            anchors.insert(tree.root());
            let v1 = verify_tx_independent_with_min_profile(&tx_real_1, &anchors, profile, |_| false)
                .expect("real proof 1 verifies");
            let v2 = verify_tx_independent_with_min_profile(&tx_real_2, &anchors, profile, |_| false)
                .expect("real proof 2 verifies");
            assert!(v1.ligerito_ok && v2.ligerito_ok);

            // 2. Honest-Verifier Zero-Knowledge (HVZK) Simulator check:
            //    Run `simulate_zk_with_evaluations` with ZERO private witness and verify that the
            //    verifier accepts the simulated proof identically to the real proof!
            let effect_hash = tx_real_1.body.effect_hash();
            let pub_words = build_tx_public_words(
                &tx_real_1.body,
                &effect_hash,
                tx_real_1.r1cs_zerocheck.num_constraints,
                tx_real_1.r1cs_zerocheck.num_vars,
            );
            let claims: Vec<EvalClaim<BinaryElem32>> = pub_words
                .iter()
                .enumerate()
                .map(|(slot, &value)| EvalClaim {
                    index: prover.layout16.public_index(slot),
                    value,
                })
                .collect();
            let mut sfs = FiatShamir::new_blake3();
            sfs.absorb_bytes(b"penumbra2-tx-hvzk-v2-bound", &effect_hash);
            let mut rng = rand::thread_rng();
            let sim_proof = simulate_zk_with_evaluations(
                &prover.cfg16,
                &prover.layout16,
                &pub_words,
                &claims,
                sfs,
                &mut rng,
            )
            .expect("HVZK simulator succeeds without secret witness");

            let vcfg = profile.verifier_config_16();
            let mut vfs = FiatShamir::new_blake3();
            vfs.absorb_bytes(b"penumbra2-tx-hvzk-v2-bound", &effect_hash);
            let sim_ok = verify_zk_with_evaluations(&vcfg, &prover.layout16, &sim_proof, &claims, vfs)
                .expect("verifier executes cleanly on simulated proof");
            assert!(
                sim_ok,
                "HVZK simulator proof MUST verify identically under {profile:?}"
            );

            // 3. Gate 1 Soundness checks:
            //    (a) Forged R1CS final_eval_a/b/c (even if sumcheck equation were re-forged) MUST fail!
            let mut forged_eval = tx_real_1.clone();
            forged_eval.r1cs_zerocheck.final_eval_a ^= 1;
            assert!(
                verify_tx_independent_with_min_profile(&forged_eval, &anchors, profile, |_| false).is_err(),
                "1-bit tampered R1CS final_eval_a MUST be rejected"
            );

            //    (b) Same-epoch retry MUST produce a fresh WOTS+C public key (zero key reuse!)
            assert_ne!(
                tx_real_1.spend_auths[0].pk, tx_real_2.spend_auths[0].pk,
                "same-epoch tx retry must derive a fresh one-time WOTS+C keypair via auth_nonce"
            );

            //    (c) Diversified addresses MUST be unlinkable (distinct diversifier AND spend_tag)
            //        and Bech32m checksum (`penumbra21...`) MUST catch 1-char typos!
            let addr0 = alice.address(0);
            let addr1 = alice.address(1);
            assert_ne!(addr0.diversifier, addr1.diversifier);
            assert_ne!(addr0.spend_tag, addr1.spend_tag, "diversified addresses must not share spend_tag");
            assert!(alice.owns_address(&addr0) && alice.owns_address(&addr1));
            assert!(!bob.owns_address(&addr0));
            let b32 = addr0.to_bech32m_string();
            assert!(b32.starts_with("penumbra21"), "expected penumbra21 Bech32m, got {b32}");
            assert_eq!(crate::keys::PqAddress::from_penumbra2_string(&b32), Some(addr0));
            let mut typo = b32.clone().into_bytes();
            let last = typo.len() - 1;
            typo[last] = if typo[last] == b'q' { b'p' } else { b'q' };
            assert_eq!(
                crate::keys::PqAddress::from_penumbra2_string(&String::from_utf8(typo).unwrap()),
                None,
                "Bech32m checksum must reject 1-char typo"
            );

            eprintln!(
                "[GATE-1 {profile:?}] real1={:.1}ms ({}B) real2={:.1}ms bound-R1CS+diversified+WOTS-nonce=VERIFIED",
                m1.prove_ms, m1.proof_bytes, m2.prove_ms
            );
        }
    }
}
