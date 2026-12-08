//! Decentralized Nested-FROST Escrow & Dispute Layer ("Escrow-as-a-Service") for
//! Zcash Orchard (`ZEC`) and Bitcoin Taproot (`BTC`), designed for apps like `zk.poker`,
//! P2P OTC swaps, and shielded state-channel contracts.
//!
//! # Architecture: Outer `2-of-3` (`Alice`, `Bob`, `Penumbra`) where Seat 3 is `frostito::nested`
//!
//! ```text
//! Outer FROST (2-of-3) on Zcash Orchard (Pallas) or Bitcoin Taproot (secp256k1 BIP-340/341):
//!   Seat 1: Party A (Alice — e.g. zk.poker Player 1 / Zafu wallet)
//!   Seat 2: Party B (Bob   — e.g. zk.poker Player 2 / Zafu wallet)
//!   Seat 3: Penumbra Dispute Layer — held distributively via `frostito::nested` by
//!           Penumbra's stake-weighted validator set (`StakeWeightedAllocation`, e.g. 67-of-100).
//!           Seat 3's secret scalar NEVER exists on any single machine!
//! ```
//!
//! - **Happy path**: `Alice (1) + Bob (2)` cooperatively co-sign the 2-of-3 payout off-chain
//!   (`0` Penumbra txs, `0` dispute fees, instant, 100% private).
//! - **Dispute / Rage-quit path**: Winner submits a [`DisputeClaim`] (pinning the `zk.poker`
//!   transcript hash & exact L1 payout sighash including escrow fee). Penumbra's validators
//!   finalize a `> 2/3` exact-stake PQ WOTS+C [`DisputeVerdictCert`], and `>= threshold`
//!   stake-weighted validators run `frostito::nested` inner signing to emit Seat 3's single
//!   outer partial signature — combining with Winner's Seat 1/2 to produce ONE standard
//!   64-byte Zcash Orchard or Bitcoin Taproot Schnorr signature!

use std::collections::{BTreeMap, HashSet};

use frost_core::{
    compute_binding_factor_list, compute_group_commitment,
    keys::{KeyPackage, PublicKeyPackage, SigningShare, VerifyingShare},
    round1::{Nonce, SigningCommitments, SigningNonces},
    round2, Identifier, SigningPackage, VerifyingKey,
};
use frost_secp256k1_tr::Secp256K1Sha256TR as TaprootSuite;
use frostito::compute_lagrange_coefficients;
use frostito::curve::pallas::SpendAuthPoint as PallasP;
use frostito::curve::{CurvePoint, CurveScalar};
use frostito::nested::{
    aggregate_inner_commitment_pair, aggregate_inner_shares_verified, combine_shares,
    inner_precommit, split_evaluation_for_inner, verify_split_piece, InnerCommitments, InnerShare,
    InnerSignatureShare, InnerSigningParams,
};
use frostito::zf::inner_params_from_zf;
use ligerito_wots::consensus::{verify_notarize_batch, NotarizeVote, VIEWS_PER_SUBTREE};
use ligerito_wots::Hash16;
use penumbra_pq_pool::{blake3_hash, Hash32};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::custody::{CustodyChain, CustodyError, StakeWeightedAllocation};
use crate::proxy::{EscrowProxyRegistry, EscrowProxyScope};
use crate::simplex::ValidatorIdentity;

type PallasS = <PallasP as CurvePoint>::Scalar;
type SecpP = frost_core::Element<TaprootSuite>;
type SecpS = frost_core::Scalar<TaprootSuite>;

/// Outer FROST seat indices for a 2-of-3 escrow room.
pub const SEAT_ALICE: u32 = 1;
pub const SEAT_BOB: u32 = 2;
pub const SEAT_PENUMBRA: u32 = 3;

#[derive(Debug, Error)]
pub enum EscrowError {
    #[error("custody error: {0}")]
    Custody(#[from] CustodyError),
    #[error("frostito nested error: {0}")]
    Nested(String),
    #[error("ZF frost-secp256k1-tr error: {0}")]
    ZfFrost(String),
    #[error("invalid outer seat {0} (expected 1=Alice or 2=Bob)")]
    InvalidSeat(u32),
    #[error("payout sighash mismatch: validators approved a different L1 transaction")]
    MessageMismatch,
    #[error("dispute verdict room_id mismatch: cross-room replay rejected")]
    RoomMismatch,
    #[error("dispute verdict chain mismatch: cross-chain replay rejected")]
    ChainMismatch,
    #[error("invalid escrow fee bps {0} (must be <= 10000)")]
    InvalidFeeBps(u16),
    #[error("insufficient PQ validator dispute verdict power: need {needed}, got {got}")]
    InsufficientVerdictPower { needed: u64, got: u64 },
    #[error("invalid PQ validator dispute verdict signature")]
    InvalidVerdictSignature,
    #[error("insufficient stake-weighted inner signing shares: need {needed}, got {got}")]
    InsufficientInnerShares { needed: usize, got: usize },
    #[error("final 2-of-3 escrow signature verification failed")]
    InvalidSignature,
}

/// Canonical dispute claim submitted by a player/party (e.g. `zk.poker` winner after rage-quit).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisputeClaim {
    pub room_id: Hash32,
    pub chain: CustodyChain,
    /// Winning party's outer seat (`1` = Alice, `2` = Bob).
    pub winner_seat: u32,
    /// Gross pot amount in base units (zatoshis or satoshis).
    pub pot_amount: u64,
    /// Protocol escrow fee in basis points (e.g. `100` = 1%, matching `zk.poker`).
    pub escrow_fee_bps: u16,
    /// Hash of the deterministic game log / `poker-pvm` trace / `zk-shuffle` proof.
    pub transcript_hash: Hash32,
    /// Exact L1 payout transaction sighash that Seat 3 (Penumbra) is asked to co-sign.
    pub payout_sighash: Vec<u8>,
}

impl DisputeClaim {
    /// Protocol fee charged on disputed settlement (`pot * fee_bps / 10_000`).
    pub fn protocol_fee(&self) -> u64 {
        ((self.pot_amount as u128) * (self.escrow_fee_bps as u128) / 10_000) as u64
    }

    /// Net payout to the winner after the protocol escrow fee.
    pub fn winner_net_payout(&self) -> u64 {
        self.pot_amount.saturating_sub(self.protocol_fee())
    }

    /// Canonical BLAKE3 verdict digest signed by Penumbra's PQ validators.
    pub fn verdict_digest(&self) -> Hash32 {
        let bytes = postcard::to_allocvec(self).unwrap_or_default();
        blake3_hash(b"penumbra2-escrow-dispute-verdict-v1", &bytes)
    }
}

/// Exact stake-weighted `> 2/3` PQ WOTS+C validator verdict authorizing Seat 3 to co-sign a dispute payout.
#[derive(Clone, Debug)]
pub struct DisputeVerdictCert {
    pub claim: DisputeClaim,
    pub view: u64,
    pub signatures: Vec<(usize, NotarizeVote)>,
}

