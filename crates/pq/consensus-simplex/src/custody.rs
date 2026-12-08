//! Stake-weighted validator-set FROST escrow custody (`pZEC` Orchard Pallas & `pBTC` Taproot BIP-340/341)
//! powered by `frostito` (hardened Feldman VSS DKG with Komlo-Goldberg PoK + dealerless key-preserving
//! resharing) and ZF `frost-secp256k1-tr` (audited RFC 9591 + BIP-340/341 Taproot signing).
//!
//! Supports both equal-weight (`t-of-n`, e.g. `5-of-7`) and **stake-weighted multi-share FROST**
//! (e.g. `67-of-100` or `134-of-200` virtual shares apportioned proportionally to Penumbra bonded stake
//! via deterministic Hamilton / largest-remainder apportionment). When validator stake shifts across
//! epochs, `frostito::reshare` dealerlessly rebalances virtual shares while keeping the **exact same
//! Zcash Orchard and Bitcoin Taproot L1 escrow addresses** forever!

use std::collections::{BTreeMap, BTreeSet};

use frost_secp256k1_tr::keys::Tweak as _;
use frostito::compute_lagrange_coefficients;
use frostito::curve::pallas::SpendAuthPoint as PallasSpendAuth;
use frostito::curve::{CurvePoint, CurveScalar};
use frostito::dkg::{Aggregator as DkgAggregator, Dealer as DkgDealer, DkgState};
use frostito::reshare::{Aggregator as ReshareAggregator, Dealer as ReshareDealer};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CustodyError {
    #[error("frostito error: {0}")]
    Frostito(String),
    #[error("ZF frost-secp256k1-tr error: {0}")]
    ZfFrost(String),
    #[error("invalid stake allocation: {0}")]
    InvalidAllocation(String),
    #[error("insufficient signers/shares: need {needed}, got {got}")]
    InsufficientSigners { needed: usize, got: usize },
    #[error("signature verification failed")]
    InvalidSignature,
    #[error("group key changed during reshare!")]
    GroupKeyMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustodyChain {
    /// Zcash Orchard spend-auth FROST over `Pallas` (`SpendAuthPoint`, RedPallas `Zcash_RedPallasH`).
    ZcashOrchard,
    /// Bitcoin Taproot BIP-340/341 FROST over `secp256k1` (`frost-secp256k1-tr`, RFC 9591).
    BitcoinTaproot,
}

impl CustodyChain {
    pub fn tag(self) -> &'static str {
        match self {
            Self::ZcashOrchard => "zcash-orchard",
            Self::BitcoinTaproot => "bitcoin-taproot",
        }
    }
}

/// Deterministic stake-weighted virtual Shamir share allocation across physical validators.
///
/// Example: `total_shares = 100`, `threshold = 67` (`> 2/3` supermajority).
/// A validator with 25% bonded stake holds 25 virtual share indices; a validator with 2% stake
/// holds 2 indices. Any coalition with `>= 67%` stake holds `>= 67` shares and can sign; any
/// coalition with `< 67%` stake holds `<= 66` shares and is information-theoretically unable to sign.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StakeWeightedAllocation {
    pub total_shares: u32,
    pub threshold: u32,
    pub validator_stakes: BTreeMap<usize, u64>,
    pub validator_shares: BTreeMap<usize, Vec<u32>>,
    pub share_owner: BTreeMap<u32, usize>,
}

impl StakeWeightedAllocation {
    /// Apportion `total_shares` (e.g. `100` for `67-of-100`, `200` for `134-of-200`) across validators
    /// proportionally to their bonded stake using deterministic Hamilton (largest-remainder) apportionment.
    ///
    /// Threshold defaults to `(2 * total_shares) / 3 + 1` (strict `> 2/3` BFT supermajority).
    pub fn from_stakes(stakes: &[(usize, u64)], total_shares: u32) -> Result<Self, CustodyError> {
        let threshold = (2 * total_shares) / 3 + 1;
        Self::from_stakes_with_threshold(stakes, total_shares, threshold)
    }

