//! Proof system for [`crate::r1cs::Cs`]: commit the witness, prove every row of
//! `(A·z) ∘ (B·z) = C·z` with a zerocheck sumcheck, and check the three final evaluations
//! `(Mz)~(r)` against the committed witness with weights the verifier derives from its own
//! copy of the matrices.
//!
//! Soundness rests on: (1) the verifier synthesizing `A, B, C` itself from public data (the
//! prover never supplies circuit rows), (2) Ligerito binding the committed witness to the dense
//! linear claims `Σ_y w_M[y]·z[y]`, (3) the sumcheck.
//!
//! **Not zero-knowledge yet:** the witness sits in Ligerito's HVZK layout, but the zerocheck
//! round polynomials and the three evaluations depend on the witness and are sent in the clear.

use std::sync::OnceLock;

use ligerito::{
    proof_to_bytes, prove_with_post_commit_linear_claims, prover_config_for_log_size,
    verifier_config_for_log_size, verify_with_post_commit_linear_claims, FiatShamir,
    FinalizedLigeritoProof, LinearClaim, Transcript, ZkLayout,
};
use ligerito_binary_fields::{BinaryElem128 as F, BinaryElem32 as T, BinaryFieldElement};
use serde::{Deserialize, Serialize};

use crate::r1cs::Cs;
use crate::vision::{fe, val};

/// Public rows reserved in the ZK layout (unused here; the public inputs are bound through the
/// transcript and folded into the verifier's claims instead).
const PUBLIC_ROWS: usize = 1;
const MIN_LOG: u32 = 16;
const MAX_LOG: u32 = 26;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct R1csProof {
    pub log_size: u32,
    /// Ligerito query count (security profile); the verifier enforces its own minimum.
    pub queries: u32,
    /// Zerocheck round polynomials as evaluations at `0, 1, α, α + 1` (α = x).
    pub rounds: Vec<[u128; 4]>,
    pub a_r: u128,
    pub b_r: u128,
    pub c_r: u128,
    pub pcs: Vec<u8>,
}