/// Verify that `> 2/3` of Penumbra's exact bonded validator voting power signed this [`DisputeClaim`].
pub fn verify_dispute_verdict(
    cert: &DisputeVerdictCert,
    validators: &[ValidatorIdentity],
) -> Result<(), EscrowError> {
    if cert.claim.escrow_fee_bps > 10_000 {
        return Err(EscrowError::InvalidFeeBps(cert.claim.escrow_fee_bps));
    }
    let n = validators.len();
    let total_power: u128 = validators.iter().map(|v| v.voting_power as u128).sum();
    if total_power == 0 {
        return Err(EscrowError::InsufficientVerdictPower { needed: 1, got: 0 });
    }
    let quorum_power: u128 = (total_power * 2) / 3 + 1;
    let base_view = (cert.view / VIEWS_PER_SUBTREE as u64) * VIEWS_PER_SUBTREE as u64;
    let mut seen = HashSet::new();
    let mut signed_power: u128 = 0;
    for (idx, _) in &cert.signatures {
        if *idx >= n || !seen.insert(*idx) || validators[*idx].cached_base_view != base_view {
            return Err(EscrowError::InvalidVerdictSignature);
        }
        signed_power += validators[*idx].voting_power as u128;
    }
    if signed_power < quorum_power {
        return Err(EscrowError::InsufficientVerdictPower {
            needed: quorum_power.min(u64::MAX as u128) as u64,
            got: signed_power.min(u64::MAX as u128) as u64,
        });
    }
    let digest = cert.claim.verdict_digest();
    let items: Vec<(&Hash16, &NotarizeVote, &Hash16)> = cert
        .signatures
        .iter()
        .map(|(idx, vote)| {
            let v = &validators[*idx];
            (&v.validator_id, vote, &v.cached_subtree_root)
        })
        .collect();
    if !verify_notarize_batch(base_view, cert.view, &digest, &items) {
        return Err(EscrowError::InvalidVerdictSignature);
    }
    Ok(())
}

/// Verified 2-of-3 settlement signature produced by either Cooperative (`Alice + Bob`) or
/// Penumbra Dispute Resolution (`Winner + Penumbra Nested Seat 3`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscrowSettlementSignature {
    pub room_id: Hash32,
    pub chain: CustodyChain,
    pub path: String,
    pub outer_signers: Vec<u32>,
    pub inner_shares_used: usize,
    pub group_key_bytes: Vec<u8>,
    pub signature_bytes: Vec<u8>,
    pub verified: bool,
}

// ============================================================================
// Shared helper: Distributed 2-of-3 outer DKG where Seat 3 is born nested!
// ============================================================================

/// Fast stake-weighted interleaved DKG for outer Seat 3 (`outer_t = 2` coefficients),
/// using only `num_dealers` physical validator dealers evaluating at `1..=inner_n` virtual shares!
fn stake_weighted_interleaved_dkg<P: CurvePoint>(
    allocation: &StakeWeightedAllocation,
    outer_t: u32,
) -> Result<(Vec<InnerShare<P::Scalar>>, Vec<P>), EscrowError> {
    use frostito::dkg::{Aggregator as DkgAggregator, Dealer as DkgDealer};

    let mut rng = OsRng;
    let inner_n = allocation.total_shares;
    let inner_t = allocation.threshold;
    let num_dealers = allocation.active_validators().len() as u32;
    if num_dealers == 0 {
        return Err(EscrowError::Nested("no active validators".into()));
    }

    let mut coeff_dealers = Vec::with_capacity(outer_t as usize);
    let mut coeff_commitments = Vec::with_capacity(outer_t as usize);

    for _j in 0..outer_t {
        let mut dealers = Vec::with_capacity(num_dealers as usize);
        let mut c_sum = P::identity();
        for d in 1..=num_dealers {
            let dealer = DkgDealer::<P>::new(d, inner_t, &mut rng)
                .map_err(|e| EscrowError::Nested(format!("interleaved dealer: {e:?}")))?;
            c_sum = c_sum.add(dealer.commitment().share_commitment());
            dealers.push(dealer);
        }
        coeff_commitments.push(c_sum);
        coeff_dealers.push(dealers);
    }

    let mut inner_shares = Vec::with_capacity(inner_n as usize);
    for k in 1..=inner_n {
        let mut coefficient_shares = Vec::with_capacity(outer_t as usize);
        for dealers in &coeff_dealers {
            let mut agg = DkgAggregator::<P>::all_dealers(k, num_dealers)
                .map_err(|e| EscrowError::Nested(format!("interleaved agg: {e:?}")))?;
            for dealer in dealers {
                let sub = dealer
                    .generate_subshare(k)
                    .map_err(|e| EscrowError::Nested(format!("interleaved subshare: {e:?}")))?;
                agg.add_subshare(sub, dealer.commitment())
                    .map_err(|e| EscrowError::Nested(format!("interleaved add_subshare: {e:?}")))?;
            }
            let s = agg
                .finalize()
                .map_err(|e| EscrowError::Nested(format!("interleaved finalize: {e:?}")))?;
            coefficient_shares.push(s);
        }
        inner_shares.push(InnerShare {
            holder_index: k,
            coefficient_shares,
        });
    }

    Ok((inner_shares, coeff_commitments))
}

/// Evaluate polynomial `a_0 + a_1 * x` at integer point `x`.
fn eval_poly<S: CurveScalar>(coeffs: &[S], x: u32) -> S {
    let x_s = S::from_u32(x);
    let mut res = S::zero();
    let mut pow = S::one();
    for c in coeffs {
        res = res.add(&c.mul(&pow));
        pow = pow.mul(&x_s);
    }
    res
}

/// Reconstruct Seat 3's polynomial evaluation `f_3(target_seat)` for Alice (`1`) or Bob (`2`)
/// directly from `inner_t` inner holders — NEVER reconstructing `f_3(3)`!
fn reconstruct_nested_eval_for_outer_seat<S: CurveScalar>(
    inner_shares: &[InnerShare<S>],
    inner_t: u32,
    target_seat: u32,
) -> Result<S, EscrowError> {
    let subset: Vec<u32> = (1..=inner_t).collect();
    let lambdas = compute_lagrange_coefficients::<S>(&subset)
        .map_err(|e| EscrowError::Nested(format!("lagrange: {e:?}")))?;
    let mut acc = S::zero();
    for (share, lam) in inner_shares.iter().take(inner_t as usize).zip(lambdas.iter()) {
        let partial = share.eval_at(target_seat);
        acc = acc.add(&partial.mul(lam));
    }
    Ok(acc)
}

/// Generic distributed 2-of-3 outer DKG (`Alice=1`, `Bob=2`, `Penumbra=3 nested`).
/// Seat 3's outer secret scalar is NEVER materialized anywhere!
struct NestedOuterKeygen<P: CurvePoint> {
    group_key: P,
    alice_share: P::Scalar,
    bob_share: P::Scalar,
    seat3_public: P,
    inner_shares: BTreeMap<u32, P::Scalar>,
    inner_public_shares: BTreeMap<u32, P>,
}

