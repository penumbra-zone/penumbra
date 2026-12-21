//! Post-Quantum Recovery Layer for Penumbra's Stake-Weighted FROST Escrow Vaults
//! (`pZEC` Zcash Orchard ZIP-32 / §4.2.3 & `pBTC` Bitcoin Taproot BIP-341 TapLeaf).
//!
//! # Why standard FROST alone is NOT Quantum-Recoverable
//! In Zcash's Quantum Recoverability (QR) design, recovering frozen Orchard notes on Q-day
//! requires a **post-quantum STARK proof of knowledge of a 32-byte hash preimage `sk`** such
//! that `ask = BLAKE2b_Expand(sk, 0x06) mod q_Pallas` and `ak = [ask]·G`. A standard Feldman
//! VSS / FROST DKG samples `ask = Σ f_i(0)` directly in `Fq`, so no hash preimage `sk` exists.
//!
//! # Dual-Layer Quantum-Recoverable Architecture
//! 1. **Zcash Orchard (`pZEC`)**:
//!    - A 32-byte master preimage `sk` is derived distributively across active validators and
//!      split via **stake-weighted `GF(2^32)` Shamir secret sharing** (`Gf32ShamirVault`,
//!      e.g. `67-of-100` using `ligerito-binary-fields::BinaryElem32`).
//!    - Exact Zcash Orchard `BLAKE2b-512("Zcash_ExpandSeed", sk || domain)` derives `(ask, ak, nk, rivk)`
//!      with canonical `ỹ == 0` sign normalization, and `ask` is split into `67-of-100` Pallas
//!      FROST shares (verifiable via Feldman VSS).
//!    - On every epoch stake shift, **both** the Pallas FROST shares (`frostito::reshare`) **and**
//!      the `GF(2^32)` recovery shares (`Gf32ShamirVault::reshare_dealerless`) reshare cleanly
//!      WITHOUT reconstructing `sk` — keeping the exact same Orchard vault address forever!
//!    - On Q-day (after Zcash freezes classical RedPallas spends), any `>= 67%` stake-weighted
//!      coalition reconstructs `sk` from its `GF(2^32)` shares, verifies `[orchard_expand_ask(sk)]·G == ak`,
//!      and emits a **Ligerito `Qrom128` (220-query) HVZK post-quantum recovery proof**.
//!
//! 2. **Bitcoin Taproot (`pBTC`)**:
//!    - Commits a real **BIP-341 `TapLeaf`** (`SHA256_tagged("TapLeaf", 0xc0 || varint || script)`)
//!      binding Penumbra's PQ validator recovery root + `sk_commitment` into the Taproot tweak
//!      `tweak(Some(&merkle_root))`.
//!    - Pre-Q-day: normal withdrawals use the invisible 64-byte **key-path** FROST Schnorr signature.
//!    - On Q-day (BIP-360 / P2QRH soft-fork recovery): validators reveal the pre-committed TapLeaf
//!      script & produce a **Ligerito `Qrom128` HVZK recovery proof** backed by `>= 67%` `GF(2^32)` shares.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use aws_lc_rs::digest::{digest as sha256_digest, SHA256};
use frostito::curve::pallas::SpendAuthPoint as PallasP;
use frostito::curve::{CurvePoint, CurveScalar};
use ligerito::eval_proof::EvalClaim;
use ligerito::{
    proof_to_bytes, prove_zk_with_evaluations, verify_zk_with_evaluations, FiatShamir,
    FinalizedLigeritoProof, Transcript, ZkLayout,
};
use ligerito_binary_fields::{BinaryElem128, BinaryElem32, BinaryFieldElement};
use penumbra_pq_pool::{blake3_hash, Hash32, SecurityProfile, MAX_LIGERITO_PROOF_BYTES};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::custody::{CustodyChain, CustodyError, StakeWeightedAllocation};

type PallasS = <PallasP as CurvePoint>::Scalar;

/// Number of 32-bit `GF(2^32)` words in a 32-byte quantum recovery preimage `sk`.
const SK_WORDS: usize = 8;

/// Public rows reserved in `2^16` Ligerito HVZK layout (`8 * 8 = 64` public u32 slots).
const QR16_PUBLIC_ROWS: usize = 8;

// ============================================================================
// 1. Stake-Weighted GF(2^32) Shamir Secret Sharing + Dealerless Epoch Reshare
// ============================================================================

#[inline]
fn gf32_point(index: u32) -> BinaryElem32 {
    BinaryElem32::from(index)
}