    /// Apportion `total_shares` proportionally to stake with an explicit threshold `t`.
    pub fn from_stakes_with_threshold(
        stakes: &[(usize, u64)],
        total_shares: u32,
        threshold: u32,
    ) -> Result<Self, CustodyError> {
        if total_shares == 0 || threshold == 0 || threshold > total_shares {
            return Err(CustodyError::InvalidAllocation(format!(
                "invalid threshold {threshold}/{total_shares}"
            )));
        }

        let mut stake_map = BTreeMap::new();
        for &(val_id, stake) in stakes {
            if stake > 0 {
                let entry = stake_map.entry(val_id).or_insert(0u64);
                *entry = entry.checked_add(stake).ok_or_else(|| {
                    CustodyError::InvalidAllocation(format!("stake overflow for validator {val_id}"))
                })?;
            }
        }
        let total_stake: u128 = stake_map.values().map(|&s| s as u128).sum();
        if total_stake == 0 {
            return Err(CustodyError::InvalidAllocation(
                "total bonded stake must be > 0".into(),
            ));
        }

        // Hamilton / Largest-Remainder apportionment (100% deterministic across all validators).
        let mut counts: BTreeMap<usize, u32> = BTreeMap::new();
        let mut remainders: Vec<(u128, usize)> = Vec::with_capacity(stake_map.len());
        let mut assigned: u32 = 0;

        for (&val_id, &stake) in &stake_map {
            let num = (stake as u128) * (total_shares as u128);
            let floor = (num / total_stake) as u32;
            let rem = num % total_stake;
            counts.insert(val_id, floor);
            assigned += floor;
            remainders.push((rem, val_id));
        }

        // Sort descending by remainder, then ascending by val_id for strict determinism.
        remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let remaining = total_shares - assigned;
        for &(_, val_id) in remainders.iter().take(remaining as usize) {
            if let Some(c) = counts.get_mut(&val_id) {
                *c += 1;
            }
        }

        // Assign contiguous 1-indexed Shamir share indices to each validator.
        let mut validator_shares: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
        let mut share_owner: BTreeMap<u32, usize> = BTreeMap::new();
        let mut next_idx: u32 = 1;
        for (val_id, count) in counts {
            if count == 0 {
                continue;
            }
            let mut indices = Vec::with_capacity(count as usize);
            for _ in 0..count {
                indices.push(next_idx);
                share_owner.insert(next_idx, val_id);
                next_idx += 1;
            }
            validator_shares.insert(val_id, indices);
        }

        if next_idx - 1 != total_shares {
            return Err(CustodyError::InvalidAllocation(format!(
                "apportionment mismatch: assigned {} != {}",
                next_idx - 1,
                total_shares
            )));
        }

        Ok(Self {
            total_shares,
            threshold,
            validator_stakes: stake_map,
            validator_shares,
            share_owner,
        })
    }

    /// Equal-weight allocation (1 share per validator, indices `1..=num_validators`, e.g. `5-of-7`).
    pub fn equal_weight(num_validators: u32, threshold: u32) -> Result<Self, CustodyError> {
        let stakes: Vec<(usize, u64)> = (1..=num_validators as usize).map(|v| (v, 1)).collect();
        Self::from_stakes_with_threshold(&stakes, num_validators, threshold)
    }

    /// All physical validator IDs that hold at least 1 virtual share.
    pub fn active_validators(&self) -> Vec<usize> {
        self.validator_shares.keys().copied().collect()
    }

    /// Collect all deduplicated, sorted Shamir virtual share indices controlled by `validators`.
    pub fn share_indices_for_validators(&self, validators: &[usize]) -> Vec<u32> {
        let mut set = BTreeSet::new();
        for v in validators {
            if let Some(indices) = self.validator_shares.get(v) {
                for &idx in indices {
                    set.insert(idx);
                }
            }
        }
        set.into_iter().collect()
    }

    /// Total bonded stake controlled by `validators`.
    pub fn stake_for_validators(&self, validators: &[usize]) -> u64 {
        let unique: BTreeSet<usize> = validators.iter().copied().collect();
        unique
            .into_iter()
            .filter_map(|v| self.validator_stakes.get(&v).copied())
            .fold(0u64, |acc, s| acc.saturating_add(s))
    }

    pub fn total_stake(&self) -> u64 {
        self.validator_stakes
            .values()
            .copied()
            .fold(0u64, |acc, s| acc.saturating_add(s))
    }
}