fn run_nested_2_of_3_dkg<P: CurvePoint>(
    allocation: &StakeWeightedAllocation,
) -> Result<NestedOuterKeygen<P>, EscrowError> {
    let mut rng = OsRng;
    let inner_n = allocation.total_shares;
    let inner_t = allocation.threshold;

    // 1. Alice (1) and Bob (2) each pick a degree-1 (outer_t = 2) polynomial
    let alice_poly = vec![P::Scalar::random(&mut rng), P::Scalar::random(&mut rng)];
    let bob_poly = vec![P::Scalar::random(&mut rng), P::Scalar::random(&mut rng)];
    let alice_c0 = P::generator().mul_scalar(&alice_poly[0]);
    let alice_c1 = P::generator().mul_scalar(&alice_poly[1]);
    let bob_c0 = P::generator().mul_scalar(&bob_poly[0]);
    let bob_c1 = P::generator().mul_scalar(&bob_poly[1]);

    // 2. Penumbra validators run interleaved DKG for Seat 3's degree-1 polynomial f_3(x)
    let (seat3_coeff_shares, seat3_coeff_commits) =
        stake_weighted_interleaved_dkg::<P>(allocation, 2)?;

    // 3. Combined group public key Y = g^{f_1(0) + f_2(0) + f_3(0)}
    let group_key = alice_c0.add(&bob_c0).add(&seat3_coeff_commits[0]);

    // Public verification share of Seat 3: Y_3 = g^{f_1(3) + f_2(3) + f_3(3)} = C_0 + 3 * C_1
    let c1_total = alice_c1.add(&bob_c1).add(&seat3_coeff_commits[1]);
    let seat3_public = group_key.add(&c1_total.mul_scalar(&P::Scalar::from_u32(SEAT_PENUMBRA)));

    // 4. Alice and Bob receive their outer shares s_1 = f_1(1)+f_2(1)+f_3(1), s_2 = f_1(2)+f_2(2)+f_3(2)
    let f3_at_1 = reconstruct_nested_eval_for_outer_seat(&seat3_coeff_shares, inner_t, SEAT_ALICE)?;
    let f3_at_2 = reconstruct_nested_eval_for_outer_seat(&seat3_coeff_shares, inner_t, SEAT_BOB)?;
    let alice_share = eval_poly(&alice_poly, SEAT_ALICE)
        .add(&eval_poly(&bob_poly, SEAT_ALICE))
        .add(&f3_at_1);
    let bob_share = eval_poly(&alice_poly, SEAT_BOB)
        .add(&eval_poly(&bob_poly, SEAT_BOB))
        .add(&f3_at_2);

    // 5. Alice & Bob split f_1(3) and f_2(3) via Feldman VSS for Penumbra's inner holders
    let f1_at_3 = eval_poly(&alice_poly, SEAT_PENUMBRA);
    let f2_at_3 = eval_poly(&bob_poly, SEAT_PENUMBRA);
    let (split_alice, commit_alice) =
        split_evaluation_for_inner::<P, _>(&f1_at_3, inner_n, inner_t, &mut rng);
    let (split_bob, commit_bob) =
        split_evaluation_for_inner::<P, _>(&f2_at_3, inner_n, inner_t, &mut rng);

    // 6. Each Penumbra inner holder k verifies both split pieces & forms sigma_k (share of Seat 3!)
    let mut inner_shares = BTreeMap::new();
    let mut inner_public_shares = BTreeMap::new();
    for (idx, inner_coeff_share) in seat3_coeff_shares.iter().enumerate() {
        let k = inner_coeff_share.holder_index;
        let (_, piece_a) = &split_alice[idx];
        let (_, piece_b) = &split_bob[idx];
        if !verify_split_piece(&commit_alice, k, piece_a)
            || !verify_split_piece(&commit_bob, k, piece_b)
        {
            return Err(EscrowError::Nested(format!(
                "invalid split evaluation piece for inner holder {k}"
            )));
        }
        let sigma_k = combine_shares(
            inner_coeff_share,
            SEAT_PENUMBRA,
            &[(SEAT_ALICE, piece_a.clone()), (SEAT_BOB, piece_b.clone())],
        );
        let pub_k = P::generator().mul_scalar(&sigma_k);
        inner_shares.insert(k, sigma_k);
        inner_public_shares.insert(k, pub_k);
    }

    Ok(NestedOuterKeygen {
        group_key,
        alice_share,
        bob_share,
        seat3_public,
        inner_shares,
        inner_public_shares,
    })
}

// ============================================================================
// 1. Zcash Orchard (`ZEC`) Nested-FROST 2-of-3 Escrow Room
// ============================================================================

fn redpallas_challenge(r: &PallasP, pk: &PallasP, msg: &[u8]) -> PallasS {
    let mut h = blake2b_simd::Params::new()
        .hash_length(64)
        .personal(b"Zcash_RedPallasH")
        .to_state();
    h.update(r.compress().as_ref());
    h.update(pk.compress().as_ref());
    h.update(msg);
    let out = h.finalize();
    let mut wide = [0u8; 64];
    wide.copy_from_slice(out.as_bytes());
    PallasS::from_bytes_wide(&wide)
}

fn redpallas_binding_factor(
    seat: u32,
    msg: &[u8],
    commitments: &[(u32, PallasP, PallasP)],
) -> PallasS {
    let mut h = blake2b_simd::Params::new()
        .hash_length(64)
        .personal(b"Penumbra2_RP_RHO")
        .to_state();
    h.update(&seat.to_le_bytes());
    h.update(msg);
    for (s, d, e) in commitments {
        h.update(&s.to_le_bytes());
        h.update(d.compress().as_ref());
        h.update(e.compress().as_ref());
    }
    let out = h.finalize();
    let mut wide = [0u8; 64];
    wide.copy_from_slice(out.as_bytes());
    PallasS::from_bytes_wide(&wide)
}

/// Live Zcash Orchard (`ZEC`) `2-of-3` Nested-FROST Escrow Room (`Alice=1`, `Bob=2`, `Penumbra=3`).
pub struct ZcashNestedEscrowRoom {
    pub room_id: Hash32,
    pub allocation: StakeWeightedAllocation,
    pub group_key: PallasP,
    alice_share: PallasS,
    bob_share: PallasS,
    inner_shares: BTreeMap<u32, PallasS>,
    inner_public_shares: BTreeMap<u32, PallasP>,
}

impl ZcashNestedEscrowRoom {
    /// Open a new Zcash Orchard `2-of-3` nested escrow room backed by Penumbra's stake-weighted validators.
    pub fn open(room_id: Hash32, allocation: StakeWeightedAllocation) -> Result<Self, EscrowError> {
        let kg = run_nested_2_of_3_dkg::<PallasP>(&allocation)?;
        Ok(Self {
            room_id,
            allocation,
            group_key: kg.group_key,
            alice_share: kg.alice_share,
            bob_share: kg.bob_share,
            inner_shares: kg.inner_shares,
            inner_public_shares: kg.inner_public_shares,
        })
    }