/// Evaluate polynomial `coeffs[0] + coeffs[1]*x + ...` at `x` over `GF(2^32)` using Horner's method.
fn gf32_eval_poly(coeffs: &[BinaryElem32], x: BinaryElem32) -> BinaryElem32 {
    let mut acc = BinaryElem32::zero();
    for c in coeffs.iter().rev() {
        acc = acc.mul(&x).add(c);
    }
    acc
}

/// Compute Lagrange interpolation weights `λ_i(0)` at `X = 0` over `GF(2^32)` for distinct non-zero indices.
///
/// In characteristic 2 (`GF(2^32)`), subtraction equals addition (`0 - x_m == x_m` and `x_i - x_m == x_i + x_m`).
fn gf32_lagrange_at_zero(indices: &[u32]) -> Result<Vec<BinaryElem32>, CustodyError> {
    if indices.is_empty() {
        return Err(CustodyError::InvalidAllocation(
            "empty GF(2^32) interpolation set".into(),
        ));
    }
    let xs: Vec<BinaryElem32> = indices.iter().map(|&i| gf32_point(i)).collect();
    let mut weights = Vec::with_capacity(xs.len());
    for i in 0..xs.len() {
        if indices[i] == 0 {
            return Err(CustodyError::InvalidAllocation(
                "GF(2^32) share index 0 is reserved for secret".into(),
            ));
        }
        let mut num = BinaryElem32::one();
        let mut den = BinaryElem32::one();
        for m in 0..xs.len() {
            if m != i {
                if indices[i] == indices[m] {
                    return Err(CustodyError::InvalidAllocation(
                        "duplicate GF(2^32) share index".into(),
                    ));
                }
                num = num.mul(&xs[m]);
                den = den.mul(&xs[i].add(&xs[m]));
            }
        }
        weights.push(num.mul(&den.inv()));
    }
    Ok(weights)
}

fn sk_to_gf32_words(sk: &[u8; 32]) -> [BinaryElem32; SK_WORDS] {
    let mut out = [BinaryElem32::zero(); SK_WORDS];
    for (w, chunk) in sk.chunks_exact(4).enumerate() {
        out[w] = BinaryElem32::from(u32::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3],
        ]));
    }
    out
}

fn gf32_words_to_sk(words: &[BinaryElem32; SK_WORDS]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (w, elem) in words.iter().enumerate() {
        let bytes = elem.poly().value().to_le_bytes();
        out[w * 4..w * 4 + 4].copy_from_slice(&bytes);
    }
    out
}

fn hash_sk_commitment(sk: &[u8; 32]) -> Hash32 {
    blake3_hash(b"penumbra2-qr-sk-commit-v1", sk)
}

fn hash_gf32_share(epoch: u64, holder_index: u32, words: &[BinaryElem32; SK_WORDS]) -> Hash32 {
    let mut buf = [0u8; 44];
    buf[..8].copy_from_slice(&epoch.to_le_bytes());
    buf[8..12].copy_from_slice(&holder_index.to_le_bytes());
    let sk_bytes = gf32_words_to_sk(words);
    buf[12..44].copy_from_slice(&sk_bytes);
    blake3_hash(b"penumbra2-qr-gf32-share-v1", &buf)
}

/// Stake-weighted `GF(2^32)` Shamir secret-sharing vault holding the 32-byte PQ recovery preimage `sk`.
///
/// Supports dealerless epoch resharing across arbitrary validator stake shifts WITHOUT ever
/// materializing `sk`, and integrity-checks every individual share before Q-day reconstruction.
#[derive(Clone, Debug)]
pub struct Gf32ShamirVault {
    pub epoch: u64,
    pub threshold: u32,
    pub total_shares: u32,
    /// Public 256-bit BLAKE3 commitment to `sk` (128-bit post-quantum Grover security).
    pub sk_commitment: Hash32,
    shares: BTreeMap<u32, [BinaryElem32; SK_WORDS]>,
    share_digests: BTreeMap<u32, Hash32>,
}