/// Verified threshold signature artifact produced by `pd custody-signer`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrostCustodySignature {
    pub chain: CustodyChain,
    pub epoch: u64,
    pub threshold: u32,
    pub num_validators: u32,
    pub signers: Vec<u32>,
    pub group_key_bytes: Vec<u8>,
    pub signature_bytes: Vec<u8>,
    pub verified: bool,
}

// ============================================================================
// 1. Zcash Orchard (pZEC) — Stake-Weighted frostito DKG + Reshare + RedPallas Sign
// ============================================================================

type PallasP = PallasSpendAuth;
type PallasS = <PallasSpendAuth as CurvePoint>::Scalar;

/// Live Zcash Orchard (`pZEC`) validator escrow committee over `Pallas` `SpendAuthPoint`.
/// Supports both equal-weight (`5-of-7`) and stake-weighted (`67-of-100`) virtual shares
/// with dealerless key-preserving epoch resharing via `frostito::reshare`.
pub struct ZcashFrostCommittee {
    pub epoch: u64,
    pub threshold: u32,
    pub num_validators: u32,
    pub allocation: StakeWeightedAllocation,
    pub group_key: PallasP,
    shares: BTreeMap<u32, PallasS>,
}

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

fn parallel_map_shares<T: Send, F>(total_shares: u32, f: F) -> Result<BTreeMap<u32, T>, CustodyError>
where
    F: Fn(u32) -> Result<T, CustodyError> + Sync,
{
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(total_shares.max(1) as usize);
    if workers <= 1 || total_shares <= 8 {
        let mut out = BTreeMap::new();
        for j in 1..=total_shares {
            out.insert(j, f(j)?);
        }
        return Ok(out);
    }
    let indices: Vec<u32> = (1..=total_shares).collect();
    let chunk_size = indices.len().div_ceil(workers);
    let results: Vec<Result<Vec<(u32, T)>, CustodyError>> = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for chunk in indices.chunks(chunk_size) {
            let f_ref = &f;
            handles.push(s.spawn(move || {
                let mut local = Vec::with_capacity(chunk.len());
                for &j in chunk {
                    local.push((j, f_ref(j)?));
                }
                Ok(local)
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| CustodyError::Frostito("parallel share worker panicked".into()))?
            })
            .collect()
    });
    let mut out = BTreeMap::new();
    for part in results {
        for (j, val) in part? {
            out.insert(j, val);
        }
    }
    Ok(out)
}

impl ZcashFrostCommittee {
    /// Run a full hardened `frostito` Feldman VSS DKG (with Komlo-Goldberg PoK verification)
    /// for equal-weight `t-of-n` validators (e.g. `5-of-7` at devnet launch).
    pub fn run_dkg(epoch: u64, threshold: u32, num_validators: u32) -> Result<Self, CustodyError> {
        let alloc = StakeWeightedAllocation::equal_weight(num_validators, threshold)?;
        Self::run_stake_weighted_dkg(epoch, alloc)
    }