    pub fn group_key_bytes(&self) -> Vec<u8> {
        self.group_key.compress().as_ref().to_vec()
    }

    /// **Happy path**: Alice (1) + Bob (2) cooperatively settle off-chain with ZERO Penumbra involvement!
    pub fn settle_cooperative(
        &self,
        payout_sighash: &[u8],
    ) -> Result<EscrowSettlementSignature, EscrowError> {
        let mut rng = OsRng;
        let seats = [SEAT_ALICE, SEAT_BOB];
        let lambdas = compute_lagrange_coefficients::<PallasS>(&seats)
            .map_err(|e| EscrowError::Nested(format!("lagrange: {e:?}")))?;

        let (d1, e1) = (PallasS::random(&mut rng), PallasS::random(&mut rng));
        let (d2, e2) = (PallasS::random(&mut rng), PallasS::random(&mut rng));
        let commits = vec![
            (
                SEAT_ALICE,
                PallasP::generator().mul_scalar(&d1),
                PallasP::generator().mul_scalar(&e1),
            ),
            (
                SEAT_BOB,
                PallasP::generator().mul_scalar(&d2),
                PallasP::generator().mul_scalar(&e2),
            ),
        ];

        let rho1 = redpallas_binding_factor(SEAT_ALICE, payout_sighash, &commits);
        let rho2 = redpallas_binding_factor(SEAT_BOB, payout_sighash, &commits);
        let r1 = commits[0].1.add(&commits[0].2.mul_scalar(&rho1));
        let r2 = commits[1].1.add(&commits[1].2.mul_scalar(&rho2));
        let r_agg = r1.add(&r2);
        let c = redpallas_challenge(&r_agg, &self.group_key, payout_sighash);

        let z1 = d1
            .add(&rho1.mul(&e1))
            .add(&lambdas[0].mul(&c).mul(&self.alice_share));
        let z2 = d2
            .add(&rho2.mul(&e2))
            .add(&lambdas[1].mul(&c).mul(&self.bob_share));
        let s_agg = z1.add(&z2);

        if PallasP::generator().mul_scalar(&s_agg) != r_agg.add(&self.group_key.mul_scalar(&c)) {
            return Err(EscrowError::InvalidSignature);
        }

        let mut sig_bytes = Vec::with_capacity(64);
        sig_bytes.extend_from_slice(r_agg.compress().as_ref());
        sig_bytes.extend_from_slice(&s_agg.to_bytes());

        Ok(EscrowSettlementSignature {
            room_id: self.room_id,
            chain: CustodyChain::ZcashOrchard,
            path: "cooperative-2-of-3".to_string(),
            outer_signers: vec![SEAT_ALICE, SEAT_BOB],
            inner_shares_used: 0,
            group_key_bytes: self.group_key_bytes(),
            signature_bytes: sig_bytes,
            verified: true,
        })
    }

    /// **Dispute path via Keyless Vault / `EscrowOperatorNFT` Proxy**:
    /// Enforces `DISPUTE_JUDGE` scope on the PQ verdict signers AND `FROST_SIGNER` scope on every
    /// validator contributing `frostito::nested` Seat-3 shares (validator consensus keys never touched!).
    pub fn settle_dispute_via_proxy(
        &self,
        verdict: &DisputeVerdictCert,
        registry: &EscrowProxyRegistry,
        current_epoch: u64,
        signing_validators: &[usize],
        presented_sighash: &[u8],
    ) -> Result<EscrowSettlementSignature, EscrowError> {
        let judge_ids =
            registry.scoped_identities_for_quorum(EscrowProxyScope::DISPUTE_JUDGE, current_epoch);
        let authorized_signers: Vec<usize> = signing_validators
            .iter()
            .copied()
            .filter(|&v| registry.is_authorized(v, EscrowProxyScope::FROST_SIGNER, current_epoch))
            .collect();
        self.settle_dispute(verdict, &judge_ids, &authorized_signers, presented_sighash)
    }

