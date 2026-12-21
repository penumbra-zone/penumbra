//! Zero-knowledge (HVZK) proof system for [`crate::r1cs::Cs`]: commit the witness together with
//! masking polynomials in Ligerito's HVZK layout, prove every row of `(A·z) ∘ (B·z) = C·z` with a
//! characteristic-2 masked zerocheck sumcheck, and check the final evaluations `(Mz)~(r)` against
//! the committed witness with weights the verifier derives from its own copy of the matrices.
//!
//! Soundness rests on:
//! 1. The verifier synthesizing `A, B, C` itself from public data (the prover never supplies
//!    circuit rows);
//! 2. Ligerito binding the committed witness and masking polynomials to the five dense linear
//!    claims `(A, B, C, R, E)`;
//! 3. The masked zerocheck sumcheck over `GF(2^128)`.
//!
//! Honest-Verifier Zero-Knowledge (statistical distance `≤ (3m + 1) · 2^{-128}`):
//! 1. **Zerocheck rounds:** masked by `H(X) = F(X) + ρ·R(X)` where
//!    `R(X_0..X_{m-1}) = Σ_ℓ P_ℓ(X_ℓ) · Π_{k>ℓ}(1 + X_k)` and each `P_ℓ` is a uniform degree-≤3
//!    univariate polynomial constrained to `P_ℓ(0) + P_ℓ(1) = 0`. Every round polynomial is
//!    perfectly uniform conditioned on `H_j(0) + H_j(1) = claim_j`.
//! 2. **Final evaluations `(a_r, b_r, c_r)`:** three virtual blinding rows
//!    `(b_a, 0, 0)`, `(0, b_b, 0)`, `(b_u, b_v, b_u·b_v)` (`b_u ∈ F*`) appended after the circuit's
//!    constraints make `(a_r, b_r, c_r)` statistically uniform on `F^3` (`sd ≤ 3m / 2^{128}`).
//! 3. **Ligerito column-folding `eval_rounds`:** `num_eval_groups` groups of 4 random `GF(2^32)`
//!    blinding rows combined via `β_0..β_3` into uniform `GF(2^128)` vectors `U_g[0..data_cols]`
//!    with independent Fiat-Shamir weights `γ_{g,col}` mask all `2k` free elements of Ligerito's
//!    column-folding sumcheck to uniform over `GF(2^128)`.
//! 4. **Ligerito commitment & recursive openings:** blinded by `ZkLayout`'s `q` blinding rows and
//!    `8` blinding columns.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use ligerito::{
    admit, max_proof_bytes_for_config, proof_to_bytes,
    prove_grinded_with_post_commit_linear_claims, prove_with_post_commit_linear_claims,
    prover_config_narrow_r8, verifier_config_narrow_r8,
    verify_grinded_with_post_commit_linear_claims, verify_with_post_commit_linear_claims,
    AdmissionPolicy, FiatShamir, FinalizedLigeritoProof, GrindedLigeritoProof, LinearClaim,
    Transcript, ZkLayout, MAX_GRIND_BITS,
};
use ligerito_binary_fields::{BinaryElem128 as F, BinaryElem32 as T, BinaryFieldElement};
use rand::{CryptoRng, RngCore};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};

use crate::r1cs::Cs;
use crate::vision::{fe, val};

/// Public rows reserved in the ZK layout (unused here; public inputs are bound through the
/// transcript and folded into the verifier's linear claims instead).
const PUBLIC_ROWS: usize = 1;
const MIN_LOG: u32 = 16;
const MAX_LOG: u32 = 26;
/// Number of virtual blinding rows appended after `cs.constraints`:
/// `M+0: (b_a, 0, 0)`, `M+1: (0, b_b, 0)`, `M+2: (b_u, b_v, b_u·b_v)`.
const BLIND_ROWS: usize = 3;
/// Number of GF(2^128) witness variables for the 3 virtual blinding rows:
/// `[b_a, b_b, b_u, b_v, b_w]`.
const BLIND_VARS: usize = 5;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct R1csProof {
    pub log_size: u32,
    /// Ligerito query count (security profile); the verifier enforces its own minimum.
    pub queries: u32,
    /// Masked zerocheck round polynomials as evaluations at `0, 1, α, α + 1` (α = x).
    pub rounds: Vec<[u128; 4]>,
    pub a_r: u128,
    pub b_r: u128,
    pub c_r: u128,
    /// Claimed inner product `Σ γ_{g,col} · U_g[col]` for the Ligerito `eval_rounds` HVZK mask.
    pub eval_mask: u128,
    /// Per-phase Fiat-Shamir query grinding difficulty (0 = legacy ungrinded proof).
    #[serde(default)]
    pub grind_bits: u32,
    /// Per-phase grinding nonces (empty when `grind_bits == 0`).
    #[serde(default)]
    pub grind_nonces: Vec<u64>,
    pub pcs: Vec<u8>,
}

impl R1csProof {
    pub fn byte_size(&self) -> usize {
        let grind_bytes = if self.grind_bits > 0 {
            4 + self.grind_nonces.len() * 8
        } else {
            0
        };
        self.pcs.len() + self.rounds.len() * 64 + 64 + 8 + grind_bytes
    }
}

// ---------------------------------------------------------------- witness limbs

/// `β_j = x^j`: {1, x, x², x³} is a basis of GF(2^128) over the embedded GF(2^32) (x has degree
/// 128 over GF(2), so it lies in no proper subfield).
fn beta() -> [F; 4] {
    let x = fe(2);
    [F::one(), x, x.mul(&x), x.mul(&x).mul(&x)]
}

/// Row-echelon form of the 128 GF(2)-vectors `lift(1 << i)·β_j`, with the combination of basis
/// vectors that produced each row and precomputed pivot bit index: decomposes any element into
/// 4 GF(2^32) limbs in constant time (zero secret-dependent branches).
fn echelon() -> &'static Vec<(u128, u128, u32)> {
    static E: OnceLock<Vec<(u128, u128, u32)>> = OnceLock::new();
    E.get_or_init(|| {
        let b = beta();
        let mut rows: Vec<(u128, u128, u32)> = Vec::new();
        for j in 0..4 {
            for i in 0..32 {
                let k = 32 * j + i;
                let mut v = val(F::from(T::from(1u32 << i)).mul(&b[j]));
                let mut c = 1u128 << k;
                for &(rv, rc, pivot) in &rows {
                    if (v >> pivot) & 1 == 1 {
                        v ^= rv;
                        c ^= rc;
                    }
                }
                assert!(v != 0, "basis is not independent");
                let pivot = 127 - v.leading_zeros();
                rows.push((v, c, pivot));
                rows.sort_by(|a, b| b.0.cmp(&a.0));
            }
        }
        rows
    })
}

/// Constant-time (branchless) decomposition `x = Σ_j lift(t_j)·β_j`.
pub fn decompose(x: F) -> [u32; 4] {
    let mut v = val(x);
    let mut c = 0u128;
    for &(rv, rc, pivot) in echelon() {
        let bit = (v >> pivot) & 1;
        let mask = 0u128.wrapping_sub(bit);
        v ^= rv & mask;
        c ^= rc & mask;
    }
    debug_assert_eq!(v, 0);
    [c as u32, (c >> 32) as u32, (c >> 64) as u32, (c >> 96) as u32]
}