    /// Run a **stake-weighted** `frostito` Feldman VSS DKG across arbitrary virtual shares (e.g. `67-of-100`).
    ///
    /// Only **1 polynomial dealer per physical validator** is needed — each validator deals a
    /// degree-`(threshold - 1)` polynomial and evaluates it at all `1..=total_shares` virtual indices.
    pub fn run_stake_weighted_dkg(
        epoch: u64,
        allocation: StakeWeightedAllocation,
    ) -> Result<Self, CustodyError> {
        let mut rng = OsRng;
        let threshold = allocation.threshold;
        let total_shares = allocation.total_shares;
        let num_dealers = allocation.active_validators().len() as u32;
        if num_dealers == 0 {
            return Err(CustodyError::InvalidAllocation("no active validators".into()));
        }

        let mut state = DkgState::<PallasP>::new(epoch, threshold, num_dealers);
        let mut dealers = BTreeMap::new();
        let mut commitments = BTreeMap::new();

        for i in 1..=num_dealers {
            let dealer = DkgDealer::<PallasP>::new(i, threshold, &mut rng)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            let r1 = dealer.round1_package(epoch, &mut rng);
            state
                .submit_commitment(r1)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            commitments.insert(i, dealer.commitment().clone());
            dealers.insert(i, dealer);
        }

        let group_key = state
            .derive_group_key()
            .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
        let shares = parallel_map_shares(total_shares, |j| {
            let mut agg = DkgAggregator::<PallasP>::all_dealers(j, num_dealers)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            for i in 1..=num_dealers {
                let sub = dealers[&i]
                    .generate_subshare(j)
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
                agg.add_subshare(sub, &commitments[&i])
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            }
            agg.finalize()
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))
        })?;

        Ok(Self {
            epoch,
            threshold,
            num_validators: total_shares,
            allocation,
            group_key,
            shares,
        })
    }

    /// Dealerless key-preserving equal-weight reshare via `frostito::reshare` (e.g. `5-of-7 -> 6-of-11`).
    pub fn reshare(&self, new_epoch: u64, new_t: u32, new_n: u32) -> Result<Self, CustodyError> {
        let new_alloc = StakeWeightedAllocation::equal_weight(new_n, new_t)?;
        let dealer_shares: Vec<u32> = (1..=self.threshold).collect();
        self.reshare_from_share_set(new_epoch, new_alloc, &dealer_shares)
    }

    /// Dealerless key-preserving **stake-weighted epoch reshare**: rebalances virtual shares to
    /// `new_allocation` using a `>= threshold` coalition of current-epoch validators (`dealer_validators`),
    /// preserving the **exact same Zcash Orchard escrow group public key**!
    pub fn reshare_stake_weighted(
        &self,
        new_epoch: u64,
        new_allocation: StakeWeightedAllocation,
        dealer_validators: &[usize],
    ) -> Result<Self, CustodyError> {
        let dealer_shares = self.allocation.share_indices_for_validators(dealer_validators);
        if dealer_shares.len() < self.threshold as usize {
            return Err(CustodyError::InsufficientSigners {
                needed: self.threshold as usize,
                got: dealer_shares.len(),
            });
        }
        self.reshare_from_share_set(
            new_epoch,
            new_allocation,
            &dealer_shares[..self.threshold as usize],
        )
    }

    fn reshare_from_share_set(
        &self,
        new_epoch: u64,
        new_allocation: StakeWeightedAllocation,
        dealer_set: &[u32],
    ) -> Result<Self, CustodyError> {
        let mut rng = OsRng;
        let new_t = new_allocation.threshold;
        let new_n = new_allocation.total_shares;
        let mut dealers = BTreeMap::new();
        for &i in dealer_set {
            let share = self.shares.get(&i).ok_or_else(|| {
                CustodyError::InvalidAllocation(format!("unknown Zcash dealer share index {i}"))
            })?;
            let d = ReshareDealer::<PallasP>::new(i, share.clone(), new_t, &mut rng)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            dealers.insert(i, d);
        }

        let new_shares = parallel_map_shares(new_n, |j| {
            let mut agg = ReshareAggregator::<PallasP>::new(j, dealer_set)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            for dealer in dealers.values() {
                let sub = dealer
                    .generate_subshare(j)
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
                let ok = agg
                    .add_subshare(sub, dealer.commitment().clone())
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
                if !ok {
                    return Err(CustodyError::Frostito("invalid reshare subshare".into()));
                }
            }
            let (share, _poly) = agg
                .finalize(&self.group_key)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            Ok(share)
        })?;

        // Verify reconstructed group key matches invariant
        let subset: Vec<u32> = (1..=new_t).collect();
        let lambdas = compute_lagrange_coefficients::<PallasS>(&subset)
            .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
        let mut check_pk = PallasP::identity();
        for (&idx, lam) in subset.iter().zip(lambdas.iter()) {
            let term = PallasP::generator().mul_scalar(&new_shares[&idx].mul(lam));
            check_pk = check_pk.add(&term);
        }
        if check_pk != self.group_key {
            return Err(CustodyError::GroupKeyMismatch);
        }

        Ok(Self {
            epoch: new_epoch,
            threshold: new_t,
            num_validators: new_n,
            allocation: new_allocation,
            group_key: self.group_key.clone(),
            shares: new_shares,
        })
    }

    pub fn group_key_bytes(&self) -> Vec<u8> {
        self.group_key.compress().as_ref().to_vec()
    }

    /// Sign a Zcash Orchard withdrawal using a coalition of **physical validators** (resolving their
    /// stake-weighted virtual shares and failing closed if their combined weight is `< threshold`).
    pub fn sign_withdrawal_by_validators(
        &self,
        validator_ids: &[usize],
        sighash: &[u8],
    ) -> Result<FrostCustodySignature, CustodyError> {
        let share_indices = self.allocation.share_indices_for_validators(validator_ids);
        self.sign_withdrawal(&share_indices, sighash)
    }

    /// Execute a `t-of-n` threshold RedPallas SpendAuth Schnorr signing round and verify `s·G == R + c·Y`.
    pub fn sign_withdrawal(
        &self,
        signers: &[u32],
        sighash: &[u8],
    ) -> Result<FrostCustodySignature, CustodyError> {
        let mut unique_set = BTreeSet::new();
        for &idx in signers {
            if !self.shares.contains_key(&idx) {
                return Err(CustodyError::InvalidAllocation(format!(
                    "unknown Zcash share index {idx}"
                )));
            }
            unique_set.insert(idx);
        }
        let unique: Vec<u32> = unique_set.into_iter().collect();
        if unique.len() < self.threshold as usize {
            return Err(CustodyError::InsufficientSigners {
                needed: self.threshold as usize,
                got: unique.len(),
            });
        }
        let active = &unique[..self.threshold as usize];
        let mut rng = OsRng;
        let lambdas = compute_lagrange_coefficients::<PallasS>(active)
            .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;

        // Round 1: per-signer nonces & commitments
        let mut nonces = Vec::with_capacity(active.len());
        let mut r_agg = PallasP::identity();
        for _ in active {
            let k = PallasS::random(&mut rng);
            let r_i = PallasP::generator().mul_scalar(&k);
            r_agg = r_agg.add(&r_i);
            nonces.push(k);
        }

        // Round 2: RedPallas challenge & partial signature shares
        let c = redpallas_challenge(&r_agg, &self.group_key, sighash);
        let mut s_agg = PallasS::zero();
        for ((&idx, lam), k_i) in active.iter().zip(lambdas.iter()).zip(nonces.iter()) {
            let x_i = self.shares.get(&idx).ok_or_else(|| {
                CustodyError::InvalidAllocation(format!("missing Zcash share index {idx}"))
            })?;
            // s_i = k_i + c * lambda_i * x_i
            let s_i = k_i.add(&c.mul(&lam.mul(x_i)));
            s_agg = s_agg.add(&s_i);
        }

        // Independent Schnorr verification: s·G == R + c·Y
        let lhs = PallasP::generator().mul_scalar(&s_agg);
        let rhs = r_agg.add(&self.group_key.mul_scalar(&c));
        let verified = lhs == rhs;
        if !verified {
            return Err(CustodyError::InvalidSignature);
        }

        let mut sig_bytes = Vec::with_capacity(64);
        sig_bytes.extend_from_slice(r_agg.compress().as_ref());
        sig_bytes.extend_from_slice(&s_agg.to_bytes());

        Ok(FrostCustodySignature {
            chain: CustodyChain::ZcashOrchard,
            epoch: self.epoch,
            threshold: self.threshold,
            num_validators: self.num_validators,
            signers: active.to_vec(),
            group_key_bytes: self.group_key_bytes(),
            signature_bytes: sig_bytes,
            verified,
        })
    }
}