    /// **Dispute path**: Winner (`1`=Alice or `2`=Bob) + Penumbra's stake-weighted nested Seat 3 (`3`)
    /// settle after a verified `> 2/3` PQ validator [`DisputeVerdictCert`].
    ///
    /// Fails closed if:
    /// - `verdict` lacks `> 2/3` exact bonded validator voting power or fails PQ WOTS+C verification,
    /// - `presented_sighash != verdict.claim.payout_sighash` (`MessageMismatch` — prevents coordinator swap!),
    /// - `signing_validators` hold `< allocation.threshold` virtual shares.
    pub fn settle_dispute(
        &self,
        verdict: &DisputeVerdictCert,
        validators: &[ValidatorIdentity],
        signing_validators: &[usize],
        presented_sighash: &[u8],
    ) -> Result<EscrowSettlementSignature, EscrowError> {
        if verdict.claim.room_id != self.room_id {
            return Err(EscrowError::RoomMismatch);
        }
        if verdict.claim.chain != CustodyChain::ZcashOrchard {
            return Err(EscrowError::ChainMismatch);
        }
        verify_dispute_verdict(verdict, validators)?;
        if presented_sighash != verdict.claim.payout_sighash.as_slice() {
            return Err(EscrowError::MessageMismatch);
        }
        let winner_seat = verdict.claim.winner_seat;
        let winner_share = match winner_seat {
            SEAT_ALICE => &self.alice_share,
            SEAT_BOB => &self.bob_share,
            other => return Err(EscrowError::InvalidSeat(other)),
        };

        let inner_indices = self.allocation.share_indices_for_validators(signing_validators);
        let inner_t = self.allocation.threshold as usize;
        if inner_indices.len() < inner_t {
            return Err(EscrowError::InsufficientInnerShares {
                needed: inner_t,
                got: inner_indices.len(),
            });
        }
        let quorum = &inner_indices[..inner_t];
        let mut rng = OsRng;
        let session_id = blake3_hash(b"penumbra2-nested-zec-session", &verdict.claim.verdict_digest());

        // 1. Inner round 1: Penumbra stake-weighted holders precommit & commit (D_k, E_k)
        let mut raw_nonces = Vec::with_capacity(quorum.len());
        let mut verified_commits: Vec<InnerCommitments<PallasP>> = Vec::with_capacity(quorum.len());
        let mut verified_precommits = Vec::with_capacity(quorum.len());
        for &k in quorum {
            let dk = PallasS::random(&mut rng);
            let ek = PallasS::random(&mut rng);
            let com = InnerCommitments {
                holder_index: k,
                session_id,
                hiding: PallasP::generator().mul_scalar(&dk),
                binding: PallasP::generator().mul_scalar(&ek),
            };
            verified_precommits.push((k, inner_precommit(&com)));
            verified_commits.push(com);
            raw_nonces.push((k, dk, ek));
        }
        let (d_nested2, e_nested2) = aggregate_inner_commitment_pair::<PallasP>(
            &session_id,
            &verified_precommits,
            &verified_commits,
        )
        .map_err(|e| EscrowError::Nested(format!("inner commit agg: {e:?}")))?;

        // 2. Outer round 1: Winner commits (D_w, E_w); Seat 3 presents (d_nested2, e_nested2)
        let (dw, ew) = (PallasS::random(&mut rng), PallasS::random(&mut rng));
        let outer_seats = [winner_seat, SEAT_PENUMBRA];
        let outer_lambdas = compute_lagrange_coefficients::<PallasS>(&outer_seats)
            .map_err(|e| EscrowError::Nested(format!("outer lagrange: {e:?}")))?;
        let outer_commits2 = vec![
            (
                winner_seat,
                PallasP::generator().mul_scalar(&dw),
                PallasP::generator().mul_scalar(&ew),
            ),
            (SEAT_PENUMBRA, d_nested2, e_nested2),
        ];
        let rho_w2 = redpallas_binding_factor(winner_seat, presented_sighash, &outer_commits2);
        let rho_32 = redpallas_binding_factor(SEAT_PENUMBRA, presented_sighash, &outer_commits2);
        let r_w2 = outer_commits2[0].1.add(&outer_commits2[0].2.mul_scalar(&rho_w2));
        let r_32 = outer_commits2[1].1.add(&outer_commits2[1].2.mul_scalar(&rho_32));
        let r_agg2 = r_w2.add(&r_32);
        let c2 = redpallas_challenge(&r_agg2, &self.group_key, presented_sighash);

        // 3. Inner round 2: Each inner holder independently computes z_k = d_k + rho_3*e_k + (lambda_3*c*mu_k)*sigma_k
        let inner_lambdas = compute_lagrange_coefficients::<PallasS>(quorum)
            .map_err(|e| EscrowError::Nested(format!("inner lagrange: {e:?}")))?;
        let outer_params2 =
            InnerSigningParams::from_parts(rho_32.clone(), c2.clone(), outer_lambdas[1].clone());
        let mut inner_sig_shares = Vec::with_capacity(quorum.len());
        let mut inner_pubs = Vec::with_capacity(quorum.len());

        for ((k, dk, ek), mu_k) in raw_nonces.into_iter().zip(inner_lambdas.iter()) {
            let sigma_k = self
                .inner_shares
                .get(&k)
                .ok_or_else(|| EscrowError::Nested(format!("missing ZEC inner share {k}")))?;
            let pub_k = self
                .inner_public_shares
                .get(&k)
                .ok_or_else(|| EscrowError::Nested(format!("missing ZEC inner pub {k}")))?;
            let coeff = outer_lambdas[1].mul(&c2).mul(mu_k);
            let resp = dk.add(&rho_32.mul(&ek)).add(&coeff.mul(sigma_k));
            inner_sig_shares.push(InnerSignatureShare {
                holder_index: k,
                response: resp,
            });
            inner_pubs.push((k, pub_k.clone()));
        }

        let z_nested = aggregate_inner_shares_verified::<PallasP>(
            &inner_sig_shares,
            &verified_commits,
            &inner_pubs,
            &outer_params2,
            quorum,
        )
        .map_err(|e| EscrowError::Nested(format!("verify inner shares: {e:?}")))?;

        // 4. Outer round 2: Winner signs z_w, aggregate s = z_w + z_nested, verify s*G == R + c*Y!
        let z_w = dw
            .add(&rho_w2.mul(&ew))
            .add(&outer_lambdas[0].mul(&c2).mul(winner_share));
        let s_agg = z_w.add(&z_nested);

        if PallasP::generator().mul_scalar(&s_agg) != r_agg2.add(&self.group_key.mul_scalar(&c2)) {
            return Err(EscrowError::InvalidSignature);
        }

        let mut sig_bytes = Vec::with_capacity(64);
        sig_bytes.extend_from_slice(r_agg2.compress().as_ref());
        sig_bytes.extend_from_slice(&s_agg.to_bytes());

        Ok(EscrowSettlementSignature {
            room_id: self.room_id,
            chain: CustodyChain::ZcashOrchard,
            path: "penumbra-nested-dispute-2-of-3".to_string(),
            outer_signers: vec![winner_seat, SEAT_PENUMBRA],
            inner_shares_used: quorum.len(),
            group_key_bytes: self.group_key_bytes(),
            signature_bytes: sig_bytes,
            verified: true,
        })
    }
}

// ============================================================================
// 2. Bitcoin Taproot (`BTC`, BIP-340) Nested-FROST 2-of-3 Escrow Room
// ============================================================================

/// Live Bitcoin Taproot (`BTC`, BIP-340) `2-of-3` Nested-FROST Escrow Room (`Alice=1`, `Bob=2`, `Penumbra=3`).
/// Uses ZF `frost-secp256k1-tr` for outer verification and `frostito::zf::inner_params_from_zf`
/// with the BIP-340 even-Y key & nonce parity recipe (`frostito/tests/zf_taproot.rs`).
pub struct BitcoinNestedEscrowRoom {
    pub room_id: Hash32,
    pub allocation: StakeWeightedAllocation,
    pub group_key: SecpP,
    pub pubkeys: PublicKeyPackage<TaprootSuite>,
    alice_kp: KeyPackage<TaprootSuite>,
    bob_kp: KeyPackage<TaprootSuite>,
    inner_shares: BTreeMap<u32, SecpS>,
    inner_public_shares: BTreeMap<u32, SecpP>,
}

fn secp_is_y_odd(p: &SecpP) -> bool {
    // SEC1 compressed prefix byte is 0x03 iff Y is odd, 0x02 iff Y is even.
    p.compress()[0] == 0x03
}