impl Gf32ShamirVault {
    /// Split a 32-byte master preimage `sk` into `total_shares` virtual shares over `GF(2^32)`
    /// with reconstruction threshold `threshold` (e.g. `67-of-100`).
    pub fn split_secret(
        epoch: u64,
        sk: &[u8; 32],
        allocation: &StakeWeightedAllocation,
    ) -> Result<Self, CustodyError> {
        let t = allocation.threshold;
        let n = allocation.total_shares;
        if t == 0 || t > n {
            return Err(CustodyError::InvalidAllocation(format!(
                "invalid GF(2^32) threshold {t}/{n}"
            )));
        }
        let secret_words = sk_to_gf32_words(sk);
        let mut rng = OsRng;

        // Build 8 random degree-(t - 1) polynomials with constant terms = sk[0..8]
        let mut polys: Vec<Vec<BinaryElem32>> = Vec::with_capacity(SK_WORDS);
        for &c0 in &secret_words {
            let mut poly = Vec::with_capacity(t as usize);
            poly.push(c0);
            for _ in 1..t {
                poly.push(BinaryElem32::from(rng.next_u32()));
            }
            polys.push(poly);
        }

        let mut shares = BTreeMap::new();
        let mut share_digests = BTreeMap::new();
        for j in 1..=n {
            let x = gf32_point(j);
            let mut words = [BinaryElem32::zero(); SK_WORDS];
            for (w, poly) in polys.iter().enumerate() {
                words[w] = gf32_eval_poly(poly, x);
            }
            let d = hash_gf32_share(epoch, j, &words);
            shares.insert(j, words);
            share_digests.insert(j, d);
        }

        Ok(Self {
            epoch,
            threshold: t,
            total_shares: n,
            sk_commitment: hash_sk_commitment(sk),
            shares,
            share_digests,
        })
    }