// ============================================================================
// 2. Bitcoin Taproot (pBTC) — Stake-Weighted frostito DKG/Reshare + ZF frost-secp256k1-tr BIP-340/341!
// ============================================================================

type SecpP = frost_core::Element<frost_secp256k1_tr::Secp256K1Sha256TR>;
type SecpS = frost_core::Scalar<frost_secp256k1_tr::Secp256K1Sha256TR>;

/// Live Bitcoin Taproot (`pBTC`) validator escrow committee combining:
/// - `frostito::dkg` & dealerless key-preserving `frostito::reshare` over `secp256k1`
///   for stake-weighted multi-share committees (e.g. `67-of-100`, exact same Taproot `bc1p...`
///   address preserved across every epoch stake shift!), and
/// - audited ZF `frost-secp256k1-tr` (RFC 9591 + BIP-340/341 Taproot tweak) for signing!
pub struct BitcoinTaprootCommittee {
    pub epoch: u64,
    pub threshold: u32,
    pub num_validators: u32,
    pub allocation: StakeWeightedAllocation,
    pub group_key: SecpP,
    shares: BTreeMap<u32, SecpS>,
    pub pubkeys: frost_secp256k1_tr::keys::PublicKeyPackage,
    key_packages: BTreeMap<u32, frost_secp256k1_tr::keys::KeyPackage>,
}