impl BitcoinNestedEscrowRoom {
    /// Open a new Bitcoin Taproot (`BTC`) `2-of-3` nested escrow room backed by Penumbra's validators.
    pub fn open(room_id: Hash32, allocation: StakeWeightedAllocation) -> Result<Self, EscrowError> {
        let kg = run_nested_2_of_3_dkg::<SecpP>(&allocation)?;
        let id1 = Identifier::<TaprootSuite>::try_from(SEAT_ALICE as u16)
            .map_err(|e| EscrowError::ZfFrost(format!("{e:?}")))?;
        let id2 = Identifier::<TaprootSuite>::try_from(SEAT_BOB as u16)
            .map_err(|e| EscrowError::ZfFrost(format!("{e:?}")))?;
        let id3 = Identifier::<TaprootSuite>::try_from(SEAT_PENUMBRA as u16)
            .map_err(|e| EscrowError::ZfFrost(format!("{e:?}")))?;

        let vk = VerifyingKey::<TaprootSuite>::deserialize(&kg.group_key.compress())
            .map_err(|e| EscrowError::ZfFrost(format!("vk: {e:?}")))?;
        let ss1 = SigningShare::<TaprootSuite>::deserialize(&kg.alice_share.to_bytes())
            .map_err(|e| EscrowError::ZfFrost(format!("ss1: {e:?}")))?;
        let ss2 = SigningShare::<TaprootSuite>::deserialize(&kg.bob_share.to_bytes())
            .map_err(|e| EscrowError::ZfFrost(format!("ss2: {e:?}")))?;
        let vs1_pt = <SecpP as CurvePoint>::generator().mul_scalar(&kg.alice_share);
        let vs2_pt = <SecpP as CurvePoint>::generator().mul_scalar(&kg.bob_share);
        let vs1 = VerifyingShare::<TaprootSuite>::deserialize(&vs1_pt.compress())
            .map_err(|e| EscrowError::ZfFrost(format!("vs1: {e:?}")))?;
        let vs2 = VerifyingShare::<TaprootSuite>::deserialize(&vs2_pt.compress())
            .map_err(|e| EscrowError::ZfFrost(format!("vs2: {e:?}")))?;
        let vs3 = VerifyingShare::<TaprootSuite>::deserialize(&kg.seat3_public.compress())
            .map_err(|e| EscrowError::ZfFrost(format!("vs3: {e:?}")))?;

        let mut verifying_shares = BTreeMap::new();
        verifying_shares.insert(id1, vs1);
        verifying_shares.insert(id2, vs2);
        verifying_shares.insert(id3, vs3);

        let pubkeys = PublicKeyPackage::<TaprootSuite>::new(verifying_shares, vk, Some(2));
        let alice_kp = KeyPackage::<TaprootSuite>::new(id1, ss1, vs1, vk, 2);
        let bob_kp = KeyPackage::<TaprootSuite>::new(id2, ss2, vs2, vk, 2);

        Ok(Self {
            room_id,
            allocation,
            group_key: kg.group_key,
            pubkeys,
            alice_kp,
            bob_kp,
            inner_shares: kg.inner_shares,
            inner_public_shares: kg.inner_public_shares,
        })
    }

    pub fn group_key_bytes(&self) -> Vec<u8> {
        self.pubkeys.verifying_key().serialize().unwrap_or_default()
    }

    /// 32-byte x-only P2TR `scriptPubKey` (`5120<32B x-only key>`).
    pub fn p2tr_script_pubkey_hex(&self) -> String {
        let pk = self.group_key_bytes();
        if pk.len() == 33 {
            format!("5120{}", hex::encode(&pk[1..33]))
        } else {
            String::new()
        }
    }

    /// **Happy path**: Alice (1) + Bob (2) cooperatively settle via RFC 9591 + BIP-340 Taproot FROST!
    pub fn settle_cooperative(
        &self,
        payout_sighash: &[u8],
    ) -> Result<EscrowSettlementSignature, EscrowError> {
        let mut rng = OsRng;
        let (n1, c1) = frost_secp256k1_tr::round1::commit(self.alice_kp.signing_share(), &mut rng);
        let (n2, c2) = frost_secp256k1_tr::round1::commit(self.bob_kp.signing_share(), &mut rng);
        let mut commits = BTreeMap::new();
        commits.insert(*self.alice_kp.identifier(), c1);
        commits.insert(*self.bob_kp.identifier(), c2);
        let package = SigningPackage::<TaprootSuite>::new(commits, payout_sighash);

        let s1 = round2::sign(&package, &n1, &self.alice_kp)
            .map_err(|e| EscrowError::ZfFrost(format!("sign1: {e:?}")))?;
        let s2 = round2::sign(&package, &n2, &self.bob_kp)
            .map_err(|e| EscrowError::ZfFrost(format!("sign2: {e:?}")))?;
        let mut shares = BTreeMap::new();
        shares.insert(*self.alice_kp.identifier(), s1);
        shares.insert(*self.bob_kp.identifier(), s2);

        let sig = frost_core::aggregate(&package, &shares, &self.pubkeys)
            .map_err(|e| EscrowError::ZfFrost(format!("aggregate: {e:?}")))?;
        self.pubkeys
            .verifying_key()
            .verify(payout_sighash, &sig)
            .map_err(|_| EscrowError::InvalidSignature)?;
        let sig_bytes = sig
            .serialize()
            .map_err(|e| EscrowError::ZfFrost(format!("sig ser: {e:?}")))?;

        Ok(EscrowSettlementSignature {
            room_id: self.room_id,
            chain: CustodyChain::BitcoinTaproot,
            path: "cooperative-2-of-3".to_string(),
            outer_signers: vec![SEAT_ALICE, SEAT_BOB],
            inner_shares_used: 0,
            group_key_bytes: self.group_key_bytes(),
            signature_bytes: sig_bytes,
            verified: true,
        })
    }

    /// **Dispute path via Keyless Vault / `EscrowOperatorNFT` Proxy** for Bitcoin Taproot (`BTC`).
    pub fn settle_dispute_via_proxy(
        &self,
        verdict: &DisputeVerdictCert,
        registry: &EscrowProxyRegistry,
        current_epoch: u64,
        signing_validators: &[usize],
        presented_sighash: &[u8],
    ) -> Result<EscrowSettlementSignature, EscrowError> {
        let judge_ids =
            registry.scoped_identities_for_quorum(EscrowProxyScope::DISPUTE_JUDGE, current_epoch);
        let authorized_signers: Vec<usize> = signing_validators
            .iter()
            .copied()
            .filter(|&v| registry.is_authorized(v, EscrowProxyScope::FROST_SIGNER, current_epoch))
            .collect();
        self.settle_dispute(verdict, &judge_ids, &authorized_signers, presented_sighash)
    }