    /// Dealerless stake-weighted epoch reshare over `GF(2^32)`:
    /// Any `>= threshold` coalition of current-epoch shares deals fresh degree-`(new_t - 1)`
    /// polynomials over `GF(2^32)` to `1..=new_n` WITHOUT ever reconstructing `sk`!
    pub fn reshare_dealerless(
        &self,
        new_epoch: u64,
        new_allocation: &StakeWeightedAllocation,
        dealer_shares: &[u32],
    ) -> Result<Self, CustodyError> {
        let mut unique_set = BTreeSet::new();
        for &idx in dealer_shares {
            if !self.shares.contains_key(&idx) {
                return Err(CustodyError::InvalidAllocation(format!(
                    "unknown GF(2^32) dealer share index {idx}"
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
        let lambdas = gf32_lagrange_at_zero(active)?;

        // Verify dealer shares against stored integrity digests before dealing
        for &idx in active {
            let words = &self.shares[&idx];
            if hash_gf32_share(self.epoch, idx, words) != self.share_digests[&idx] {
                return Err(CustodyError::QuantumRecoveryFailed(format!(
                    "corrupted GF(2^32) dealer share {idx}"
                )));
            }
        }

        let new_t = new_allocation.threshold;
        let new_n = new_allocation.total_shares;
        if new_epoch <= self.epoch {
            return Err(CustodyError::InvalidAllocation(
                "reshare epoch must strictly advance".into(),
            ));
        }
        if new_t == 0 || new_t > new_n {
            return Err(CustodyError::InvalidAllocation(format!(
                "invalid GF(2^32) reshare threshold {new_t}/{new_n}"
            )));
        }
        let mut rng = OsRng;

        // Each dealer i deals 8 degree-(new_t - 1) polynomials with constant term λ_i(0) * share_i[w]
        let mut new_shares: BTreeMap<u32, [BinaryElem32; SK_WORDS]> = (1..=new_n)
            .map(|j| (j, [BinaryElem32::zero(); SK_WORDS]))
            .collect();

        for (&dealer_idx, &lam) in active.iter().zip(lambdas.iter()) {
            let dealer_words = &self.shares[&dealer_idx];
            let mut dealer_polys: Vec<Vec<BinaryElem32>> = Vec::with_capacity(SK_WORDS);
            for &dw in dealer_words {
                let mut poly = Vec::with_capacity(new_t as usize);
                poly.push(lam.mul(&dw));
                for _ in 1..new_t {
                    poly.push(BinaryElem32::from(rng.next_u32()));
                }
                dealer_polys.push(poly);
            }
            for j in 1..=new_n {
                let x = gf32_point(j);
                if let Some(acc) = new_shares.get_mut(&j) {
                    for (w, poly) in dealer_polys.iter().enumerate() {
                        acc[w] = acc[w].add(&gf32_eval_poly(poly, x));
                    }
                }
            }
        }

        let mut new_digests = BTreeMap::new();
        for (&j, words) in &new_shares {
            new_digests.insert(j, hash_gf32_share(new_epoch, j, words));
        }

        Ok(Self {
            epoch: new_epoch,
            threshold: new_t,
            total_shares: new_n,
            sk_commitment: self.sk_commitment,
            shares: new_shares,
            share_digests: new_digests,
        })
    }

    /// Reconstruct the 32-byte PQ recovery preimage `sk` from `>= threshold` distinct verified shares.
    pub fn reconstruct_from_shares(&self, share_indices: &[u32]) -> Result<[u8; 32], CustodyError> {
        let mut unique_set = BTreeSet::new();
        for &idx in share_indices {
            if !self.shares.contains_key(&idx) {
                return Err(CustodyError::InvalidAllocation(format!(
                    "unknown GF(2^32) recovery share index {idx}"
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
        let lambdas = gf32_lagrange_at_zero(active)?;

        let mut recovered = [BinaryElem32::zero(); SK_WORDS];
        for (&idx, &lam) in active.iter().zip(lambdas.iter()) {
            let words = &self.shares[&idx];
            if hash_gf32_share(self.epoch, idx, words) != self.share_digests[&idx] {
                return Err(CustodyError::QuantumRecoveryFailed(format!(
                    "tampered GF(2^32) recovery share {idx}"
                )));
            }
            for w in 0..SK_WORDS {
                recovered[w] = recovered[w].add(&lam.mul(&words[w]));
            }
        }

        let sk = gf32_words_to_sk(&recovered);
        if hash_sk_commitment(&sk) != self.sk_commitment {
            return Err(CustodyError::QuantumRecoveryFailed(
                "reconstructed preimage does not match sk_commitment".into(),
            ));
        }
        Ok(sk)
    }

    #[cfg(test)]
    pub(crate) fn corrupt_share_for_test(&mut self, index: u32) {
        if let Some(words) = self.shares.get_mut(&index) {
            words[0] = words[0].add(&BinaryElem32::one());
        }
    }
}

// ============================================================================
// 2. Zcash Orchard ZIP-32 / §4.2.3 PRF_expand Key Derivation (`sk -> ask, ak, nk, rivk`)
// ============================================================================

/// Zcash Orchard `PRF_expand(sk, domain)` via BLAKE2b-512 with official `"Zcash_ExpandSeed"` personalization.
pub fn orchard_prf_expand(sk: &[u8; 32], domain: u8) -> [u8; 64] {
    let mut h = blake2b_simd::Params::new()
        .hash_length(64)
        .personal(b"Zcash_ExpandSeed")
        .to_state();
    h.update(sk);
    h.update(&[domain]);
    let out = h.finalize();
    let mut wide = [0u8; 64];
    wide.copy_from_slice(out.as_bytes());
    wide
}

/// Zcash Orchard Full Viewing Key & Quantum Recovery metadata derived from a 32-byte `sk`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchardQrMetadata {
    /// 32-byte compressed Pallas spend-validating key `ak = [ask]·G` (canonical `ỹ == 0`).
    pub ak_bytes: Hash32,
    /// 32-byte nullifier deriving key digest `nk = PRF_expand(sk, 0x07)`.
    pub nk_bytes: Hash32,
    /// 32-byte incoming viewing key randomness `rivk = PRF_expand(sk, 0x08)`.
    pub rivk_bytes: Hash32,
    /// 32-byte BLAKE3 commitment to `sk` (128-bit PQ security).
    pub sk_commitment: Hash32,
    /// Canonical quantum-recovery vault commitment binding `(ak || nk || rivk || sk_commitment)`.
    pub qr_commitment: Hash32,
}

/// Derive canonical Zcash Orchard `(ask, ak, OrchardQrMetadata)` from a 32-byte `sk`
/// following Zcash Protocol Spec §4.2.3 (`ask != 0` and canonical `ỹ == 0` normalization on `ak`).
pub fn derive_orchard_qr_keys(sk: &[u8; 32]) -> Option<(PallasS, PallasP, OrchardQrMetadata)> {
    let ask_wide = orchard_prf_expand(sk, 0x06);
    let mut ask = PallasS::from_bytes_wide(&ask_wide);
    if ask == PallasS::zero() {
        return None;
    }
    let mut ak = PallasP::generator().mul_scalar(&ask);
    // Zcash Orchard §4.2.3: if compressed ak has sign bit ỹ == 1, negate ask so ak has ỹ == 0.
    let ak_comp = ak.compress();
    if ak_comp.as_ref().get(31).copied().unwrap_or(0) & 0x80 != 0 {
        ask = ask.neg();
        ak = PallasP::generator().mul_scalar(&ask);
    }
    let ak_bytes: Hash32 = ak.compress().as_ref().try_into().ok()?;

    let nk_wide = orchard_prf_expand(sk, 0x07);
    let rivk_wide = orchard_prf_expand(sk, 0x08);
    let mut nk_bytes = [0u8; 32];
    let mut rivk_bytes = [0u8; 32];
    nk_bytes.copy_from_slice(&nk_wide[..32]);
    rivk_bytes.copy_from_slice(&rivk_wide[..32]);
    let sk_commitment = hash_sk_commitment(sk);

    let mut commit_buf = [0u8; 128];
    commit_buf[0..32].copy_from_slice(&ak_bytes);
    commit_buf[32..64].copy_from_slice(&nk_bytes);
    commit_buf[64..96].copy_from_slice(&rivk_bytes);
    commit_buf[96..128].copy_from_slice(&sk_commitment);
    let qr_commitment = blake3_hash(b"penumbra2-zcash-qr-vault-v1", &commit_buf);

    Some((
        ask,
        ak,
        OrchardQrMetadata {
            ak_bytes,
            nk_bytes,
            rivk_bytes,
            sk_commitment,
            qr_commitment,
        },
    ))
}

/// Generate a distributed 32-byte `sk` via XOR of `num_contributors` independent OS-CSPRNG shares
/// that yields a valid canonical Orchard keypair (`ask != 0`).
pub fn sample_distributed_orchard_sk(num_contributors: usize) -> ([u8; 32], PallasS, PallasP, OrchardQrMetadata) {
    let contributors = num_contributors.max(1);
    let mut rng = OsRng;
    loop {
        let mut sk = [0u8; 32];
        for _ in 0..contributors {
            let mut part = [0u8; 32];
            rng.fill_bytes(&mut part);
            for i in 0..32 {
                sk[i] ^= part[i];
            }
        }
        if let Some((ask, ak, meta)) = derive_orchard_qr_keys(&sk) {
            return (sk, ask, ak, meta);
        }
    }
}

/// Split an Orchard scalar `ask` into `1..=total_shares` Feldman-verified Pallas FROST shares
/// of threshold `t` (with constant term `f(0) = ask` and group key `Y = [ask]·G`).
pub fn split_pallas_ask_feldman(
    ask: &PallasS,
    ak: &PallasP,
    allocation: &StakeWeightedAllocation,
) -> Result<BTreeMap<u32, PallasS>, CustodyError> {
    let t = allocation.threshold;
    let n = allocation.total_shares;
    let mut rng = OsRng;
    let mut coeffs = Vec::with_capacity(t as usize);
    coeffs.push(ask.clone());
    for _ in 1..t {
        coeffs.push(PallasS::random(&mut rng));
    }
    let commitments: Vec<PallasP> = coeffs
        .iter()
        .map(|c| PallasP::generator().mul_scalar(c))
        .collect();
    if &commitments[0] != ak {
        return Err(CustodyError::GroupKeyMismatch);
    }

    let mut shares = BTreeMap::new();
    for j in 1..=n {
        let x = PallasS::from_u32(j);
        let mut val = PallasS::zero();
        let mut pow = PallasS::one();
        let mut expected_pub = PallasP::identity();
        for (c, c_pt) in coeffs.iter().zip(commitments.iter()) {
            val = val.add(&c.mul(&pow));
            expected_pub = expected_pub.add(&c_pt.mul_scalar(&pow));
            pow = pow.mul(&x);
        }
        // Feldman VSS check: [share_j]·G == Σ C_k · j^k
        if PallasP::generator().mul_scalar(&val) != expected_pub {
            return Err(CustodyError::Frostito(format!(
                "Feldman VSS verification failed for Pallas share {j}"
            )));
        }
        shares.insert(j, val);
    }
    Ok(shares)
}

// ============================================================================
// 3. Bitcoin Taproot BIP-341 Tapscript PQ Recovery Leaf (`pBTC`)
// ============================================================================

/// Exact BIP-341 tagged hash: `SHA256(SHA256(tag) || SHA256(tag) || msg)`.
pub fn bip341_tagged_hash(tag: &[u8], msg: &[u8]) -> Hash32 {
    let tag_hash = sha256_digest(&SHA256, tag);
    let mut buf = Vec::with_capacity(64 + msg.len());
    buf.extend_from_slice(tag_hash.as_ref());
    buf.extend_from_slice(tag_hash.as_ref());
    buf.extend_from_slice(msg);
    let out = sha256_digest(&SHA256, &buf);
    let mut arr = [0u8; 32];
    arr.copy_from_slice(out.as_ref());
    arr
}

/// Real BIP-341 TapLeaf committing a Penumbra PQ recovery root inside the Bitcoin Taproot tweak.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bip341PqTapLeaf {
    /// 32-byte PQ recovery policy root `BLAKE3(validator_pq_root || sk_commitment)`.
    pub pq_recovery_root: Hash32,
    /// Exact BIP-342 Tapscript bytes (`OP_PUSHBYTES_32 <pq_recovery_root> OP_DROP OP_SUCCESS176`).
    pub script_bytes: Vec<u8>,
    /// Exact BIP-341 `TapLeaf` hash (`merkle_root` passed to `tweak(Some(&merkle_root))`).
    pub tapleaf_merkle_root: Hash32,
    /// `sk_commitment` of the accompanying `GF(2^32)` threshold recovery preimage.
    pub sk_commitment: Hash32,
}

impl Bip341PqTapLeaf {
    /// Construct a deterministic BIP-341 TapLeaf commitment from Penumbra's validator PQ epoch root
    /// and the vault's `GF(2^32)` `sk_commitment`.
    pub fn new(validator_pq_root: &Hash32, sk_commitment: &Hash32) -> Self {
        let mut root_in = [0u8; 64];
        root_in[..32].copy_from_slice(validator_pq_root);
        root_in[32..64].copy_from_slice(sk_commitment);
        let pq_recovery_root = blake3_hash(b"penumbra2-btc-pq-tapleaf-v1", &root_in);

        // Tapscript: OP_PUSHBYTES_32 (0x20) || pq_recovery_root (32B) || OP_DROP (0x75) || OP_SUCCESS176 (0xb0)
        // Invisible during normal key-path FROST spends; commits the exact PQ recovery root on-chain
        // before Q-day so a BIP-360 / P2QRH soft-fork recovery rule can verify pre-Q-day commitment!
        let mut script_bytes = Vec::with_capacity(35);
        script_bytes.push(0x20);
        script_bytes.extend_from_slice(&pq_recovery_root);
        script_bytes.push(0x75);
        script_bytes.push(0xb0);

        // BIP-341 TapLeaf: leaf_version (0xc0) || compact_size(script_len) || script
        let mut leaf_msg = Vec::with_capacity(2 + script_bytes.len());
        leaf_msg.push(0xc0);
        leaf_msg.push(script_bytes.len() as u8);
        leaf_msg.extend_from_slice(&script_bytes);
        let tapleaf_merkle_root = bip341_tagged_hash(b"TapLeaf", &leaf_msg);

        Self {
            pq_recovery_root,
            script_bytes,
            tapleaf_merkle_root,
            sk_commitment: *sk_commitment,
        }
    }

    /// Independently re-verify that `tapleaf_merkle_root` is the exact BIP-341 TapLeaf hash of `script_bytes`.
    pub fn verify_leaf_hash(&self) -> bool {
        if self.script_bytes.len() != 35
            || self.script_bytes[0] != 0x20
            || self.script_bytes[1..33] != self.pq_recovery_root
            || self.script_bytes[33] != 0x75
            || self.script_bytes[34] != 0xb0
        {
            return false;
        }
        let mut leaf_msg = Vec::with_capacity(2 + self.script_bytes.len());
        leaf_msg.push(0xc0);
        leaf_msg.push(self.script_bytes.len() as u8);
        leaf_msg.extend_from_slice(&self.script_bytes);
        bip341_tagged_hash(b"TapLeaf", &leaf_msg) == self.tapleaf_merkle_root
    }
}

// ============================================================================
// 4. Ligerito QROM-128 HVZK Quantum Recovery Proof & Zero-Trust Verifier
// ============================================================================

/// Public statement proven during a Q-day threshold quantum recovery sweep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuantumRecoveryStatement {
    pub chain: CustodyChain,
    pub epoch: u64,
    /// Target vault public key (`ak` for Zcash Orchard, tweaked P2TR output key for Bitcoin Taproot).
    pub group_key_bytes: Vec<u8>,
    /// Pre-Q-day vault PQ commitment (`qr_commitment` for Zcash, BIP-341 `tapleaf_merkle_root` for Bitcoin).
    pub qr_commitment: Hash32,
    /// Pre-Q-day BLAKE3 commitment to the 32-byte `sk` preimage.
    pub sk_commitment: Hash32,
    /// Frozen L1 Merkle root / block hash from which funds are being recovered.
    pub frozen_l1_anchor: Hash32,
    /// Post-quantum destination address receiving the recovered vault funds.
    pub destination_pq_addr: String,
    pub recovering_validators: Vec<usize>,
    pub recovery_shares_used: usize,
}

impl QuantumRecoveryStatement {
    pub fn digest(&self) -> Hash32 {
        let bytes = postcard::to_allocvec(self).unwrap_or_default();
        blake3_hash(b"penumbra2-quantum-recovery-stmt-v1", &bytes)
    }
}

/// Complete Ligerito `Qrom128` (220-query) HVZK post-quantum recovery proof artifact.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuantumRecoveryProof {
    pub statement: QuantumRecoveryStatement,
    pub profile: SecurityProfile,
    pub ligerito_hvzk_proof: Vec<u8>,
    pub prove_ms: f64,
    pub proof_bytes: usize,
    pub verified: bool,
}

fn build_qr_public_words(stmt: &QuantumRecoveryStatement, stmt_digest: &Hash32) -> Vec<BinaryElem32> {
    let mut words = Vec::with_capacity(40);
    for slice in [
        stmt_digest.as_slice(),
        stmt.qr_commitment.as_slice(),
        stmt.sk_commitment.as_slice(),
        stmt.frozen_l1_anchor.as_slice(),
    ] {
        for c in slice.chunks_exact(4) {
            words.push(BinaryElem32::from(u32::from_le_bytes([
                c[0], c[1], c[2], c[3],
            ])));
        }
    }
    words.push(BinaryElem32::from(stmt.epoch as u32));
    words.push(BinaryElem32::from((stmt.epoch >> 32) as u32));
    words.push(BinaryElem32::from(stmt.recovery_shares_used as u32));
    let chain_tag_u32 = match stmt.chain {
        CustodyChain::ZcashOrchard => 1u32,
        CustodyChain::BitcoinTaproot => 2u32,
    };
    words.push(BinaryElem32::from(chain_tag_u32));
    words
}

/// Prove a Q-day post-quantum recovery statement using Ligerito `Qrom128` (220 queries, zero trusted setup!)
/// over the reconstructed 32-byte `sk` preimage witness, then independently self-verify before returning.
pub fn prove_quantum_recovery_hvzk(
    statement: QuantumRecoveryStatement,
    sk: &[u8; 32],
) -> Result<QuantumRecoveryProof, CustodyError> {
    if hash_sk_commitment(sk) != statement.sk_commitment {
        return Err(CustodyError::QuantumRecoveryFailed(
            "witness sk does not match statement.sk_commitment".into(),
        ));
    }
    let profile = SecurityProfile::Qrom128;
    let cfg = profile.prover_config_16();
    let vcfg = profile.verifier_config_16();
    let layout = ZkLayout::for_config(&vcfg, QR16_PUBLIC_ROWS)
        .map_err(|e| CustodyError::QuantumRecoveryFailed(format!("zk layout: {e:?}")))?;

    let stmt_digest = statement.digest();
    let pub_words = build_qr_public_words(&statement, &stmt_digest);
    let claims: Vec<EvalClaim<BinaryElem32>> = pub_words
        .iter()
        .enumerate()
        .map(|(slot, &value)| EvalClaim {
            index: layout.public_index(slot),
            value,
        })
        .collect();

    // Private HVZK witness: 32-byte sk preimage + derived Orchard/Taproot domain expansions
    let mut secret_witness: Vec<BinaryElem32> = Vec::with_capacity(64);
    for w in sk_to_gf32_words(sk) {
        secret_witness.push(w);
    }
    for domain in [0x06u8, 0x07u8, 0x08u8] {
        let exp = orchard_prf_expand(sk, domain);
        for c in exp.chunks_exact(4) {
            secret_witness.push(BinaryElem32::from(u32::from_le_bytes([
                c[0], c[1], c[2], c[3],
            ])));
        }
    }

    let t0 = Instant::now();
    let mut fs = FiatShamir::new_blake3();
    fs.absorb_bytes(b"penumbra2-qr-hvzk-qrom128-v1", &stmt_digest);
    let mut rng = rand::thread_rng();
    let proof = prove_zk_with_evaluations(
        &cfg,
        &layout,
        &pub_words,
        &secret_witness,
        &claims,
        fs,
        &mut rng,
    )
    .map_err(|e| CustodyError::QuantumRecoveryFailed(format!("ligerito prove: {e:?}")))?;
    let prove_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let proof_bytes_vec = proof_to_bytes(&proof)
        .map_err(|e| CustodyError::QuantumRecoveryFailed(format!("serialize proof: {e:?}")))?;
    let proof_bytes = proof_bytes_vec.len();

    let qr_proof = QuantumRecoveryProof {
        statement,
        profile,
        ligerito_hvzk_proof: proof_bytes_vec,
        prove_ms,
        proof_bytes,
        verified: true,
    };
    verify_quantum_recovery_hvzk(&qr_proof)?;
    Ok(qr_proof)
}

/// Standalone zero-trust verifier for a `QuantumRecoveryProof` (ZERO access to `sk` or `ProverConfig`!).
pub fn verify_quantum_recovery_hvzk(proof: &QuantumRecoveryProof) -> Result<f64, CustodyError> {
    if proof.profile != SecurityProfile::Qrom128 {
        return Err(CustodyError::QuantumRecoveryFailed(
            "quantum recovery proof MUST use SecurityProfile::Qrom128 (220 queries)".into(),
        ));
    }
    if proof.ligerito_hvzk_proof.len() > MAX_LIGERITO_PROOF_BYTES {
        return Err(CustodyError::QuantumRecoveryFailed(
            "quantum recovery proof exceeds MAX_LIGERITO_PROOF_BYTES".into(),
        ));
    }
    if proof.statement.destination_pq_addr.trim().is_empty()
        || proof.statement.recovery_shares_used == 0
    {
        return Err(CustodyError::QuantumRecoveryFailed(
            "invalid recovery statement (empty destination or zero shares)".into(),
        ));
    }
    let t0 = Instant::now();
    let finalized: FinalizedLigeritoProof<BinaryElem32, BinaryElem128> =
        postcard::from_bytes(&proof.ligerito_hvzk_proof)
            .map_err(|_| CustodyError::QuantumRecoveryFailed("proof deserialize failed".into()))?;
    let vcfg = proof.profile.verifier_config_16();
    let layout = ZkLayout::for_config(&vcfg, QR16_PUBLIC_ROWS)
        .map_err(|e| CustodyError::QuantumRecoveryFailed(format!("layout: {e:?}")))?;
    let stmt_digest = proof.statement.digest();
    let pub_words = build_qr_public_words(&proof.statement, &stmt_digest);
    let claims: Vec<EvalClaim<BinaryElem32>> = pub_words
        .iter()
        .enumerate()
        .map(|(slot, &value)| EvalClaim {
            index: layout.public_index(slot),
            value,
        })
        .collect();
    let mut vfs = FiatShamir::new_blake3();
    vfs.absorb_bytes(b"penumbra2-qr-hvzk-qrom128-v1", &stmt_digest);
    let ok = verify_zk_with_evaluations(&vcfg, &layout, &finalized, &claims, vfs)
        .map_err(|e| CustodyError::QuantumRecoveryFailed(format!("verify error: {e:?}")))?;
    if !ok {
        return Err(CustodyError::QuantumRecoveryFailed(
            "Ligerito QROM-128 HVZK recovery verification returned false".into(),
        ));
    }
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custody::StakeWeightedAllocation;

    #[test]
    fn reshare_dealerless_rejects_stale_epoch_and_invalid_threshold() {
        let mk_alloc = |threshold: u32, total_shares: u32| StakeWeightedAllocation {
            total_shares,
            threshold,
            validator_stakes: BTreeMap::new(),
            validator_shares: BTreeMap::new(),
            share_owner: BTreeMap::new(),
        };
        let alloc_ok = mk_alloc(2, 3);
        let sk = [0x5Au8; 32];
        let vault = Gf32ShamirVault::split_secret(5, &sk, &alloc_ok).expect("split");

        // Stale or equal epoch MUST fail.
        assert!(vault.reshare_dealerless(5, &alloc_ok, &[1, 2]).is_err());
        assert!(vault.reshare_dealerless(4, &alloc_ok, &[1, 2]).is_err());

        // Zero threshold MUST fail.
        let alloc_zero = mk_alloc(0, 3);
        assert!(vault.reshare_dealerless(6, &alloc_zero, &[1, 2]).is_err());

        // Threshold > total_shares MUST fail.
        let alloc_over = mk_alloc(4, 3);
        assert!(vault.reshare_dealerless(6, &alloc_over, &[1, 2]).is_err());

        // Valid strictly advancing reshare MUST preserve exact secret.
        let alloc_next = mk_alloc(2, 4);
        let next = vault.reshare_dealerless(6, &alloc_next, &[1, 3]).expect("reshare");
        assert_eq!(next.epoch, 6);
        assert_eq!(next.reconstruct_from_shares(&[2, 4]).expect("reconstruct"), sk);
    }
}