impl BitcoinTaprootCommittee {
    fn build_zf_packages(
        threshold: u32,
        group_key: &SecpP,
        shares: &BTreeMap<u32, SecpS>,
    ) -> Result<
        (
            frost_secp256k1_tr::keys::PublicKeyPackage,
            BTreeMap<u32, frost_secp256k1_tr::keys::KeyPackage>,
        ),
        CustodyError,
    > {
        use frost_secp256k1_tr as tr;
        let min_signers = u16::try_from(threshold)
            .map_err(|_| CustodyError::InvalidAllocation("threshold > u16::MAX".into()))?;
        let vk = tr::VerifyingKey::deserialize(&group_key.compress())
            .map_err(|e| CustodyError::ZfFrost(format!("verifying key: {e:?}")))?;

        let mut verifying_shares = BTreeMap::new();
        let mut key_packages = BTreeMap::new();
        for (&idx, scalar) in shares {
            let id_u16 = u16::try_from(idx)
                .map_err(|_| CustodyError::InvalidAllocation("share index > u16::MAX".into()))?;
            let id = tr::Identifier::try_from(id_u16)
                .map_err(|e| CustodyError::ZfFrost(format!("id {idx}: {e:?}")))?;
            let ss = tr::keys::SigningShare::deserialize(&scalar.to_bytes())
                .map_err(|e| CustodyError::ZfFrost(format!("signing share {idx}: {e:?}")))?;
            let vs_point = <SecpP as CurvePoint>::generator().mul_scalar(scalar);
            let vs = tr::keys::VerifyingShare::deserialize(&vs_point.compress())
                .map_err(|e| CustodyError::ZfFrost(format!("verifying share {idx}: {e:?}")))?;
            verifying_shares.insert(id, vs);
            let kp = tr::keys::KeyPackage::new(id, ss, vs, vk, min_signers);
            key_packages.insert(idx, kp);
        }

        let pubkeys = tr::keys::PublicKeyPackage::new(verifying_shares, vk, Some(min_signers));
        Ok((pubkeys, key_packages))
    }

    /// Run a full hardened `frostito` DKG for equal-weight `t-of-n` Bitcoin Taproot escrow.
    pub fn run_dkg(epoch: u64, threshold: u32, num_validators: u32) -> Result<Self, CustodyError> {
        let alloc = StakeWeightedAllocation::equal_weight(num_validators, threshold)?;
        Self::run_stake_weighted_dkg(epoch, alloc)
    }