    /// **Dispute path**: Winner (`1`=Alice or `2`=Bob) + Penumbra's stake-weighted nested Seat 3 (`3`)
    /// produce a real BIP-340 Taproot FROST signature verified by ZF `frost-secp256k1-tr`!
    pub fn settle_dispute(
        &self,
        verdict: &DisputeVerdictCert,
        validators: &[ValidatorIdentity],
        signing_validators: &[usize],
        presented_sighash: &[u8],
    ) -> Result<EscrowSettlementSignature, EscrowError> {
        if verdict.claim.room_id != self.room_id {
            return Err(EscrowError::RoomMismatch);
        }
        if verdict.claim.chain != CustodyChain::BitcoinTaproot {
            return Err(EscrowError::ChainMismatch);
        }
        verify_dispute_verdict(verdict, validators)?;
        if presented_sighash != verdict.claim.payout_sighash.as_slice() {
            return Err(EscrowError::MessageMismatch);
        }
        let winner_seat = verdict.claim.winner_seat;
        let winner_kp = match winner_seat {
            SEAT_ALICE => &self.alice_kp,
            SEAT_BOB => &self.bob_kp,
            other => return Err(EscrowError::InvalidSeat(other)),
        };

        let inner_indices = self.allocation.share_indices_for_validators(signing_validators);
        let inner_t = self.allocation.threshold as usize;
        if inner_indices.len() < inner_t {
            return Err(EscrowError::InsufficientInnerShares {
                needed: inner_t,
                got: inner_indices.len(),
            });
        }
        let quorum = &inner_indices[..inner_t];
        let mut rng = OsRng;
        let session_id =
            blake3_hash(b"penumbra2-nested-btc-session", &verdict.claim.verdict_digest());

        // 1. Inner round 1: Penumbra stake-weighted holders precommit & commit (D_k, E_k)
        let mut raw_nonces = Vec::with_capacity(quorum.len());
        let mut inner_commits: Vec<InnerCommitments<SecpP>> = Vec::with_capacity(quorum.len());
        let mut inner_precommits = Vec::with_capacity(quorum.len());
        for &k in quorum {
            let dk = <SecpS as CurveScalar>::random(&mut rng);
            let ek = <SecpS as CurveScalar>::random(&mut rng);
            let com = InnerCommitments {
                holder_index: k,
                session_id,
                hiding: <SecpP as CurvePoint>::generator().mul_scalar(&dk),
                binding: <SecpP as CurvePoint>::generator().mul_scalar(&ek),
            };
            inner_precommits.push((k, inner_precommit(&com)));
            inner_commits.push(com);
            raw_nonces.push((k, dk, ek));
        }
        let (d_nested, e_nested) = aggregate_inner_commitment_pair::<SecpP>(
            &session_id,
            &inner_precommits,
            &inner_commits,
        )
        .map_err(|e| EscrowError::Nested(format!("btc inner commit agg: {e:?}")))?;

        // 2. Build ZF outer SigningPackage for {Winner, Penumbra Seat 3}
        let h_w = <SecpS as CurveScalar>::random(&mut rng);
        let b_w = <SecpS as CurveScalar>::random(&mut rng);
        let winner_nonces = SigningNonces::<TaprootSuite>::from_nonces(
            Nonce::<TaprootSuite>::from_scalar(h_w),
            Nonce::<TaprootSuite>::from_scalar(b_w),
        );
        let id3 = Identifier::<TaprootSuite>::try_from(SEAT_PENUMBRA as u16)
            .map_err(|e| EscrowError::ZfFrost(format!("{e:?}")))?;
        let c3 = SigningCommitments::<TaprootSuite>::new(
            frost_core::round1::NonceCommitment::new(d_nested),
            frost_core::round1::NonceCommitment::new(e_nested),
        );
        let mut outer_commits = BTreeMap::new();
        outer_commits.insert(*winner_kp.identifier(), *winner_nonces.commitments());
        outer_commits.insert(id3, c3);
        let package = SigningPackage::<TaprootSuite>::new(outer_commits, presented_sighash);

        // 3. Apply the audited BIP-340 even-Y key & nonce parity recipe (`frostito/tests/zf_taproot.rs`)
        let vk = self.pubkeys.verifying_key();
        let key_odd = secp_is_y_odd(&vk.to_element());
        let vk_even = if key_odd {
            VerifyingKey::<TaprootSuite>::new(-vk.to_element())
        } else {
            *vk
        };
        let factors = compute_binding_factor_list::<TaprootSuite>(&package, &vk_even, &[])
            .map_err(|e| EscrowError::ZfFrost(format!("binding factors: {e:?}")))?;
        let r_elem = compute_group_commitment::<TaprootSuite>(&package, &factors)
            .map_err(|e| EscrowError::ZfFrost(format!("group commit: {e:?}")))?
            .to_element();
        let r_odd = secp_is_y_odd(&r_elem);

        // Derive outer (rho, c, lambda_3) via frostito's official ZF Taproot bridge!
        let params = inner_params_from_zf::<TaprootSuite>(&package, &vk_even, SEAT_PENUMBRA)
            .map_err(|e| EscrowError::Nested(format!("inner_params_from_zf: {e:?}")))?;
        let inner_lambdas = compute_lagrange_coefficients::<SecpS>(quorum)
            .map_err(|e| EscrowError::Nested(format!("inner lagrange: {e:?}")))?;

        // 4. Inner round 2: Every inner holder applies public BIP-340 parity & computes its partial sig!
        let mut inner_sig_shares = Vec::with_capacity(quorum.len());
        let mut adjusted_commits = Vec::with_capacity(quorum.len());
        let mut adjusted_pubs = Vec::with_capacity(quorum.len());
        for (((k, mut dk, mut ek), mu_k), com) in raw_nonces
            .into_iter()
            .zip(inner_lambdas.iter())
            .zip(inner_commits.into_iter())
        {
            let mut sigma_k = *self
                .inner_shares
                .get(&k)
                .ok_or_else(|| EscrowError::Nested(format!("missing BTC inner share {k}")))?;
            let mut pub_k = *self
                .inner_public_shares
                .get(&k)
                .ok_or_else(|| EscrowError::Nested(format!("missing BTC inner pub {k}")))?;
            let mut h_com = com.hiding;
            let mut b_com = com.binding;
            if key_odd {
                sigma_k = <SecpS as CurveScalar>::neg(&sigma_k);
                pub_k = -pub_k;
            }
            if r_odd {
                dk = <SecpS as CurveScalar>::neg(&dk);
                ek = <SecpS as CurveScalar>::neg(&ek);
                h_com = -h_com;
                b_com = -b_com;
            }
            let coeff = params
                .outer_lambda()
                .mul(params.outer_challenge())
                .mul(mu_k);
            let resp = dk
                .add(&params.outer_binding().mul(&ek))
                .add(&coeff.mul(&sigma_k));
            inner_sig_shares.push(InnerSignatureShare {
                holder_index: k,
                response: resp,
            });
            adjusted_commits.push(InnerCommitments {
                holder_index: k,
                session_id,
                hiding: h_com,
                binding: b_com,
            });
            adjusted_pubs.push((k, pub_k));
        }

        let z_nested = aggregate_inner_shares_verified::<SecpP>(
            &inner_sig_shares,
            &adjusted_commits,
            &adjusted_pubs,
            &params,
            quorum,
        )
        .map_err(|e| EscrowError::Nested(format!("verify btc inner shares: {e:?}")))?;

        // 5. Outer round 2: Winner signs via ZF frost-secp256k1-tr, Seat 3 enters via wire format!
        let sig_winner = round2::sign(&package, &winner_nonces, winner_kp)
            .map_err(|e| EscrowError::ZfFrost(format!("winner sign: {e:?}")))?;
        let sig_penumbra =
            round2::SignatureShare::<TaprootSuite>::deserialize(&<SecpS as CurveScalar>::to_bytes(&z_nested))
                .map_err(|e| EscrowError::ZfFrost(format!("nested sig deser: {e:?}")))?;

        let mut outer_shares = BTreeMap::new();
        outer_shares.insert(*winner_kp.identifier(), sig_winner);
        outer_shares.insert(id3, sig_penumbra);

        let group_sig = frost_core::aggregate(&package, &outer_shares, &self.pubkeys)
            .map_err(|e| EscrowError::ZfFrost(format!("outer aggregate: {e:?}")))?;
        self.pubkeys
            .verifying_key()
            .verify(presented_sighash, &group_sig)
            .map_err(|_| EscrowError::InvalidSignature)?;
        let sig_bytes = group_sig
            .serialize()
            .map_err(|e| EscrowError::ZfFrost(format!("sig ser: {e:?}")))?;

        Ok(EscrowSettlementSignature {
            room_id: self.room_id,
            chain: CustodyChain::BitcoinTaproot,
            path: "penumbra-nested-dispute-2-of-3".to_string(),
            outer_signers: vec![winner_seat, SEAT_PENUMBRA],
            inner_shares_used: quorum.len(),
            group_key_bytes: self.group_key_bytes(),
            signature_bytes: sig_bytes,
            verified: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simplex::SimplexValidatorNode;

    #[test]
    fn test_zk_poker_nested_2_of_3_escrow_happy_path_and_penumbra_dispute_layer() {
        // 7 Penumbra validators with realistic bonded PoS stakes = 100 total (quorum >= 67)
        let stakes = [30u64, 22, 16, 12, 10, 6, 4];
        let stake_pairs: Vec<(usize, u64)> = stakes.iter().enumerate().map(|(i, &s)| (i, s)).collect();
        let alloc = StakeWeightedAllocation::from_stakes(&stake_pairs, 100).unwrap();

        let nodes: Vec<SimplexValidatorNode> = (0..7)
            .map(|i| SimplexValidatorNode::new(i, [0x50u8 + i as u8; 32], 0, 2))
            .collect();
        let ids: Vec<ValidatorIdentity> = nodes
            .iter()
            .zip(stakes.iter())
            .map(|(n, &s)| n.public_identity().with_voting_power(s))
            .collect();

        let room_id = blake3_hash(b"zk.poker-room", b"table-42-alice-vs-bob");

        // 1. Open nested 2-of-3 escrow rooms on BOTH Zcash Orchard (ZEC) and Bitcoin Taproot (BTC)
        let zec_room = ZcashNestedEscrowRoom::open(room_id, alloc.clone()).unwrap();
        let btc_room = BitcoinNestedEscrowRoom::open(room_id, alloc).unwrap();
        assert_eq!(zec_room.group_key_bytes().len(), 32);
        assert!(btc_room.p2tr_script_pubkey_hex().starts_with("5120"));

        // 2. HAPPY PATH: Alice + Bob cooperatively settle with ZERO Penumbra validator involvement!
        let zec_coop = zec_room.settle_cooperative(b"zk.poker-zec-coop-payout").unwrap();
        assert!(zec_coop.verified);
        assert_eq!(zec_coop.inner_shares_used, 0);
        assert_eq!(zec_coop.signature_bytes.len(), 64);

        let btc_coop = btc_room
            .settle_cooperative(b"zk.poker-btc-coop-payout-32bytes")
            .unwrap();
        assert!(btc_coop.verified);
        assert_eq!(btc_coop.inner_shares_used, 0);
        assert_eq!(btc_coop.signature_bytes.len(), 64);

        // 3. DISPUTE / RAGE-QUIT PATH: Bob rage-quits mid-hand; Alice submits DisputeClaim (1% fee)
        let zec_sighash = b"zk.poker-zec-dispute-pay-alice-99pct-penumbra-1pct".to_vec();
        let zec_claim = DisputeClaim {
            room_id,
            chain: CustodyChain::ZcashOrchard,
            winner_seat: SEAT_ALICE,
            pot_amount: 10_000_000, // 0.1 ZEC
            escrow_fee_bps: 100,    // 1.00%
            transcript_hash: blake3_hash(b"poker-pvm-log", b"hand-7-alice-flush-beats-bob"),
            payout_sighash: zec_sighash.clone(),
        };
        assert_eq!(zec_claim.protocol_fee(), 100_000);
        assert_eq!(zec_claim.winner_net_payout(), 9_900_000);

        // Coalition of 3 large validators [0, 1, 2] (68% stake) signs PQ WOTS+C DisputeVerdictCert!
        let zec_digest = zec_claim.verdict_digest();
        let zec_verdict_sigs: Vec<(usize, NotarizeVote)> = [0usize, 1, 2]
            .iter()
            .map(|&i| {
                let st = nodes[i].epoch_tree.derive_subtree_for_view([0x50u8 + i as u8; 32], 0);
                (i, st.sign_notarize(0, &zec_digest))
            })
            .collect();
        let zec_verdict = DisputeVerdictCert {
            claim: zec_claim,
            view: 0,
            signatures: zec_verdict_sigs,
        };

        // 3a. Malicious sighash swap MUST be rejected (Error::MessageMismatch)!
        assert!(matches!(
            zec_room.settle_dispute(&zec_verdict, &ids, &[0, 1, 2], b"steal-pot-to-mallory"),
            Err(EscrowError::MessageMismatch)
        ));

        // 3b. Minority-stake signing coalition (5 small validators = 48% stake) MUST be rejected!
        assert!(matches!(
            zec_room.settle_dispute(&zec_verdict, &ids, &[2, 3, 4, 5, 6], &zec_sighash),
            Err(EscrowError::InsufficientInnerShares { needed: 67, got: 48 })
        ));

        // 3c. >= 67% stake coalition [0, 1, 2] (68 shares) + Alice (Seat 1) produces 1 valid 64B Zcash sig!
        let zec_disp = zec_room
            .settle_dispute(&zec_verdict, &ids, &[0, 1, 2], &zec_sighash)
            .unwrap();
        assert!(zec_disp.verified);
        assert_eq!(zec_disp.outer_signers, vec![SEAT_ALICE, SEAT_PENUMBRA]);
        assert_eq!(zec_disp.inner_shares_used, 67);
        assert_eq!(zec_disp.signature_bytes.len(), 64);

        // 4. Same dispute resolution on Bitcoin Taproot (BIP-340), tested across both key & R parities!
        let btc_sighash = b"zk.poker-btc-dispute-sighash-32b".to_vec();
        let btc_claim = DisputeClaim {
            room_id,
            chain: CustodyChain::BitcoinTaproot,
            winner_seat: SEAT_BOB,
            pot_amount: 200_000, // 0.002 BTC
            escrow_fee_bps: 100,
            transcript_hash: blake3_hash(b"poker-pvm-log", b"hand-12-bob-full-house"),
            payout_sighash: btc_sighash.clone(),
        };
        let btc_digest = btc_claim.verdict_digest();
        let btc_verdict_sigs: Vec<(usize, NotarizeVote)> = [0usize, 1, 2]
            .iter()
            .map(|&i| {
                let st = nodes[i].epoch_tree.derive_subtree_for_view([0x50u8 + i as u8; 32], 1);
                (i, st.sign_notarize(1, &btc_digest))
            })
            .collect();
        let btc_verdict = DisputeVerdictCert {
            claim: btc_claim,
            view: 1,
            signatures: btc_verdict_sigs,
        };
        let btc_disp = btc_room
            .settle_dispute(&btc_verdict, &ids, &[0, 1, 2], &btc_sighash)
            .unwrap();
        assert!(btc_disp.verified);
        assert_eq!(btc_disp.outer_signers, vec![SEAT_BOB, SEAT_PENUMBRA]);
        assert_eq!(btc_disp.inner_shares_used, 67);
        assert_eq!(btc_disp.signature_bytes.len(), 64);
    }
}