impl R1csProof {
    pub fn byte_size(&self) -> usize {
        self.pcs.len() + self.rounds.len() * 64 + 48 + 4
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
/// vectors that produced each row: decomposes any element into 4 GF(2^32) limbs.
fn echelon() -> &'static Vec<(u128, u128)> {
    static E: OnceLock<Vec<(u128, u128)>> = OnceLock::new();
    E.get_or_init(|| {
        let b = beta();
        let mut rows: Vec<(u128, u128)> = Vec::new(); // (vector, combination), distinct pivots
        for j in 0..4 {
            for i in 0..32 {
                let k = 32 * j + i;
                let mut v = val(F::from(T::from(1u32 << i)).mul(&b[j]));
                let mut c = 1u128 << k;
                for &(rv, rc) in &rows {
                    let pivot = 127 - rv.leading_zeros();
                    if (v >> pivot) & 1 == 1 {
                        v ^= rv;
                        c ^= rc;
                    }
                }
                assert!(v != 0, "basis is not independent");
                rows.push((v, c));
                // descending pivot order (pivots are distinct, so this is descending value)
                rows.sort_by(|a, b| b.0.cmp(&a.0));
            }
        }
        rows
    })
}

/// `x = Σ_j lift(t_j)·β_j`.
pub fn decompose(x: F) -> [u32; 4] {
    let mut v = val(x);
    let mut c = 0u128;
    for &(rv, rc) in echelon() {
        let pivot = 127 - rv.leading_zeros();
        if (v >> pivot) & 1 == 1 {
            v ^= rv;
            c ^= rc;
        }
    }
    debug_assert_eq!(v, 0);
    [c as u32, (c >> 32) as u32, (c >> 64) as u32, (c >> 96) as u32]
}

pub fn recompose(t: [u32; 4]) -> F {
    let b = beta();
    (0..4).fold(F::zero(), |acc, j| acc.add(&F::from(T::from(t[j])).mul(&b[j])))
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
        // reorder so bit j is the new most-significant bit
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
    cs.constraints.len().max(2).next_power_of_two().trailing_zeros() as usize
}

fn vcfg_for(log: u32, queries: usize) -> ligerito::VerifierConfig {
    let mut v = verifier_config_for_log_size(log);
    v.num_queries = queries;
    v
}

fn select_layout(n_limbs: usize, queries: usize) -> Option<(u32, ZkLayout)> {
    (MIN_LOG..=MAX_LOG).find_map(|log| {
        let vcfg = vcfg_for(log, queries);
        let layout = ZkLayout::for_config(&vcfg, PUBLIC_ROWS).ok()?;
        (layout.private_capacity() >= n_limbs).then_some((log, layout))
    })
}

fn init_transcript(domain: &[u8], context: &[u8], cs: &Cs, log_size: u32, queries: usize) -> FiatShamir {
    let mut fs = FiatShamir::new_blake3();
    fs.absorb_bytes(b"penumbra2-r1cs-v2-domain", domain);
    fs.absorb_bytes(b"penumbra2-r1cs-v2-context", context);
    fs.absorb_bytes(b"penumbra2-r1cs-v2-shape", &cs.shape_digest());
    fs.absorb_bytes(b"penumbra2-r1cs-v2-log", &log_size.to_le_bytes());
    fs.absorb_bytes(b"penumbra2-r1cs-v2-queries", &(queries as u64).to_le_bytes());
    absorb_f(&mut fs, b"penumbra2-r1cs-v2-public", &cs.public);
    fs
}

/// `w_M[y] = Σ_x eq(r, x)·M[x, y]` for M ∈ {A, B, C}.
fn matrix_weights(cs: &Cs, r: &[F]) -> [Vec<F>; 3] {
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
    w
}

/// The three linear claims on committed limbs: `Σ_wit w_M[y]·z[y] = claimed_M − Σ_pub w_M[y]·z[y]`.
fn linear_claims(cs: &Cs, layout: &ZkLayout, r: &[F], claimed: [F; 3]) -> Vec<LinearClaim<F>> {
    let w = matrix_weights(cs, r);
    let b = beta();
    let first_wit = 1 + cs.n_pub;
    let mut z_pub = vec![F::one()];
    z_pub.extend_from_slice(&cs.public);
    (0..3)
        .map(|m| {
            let public_part = (0..first_wit).fold(F::zero(), |acc, y| acc.add(&w[m][y].mul(&z_pub[y])));
            let mut weights = Vec::new();
            for y in first_wit..cs.num_vars() {
                if w[m][y] != F::zero() {
                    let k = y - first_wit;
                    for j in 0..4 {
                        weights.push((layout.private_index(4 * k + j), w[m][y].mul(&b[j])));
                    }
                }
            }
            LinearClaim { weights, value: claimed[m].add(&public_part) }
        })
        .collect()
}

// ---------------------------------------------------------------- prove / verify

#[derive(Debug)]
pub enum R1csError {
    Unsatisfied(usize),
    TooLarge,
    Ligerito(String),
}

/// Prove a satisfied prover-mode `cs`. `domain` names the statement, `context` binds
/// application data (e.g. the transaction effect hash).
pub fn prove(cs: &Cs, domain: &[u8], context: &[u8], queries: usize) -> Result<R1csProof, R1csError> {
    let z = cs.values.as_ref().expect("prover-mode constraint system");
    if let Some(i) = cs.first_unsatisfied(z) {
        return Err(R1csError::Unsatisfied(i));
    }
    prove_core(cs, domain, context, queries)
}

/// The prover without its satisfaction check. Tests use it as a cheating prover.
pub(crate) fn prove_core(cs: &Cs, domain: &[u8], context: &[u8], queries: usize) -> Result<R1csProof, R1csError> {
    let z = cs.values.as_ref().expect("prover-mode constraint system");
    prove_split(cs, z, domain, context, queries)
}

/// Commits `committed_z` but computes the sumcheck from `cs.values`. Honest provers pass the
/// same vector; tests pass different ones to check that the commitment binds the sumcheck.
pub(crate) fn prove_split(cs: &Cs, committed_z: &[F], domain: &[u8], context: &[u8], queries: usize) -> Result<R1csProof, R1csError> {
    let z = cs.values.as_ref().expect("prover-mode constraint system");
    let first_wit = 1 + cs.n_pub;
    let limbs: Vec<T> = committed_z[first_wit..].iter().flat_map(|&x| decompose(x)).map(T::from).collect();
    let (log_size, layout) = select_layout(limbs.len(), queries).ok_or(R1csError::TooLarge)?;
    let mut cfg = prover_config_for_log_size::<T, F>(log_size);
    cfg.num_queries = queries;
    let mut rng = rand::thread_rng();
    let poly = ligerito::pack_zk_poly(&layout, &[], &limbs, &mut rng)
        .map_err(|e| R1csError::Ligerito(format!("{e:?}")))?;

    // row values (Az)_x, (Bz)_x, (Cz)_x
    let m = row_log(cs);
    let rows = 1usize << m;
    let ev = |lc: &crate::r1cs::Lc| lc.0.iter().fold(F::zero(), |acc, (v, c)| acc.add(&c.mul(&z[v.0])));
    let mut ta = vec![F::zero(); rows];
    let mut tb = vec![F::zero(); rows];
    let mut tc = vec![F::zero(); rows];
    for (x, k) in cs.constraints.iter().enumerate() {
        ta[x] = ev(&k.a);
        tb[x] = ev(&k.b);
        tc[x] = ev(&k.c);
    }

    let fs = init_transcript(domain, context, cs, log_size, queries);
    let (proof, (rounds, finals)) =
        prove_with_post_commit_linear_claims(&cfg, &poly, fs, |fs, _root| {
            let tau: Vec<F> = (0..m).map(|_| challenge(fs)).collect();
            let mut te = eq_table(&tau);
            let (mut ta, mut tb, mut tc) = (ta, tb, tc);
            let mut rounds = Vec::with_capacity(m);
            let mut r = Vec::with_capacity(m);
            let pts = points();
            for _ in 0..m {
                let half = te.len() / 2;
                let mut g = [F::zero(); 4];
                for i in 0..half {
                    let (e0, e1) = (te[2 * i], te[2 * i + 1]);
                    let (a0, a1) = (ta[2 * i], ta[2 * i + 1]);
                    let (b0, b1) = (tb[2 * i], tb[2 * i + 1]);
                    let (c0, c1) = (tc[2 * i], tc[2 * i + 1]);
                    for (k, &t) in pts.iter().enumerate() {
                        let lerp = |u0: F, u1: F| u0.add(&t.mul(&u1.add(&u0)));
                        let term = lerp(e0, e1).mul(&lerp(a0, a1).mul(&lerp(b0, b1)).add(&lerp(c0, c1)));
                        g[k] = g[k].add(&term);
                    }
                }
                absorb_f(fs, b"penumbra2-r1cs-v2-round", &g);
                rounds.push(g.map(val));
                let rj = challenge(fs);
                r.push(rj);
                let fold = |t: &mut Vec<F>| {
                    let n: Vec<F> = (0..half).map(|i| t[2 * i].add(&rj.mul(&t[2 * i + 1].add(&t[2 * i])))).collect();
                    *t = n;
                };
                fold(&mut te);
                fold(&mut ta);
                fold(&mut tb);
                fold(&mut tc);
            }
            let finals = [ta[0], tb[0], tc[0]];
            absorb_f(fs, b"penumbra2-r1cs-v2-finals", &finals);
            Ok((linear_claims(cs, &layout, &r, finals), (rounds, finals)))
        })
        .map_err(|e| R1csError::Ligerito(format!("{e:?}")))?;

    Ok(R1csProof {
        log_size,
        queries: queries as u32,
        rounds,
        a_r: val(finals[0]),
        b_r: val(finals[1]),
        c_r: val(finals[2]),
        pcs: proof_to_bytes(&proof).map_err(|e| R1csError::Ligerito(format!("{e:?}")))?,
    })
}

/// Verify against a constraint system the verifier synthesized itself (verifier mode, same
/// public inputs). Returns `false` on any failure.
/// `min_queries` is the verifier's security floor; the proof's own query count must meet it.
pub fn verify(cs: &Cs, domain: &[u8], context: &[u8], proof: &R1csProof, min_queries: usize) -> bool {
    let m = row_log(cs);
    let queries = proof.queries as usize;
    if proof.rounds.len() != m || !(MIN_LOG..=MAX_LOG).contains(&proof.log_size) || queries < min_queries || queries > 1024 {
        return false;
    }
    let n_limbs = 4 * cs.n_wit;
    let Some((log_size, layout)) = select_layout(n_limbs, queries) else { return false };
    if log_size != proof.log_size {
        return false;
    }
    let Ok(pcs) = postcard::from_bytes::<FinalizedLigeritoProof<T, F>>(&proof.pcs) else { return false };
    let vcfg = vcfg_for(log_size, queries);
    let finals = [fe(proof.a_r), fe(proof.b_r), fe(proof.c_r)];

    let fs = init_transcript(domain, context, cs, log_size, queries);
    let ok = verify_with_post_commit_linear_claims(&vcfg, &pcs, fs, |fs, _root| {
        let tau: Vec<F> = (0..m).map(|_| challenge(fs)).collect();
        let mut claim = F::zero();
        let mut r = Vec::with_capacity(m);
        for g in &proof.rounds {
            let g = g.map(fe);
            if g[0].add(&g[1]) != claim {
                return None;
            }
            absorb_f(fs, b"penumbra2-r1cs-v2-round", &g);
            let rj = challenge(fs);
            claim = interpolate(&g, rj);
            r.push(rj);
        }
        // final: claim = eq(τ, r)·(a·b + c)
        if claim != eq_eval(&tau, &r).mul(&finals[0].mul(&finals[1]).add(&finals[2])) {
            return None;
        }
        absorb_f(fs, b"penumbra2-r1cs-v2-finals", &finals);
        Some(linear_claims(cs, &layout, &r, finals))
    });
    matches!(ok, Ok(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gadgets;
    const Q: usize = 148;
    use crate::r1cs::Lc;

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
        let w: Vec<Lc> = (0..4).map(|i| Lc::var(cs.witness(|| fe(pre.map_or(0, |p| p[i]))))).collect();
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
            "preimage proof: {} constraints, {} witness, log {}, {} bytes, prove {:?}",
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

        // tampered final evaluations / round polynomials
        let mut p = proof.clone();
        p.c_r ^= 1;
        assert!(!verify(&vcs(digest), b"test", b"ctx", &p, Q));
        let mut p = proof.clone();
        p.rounds[3][2] ^= 1;
        assert!(!verify(&vcs(digest), b"test", b"ctx", &p, Q));
    }

    /// Cheating prover: a witness that does NOT satisfy the circuit, proven anyway by bypassing
    /// the prover's own satisfaction check. This is the analogue of the old all-zero-rows forgery.
    #[test]
    fn unsatisfying_witness_cannot_be_proven() {
        let pre = [1u128, 2, 3, 4];
        let digest = crate::vision::hash_elems(99, &pre.map(fe));
        let wrong_digest = crate::vision::hash_elems(99, &[5u128, 6, 7, 8].map(fe));
        // prover synthesizes with the right preimage but claims the wrong digest
        let mut pcs = Cs::new_prover();
        preimage_circuit(&mut pcs, wrong_digest, Some(pre));
        assert!(!pcs.is_satisfied());
        assert!(matches!(prove(&pcs, b"test", b"ctx", Q), Err(R1csError::Unsatisfied(_))));

        // all-zero witness against the true digest (the old attack), forced through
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
                committed[i] = if what.contains("zeroed") { F::zero() } else { committed[i].add(&fe(0x1234_5678)) };
            }
            let p = super::prove_split(&pcs, &committed, b"test", b"ctx", Q).unwrap();
            assert!(!verify(&v, b"test", b"ctx", &p, Q), "{what}: commitment not bound to sumcheck");
        }
        // sanity: an untampered split proof verifies
        let p = super::prove_split(&pcs, &honest, b"test", b"ctx", Q).unwrap();
        assert!(verify(&v, b"test", b"ctx", &p, Q));
    }

    fn prove_unchecked(cs: &Cs, domain: &[u8], context: &[u8]) -> R1csProof {
        super::prove_core(cs, domain, context, Q).unwrap()
    }
}