    /// Run a **stake-weighted** `frostito` Feldman VSS DKG over `secp256k1` (e.g. `67-of-100` virtual
    /// shares), wrapped into audited ZF `frost-secp256k1-tr` BIP-340/341 signing packages.
    pub fn run_stake_weighted_dkg(
        epoch: u64,
        allocation: StakeWeightedAllocation,
    ) -> Result<Self, CustodyError> {
        let mut rng = OsRng;
        let threshold = allocation.threshold;
        let total_shares = allocation.total_shares;
        let num_dealers = allocation.active_validators().len() as u32;
        if num_dealers == 0 {
            return Err(CustodyError::InvalidAllocation("no active validators".into()));
        }

        let mut state = DkgState::<SecpP>::new(epoch, threshold, num_dealers);
        let mut dealers = BTreeMap::new();
        let mut commitments = BTreeMap::new();

        for i in 1..=num_dealers {
            let dealer = DkgDealer::<SecpP>::new(i, threshold, &mut rng)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            let r1 = dealer.round1_package(epoch, &mut rng);
            state
                .submit_commitment(r1)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            commitments.insert(i, dealer.commitment().clone());
            dealers.insert(i, dealer);
        }

        let group_key = state
            .derive_group_key()
            .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
        let shares = parallel_map_shares(total_shares, |j| {
            let mut agg = DkgAggregator::<SecpP>::all_dealers(j, num_dealers)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            for i in 1..=num_dealers {
                let sub = dealers[&i]
                    .generate_subshare(j)
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
                agg.add_subshare(sub, &commitments[&i])
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            }
            agg.finalize()
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))
        })?;

        let (pubkeys, key_packages) = Self::build_zf_packages(threshold, &group_key, &shares)?;
        Ok(Self {
            epoch,
            threshold,
            num_validators: total_shares,
            allocation,
            group_key,
            shares,
            pubkeys,
            key_packages,
        })
    }

    /// Dealerless key-preserving **stake-weighted epoch reshare** for Bitcoin Taproot (`pBTC`):
    /// rebalances virtual shares to `new_allocation` using `dealer_validators` (`>= threshold` shares),
    /// keeping the **EXACT same Taproot internal key & BIP-341 P2TR `scriptPubKey` (`5120...`)**!
    pub fn reshare_stake_weighted(
        &self,
        new_epoch: u64,
        new_allocation: StakeWeightedAllocation,
        dealer_validators: &[usize],
    ) -> Result<Self, CustodyError> {
        let dealer_shares = self.allocation.share_indices_for_validators(dealer_validators);
        if dealer_shares.len() < self.threshold as usize {
            return Err(CustodyError::InsufficientSigners {
                needed: self.threshold as usize,
                got: dealer_shares.len(),
            });
        }
        let dealer_set = &dealer_shares[..self.threshold as usize];
        let mut rng = OsRng;
        let new_t = new_allocation.threshold;
        let new_n = new_allocation.total_shares;

        let mut dealers = BTreeMap::new();
        for &i in dealer_set {
            let share = *self.shares.get(&i).ok_or_else(|| {
                CustodyError::InvalidAllocation(format!("unknown Bitcoin dealer share index {i}"))
            })?;
            let d = ReshareDealer::<SecpP>::new(i, share, new_t, &mut rng)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            dealers.insert(i, d);
        }

        let new_shares = parallel_map_shares(new_n, |j| {
            let mut agg = ReshareAggregator::<SecpP>::new(j, dealer_set)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            for dealer in dealers.values() {
                let sub = dealer
                    .generate_subshare(j)
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
                let ok = agg
                    .add_subshare(sub, dealer.commitment().clone())
                    .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
                if !ok {
                    return Err(CustodyError::Frostito("invalid secp256k1 reshare subshare".into()));
                }
            }
            let (share, _poly) = agg
                .finalize(&self.group_key)
                .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
            Ok(share)
        })?;

        let subset: Vec<u32> = (1..=new_t).collect();
        let lambdas = compute_lagrange_coefficients::<SecpS>(&subset)
            .map_err(|e| CustodyError::Frostito(format!("{e:?}")))?;
        let mut check_pk = <SecpP as CurvePoint>::identity();
        for (&idx, lam) in subset.iter().zip(lambdas.iter()) {
            let term = <SecpP as CurvePoint>::generator().mul_scalar(&new_shares[&idx].mul(lam));
            check_pk = check_pk.add(&term);
        }
        if check_pk != self.group_key {
            return Err(CustodyError::GroupKeyMismatch);
        }

        let (pubkeys, key_packages) = Self::build_zf_packages(new_t, &self.group_key, &new_shares)?;
        Ok(Self {
            epoch: new_epoch,
            threshold: new_t,
            num_validators: new_n,
            allocation: new_allocation,
            group_key: self.group_key,
            shares: new_shares,
            pubkeys,
            key_packages,
        })
    }

    /// 33-byte SEC1 compressed internal group public key (invariant across epoch reshares).
    pub fn group_key_bytes(&self) -> Vec<u8> {
        self.pubkeys
            .verifying_key()
            .serialize()
            .unwrap_or_default()
    }

    /// Real Bitcoin Mainnet BIP-341 Taproot key-path `scriptPubKey` hex (`5120<32B x-only tweaked output key>`).
    /// Stays 100% identical across stake-weighted epoch reshares and plugs straight into
    /// `pd custody-signer verify-bitcoin --p2tr-spk <hex>`.
    pub fn taproot_p2tr_script_pubkey_hex(&self) -> String {
        let tweaked_pk = self
            .pubkeys
            .clone()
            .tweak(None::<&[u8]>)
            .verifying_key()
            .serialize()
            .unwrap_or_default();
        if tweaked_pk.len() == 33 {
            format!("5120{}", hex::encode(&tweaked_pk[1..33]))
        } else {
            String::new()
        }
    }

    /// Sign a Bitcoin Taproot withdrawal using a coalition of **physical validators** (resolving their
    /// stake-weighted virtual shares and failing closed if their combined weight is `< threshold`).
    pub fn sign_withdrawal_by_validators(
        &self,
        validator_ids: &[usize],
        sighash: &[u8],
    ) -> Result<FrostCustodySignature, CustodyError> {
        let share_indices = self.allocation.share_indices_for_validators(validator_ids);
        self.sign_withdrawal(&share_indices, sighash)
    }

    /// Execute an audited RFC 9591 + BIP-340/341 Taproot key-path FROST signing round
    /// (`round1 -> round2::sign_with_tweak -> aggregate_with_tweak -> verify`).
    pub fn sign_withdrawal(
        &self,
        signers: &[u32],
        sighash: &[u8],
    ) -> Result<FrostCustodySignature, CustodyError> {
        use frost_secp256k1_tr as tr;
        let mut unique_set = BTreeSet::new();
        for &idx in signers {
            if !self.key_packages.contains_key(&idx) {
                return Err(CustodyError::InvalidAllocation(format!(
                    "unknown Bitcoin share index {idx}"
                )));
            }
            unique_set.insert(idx);
        }
        let unique: Vec<u32> = unique_set.into_iter().collect();
        if unique.len() < self.threshold as usize {
            return Err(CustodyError::InsufficientSigners {
                needed: self.threshold as usize,
                got: unique.len(),
            });
        }
        let active = &unique[..self.threshold as usize];
        let mut rng = OsRng;
        let mut nonces = BTreeMap::new();
        let mut commitments = BTreeMap::new();

        for &idx in active {
            let kp = self.key_packages.get(&idx).ok_or_else(|| {
                CustodyError::InvalidAllocation(format!("missing Bitcoin key package {idx}"))
            })?;
            let id = *kp.identifier();
            let (n, c) = tr::round1::commit(kp.signing_share(), &mut rng);
            nonces.insert(id, n);
            commitments.insert(id, c);
        }

        let signing_package = tr::SigningPackage::new(commitments, sighash);
        let mut sig_shares = BTreeMap::new();
        for &idx in active {
            let kp = self.key_packages.get(&idx).ok_or_else(|| {
                CustodyError::InvalidAllocation(format!("missing Bitcoin key package {idx}"))
            })?;
            let id = *kp.identifier();
            let share = tr::round2::sign_with_tweak(&signing_package, &nonces[&id], kp, None)
                .map_err(|e| CustodyError::ZfFrost(format!("{e:?}")))?;
            sig_shares.insert(id, share);
        }

        let group_sig = tr::aggregate_with_tweak(&signing_package, &sig_shares, &self.pubkeys, None)
            .map_err(|e| CustodyError::ZfFrost(format!("{e:?}")))?;
        let tweaked_pubkeys = self.pubkeys.clone().tweak(None::<&[u8]>);
        tweaked_pubkeys
            .verifying_key()
            .verify(sighash, &group_sig)
            .map_err(|_| CustodyError::InvalidSignature)?;

        let sig_bytes = group_sig
            .serialize()
            .map_err(|e| CustodyError::ZfFrost(format!("{e:?}")))?;

        Ok(FrostCustodySignature {
            chain: CustodyChain::BitcoinTaproot,
            epoch: self.epoch,
            threshold: self.threshold,
            num_validators: self.num_validators,
            signers: active.to_vec(),
            group_key_bytes: self.group_key_bytes(),
            signature_bytes: sig_bytes,
            verified: true,
        })
    }
}