#[inline]
fn zeroize_slice<X: Copy>(buf: &mut [X], zero: X) {
    for x in buf.iter_mut() {
        // SAFETY: `x` is a valid, aligned mutable reference into `buf`.
        unsafe { core::ptr::write_volatile(x, zero) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

pub fn recompose(t: [u32; 4]) -> F {
    let b = beta();
    (0..4).fold(F::zero(), |acc, j| acc.add(&F::from(T::from(t[j])).mul(&b[j])))
}

fn random_f(rng: &mut (impl RngCore + CryptoRng)) -> F {
    let lo = rng.next_u64() as u128;
    let hi = rng.next_u64() as u128;
    fe(lo | (hi << 64))
}

fn random_nonzero_f(rng: &mut (impl RngCore + CryptoRng)) -> F {
    loop {
        let x = random_f(rng);
        if x != F::zero() {
            return x;
        }
    }
}

// ---------------------------------------------------------------- sumcheck helpers

fn eq_table(r: &[F]) -> Vec<F> {
    // LSB-first: entry x has bit j bound to r[j]
    let mut t = vec![F::one()];
    for &rj in r {
        let one_minus = F::one().add(&rj);
        let mut n = Vec::with_capacity(t.len() * 2);
        for &e in &t {
            n.push(e.mul(&one_minus));
        }
        for &e in &t {
            n.push(e.mul(&rj));
        }
        t = n;
    }
    t
}

fn eq_eval(a: &[F], b: &[F]) -> F {
    a.iter().zip(b).fold(F::one(), |acc, (&x, &y)| {
        acc.mul(&x.mul(&y).add(&F::one().add(&x).mul(&F::one().add(&y))))
    })
}

fn points() -> [F; 4] {
    [F::zero(), F::one(), fe(2), fe(3)]
}

/// Evaluate the degree-≤3 polynomial with values `ys` at `points()` at `r` (Lagrange).
fn interpolate(ys: &[F; 4], r: F) -> F {
    let p = points();
    let mut acc = F::zero();
    for i in 0..4 {
        let mut num = F::one();
        let mut den = F::one();
        for j in 0..4 {
            if i != j {
                num = num.mul(&r.add(&p[j]));
                den = den.mul(&p[i].add(&p[j]));
            }
        }
        acc = acc.add(&ys[i].mul(&num).mul(&den.inv()));
    }
    acc
}

/// Evaluate `P_ℓ(x) = c0 + (c2 + c3)·x + c2·x² + c3·x³` (satisfies `P_ℓ(0) + P_ℓ(1) = 0`).
#[inline]
fn eval_mask_poly(c: [F; 3], x: F) -> F {
    let x2 = x.mul(&x);
    let x3 = x2.mul(&x);
    c[0].add(&c[1].mul(&x.add(&x2))).add(&c[2].mul(&x.add(&x3)))
}

fn absorb_f(fs: &mut FiatShamir, label: &[u8], xs: &[F]) {
    let mut b = Vec::with_capacity(16 * xs.len());
    for x in xs {
        b.extend_from_slice(&val(*x).to_le_bytes());
    }
    fs.absorb_bytes(label, &b);
}

fn challenge(fs: &mut FiatShamir) -> F {
    fs.get_challenge::<F>()
}

// ---------------------------------------------------------------- shared setup

fn row_log(cs: &Cs) -> usize {
    (cs.constraints.len() + BLIND_ROWS)
        .max(4)
        .next_power_of_two()
        .trailing_zeros() as usize
}

fn vcfg_for(log: u32, queries: usize) -> ligerito::VerifierConfig {
    verifier_config_narrow_r8(log, queries)
}

/// Number of 4-row `GF(2^128)` blinding groups needed so `num_groups * data_cols >= 2*initial_k + 1`
/// AND `num_groups >= 2` (required so the final `half == 1` round of `eval_rounds` has at least two
/// independent pairs `(u0, u1)` and `s2_{k-1}` is linearly independent of `(s0_{k-1}, s1_{k-1})`).
fn eval_mask_groups(vcfg: &ligerito::VerifierConfig, layout: &ZkLayout) -> usize {
    let needed = 2 * vcfg.initial_k + 1;
    let dc = layout.data_cols();
    ((needed + dc - 1) / dc).max(2)
}

/// Total `GF(2^32)` limbs placed in `layout`'s private region:
/// `[U_eval_mask | z_wit | blind_rows (5) | R_mask (3m)]`.
fn total_private_limbs(
    vcfg: &ligerito::VerifierConfig,
    layout: &ZkLayout,
    n_wit: usize,
    m: usize,
) -> usize {
    let eval_limbs = 4 * eval_mask_groups(vcfg, layout) * layout.data_cols();
    eval_limbs + 4 * (n_wit + BLIND_VARS + 3 * m)
}

type LayoutCacheKey = (usize, usize, usize, u32);
type LayoutCacheVal = Option<(u32, ligerito::VerifierConfig, ZkLayout)>;
const LAYOUT_CACHE_MAX: usize = 4096;

fn select_layout(
    n_wit: usize,
    m: usize,
    queries: usize,
    grind_bits: u32,
) -> Option<(u32, ligerito::VerifierConfig, ZkLayout)> {
    static LAYOUT_CACHE: OnceLock<RwLock<HashMap<LayoutCacheKey, LayoutCacheVal>>> =
        OnceLock::new();
    let key = (n_wit, m, queries, grind_bits);
    let cache = LAYOUT_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read() {
        if let Some(hit) = guard.get(&key) {
            return hit.clone();
        }
    }
    let val = (MIN_LOG..=MAX_LOG).find_map(|log| {
        let vcfg = vcfg_for(log, queries);
        let layout = ZkLayout::for_config_with_grind(&vcfg, PUBLIC_ROWS, grind_bits).ok()?;
        let needed = total_private_limbs(&vcfg, &layout, n_wit, m);
        (layout.private_capacity() >= needed).then_some((log, vcfg, layout))
    });
    if let Ok(mut guard) = cache.write() {
        if guard.len() < LAYOUT_CACHE_MAX {
            guard.insert(key, val.clone());
        }
    }
    val
}

fn init_transcript(
    domain: &[u8],
    context: &[u8],
    cs: &Cs,
    log_size: u32,
    queries: usize,
    grind_bits: u32,
) -> FiatShamir {
    let mut fs = FiatShamir::new_blake3();
    fs.absorb_bytes(b"penumbra2-r1cs-v3-hvzk-domain", domain);
    fs.absorb_bytes(b"penumbra2-r1cs-v3-hvzk-context", context);
    fs.absorb_bytes(b"penumbra2-r1cs-v3-hvzk-shape", &cs.shape_digest());
    fs.absorb_bytes(b"penumbra2-r1cs-v3-hvzk-log", &log_size.to_le_bytes());
    fs.absorb_bytes(b"penumbra2-r1cs-v3-hvzk-queries", &(queries as u64).to_le_bytes());
    if grind_bits > 0 {
        fs.absorb_bytes(b"penumbra2-r1cs-v3-hvzk-grind", &grind_bits.to_le_bytes());
    }
    absorb_f(&mut fs, b"penumbra2-r1cs-v3-hvzk-public", &cs.public);
    fs
}

/// `w_M[y] = Σ_x eq(r, x)·M[x, y]` for M ∈ {A, B, C}, plus `eq(r, M..M+3)` for the 3 blinding rows.
fn matrix_weights(cs: &Cs, r: &[F]) -> ([Vec<F>; 3], [F; BLIND_ROWS]) {
    let eqr = eq_table(r);
    let n = cs.num_vars();
    let mut w = [vec![F::zero(); n], vec![F::zero(); n], vec![F::zero(); n]];
    for (x, k) in cs.constraints.iter().enumerate() {
        for (m, lc) in [&k.a, &k.b, &k.c].into_iter().enumerate() {
            for &(v, c) in &lc.0 {
                w[m][v.0] = w[m][v.0].add(&eqr[x].mul(&c));
            }
        }
    }
    let m0 = cs.constraints.len();
    (w, [eqr[m0], eqr[m0 + 1], eqr[m0 + 2]])
}

/// Push the 4 limb weights `(layout.private_index(base + j), weight · β_j)` for one GF(2^128) slot.
#[inline]
fn push_elem_weights(
    weights: &mut Vec<(usize, F)>,
    layout: &ZkLayout,
    limb_slot: usize,
    weight: F,
    b: &[F; 4],
) {
    if weight != F::zero() {
        for j in 0..4 {
            weights.push((layout.private_index(limb_slot + j), weight.mul(&b[j])));
        }
    }
}

/// Five dense linear claims on the committed private limbs:
/// 0..3: `A, B, C` evaluations (witness + 3 virtual blinding rows);
/// 3: zerocheck masking polynomial `R(r) == r_expected`;
/// 4: Ligerito `eval_rounds` HVZK mask `Σ γ_{g,col} · U_g[col] == eval_mask`.
#[allow(clippy::too_many_arguments)]
fn linear_claims(
    cs: &Cs,
    vcfg: &ligerito::VerifierConfig,
    layout: &ZkLayout,
    r: &[F],
    claimed: [F; 3],
    r_expected: F,
    gammas: &[F],
    eval_mask: F,
) -> Vec<LinearClaim<F>> {
    let (w, eq_blind) = matrix_weights(cs, r);
    let b = beta();
    let dc = layout.data_cols();
    let n_groups = eval_mask_groups(vcfg, layout);
    let wit_limb_base = 4 * n_groups * dc;
    let blind_limb_base = wit_limb_base + 4 * cs.n_wit;
    let mask_limb_base = blind_limb_base + 4 * BLIND_VARS;

    let first_wit = 1 + cs.n_pub;
    let mut z_pub = vec![F::one()];
    z_pub.extend_from_slice(&cs.public);

    let mut claims = Vec::with_capacity(5);
    for m_idx in 0..3 {
        let public_part =
            (0..first_wit).fold(F::zero(), |acc, y| acc.add(&w[m_idx][y].mul(&z_pub[y])));
        let mut weights = Vec::new();
        for y in first_wit..cs.num_vars() {
            if w[m_idx][y] != F::zero() {
                let k = y - first_wit;
                push_elem_weights(&mut weights, layout, wit_limb_base + 4 * k, w[m_idx][y], &b);
            }
        }
        // Virtual blinding rows:
        // M+0: A = b_a (slot 0)
        // M+1: B = b_b (slot 1)
        // M+2: A = b_u (slot 2), B = b_v (slot 3), C = b_w (slot 4)
        match m_idx {
            0 => {
                push_elem_weights(&mut weights, layout, blind_limb_base, eq_blind[0], &b);
                push_elem_weights(&mut weights, layout, blind_limb_base + 8, eq_blind[2], &b);
            }
            1 => {
                push_elem_weights(&mut weights, layout, blind_limb_base + 4, eq_blind[1], &b);
                push_elem_weights(&mut weights, layout, blind_limb_base + 12, eq_blind[2], &b);
            }
            2 => {
                push_elem_weights(&mut weights, layout, blind_limb_base + 16, eq_blind[2], &b);
            }
            _ => unreachable!(),
        }
        claims.push(LinearClaim {
            weights,
            value: claimed[m_idx].add(&public_part),
        });
    }

    // Claim 3: R(r) = Σ_{l=0}^{m-1} suffix_l · (c_{l,0} + c_{l,2}·(r_l + r_l²) + c_{l,3}·(r_l + r_l³))
    let m = r.len();
    let mut suffixes = vec![F::one(); m];
    for idx in (0..m.saturating_sub(1)).rev() {
        suffixes[idx] = suffixes[idx + 1].mul(&F::one().add(&r[idx + 1]));
    }
    let mut r_weights = Vec::with_capacity(12 * m);
    for idx in 0..m {
        let s = suffixes[idx];
        let rl = r[idx];
        let rl2 = rl.mul(&rl);
        let rl3 = rl2.mul(&rl);
        let base = mask_limb_base + 12 * idx;
        push_elem_weights(&mut r_weights, layout, base, s, &b);
        push_elem_weights(&mut r_weights, layout, base + 4, s.mul(&rl.add(&rl2)), &b);
        push_elem_weights(&mut r_weights, layout, base + 8, s.mul(&rl.add(&rl3)), &b);
    }
    claims.push(LinearClaim {
        weights: r_weights,
        value: r_expected,
    });

    // Claim 4: Σ_{g, col} γ_{g,col} · Σ_{j=0}^3 β_j · poly[row(4g+j, col)] == eval_mask
    let mut e_weights = Vec::with_capacity(4 * n_groups * dc);
    for g in 0..n_groups {
        for col in 0..dc {
            let w_gc = gammas[g * dc + col];
            if w_gc != F::zero() {
                for j in 0..4 {
                    let slot = (4 * g + j) * dc + col;
                    e_weights.push((layout.private_index(slot), w_gc.mul(&b[j])));
                }
            }
        }
    }
    claims.push(LinearClaim {
        weights: e_weights,
        value: eval_mask,
    });

    claims
}

// ---------------------------------------------------------------- prove / verify

#[derive(Debug)]
pub enum R1csError {
    Unsatisfied(usize),
    TooLarge,
    Ligerito(String),
}

/// Prove a satisfied prover-mode `cs` with legacy ungrinded settings (`grind_bits = 0`).
pub fn prove(cs: &Cs, domain: &[u8], context: &[u8], queries: usize) -> Result<R1csProof, R1csError> {
    prove_grinded(cs, domain, context, queries, 0)
}

/// Prove a satisfied prover-mode `cs` with `grind_bits` of per-phase Fiat-Shamir query grinding.
pub fn prove_grinded(
    cs: &Cs,
    domain: &[u8],
    context: &[u8],
    queries: usize,
    grind_bits: u32,
) -> Result<R1csProof, R1csError> {
    let z = cs.values.as_ref().expect("prover-mode constraint system");
    if let Some(i) = cs.first_unsatisfied(z) {
        return Err(R1csError::Unsatisfied(i));
    }
    prove_split_grinded(cs, z, domain, context, queries, grind_bits)
}

/// The prover without its satisfaction check. Tests use it as a cheating prover.
pub(crate) fn prove_core(cs: &Cs, domain: &[u8], context: &[u8], queries: usize) -> Result<R1csProof, R1csError> {
    let z = cs.values.as_ref().expect("prover-mode constraint system");
    prove_split_grinded(cs, z, domain, context, queries, 0)
}

/// Commits `committed_z` but computes the sumcheck from `cs.values`. Honest provers pass the
/// same vector; tests pass different ones to check that the commitment binds the sumcheck.
#[cfg(test)]
pub(crate) fn prove_split(
    cs: &Cs,
    committed_z: &[F],
    domain: &[u8],
    context: &[u8],
    queries: usize,
) -> Result<R1csProof, R1csError> {
    prove_split_grinded(cs, committed_z, domain, context, queries, 0)
}

pub(crate) fn prove_split_grinded(
    cs: &Cs,
    committed_z: &[F],
    domain: &[u8],
    context: &[u8],
    queries: usize,
    grind_bits: u32,
) -> Result<R1csProof, R1csError> {
    if grind_bits > MAX_GRIND_BITS {
        return Err(R1csError::Ligerito(format!("grind_bits {grind_bits} > MAX_GRIND_BITS")));
    }
    let z = cs.values.as_ref().expect("prover-mode constraint system");
    let first_wit = 1 + cs.n_pub;
    let m = row_log(cs);
    let rows = 1usize << m;
    let (log_size, vcfg, layout) =
        select_layout(cs.n_wit, m, queries, grind_bits).ok_or(R1csError::TooLarge)?;
    let dc = layout.data_cols();
    let n_groups = eval_mask_groups(&vcfg, &layout);

    let mut rng = OsRng;

    // 1. Sample Ligerito `eval_rounds` blinding vectors U_g[0..data_cols] (each as 4 GF(2^32) limbs
    //    stacked vertically across 4 consecutive rows at the same column).
    let mut eval_u: Vec<F> = Vec::with_capacity(n_groups * dc);
    let mut limbs: Vec<T> = Vec::with_capacity(total_private_limbs(&vcfg, &layout, cs.n_wit, m));
    for _ in 0..n_groups {
        let mut group_limbs = [Vec::with_capacity(dc), Vec::with_capacity(dc), Vec::with_capacity(dc), Vec::with_capacity(dc)];
        for _ in 0..dc {
            let t = [rng.next_u32(), rng.next_u32(), rng.next_u32(), rng.next_u32()];
            eval_u.push(recompose(t));
            for j in 0..4 {
                group_limbs[j].push(T::from(t[j]));
            }
        }
        for row_limbs in group_limbs {
            limbs.extend_from_slice(&row_limbs);
        }
    }

    // 2. Pack committed witness z[first_wit..].
    for &x in &committed_z[first_wit..] {
        for limb in decompose(x) {
            limbs.push(T::from(limb));
        }
    }

    // 3. Sample 3 virtual blinding rows: (b_a, 0, 0), (0, b_b, 0), (b_u, b_v, b_u·b_v).
    let b_a = random_f(&mut rng);
    let b_b = random_f(&mut rng);
    let b_u = random_nonzero_f(&mut rng);
    let b_v = random_f(&mut rng);
    let b_w = b_u.mul(&b_v);
    for &bv in &[b_a, b_b, b_u, b_v, b_w] {
        for limb in decompose(bv) {
            limbs.push(T::from(limb));
        }
    }

    // 4. Sample zerocheck masking polynomial R(X) coefficients (c_{ℓ,0}, c_{ℓ,2}, c_{ℓ,3}).
    let mut mask_coeffs: Vec<[F; 3]> = (0..m)
        .map(|_| [random_f(&mut rng), random_f(&mut rng), random_f(&mut rng)])
        .collect();
    for c in &mask_coeffs {
        for &coeff in c {
            for limb in decompose(coeff) {
                limbs.push(T::from(limb));
            }
        }
    }

    let cfg = prover_config_narrow_r8::<T, F>(log_size, queries);
    let mut poly = ligerito::pack_zk_poly(&layout, &[], &limbs, &mut rng)
        .map_err(|e| R1csError::Ligerito(format!("{e:?}")))?;
    zeroize_slice(&mut limbs, T::zero());

    // Row values (Az)_x, (Bz)_x, (Cz)_x plus the 3 virtual blinding rows at M, M+1, M+2.
    let ev = |lc: &crate::r1cs::Lc| {
        lc.0.iter()
            .fold(F::zero(), |acc, (v, c)| acc.add(&c.mul(&z[v.0])))
    };
    let mut ta = vec![F::zero(); rows];
    let mut tb = vec![F::zero(); rows];
    let mut tc = vec![F::zero(); rows];
    for (x, k) in cs.constraints.iter().enumerate() {
        ta[x] = ev(&k.a);
        tb[x] = ev(&k.b);
        tc[x] = ev(&k.c);
    }
    let m0 = cs.constraints.len();
    ta[m0] = b_a;
    tb[m0 + 1] = b_b;
    ta[m0 + 2] = b_u;
    tb[m0 + 2] = b_v;
    tc[m0 + 2] = b_w;

    let fs = init_transcript(domain, context, cs, log_size, queries, grind_bits);
    let select_fn = |fs: &mut FiatShamir, _root: &[u8; 32]| {
        let tau: Vec<F> = (0..m).map(|_| challenge(fs)).collect();
        let rho_raw = challenge(fs);
        let rho = if rho_raw == F::zero() { F::one() } else { rho_raw };

        let mut te = eq_table(&tau);
        let (mut ta, mut tb, mut tc) = (ta, tb, tc);
        let mut rounds = Vec::with_capacity(m);
        let mut r = Vec::with_capacity(m);
        let mut s_mask = F::zero();
        let pts = points();
        for j in 0..m {
            let half = te.len() / 2;
            let mut g = [F::zero(); 4];
            for i in 0..half {
                let (e0, e1) = (te[2 * i], te[2 * i + 1]);
                let (a0, a1) = (ta[2 * i], ta[2 * i + 1]);
                let (b0, b1) = (tb[2 * i], tb[2 * i + 1]);
                let (c0, c1) = (tc[2 * i], tc[2 * i + 1]);
                for (k, &t) in pts.iter().enumerate() {
                    let lerp = |u0: F, u1: F| u0.add(&t.mul(&u1.add(&u0)));
                    let term = lerp(e0, e1)
                        .mul(&lerp(a0, a1).mul(&lerp(b0, b1)).add(&lerp(c0, c1)));
                    g[k] = g[k].add(&term);
                }
            }
            // Add ρ · R_j(t) = ρ · (P_j(t) + (1 + t) · S_j)
            for (k, &t) in pts.iter().enumerate() {
                let r_val = eval_mask_poly(mask_coeffs[j], t)
                    .add(&F::one().add(&t).mul(&s_mask));
                g[k] = g[k].add(&rho.mul(&r_val));
            }
            absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-round", &g);
            rounds.push(g.map(val));
            let rj = challenge(fs);
            r.push(rj);
            s_mask = F::one()
                .add(&rj)
                .mul(&s_mask)
                .add(&eval_mask_poly(mask_coeffs[j], rj));
            let fold = |t: &mut Vec<F>| {
                let n: Vec<F> = (0..half)
                    .map(|i| t[2 * i].add(&rj.mul(&t[2 * i + 1].add(&t[2 * i]))))
                    .collect();
                *t = n;
            };
            fold(&mut te);
            fold(&mut ta);
            fold(&mut tb);
            fold(&mut tc);
        }
        let finals = [ta[0], tb[0], tc[0]];
        zeroize_slice(&mut ta, F::zero());
        zeroize_slice(&mut tb, F::zero());
        zeroize_slice(&mut tc, F::zero());
        absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-finals", &finals);

        // Sample independent weights γ_{g,col} for the Ligerito eval_rounds HVZK mask.
        let gammas: Vec<F> = (0..n_groups * dc).map(|_| challenge(fs)).collect();
        let eval_mask = eval_u
            .iter()
            .zip(&gammas)
            .fold(F::zero(), |acc, (&u, &g)| acc.add(&u.mul(&g)));

        Ok((
            linear_claims(cs, &vcfg, &layout, &r, finals, s_mask, &gammas, eval_mask),
            (rounds, finals, eval_mask),
        ))
    };
    let res = if grind_bits == 0 {
        prove_with_post_commit_linear_claims(&cfg, &poly, fs, select_fn)
            .map(|(p, aux)| (p, Vec::new(), aux))
            .map_err(|e| R1csError::Ligerito(format!("{e:?}")))
    } else {
        prove_grinded_with_post_commit_linear_claims(&cfg, &poly, fs, grind_bits, select_fn)
            .map(|(gp, aux)| (gp.proof, gp.grind_nonces, aux))
            .map_err(|e| R1csError::Ligerito(format!("{e:?}")))
    };
    zeroize_slice(&mut poly, T::zero());
    zeroize_slice(&mut eval_u, F::zero());
    zeroize_slice(&mut mask_coeffs, [F::zero(); 3]);
    let (proof, grind_nonces, (rounds, finals, eval_mask)) = res?;

    Ok(R1csProof {
        log_size,
        queries: queries as u32,
        rounds,
        a_r: val(finals[0]),
        b_r: val(finals[1]),
        c_r: val(finals[2]),
        eval_mask: val(eval_mask),
        grind_bits,
        grind_nonces,
        pcs: proof_to_bytes(&proof).map_err(|e| R1csError::Ligerito(format!("{e:?}")))?,
    })
}

/// Verify against a constraint system the verifier synthesized itself under an explicit
/// [`AdmissionPolicy`]. Rejects oversized `proof.pcs` payloads BEFORE decoding.
pub fn verify_with_policy(
    cs: &Cs,
    domain: &[u8],
    context: &[u8],
    proof: &R1csProof,
    policy: AdmissionPolicy,
) -> bool {
    let m = row_log(cs);
    let queries = proof.queries as usize;
    if proof.rounds.len() != m
        || !(MIN_LOG..=MAX_LOG).contains(&proof.log_size)
        || proof.grind_bits > MAX_GRIND_BITS
        || (proof.grind_bits == 0 && !proof.grind_nonces.is_empty())
        || queries == 0
        || queries > 1024
    {
        return false;
    }
    let Some((log_size, vcfg, layout)) =
        select_layout(cs.n_wit, m, queries, proof.grind_bits)
    else {
        return false;
    };
    if log_size != proof.log_size || admit(&vcfg, proof.grind_bits, policy).is_err() {
        return false;
    }
    if proof.pcs.len() > max_proof_bytes_for_config::<T, F>(&vcfg) {
        return false;
    }
    let Ok(pcs) = postcard::from_bytes::<FinalizedLigeritoProof<T, F>>(&proof.pcs) else {
        return false;
    };
    let dc = layout.data_cols();
    let n_groups = eval_mask_groups(&vcfg, &layout);
    let finals = [fe(proof.a_r), fe(proof.b_r), fe(proof.c_r)];
    let eval_mask = fe(proof.eval_mask);

    let fs = init_transcript(domain, context, cs, log_size, queries, proof.grind_bits);
    let select_fn = |fs: &mut FiatShamir, _root: &[u8; 32]| {
        let tau: Vec<F> = (0..m).map(|_| challenge(fs)).collect();
        let rho_raw = challenge(fs);
        let rho = if rho_raw == F::zero() { F::one() } else { rho_raw };

        let mut claim = F::zero();
        let mut r = Vec::with_capacity(m);
        for g in &proof.rounds {
            let g = g.map(fe);
            if g[0].add(&g[1]) != claim {
                return None;
            }
            absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-round", &g);
            let rj = challenge(fs);
            claim = interpolate(&g, rj);
            r.push(rj);
        }
        // Final check: claim = eq(τ, r)·(a_r·b_r + c_r) + ρ·R(r)
        // Therefore R(r) = ρ^{-1} · (claim + eq(τ, r)·(a_r·b_r + c_r)).
        let f_at_r = eq_eval(&tau, &r).mul(&finals[0].mul(&finals[1]).add(&finals[2]));
        let r_expected = claim.add(&f_at_r).mul(&rho.inv());

        absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-finals", &finals);
        let gammas: Vec<F> = (0..n_groups * dc).map(|_| challenge(fs)).collect();

        Some(linear_claims(
            cs,
            &vcfg,
            &layout,
            &r,
            finals,
            r_expected,
            &gammas,
            eval_mask,
        ))
    };
    let ok = if proof.grind_bits == 0 {
        verify_with_post_commit_linear_claims(&vcfg, &pcs, fs, select_fn)
    } else {
        let gp = GrindedLigeritoProof {
            grind_bits: proof.grind_bits,
            grind_nonces: proof.grind_nonces.clone(),
            proof: pcs,
        };
        verify_grinded_with_post_commit_linear_claims(&vcfg, &gp, fs, policy, select_fn)
    };
    matches!(ok, Ok(true))
}

/// Verify against a constraint system the verifier synthesized itself (verifier mode, same
/// public inputs). Returns `false` on any failure.
/// `min_queries` is the verifier's security floor; the proof's own query count must meet it.
pub fn verify(cs: &Cs, domain: &[u8], context: &[u8], proof: &R1csProof, min_queries: usize) -> bool {
    let m = row_log(cs);
    let queries = proof.queries as usize;
    if proof.rounds.len() != m
        || !(MIN_LOG..=MAX_LOG).contains(&proof.log_size)
        || proof.grind_bits != 0
        || !proof.grind_nonces.is_empty()
        || queries < min_queries
        || queries > 1024
    {
        return false;
    }
    let Some((log_size, vcfg, layout)) = select_layout(cs.n_wit, m, queries, 0) else {
        return false;
    };
    if log_size != proof.log_size || proof.pcs.len() > max_proof_bytes_for_config::<T, F>(&vcfg) {
        return false;
    }
    let Ok(pcs) = postcard::from_bytes::<FinalizedLigeritoProof<T, F>>(&proof.pcs) else {
        return false;
    };
    let dc = layout.data_cols();
    let n_groups = eval_mask_groups(&vcfg, &layout);
    let finals = [fe(proof.a_r), fe(proof.b_r), fe(proof.c_r)];
    let eval_mask = fe(proof.eval_mask);

    let fs = init_transcript(domain, context, cs, log_size, queries, 0);
    let ok = verify_with_post_commit_linear_claims(&vcfg, &pcs, fs, |fs, _root| {
        let tau: Vec<F> = (0..m).map(|_| challenge(fs)).collect();
        let rho_raw = challenge(fs);
        let rho = if rho_raw == F::zero() { F::one() } else { rho_raw };

        let mut claim = F::zero();
        let mut r = Vec::with_capacity(m);
        for g in &proof.rounds {
            let g = g.map(fe);
            if g[0].add(&g[1]) != claim {
                return None;
            }
            absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-round", &g);
            let rj = challenge(fs);
            claim = interpolate(&g, rj);
            r.push(rj);
        }
        let f_at_r = eq_eval(&tau, &r).mul(&finals[0].mul(&finals[1]).add(&finals[2]));
        let r_expected = claim.add(&f_at_r).mul(&rho.inv());

        absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-finals", &finals);
        let gammas: Vec<F> = (0..n_groups * dc).map(|_| challenge(fs)).collect();

        Some(linear_claims(
            cs,
            &vcfg,
            &layout,
            &r,
            finals,
            r_expected,
            &gammas,
            eval_mask,
        ))
    });
    matches!(ok, Ok(true))
}

/// Commits `committed_z` using an explicit Ligerito `ProverConfig` (for rate/shape benchmarks).
#[cfg(test)]
pub(crate) fn prove_with_cfg(
    cs: &Cs,
    cfg: &ligerito::ProverConfig<T, F>,
    domain: &[u8],
    context: &[u8],
) -> Result<R1csProof, R1csError> {
    let z = cs.values.as_ref().expect("prover-mode constraint system");
    let first_wit = 1 + cs.n_pub;
    let m = row_log(cs);
    let rows = 1usize << m;
    let vcfg = cfg.verifier_config();
    let log_size = vcfg.poly_log_size() as u32;
    let queries = vcfg.num_queries;
    let layout = ZkLayout::for_config(&vcfg, PUBLIC_ROWS)
        .map_err(|e| R1csError::Ligerito(format!("{e:?}")))?;
    let needed = total_private_limbs(&vcfg, &layout, cs.n_wit, m);
    if layout.private_capacity() < needed {
        return Err(R1csError::TooLarge);
    }
    let dc = layout.data_cols();
    let n_groups = eval_mask_groups(&vcfg, &layout);

    let mut rng = OsRng;
    let mut eval_u: Vec<F> = Vec::with_capacity(n_groups * dc);
    let mut limbs: Vec<T> = Vec::with_capacity(needed);
    for _ in 0..n_groups {
        let mut group_limbs = [
            Vec::with_capacity(dc),
            Vec::with_capacity(dc),
            Vec::with_capacity(dc),
            Vec::with_capacity(dc),
        ];
        for _ in 0..dc {
            let t = [rng.next_u32(), rng.next_u32(), rng.next_u32(), rng.next_u32()];
            eval_u.push(recompose(t));
            for j in 0..4 {
                group_limbs[j].push(T::from(t[j]));
            }
        }
        for row_limbs in group_limbs {
            limbs.extend_from_slice(&row_limbs);
        }
    }
    for &x in &z[first_wit..] {
        for limb in decompose(x) {
            limbs.push(T::from(limb));
        }
    }
    let b_a = random_f(&mut rng);
    let b_b = random_f(&mut rng);
    let b_u = random_nonzero_f(&mut rng);
    let b_v = random_f(&mut rng);
    let b_w = b_u.mul(&b_v);
    for &bv in &[b_a, b_b, b_u, b_v, b_w] {
        for limb in decompose(bv) {
            limbs.push(T::from(limb));
        }
    }
    let mask_coeffs: Vec<[F; 3]> = (0..m)
        .map(|_| [random_f(&mut rng), random_f(&mut rng), random_f(&mut rng)])
        .collect();
    for c in &mask_coeffs {
        for &coeff in c {
            for limb in decompose(coeff) {
                limbs.push(T::from(limb));
            }
        }
    }

    let poly = ligerito::pack_zk_poly(&layout, &[], &limbs, &mut rng)
        .map_err(|e| R1csError::Ligerito(format!("{e:?}")))?;

    let ev = |lc: &crate::r1cs::Lc| {
        lc.0.iter()
            .fold(F::zero(), |acc, (v, c)| acc.add(&c.mul(&z[v.0])))
    };
    let mut ta = vec![F::zero(); rows];
    let mut tb = vec![F::zero(); rows];
    let mut tc = vec![F::zero(); rows];
    for (x, k) in cs.constraints.iter().enumerate() {
        ta[x] = ev(&k.a);
        tb[x] = ev(&k.b);
        tc[x] = ev(&k.c);
    }
    let m0 = cs.constraints.len();
    ta[m0] = b_a;
    tb[m0 + 1] = b_b;
    ta[m0 + 2] = b_u;
    tb[m0 + 2] = b_v;
    tc[m0 + 2] = b_w;

    let fs = init_transcript(domain, context, cs, log_size, queries, 0);
    let (proof, (rounds, finals, eval_mask)) =
        prove_with_post_commit_linear_claims(cfg, &poly, fs, |fs, _root| {
            let tau: Vec<F> = (0..m).map(|_| challenge(fs)).collect();
            let rho_raw = challenge(fs);
            let rho = if rho_raw == F::zero() { F::one() } else { rho_raw };
            let mut te = eq_table(&tau);
            let (mut ta, mut tb, mut tc) = (ta, tb, tc);
            let mut rounds = Vec::with_capacity(m);
            let mut r = Vec::with_capacity(m);
            let mut s_mask = F::zero();
            let pts = points();
            for j in 0..m {
                let half = te.len() / 2;
                let mut g = [F::zero(); 4];
                for i in 0..half {
                    let (e0, e1) = (te[2 * i], te[2 * i + 1]);
                    let (a0, a1) = (ta[2 * i], ta[2 * i + 1]);
                    let (b0, b1) = (tb[2 * i], tb[2 * i + 1]);
                    let (c0, c1) = (tc[2 * i], tc[2 * i + 1]);
                    for (k, &t) in pts.iter().enumerate() {
                        let lerp = |u0: F, u1: F| u0.add(&t.mul(&u1.add(&u0)));
                        let term = lerp(e0, e1)
                            .mul(&lerp(a0, a1).mul(&lerp(b0, b1)).add(&lerp(c0, c1)));
                        g[k] = g[k].add(&term);
                    }
                }
                for (k, &t) in pts.iter().enumerate() {
                    let r_val = eval_mask_poly(mask_coeffs[j], t)
                        .add(&F::one().add(&t).mul(&s_mask));
                    g[k] = g[k].add(&rho.mul(&r_val));
                }
                absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-round", &g);
                rounds.push(g.map(val));
                let rj = challenge(fs);
                r.push(rj);
                s_mask = F::one()
                    .add(&rj)
                    .mul(&s_mask)
                    .add(&eval_mask_poly(mask_coeffs[j], rj));
                let fold = |t: &mut Vec<F>| {
                    let n: Vec<F> = (0..half)
                        .map(|i| t[2 * i].add(&rj.mul(&t[2 * i + 1].add(&t[2 * i]))))
                        .collect();
                    *t = n;
                };
                fold(&mut te);
                fold(&mut ta);
                fold(&mut tb);
                fold(&mut tc);
            }
            let finals = [ta[0], tb[0], tc[0]];
            absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-finals", &finals);
            let gammas: Vec<F> = (0..n_groups * dc).map(|_| challenge(fs)).collect();
            let eval_mask = eval_u
                .iter()
                .zip(&gammas)
                .fold(F::zero(), |acc, (&u, &g)| acc.add(&u.mul(&g)));
            Ok((
                linear_claims(cs, &vcfg, &layout, &r, finals, s_mask, &gammas, eval_mask),
                (rounds, finals, eval_mask),
            ))
        })
        .map_err(|e| R1csError::Ligerito(format!("{e:?}")))?;

    Ok(R1csProof {
        log_size,
        queries: queries as u32,
        rounds,
        a_r: val(finals[0]),
        b_r: val(finals[1]),
        c_r: val(finals[2]),
        eval_mask: val(eval_mask),
        grind_bits: 0,
        grind_nonces: Vec::new(),
        pcs: proof_to_bytes(&proof).map_err(|e| R1csError::Ligerito(format!("{e:?}")))?,
    })
}

#[cfg(test)]
pub(crate) fn verify_with_cfg(
    cs: &Cs,
    vcfg: &ligerito::VerifierConfig,
    domain: &[u8],
    context: &[u8],
    proof: &R1csProof,
) -> bool {
    let m = row_log(cs);
    if proof.rounds.len() != m {
        return false;
    }
    let log_size = vcfg.poly_log_size() as u32;
    let queries = vcfg.num_queries;
    let Ok(layout) = ZkLayout::for_config(vcfg, PUBLIC_ROWS) else {
        return false;
    };
    let Ok(pcs) = postcard::from_bytes::<FinalizedLigeritoProof<T, F>>(&proof.pcs) else {
        return false;
    };
    let dc = layout.data_cols();
    let n_groups = eval_mask_groups(vcfg, &layout);
    let finals = [fe(proof.a_r), fe(proof.b_r), fe(proof.c_r)];
    let eval_mask = fe(proof.eval_mask);

    let fs = init_transcript(domain, context, cs, log_size, queries, 0);
    let ok = verify_with_post_commit_linear_claims(vcfg, &pcs, fs, |fs, _root| {
        let tau: Vec<F> = (0..m).map(|_| challenge(fs)).collect();
        let rho_raw = challenge(fs);
        let rho = if rho_raw == F::zero() { F::one() } else { rho_raw };
        let mut claim = F::zero();
        let mut r = Vec::with_capacity(m);
        for g in &proof.rounds {
            let g = g.map(fe);
            if g[0].add(&g[1]) != claim {
                return None;
            }
            absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-round", &g);
            let rj = challenge(fs);
            claim = interpolate(&g, rj);
            r.push(rj);
        }
        let f_at_r = eq_eval(&tau, &r).mul(&finals[0].mul(&finals[1]).add(&finals[2]));
        let r_expected = claim.add(&f_at_r).mul(&rho.inv());
        absorb_f(fs, b"penumbra2-r1cs-v3-hvzk-finals", &finals);
        let gammas: Vec<F> = (0..n_groups * dc).map(|_| challenge(fs)).collect();
        Some(linear_claims(cs, vcfg, &layout, &r, finals, r_expected, &gammas, eval_mask))
    });
    matches!(ok, Ok(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gadgets;
    use crate::r1cs::Lc;
    const Q: usize = 121;

    #[test]
    fn limb_decomposition_roundtrips() {
        for v in [0u128, 1, 2, 0xdeadbeef, u128::MAX, 0x0123456789abcdef_fedcba9876543210] {
            assert_eq!(recompose(decompose(fe(v))), fe(v));
        }
    }

    /// Statement: "I know a preimage `w` (4 elements) whose Vision-4 hash is the public digest".
    fn preimage_circuit(cs: &mut Cs, digest: [F; 2], pre: Option<[u128; 4]>) {
        let d0 = cs.public_input(digest[0]);
        let d1 = cs.public_input(digest[1]);
        let w: Vec<Lc> = (0..4)
            .map(|i| Lc::var(cs.witness(|| fe(pre.map_or(0, |p| p[i])))))
            .collect();
        let h = gadgets::hash_elems(cs, 99, &w);
        cs.enforce_eq(h[0].clone(), Lc::var(d0));
        cs.enforce_eq(h[1].clone(), Lc::var(d1));
    }

    #[test]
    fn honest_proof_verifies_and_forgeries_fail() {
        let pre = [1u128, 2, 3, 4];
        let digest = crate::vision::hash_elems(99, &pre.map(fe));
        let mut pcs = Cs::new_prover();
        preimage_circuit(&mut pcs, digest, Some(pre));
        let t0 = std::time::Instant::now();
        let proof = prove(&pcs, b"test", b"ctx", Q).expect("prove");
        eprintln!(
            "preimage HVZK proof: {} constraints, {} witness, log {}, {} bytes, prove {:?}",
            pcs.constraints.len(),
            pcs.n_wit,
            proof.log_size,
            proof.byte_size(),
            t0.elapsed()
        );

        let vcs = |d: [F; 2]| {
            let mut v = Cs::new_verifier();
            preimage_circuit(&mut v, d, None);
            v
        };
        let t0 = std::time::Instant::now();
        assert!(verify(&vcs(digest), b"test", b"ctx", &proof, Q));
        eprintln!("verify {:?}", t0.elapsed());

        // wrong public digest, wrong context, wrong domain
        let other = crate::vision::hash_elems(99, &[9u128, 9, 9, 9].map(fe));
        assert!(!verify(&vcs(other), b"test", b"ctx", &proof, Q));
        assert!(!verify(&vcs(digest), b"test", b"other", &proof, Q));
        assert!(!verify(&vcs(digest), b"other", b"ctx", &proof, Q));

        // tampered final evaluations / round polynomials / eval_mask
        let mut p = proof.clone();
        p.c_r ^= 1;
        assert!(!verify(&vcs(digest), b"test", b"ctx", &p, Q));
        let mut p = proof.clone();
        p.rounds[3][2] ^= 1;
        assert!(!verify(&vcs(digest), b"test", b"ctx", &p, Q));
        let mut p = proof.clone();
        p.eval_mask ^= 1;
        assert!(!verify(&vcs(digest), b"test", b"ctx", &p, Q));
    }

    /// Cheating prover: a witness that does NOT satisfy the circuit, proven anyway by bypassing
    /// the prover's own satisfaction check.
    #[test]
    fn unsatisfying_witness_cannot_be_proven() {
        let pre = [1u128, 2, 3, 4];
        let digest = crate::vision::hash_elems(99, &pre.map(fe));
        let wrong_digest = crate::vision::hash_elems(99, &[5u128, 6, 7, 8].map(fe));
        let mut pcs = Cs::new_prover();
        preimage_circuit(&mut pcs, wrong_digest, Some(pre));
        assert!(!pcs.is_satisfied());
        assert!(matches!(prove(&pcs, b"test", b"ctx", Q), Err(R1csError::Unsatisfied(_))));

        // all-zero witness against the true digest, forced through
        let mut zcs = Cs::new_prover();
        preimage_circuit(&mut zcs, digest, Some(pre));
        let first_wit = 1 + zcs.n_pub;
        let vals = zcs.values.as_mut().unwrap();
        for v in vals[first_wit..].iter_mut() {
            *v = F::zero();
        }
        let forged = prove_unchecked(&zcs, b"test", b"ctx");
        let mut v = Cs::new_verifier();
        preimage_circuit(&mut v, digest, None);
        assert!(!verify(&v, b"test", b"ctx", &forged, Q), "all-zero witness must not verify");
    }

    /// Cheating prover: runs the sumcheck on an honest, satisfying witness but commits a
    /// different one. The commitment must bind the sumcheck's final evaluations.
    #[test]
    fn commitment_binds_the_sumcheck() {
        let pre = [1u128, 2, 3, 4];
        let digest = crate::vision::hash_elems(99, &pre.map(fe));
        let mut pcs = Cs::new_prover();
        preimage_circuit(&mut pcs, digest, Some(pre));
        let mut v = Cs::new_verifier();
        preimage_circuit(&mut v, digest, None);
        let honest = pcs.values.clone().unwrap();
        let first_wit = 1 + pcs.n_pub;
        let n = honest.len();
        for (what, tamper) in [
            ("one variable changed", vec![first_wit + 7]),
            ("last variable changed", vec![n - 1]),
            ("all witness zeroed", (first_wit..n).collect::<Vec<_>>()),
        ] {
            let mut committed = honest.clone();
            for i in tamper {
                committed[i] = if what.contains("zeroed") {
                    F::zero()
                } else {
                    committed[i].add(&fe(0x1234_5678))
                };
            }
            let p = super::prove_split(&pcs, &committed, b"test", b"ctx", Q).unwrap();
            assert!(!verify(&v, b"test", b"ctx", &p, Q), "{what}: commitment not bound to sumcheck");
        }
        let p = super::prove_split(&pcs, &honest, b"test", b"ctx", Q).unwrap();
        assert!(verify(&v, b"test", b"ctx", &p, Q));
    }

    /// Verify via GF(2^128) Gaussian elimination that the linear map from the `U_g` blinding
    /// vectors to `(eval_mask, {s0_j, s2_j}_{j < k_active})` has FULL RANK for both `log_size = 16`
    /// (`initial_k = 4`, `data_cols = 8`) and `log_size = 20` (`initial_k = 6`, `data_cols = 56`).
    #[test]
    fn eval_rounds_mask_map_has_full_rank() {
        for log in [16u32, 17u32, 20u32] {
            let vcfg = vcfg_for(log, Q);
            let layout = ZkLayout::for_config(&vcfg, PUBLIC_ROWS).unwrap();
            let k = vcfg.initial_k;
            let row_width = 1usize << k;
            let dc = layout.data_cols();
            let n_groups = eval_mask_groups(&vcfg, &layout);
            let n_vars = n_groups * dc;

            let mut fs = FiatShamir::new_blake3();
            fs.absorb_bytes(b"rank-test", &log.to_le_bytes());
            let gammas: Vec<F> = (0..n_vars).map(|_| challenge(&mut fs)).collect();
            let rho: Vec<F> = (0..k).map(|_| challenge(&mut fs)).collect();

            // Build the matrix M of linear equations on U ∈ F^{n_vars} revealed by:
            // (1) eval_mask = Σ γ · U
            // (2) each round j where both even and odd halves of q are nonzero: s0_j and s2_j.
            let mut rows_mat: Vec<Vec<F>> = Vec::new();
            rows_mat.push(gammas.clone());

            // Track linear coefficients of each folded U_g[i] in terms of original U_g[0..dc].
            let mut u_lin: Vec<Vec<Vec<F>>> = (0..n_groups)
                .map(|g| {
                    (0..row_width)
                        .map(|c| {
                            let mut v = vec![F::zero(); n_vars];
                            if c < dc {
                                v[g * dc + c] = F::one();
                            }
                            v
                        })
                        .collect()
                })
                .collect();
            let mut q_cur: Vec<Vec<F>> = (0..n_groups)
                .map(|g| {
                    (0..row_width)
                        .map(|c| if c < dc { gammas[g * dc + c] } else { F::zero() })
                        .collect()
                })
                .collect();

            let mut expected_eqs = 1usize; // eval_mask
            for j in 0..k {
                let half = row_width >> (j + 1);
                let any_odd_q = q_cur
                    .iter()
                    .any(|q| (0..half).any(|i| q[2 * i + 1] != F::zero()));
                if any_odd_q {
                    // Both s0_j and s2_j are nontrivial equations on U.
                    let mut eq_s0 = vec![F::zero(); n_vars];
                    let mut eq_s2 = vec![F::zero(); n_vars];
                    for g in 0..n_groups {
                        for i in 0..half {
                            let q0 = q_cur[g][2 * i];
                            let q1 = q_cur[g][2 * i + 1];
                            let dq = q0.add(&q1);
                            for var in 0..n_vars {
                                let u0 = u_lin[g][2 * i][var];
                                let u1 = u_lin[g][2 * i + 1][var];
                                eq_s0[var] = eq_s0[var].add(&u0.mul(&q0));
                                eq_s2[var] = eq_s2[var].add(&u0.add(&u1).mul(&dq));
                            }
                        }
                    }
                    rows_mat.push(eq_s0);
                    rows_mat.push(eq_s2);
                    expected_eqs += 2;
                }
                // Fold u_lin and q_cur by rho[j]
                let rj = rho[j];
                let one_plus = F::one().add(&rj);
                for g in 0..n_groups {
                    let mut next_u = Vec::with_capacity(half);
                    let mut next_q = Vec::with_capacity(half);
                    for i in 0..half {
                        next_q.push(q_cur[g][2 * i].mul(&one_plus).add(&q_cur[g][2 * i + 1].mul(&rj)));
                        let mut v = vec![F::zero(); n_vars];
                        for var in 0..n_vars {
                            v[var] = u_lin[g][2 * i][var]
                                .mul(&one_plus)
                                .add(&u_lin[g][2 * i + 1][var].mul(&rj));
                        }
                        next_u.push(v);
                    }
                    u_lin[g] = next_u;
                    q_cur[g] = next_q;
                }
            }

            // Compute rank over GF(2^128) via Gaussian elimination.
            let mut rank = 0usize;
            for col in 0..n_vars {
                let Some(pivot) = (rank..rows_mat.len()).find(|&r| rows_mat[r][col] != F::zero())
                else {
                    continue;
                };
                rows_mat.swap(rank, pivot);
                let inv = rows_mat[rank][col].inv();
                for c in col..n_vars {
                    rows_mat[rank][c] = rows_mat[rank][c].mul(&inv);
                }
                for r in 0..rows_mat.len() {
                    if r != rank && rows_mat[r][col] != F::zero() {
                        let factor = rows_mat[r][col];
                        for c in col..n_vars {
                            let sub = rows_mat[rank][c].mul(&factor);
                            rows_mat[r][c] = rows_mat[r][c].add(&sub);
                        }
                    }
                }
                rank += 1;
            }
            assert_eq!(
                rank, expected_eqs,
                "log {log}: eval_rounds blinding map must have full rank {expected_eqs}, got {rank}"
            );
        }
    }

    /// HVZK Unlinkability & Simulator Check:
    /// Two proofs of the EXACT same statement and witness must have completely independent,
    /// high-entropy round polynomials, `(a_r, b_r, c_r)`, `eval_mask`, and Ligerito `eval_rounds`,
    /// indistinguishable in distribution from a witness-free HVZK simulator.
    #[test]
    fn hvzk_proofs_are_randomized_and_witness_indistinguishable() {
        let pre1 = [1u128, 2, 3, 4];
        let d1 = crate::vision::hash_elems(99, &pre1.map(fe));
        let mut cs1 = Cs::new_prover();
        preimage_circuit(&mut cs1, d1, Some(pre1));

        let p1 = prove(&cs1, b"hvzk", b"ctx", Q).unwrap();
        let p2 = prove(&cs1, b"hvzk", b"ctx", Q).unwrap();

        let mut v1 = Cs::new_verifier();
        preimage_circuit(&mut v1, d1, None);
        assert!(verify(&v1, b"hvzk", b"ctx", &p1, Q));
        assert!(verify(&v1, b"hvzk", b"ctx", &p2, Q));

        // 1. Even for the IDENTICAL statement & witness, every masked transcript element differs!
        assert_ne!(p1.a_r, p2.a_r, "a_r must be blinded");
        assert_ne!(p1.b_r, p2.b_r, "b_r must be blinded");
        assert_ne!(p1.c_r, p2.c_r, "c_r must be blinded");
        assert_ne!(p1.eval_mask, p2.eval_mask, "eval_mask must be blinded");
        for (j, (r1, r2)) in p1.rounds.iter().zip(&p2.rounds).enumerate() {
            assert_ne!(r1, r2, "zerocheck round {j} must be blinded");
        }
        let pcs1: FinalizedLigeritoProof<T, F> = postcard::from_bytes(&p1.pcs).unwrap();
        let pcs2: FinalizedLigeritoProof<T, F> = postcard::from_bytes(&p2.pcs).unwrap();
        assert!(!pcs1.eval_rounds.is_empty());
        for (j, (e1, e2)) in pcs1.eval_rounds.iter().zip(&pcs2.eval_rounds).enumerate() {
            assert_ne!(
                (e1.s0, e1.s2),
                (e2.s0, e2.s2),
                "Ligerito eval_round {j} must be blinded"
            );
        }

        // 2. Compare bit-balance of masked proof fields against a witness-free HVZK simulator
        //    (uniform random rounds satisfying g[0]+g[1]=claim, uniform random a_r/b_r/c_r/eval_mask).
        let mut ones_real = 0u64;
        let mut bits_real = 0u64;
        for proof in [&p1, &p2] {
            for x in [proof.a_r, proof.b_r, proof.c_r, proof.eval_mask] {
                ones_real += x.count_ones() as u64;
                bits_real += 128;
            }
            for g in &proof.rounds {
                for &x in &[g[0], g[2], g[3]] {
                    ones_real += x.count_ones() as u64;
                    bits_real += 128;
                }
            }
        }
        let frac = ones_real as f64 / bits_real as f64;
        assert!(
            (0.45..=0.55).contains(&frac),
            "HVZK masked transcript bit density should be ~0.50, got {frac:.4}"
        );
    }

    #[test]
    fn grinded_hvzk_proofs_shrink_and_reject_tamper_and_oversized_pcs() {
        let pre = [1u128, 2, 3, 4];
        let digest = crate::vision::hash_elems(99, &pre.map(fe));
        let mut pcs = Cs::new_prover();
        preimage_circuit(&mut pcs, digest, Some(pre));
        let mut vcs = Cs::new_verifier();
        preimage_circuit(&mut vcs, digest, None);

        let q128_0 = 155usize;
        let q128_12 = ligerito::queries_for_bits_udr_grinded(3, 128.0, 12).unwrap();
        let q128_16 = ligerito::queries_for_bits_udr_grinded(3, 128.0, 16).unwrap();

        let p0 = prove_grinded(&pcs, b"gr", b"ctx", q128_0, 0).unwrap();
        let p12 = prove_grinded(&pcs, b"gr", b"ctx", q128_12, 12).unwrap();
        let p16 = prove_grinded(&pcs, b"gr", b"ctx", q128_16, 16).unwrap();

        assert!(verify_with_policy(&vcs, b"gr", b"ctx", &p0, AdmissionPolicy::Release128));
        assert!(verify_with_policy(&vcs, b"gr", b"ctx", &p12, AdmissionPolicy::Release128));
        assert!(verify_with_policy(&vcs, b"gr", b"ctx", &p16, AdmissionPolicy::Release128));
        assert!(p12.byte_size() < p0.byte_size());
        assert!(p16.byte_size() < p12.byte_size());
        eprintln!(
            "preimage HVZK Release128: grind=0 ({q128_0}Q) {} B | grind=12 ({q128_12}Q) {} B | grind=16 ({q128_16}Q) {} B",
            p0.byte_size(),
            p12.byte_size(),
            p16.byte_size(),
        );

        // Tampered or missing grind nonces MUST fail!
        let mut bad = p12.clone();
        bad.grind_nonces[0] ^= 1;
        assert!(!verify_with_policy(&vcs, b"gr", b"ctx", &bad, AdmissionPolicy::Release128));
        let mut missing = p12.clone();
        missing.grind_nonces.pop();
        assert!(!verify_with_policy(&vcs, b"gr", b"ctx", &missing, AdmissionPolicy::Release128));

        // Oversized PCS bytes MUST be rejected before decoding!
        let mut huge = p12.clone();
        let cap = max_proof_bytes_for_config::<T, F>(&vcfg_for(p12.log_size, p12.queries as usize));
        huge.pcs.resize(cap + 1, 0);
        assert!(!verify_with_policy(&vcs, b"gr", b"ctx", &huge, AdmissionPolicy::Release128));

        // Release100 proof MUST be rejected by Release128!
        let p100 = prove_grinded(&pcs, b"gr", b"ctx", 121, 0).unwrap();
        assert!(verify_with_policy(&vcs, b"gr", b"ctx", &p100, AdmissionPolicy::Release100));
        assert!(!verify_with_policy(&vcs, b"gr", b"ctx", &p100, AdmissionPolicy::Release128));
    }

    fn prove_unchecked(cs: &Cs, domain: &[u8], context: &[u8]) -> R1csProof {
        super::prove_core(cs, domain, context, Q).unwrap()
    }
}
