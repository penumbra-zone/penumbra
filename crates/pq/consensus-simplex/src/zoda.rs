//! Binary-field ZODA-style Data Availability over `GF(2^32)` (systematic MDS Reed-Solomon):
//! - Supports arbitrary `(k, n)` validator sets (e.g., `k=3, n=7` today; `k=6, n=11`; `k=34, n=100`).
//! - Uses `ligerito-binary-fields::BinaryElem32` (hardware `VPCLMULQDQ` / `PMULL` / WASM `simd128`).
//! - Commits all `n` shards into a 32-byte BLAKE3 Merkle root (`zoda_root`) + per-shard inclusion proofs.
//! - Validators verify their shard BEFORE casting a Simplex `NotarizeVote`; any `k` honest validators
//!   can reconstruct 100% of the DA payload and cross-verify against `zoda_root`.

use ligerito_binary_fields::{BinaryElem32, BinaryFieldElement};
use penumbra_pq_pool::{blake3_hash, Hash32};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ZodaError {
    #[error("invalid ZODA parameters k={k}, n={n} (need 1 <= k <= n)")]
    InvalidParams { k: usize, n: usize },
    #[error("need at least {needed} distinct valid shards to reconstruct, got {got}")]
    InsufficientShards { needed: usize, got: usize },
    #[error("shard length mismatch")]
    ShardLenMismatch,
    #[error("reconstructed payload failed zoda_root integrity check")]
    IntegrityCheckFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZodaConfig {
    pub k: usize,
    pub n: usize,
}

impl ZodaConfig {
    /// Default for a 7-validator launch (`f = 2`): any 3 of 7 honest validators reconstruct.
    pub const fn validators_7() -> Self {
        Self { k: 3, n: 7 }
    }

    /// 11-validator set (`f = 3`): any 4 of 11 honest validators reconstruct.
    pub const fn validators_11() -> Self {
        Self { k: 4, n: 11 }
    }

    pub fn validate(&self) -> Result<(), ZodaError> {
        if self.k == 0 || self.k > self.n || self.n > u32::MAX as usize {
            return Err(ZodaError::InvalidParams {
                k: self.k,
                n: self.n,
            });
        }
        Ok(())
    }
}

/// One validator's ZODA DA shard + Merkle inclusion proof against `zoda_root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZodaShard {
    pub index: usize,
    pub original_len: usize,
    pub k: usize,
    pub n: usize,
    pub words: Vec<u32>,
    pub merkle_proof: Vec<(Hash32, bool)>, // (sibling, sibling_is_right)
}

/// Complete ZODA-encoded DA block (`zoda_root` goes into the Simplex block header; shards go to validators).
#[derive(Clone, Debug)]
pub struct ZodaEncodedBlock {
    pub config: ZodaConfig,
    pub original_len: usize,
    pub zoda_root: Hash32,
    pub shards: Vec<ZodaShard>,
}

#[inline]
fn eval_point(idx: usize) -> BinaryElem32 {
    BinaryElem32::from(idx as u32)
}

/// Precompute Lagrange weights `L_j(x)` for nodes `xs[0..k]` evaluated at `x`.
fn lagrange_weights(xs: &[BinaryElem32], x: BinaryElem32) -> Vec<BinaryElem32> {
    let k = xs.len();
    let mut weights = Vec::with_capacity(k);
    for j in 0..k {
        let mut num = BinaryElem32::one();
        let mut den = BinaryElem32::one();
        for m in 0..k {
            if m != j {
                num = num.mul(&x.add(&xs[m]));
                den = den.mul(&xs[j].add(&xs[m]));
            }
        }
        weights.push(num.mul(&den.inv()));
    }
    weights
}

fn shard_leaf_hash(index: usize, original_len: usize, k: usize, n: usize, words: &[u32]) -> Hash32 {
    let mut buf = Vec::with_capacity(32 + words.len() * 4);
    buf.extend_from_slice(&(index as u64).to_le_bytes());
    buf.extend_from_slice(&(original_len as u64).to_le_bytes());
    buf.extend_from_slice(&(k as u64).to_le_bytes());
    buf.extend_from_slice(&(n as u64).to_le_bytes());
    for &w in words {
        buf.extend_from_slice(&w.to_le_bytes());
    }
    blake3_hash(b"penumbra2-zoda-shard", &buf)
}

fn hash_node(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left);
    buf[32..].copy_from_slice(right);
    blake3_hash(b"penumbra2-zoda-node", &buf)
}

fn build_shard_merkle(leaves: &[Hash32]) -> (Hash32, Vec<Vec<(Hash32, bool)>>) {
    let n = leaves.len();
    let padded = n.next_power_of_two();
    let mut layers: Vec<Vec<Hash32>> = Vec::new();
    let mut base = leaves.to_vec();
    let empty = blake3_hash(b"penumbra2-zoda-empty", &[]);
    base.resize(padded, empty);
    layers.push(base);

    while layers.last().unwrap().len() > 1 {
        let prev = layers.last().unwrap();
        let mut next = Vec::with_capacity(prev.len() / 2);
        for pair in prev.chunks_exact(2) {
            next.push(hash_node(&pair[0], &pair[1]));
        }
        layers.push(next);
    }

    let root = layers.last().unwrap()[0];
    let mut proofs = Vec::with_capacity(n);
    for i in 0..n {
        let mut proof = Vec::with_capacity(layers.len() - 1);
        let mut idx = i;
        for layer in &layers[..layers.len() - 1] {
            let sib_is_right = idx & 1 == 0;
            let sib = layer[idx ^ 1];
            proof.push((sib, sib_is_right));
            idx >>= 1;
        }
        proofs.push(proof);
    }
    (root, proofs)
}

/// Systematic MDS Reed-Solomon encode `payload` into `n` ZODA shards over `GF(2^32)` (any `k` reconstruct).
pub fn encode_block_da(payload: &[u8], cfg: ZodaConfig) -> Result<ZodaEncodedBlock, ZodaError> {
    cfg.validate()?;
    let original_len = payload.len();
    let total_words = original_len.div_ceil(4).max(cfg.k);
    let shard_words = total_words.div_ceil(cfg.k);

    // Split payload into `k` systematic data rows of length `shard_words`
    let mut data_rows: Vec<Vec<BinaryElem32>> = vec![vec![BinaryElem32::zero(); shard_words]; cfg.k];
    for w_idx in 0..total_words {
        let off = w_idx * 4;
        let mut b = [0u8; 4];
        for j in 0..4 {
            if off + j < original_len {
                b[j] = payload[off + j];
            }
        }
        let row = w_idx / shard_words;
        let col = w_idx % shard_words;
        data_rows[row][col] = BinaryElem32::from(u32::from_le_bytes(b));
    }

    let sys_points: Vec<BinaryElem32> = (0..cfg.k).map(eval_point).collect();
    let mut raw_shards: Vec<Vec<u32>> = Vec::with_capacity(cfg.n);

    // Systematic shards (0..k): direct copy
    for row in &data_rows {
        raw_shards.push(row.iter().map(|e| e.poly().value()).collect());
    }

    // Parity shards (k..n): parallelize across shards AND column chunks on large blocks
    let n_parity = cfg.n - cfg.k;
    if n_parity > 0 {
        let weights: Vec<Vec<BinaryElem32>> = (cfg.k..cfg.n)
            .map(|i| lagrange_weights(&sys_points, eval_point(i)))
            .collect();
        let mut parity_shards: Vec<Vec<u32>> = vec![vec![0u32; shard_words]; n_parity];
        if shard_words >= 4096 {
            let n_cores = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .max(1);
            let chunks_per_shard = (n_cores / n_parity).max(1);
            let chunk_cols = shard_words.div_ceil(chunks_per_shard);
            let data_ref = &data_rows;
            std::thread::scope(|s| {
                for (p_idx, out) in parity_shards.iter_mut().enumerate() {
                    let w = &weights[p_idx];
                    for (c_idx, slice) in out.chunks_mut(chunk_cols).enumerate() {
                        let col_start = c_idx * chunk_cols;
                        s.spawn(move || {
                            for (offset, dst) in slice.iter_mut().enumerate() {
                                let col = col_start + offset;
                                let mut acc = BinaryElem32::zero();
                                for j in 0..cfg.k {
                                    acc = acc.add(&w[j].mul(&data_ref[j][col]));
                                }
                                *dst = acc.poly().value();
                            }
                        });
                    }
                }
            });
        } else {
            for (p_idx, out) in parity_shards.iter_mut().enumerate() {
                let w = &weights[p_idx];
                for (col, dst) in out.iter_mut().enumerate() {
                    let mut acc = BinaryElem32::zero();
                    for j in 0..cfg.k {
                        acc = acc.add(&w[j].mul(&data_rows[j][col]));
                    }
                    *dst = acc.poly().value();
                }
            }
        }
        raw_shards.extend(parity_shards);
    }

    let leaves: Vec<Hash32> = if shard_words >= 4096 {
        let mut out = vec![[0u8; 32]; cfg.n];
        let shards_ref = &raw_shards;
        std::thread::scope(|s| {
            for (i, dst) in out.iter_mut().enumerate() {
                let words = &shards_ref[i];
                s.spawn(move || {
                    *dst = shard_leaf_hash(i, original_len, cfg.k, cfg.n, words);
                });
            }
        });
        out
    } else {
        raw_shards
            .iter()
            .enumerate()
            .map(|(i, words)| shard_leaf_hash(i, original_len, cfg.k, cfg.n, words))
            .collect()
    };
    let (zoda_root, proofs) = build_shard_merkle(&leaves);

    let shards = raw_shards
        .into_iter()
        .zip(proofs)
        .enumerate()
        .map(|(index, (words, merkle_proof))| ZodaShard {
            index,
            original_len,
            k: cfg.k,
            n: cfg.n,
            words,
            merkle_proof,
        })
        .collect();

    Ok(ZodaEncodedBlock {
        config: cfg,
        original_len,
        zoda_root,
        shards,
    })
}

/// Verify a single validator's ZODA shard against the block header's `zoda_root`
/// (executed by every validator BEFORE casting a Simplex `NotarizeVote`!).
pub fn verify_shard(zoda_root: &Hash32, shard: &ZodaShard) -> bool {
    if shard.k == 0 || shard.k > shard.n || shard.n > u32::MAX as usize || shard.index >= shard.n {
        return false;
    }
    let max_bytes = shard
        .k
        .saturating_mul(shard.words.len())
        .saturating_mul(4);
    if shard.original_len > max_bytes || shard.words.is_empty() {
        return false;
    }
    let expected_depth = shard.n.next_power_of_two().trailing_zeros() as usize;
    if shard.merkle_proof.len() != expected_depth {
        return false;
    }

    let mut cur = shard_leaf_hash(shard.index, shard.original_len, shard.k, shard.n, &shard.words);
    let mut idx = shard.index;
    for &(sib, sib_is_right) in &shard.merkle_proof {
        let expected_sib_is_right = (idx & 1) == 0;
        if sib_is_right != expected_sib_is_right {
            return false;
        }
        cur = if sib_is_right {
            hash_node(&cur, &sib)
        } else {
            hash_node(&sib, &cur)
        };
        idx >>= 1;
    }
    &cur == zoda_root
}

/// Reconstruct 100% of the original DA payload from ANY `k` valid shards, then re-encode and
/// cross-check against `zoda_root` (catches any malicious proposer who published invalid parity!).
///
/// Resilient against poisoned/forged shards anywhere in `shards` (including index 0): invalid
/// shards are filtered out by `verify_shard` BEFORE trusting `(k, n, original_len, words.len())`.
pub fn reconstruct_and_verify(zoda_root: &Hash32, shards: &[ZodaShard]) -> Result<Vec<u8>, ZodaError> {
    let mut cfg: Option<ZodaConfig> = None;
    let mut original_len = 0usize;
    let mut shard_words = 0usize;
    let mut valid: Vec<&ZodaShard> = Vec::new();

    for s in shards {
        if !verify_shard(zoda_root, s) {
            continue;
        }
        if let Some(c) = cfg {
            if s.k != c.k || s.n != c.n || s.original_len != original_len || s.words.len() != shard_words {
                continue;
            }
        } else {
            let c = ZodaConfig { k: s.k, n: s.n };
            c.validate()?;
            cfg = Some(c);
            original_len = s.original_len;
            shard_words = s.words.len();
        }
        if !valid.iter().any(|v| v.index == s.index) {
            valid.push(s);
            if let Some(c) = cfg {
                if valid.len() == c.k {
                    break;
                }
            }
        }
    }

    let cfg = cfg.ok_or(ZodaError::InsufficientShards { needed: 1, got: 0 })?;
    if valid.len() < cfg.k {
        return Err(ZodaError::InsufficientShards {
            needed: cfg.k,
            got: valid.len(),
        });
    }

    let pts: Vec<BinaryElem32> = valid.iter().map(|s| eval_point(s.index)).collect();
    let mut out_bytes = Vec::with_capacity(cfg.k * shard_words * 4);
    for row in 0..cfg.k {
        let w = lagrange_weights(&pts, eval_point(row));
        for col in 0..shard_words {
            let mut acc = BinaryElem32::zero();
            for j in 0..cfg.k {
                let elem = BinaryElem32::from(valid[j].words[col]);
                acc = acc.add(&w[j].mul(&elem));
            }
            out_bytes.extend_from_slice(&acc.poly().value().to_le_bytes());
        }
    }
    out_bytes.truncate(original_len);

    // Re-encode and verify exact zoda_root match (guarantees all n shards are consistent!)
    let reencoded = encode_block_da(&out_bytes, cfg)?;
    if &reencoded.zoda_root != zoda_root {
        return Err(ZodaError::IntegrityCheckFailed);
    }
    Ok(out_bytes)
}

// ============================================================================
// ZODA-VSS: Post-Quantum, Information-Theoretically Hiding Verifiable Secret
// Sharing over GF(2^32) (128-bit dealer soundness via 4 blinded random linear
// checks, zero elliptic curves, zero pairings).
// ============================================================================

/// Number of independent GF(2^32) random linear checks (4 * 32 = 128-bit soundness).
pub const ZODA_VSS_CHECKS: usize = 4;

/// Public ZODA-VSS commitment posted on-chain (or in a listing / mempool envelope).
/// - `vss_root`: 32-byte BLAKE3 Merkle root over all `n` validator shards.
/// - `check_polys`: `4` degree-`(k-1)` polynomials `Q_m(x) = B_m(x) + sum_c alpha_{m,c} * P_c(x)`
///   where each `B_m(x)` is a fresh uniformly random degree-`(k-1)` blinding polynomial so
///   `Q_m(0)` reveals 0 bits about the secret even given all 4 polynomials + any `k - 1` shards!
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZodaVssCommitment {
    pub k: usize,
    pub n: usize,
    pub secret_len: usize,
    pub vss_root: Hash32,
    /// `check_polys[m]` holds the `k` coefficients `[c_0, c_1, ..., c_{k-1}]` of `Q_m(x)`.
    pub check_polys: Vec<Vec<u32>>,
}

/// One validator's private ZODA-VSS shard + Merkle inclusion proof against `vss_root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZodaVssShard {
    pub index: usize, // 0..n (evaluated at nonzero field point x = index + 1)
    pub secret_words: Vec<u32>,
    pub blind_words: [u32; ZODA_VSS_CHECKS],
    pub merkle_proof: Vec<(Hash32, bool)>,
}

/// Output of `encode_vss`: public commitment + `n` private shards (one per validator).
#[derive(Clone, Debug)]
pub struct ZodaVssDeal {
    pub commitment: ZodaVssCommitment,
    pub shards: Vec<ZodaVssShard>,
}

#[inline]
fn eval_poly_horner(coeffs: &[u32], x: BinaryElem32) -> BinaryElem32 {
    let mut acc = BinaryElem32::zero();
    for &c in coeffs.iter().rev() {
        acc = acc.mul(&x).add(&BinaryElem32::from(c));
    }
    acc
}

fn vss_challenge_alpha(vss_root: &Hash32, check_idx: usize, col: usize) -> BinaryElem32 {
    let mut buf = [0u8; 48];
    buf[..32].copy_from_slice(vss_root);
    buf[32..40].copy_from_slice(&(check_idx as u64).to_le_bytes());
    buf[40..48].copy_from_slice(&(col as u64).to_le_bytes());
    let h = blake3_hash(b"penumbra2-zoda-vss-chal-v1", &buf);
    BinaryElem32::from(u32::from_le_bytes([h[0], h[1], h[2], h[3]]))
}

fn vss_shard_leaf_hash(
    index: usize,
    secret_len: usize,
    k: usize,
    n: usize,
    secret_words: &[u32],
    blind_words: &[u32; ZODA_VSS_CHECKS],
) -> Hash32 {
    let mut buf = Vec::with_capacity(32 + (secret_words.len() + ZODA_VSS_CHECKS) * 4);
    buf.extend_from_slice(&(index as u64).to_le_bytes());
    buf.extend_from_slice(&(secret_len as u64).to_le_bytes());
    buf.extend_from_slice(&(k as u64).to_le_bytes());
    buf.extend_from_slice(&(n as u64).to_le_bytes());
    for &w in secret_words {
        buf.extend_from_slice(&w.to_le_bytes());
    }
    for &b in blind_words {
        buf.extend_from_slice(&b.to_le_bytes());
    }
    blake3_hash(b"penumbra2-zoda-vss-leaf-v1", &buf)
}

/// Information-theoretically hiding, post-quantum Verifiable Secret Sharing (`(k, n)` over `GF(2^32)`).
///
/// - Any `< k` shards + the entire `ZodaVssCommitment` reveal **0 bits** of `secret`.
/// - Every validator verifies its own shard in `O(secret_len + log n)` via `verify_vss_shard`.
/// - Any `>= k` verified shards reconstruct `secret` via `reconstruct_vss`.
pub fn encode_vss(secret: &[u8], cfg: ZodaConfig) -> Result<ZodaVssDeal, ZodaError> {
    use rand::RngCore;
    let mut rng = rand::rngs::OsRng;
    let mut seed = [0u8; 32];
    rng.fill_bytes(&mut seed);
    encode_vss_with_seed(secret, cfg, seed)
}

/// Deterministic-seed variant of `encode_vss` (useful for reproducible testing; production uses `encode_vss`).
pub fn encode_vss_with_seed(
    secret: &[u8],
    cfg: ZodaConfig,
    seed: [u8; 32],
) -> Result<ZodaVssDeal, ZodaError> {
    cfg.validate()?;
    if cfg.n >= u32::MAX as usize {
        return Err(ZodaError::InvalidParams { k: cfg.k, n: cfg.n });
    }
    let secret_len = secret.len();
    let num_words = secret_len.div_ceil(4).max(1);

    let next_rand_u32 = |tag: u8, a: usize, b: usize| -> u32 {
        let mut buf = [0u8; 49];
        buf[..32].copy_from_slice(&seed);
        buf[32] = tag;
        buf[33..41].copy_from_slice(&(a as u64).to_le_bytes());
        buf[41..49].copy_from_slice(&(b as u64).to_le_bytes());
        let h = blake3_hash(b"penumbra2-zoda-vss-rng-v1", &buf);
        u32::from_le_bytes([h[0], h[1], h[2], h[3]])
    };

    // 1. Build degree-(k-1) Shamir polynomials P_c(x) with P_c(0) = secret_word[c].
    let mut secret_polys: Vec<Vec<u32>> = Vec::with_capacity(num_words);
    for c in 0..num_words {
        let mut coeffs = Vec::with_capacity(cfg.k);
        let off = c * 4;
        let mut b = [0u8; 4];
        for j in 0..4 {
            if off + j < secret_len {
                b[j] = secret[off + j];
            }
        }
        coeffs.push(u32::from_le_bytes(b));
        for d in 1..cfg.k {
            coeffs.push(next_rand_u32(1, c, d));
        }
        secret_polys.push(coeffs);
    }

    // 2. Build 4 uniformly random degree-(k-1) blinding polynomials B_m(x) (random B_m(0)!).
    let mut blind_polys: Vec<Vec<u32>> = Vec::with_capacity(ZODA_VSS_CHECKS);
    for m in 0..ZODA_VSS_CHECKS {
        let mut coeffs = Vec::with_capacity(cfg.k);
        for d in 0..cfg.k {
            coeffs.push(next_rand_u32(2, m, d));
        }
        blind_polys.push(coeffs);
    }

    // 3. Evaluate all polynomials at nonzero points x = index + 1 (1..=n).
    let mut raw_secret_shards: Vec<Vec<u32>> = Vec::with_capacity(cfg.n);
    let mut raw_blind_shards: Vec<[u32; ZODA_VSS_CHECKS]> = Vec::with_capacity(cfg.n);
    for i in 0..cfg.n {
        let x = eval_point(i + 1);
        let mut sw = Vec::with_capacity(num_words);
        for poly in &secret_polys {
            sw.push(eval_poly_horner(poly, x).poly().value());
        }
        let mut bw = [0u32; ZODA_VSS_CHECKS];
        for (m, bpoly) in blind_polys.iter().enumerate() {
            bw[m] = eval_poly_horner(bpoly, x).poly().value();
        }
        raw_secret_shards.push(sw);
        raw_blind_shards.push(bw);
    }

    // 4. Commit all n shards into BLAKE3 Merkle tree -> vss_root.
    let leaves: Vec<Hash32> = (0..cfg.n)
        .map(|i| {
            vss_shard_leaf_hash(
                i,
                secret_len,
                cfg.k,
                cfg.n,
                &raw_secret_shards[i],
                &raw_blind_shards[i],
            )
        })
        .collect();
    let (vss_root, proofs) = build_shard_merkle(&leaves);

    // 5. Fiat-Shamir 4 blinded check polynomials Q_m(x) = B_m(x) + sum_c alpha_{m,c} * P_c(x).
    let mut check_polys: Vec<Vec<u32>> = Vec::with_capacity(ZODA_VSS_CHECKS);
    for m in 0..ZODA_VSS_CHECKS {
        let mut q = vec![BinaryElem32::zero(); cfg.k];
        for d in 0..cfg.k {
            q[d] = BinaryElem32::from(blind_polys[m][d]);
        }
        for c in 0..num_words {
            let alpha = vss_challenge_alpha(&vss_root, m, c);
            for d in 0..cfg.k {
                let term = alpha.mul(&BinaryElem32::from(secret_polys[c][d]));
                q[d] = q[d].add(&term);
            }
        }
        check_polys.push(q.into_iter().map(|e| e.poly().value()).collect());
    }

    let shards = raw_secret_shards
        .into_iter()
        .zip(raw_blind_shards)
        .zip(proofs)
        .enumerate()
        .map(|(index, ((secret_words, blind_words), merkle_proof))| ZodaVssShard {
            index,
            secret_words,
            blind_words,
            merkle_proof,
        })
        .collect();

    Ok(ZodaVssDeal {
        commitment: ZodaVssCommitment {
            k: cfg.k,
            n: cfg.n,
            secret_len,
            vss_root,
            check_polys,
        },
        shards,
    })
}

/// Verify one validator's ZODA-VSS shard against the public `ZodaVssCommitment`.
/// Checks:
/// 1. Parameter & length bounds
/// 2. BLAKE3 Merkle inclusion in `vss_root`
/// 3. All 4 Fiat-Shamir degree-`(k-1)` consistency equations at `x = index + 1` (128-bit soundness)
pub fn verify_vss_shard(commitment: &ZodaVssCommitment, shard: &ZodaVssShard) -> bool {
    if commitment.k == 0
        || commitment.k > commitment.n
        || commitment.n >= u32::MAX as usize
        || shard.index >= commitment.n
        || commitment.check_polys.len() != ZODA_VSS_CHECKS
    {
        return false;
    }
    let expected_words = commitment.secret_len.div_ceil(4).max(1);
    if shard.secret_words.len() != expected_words {
        return false;
    }
    for q in &commitment.check_polys {
        if q.len() != commitment.k {
            return false;
        }
    }
    let expected_depth = commitment.n.next_power_of_two().trailing_zeros() as usize;
    if shard.merkle_proof.len() != expected_depth {
        return false;
    }

    // 1. Merkle inclusion against vss_root
    let mut cur = vss_shard_leaf_hash(
        shard.index,
        commitment.secret_len,
        commitment.k,
        commitment.n,
        &shard.secret_words,
        &shard.blind_words,
    );
    let mut idx = shard.index;
    for &(sib, sib_is_right) in &shard.merkle_proof {
        let expected_sib_is_right = (idx & 1) == 0;
        if sib_is_right != expected_sib_is_right {
            return false;
        }
        cur = if sib_is_right {
            hash_node(&cur, &sib)
        } else {
            hash_node(&sib, &cur)
        };
        idx >>= 1;
    }
    if cur != commitment.vss_root {
        return false;
    }

    // 2. Verify all 4 blinded ZODA-VSS linear checks: B_i[m] + sum_c alpha_{m,c} * S_i[c] == Q_m(i + 1)
    let x = eval_point(shard.index + 1);
    for m in 0..ZODA_VSS_CHECKS {
        let mut lhs = BinaryElem32::from(shard.blind_words[m]);
        for (c, &sw) in shard.secret_words.iter().enumerate() {
            let alpha = vss_challenge_alpha(&commitment.vss_root, m, c);
            lhs = lhs.add(&alpha.mul(&BinaryElem32::from(sw)));
        }
        let rhs = eval_poly_horner(&commitment.check_polys[m], x);
        if lhs != rhs {
            return false;
        }
    }
    true
}

/// Reconstruct the secret from any `>= k` valid ZODA-VSS shards via Lagrange interpolation at `x = 0`.
/// Automatically filters out forged/corrupted shards using `verify_vss_shard`.
pub fn reconstruct_vss(
    commitment: &ZodaVssCommitment,
    shards: &[ZodaVssShard],
) -> Result<Vec<u8>, ZodaError> {
    let cfg = ZodaConfig {
        k: commitment.k,
        n: commitment.n,
    };
    cfg.validate()?;

    let mut valid: Vec<&ZodaVssShard> = Vec::with_capacity(cfg.k);
    for s in shards {
        if verify_vss_shard(commitment, s) && !valid.iter().any(|v| v.index == s.index) {
            valid.push(s);
            if valid.len() == cfg.k {
                break;
            }
        }
    }
    if valid.len() < cfg.k {
        return Err(ZodaError::InsufficientShards {
            needed: cfg.k,
            got: valid.len(),
        });
    }

    let pts: Vec<BinaryElem32> = valid.iter().map(|s| eval_point(s.index + 1)).collect();
    let weights = lagrange_weights(&pts, BinaryElem32::zero());
    let num_words = commitment.secret_len.div_ceil(4).max(1);
    let mut out = Vec::with_capacity(num_words * 4);
    for c in 0..num_words {
        let mut acc = BinaryElem32::zero();
        for j in 0..cfg.k {
            acc = acc.add(&weights[j].mul(&BinaryElem32::from(valid[j].secret_words[c])));
        }
        out.extend_from_slice(&acc.poly().value().to_le_bytes());
    }
    out.truncate(commitment.secret_len);
    Ok(out)
}

#[cfg(test)]
mod vss_tests {
    use super::*;

    #[test]
    fn test_zoda_vss_roundtrip_and_tamper_rejection() {
        let cfg = ZodaConfig::validators_7(); // k=3, n=7
        let secret = b"penumbra2-secret-decryption-key-32-bytes!!";
        let deal = encode_vss_with_seed(secret, cfg, [0x42u8; 32]).expect("encode_vss");

        // All 7 validator shards verify independently!
        for s in &deal.shards {
            assert!(verify_vss_shard(&deal.commitment, s), "shard {} failed", s.index);
        }

        // Any 3 shards reconstruct the exact secret!
        let rec = reconstruct_vss(
            &deal.commitment,
            &[deal.shards[1].clone(), deal.shards[4].clone(), deal.shards[6].clone()],
        )
        .expect("reconstruct 3-of-7");
        assert_eq!(rec.as_slice(), secret);

        // Fewer than k (2 shards) MUST fail!
        assert!(reconstruct_vss(
            &deal.commitment,
            &[deal.shards[0].clone(), deal.shards[2].clone()],
        )
        .is_err());

        // Tampered shard fails verification AND reconstruct skips it cleanly when 3 honest shards remain!
        let mut bad = deal.shards[0].clone();
        bad.secret_words[0] ^= 1;
        assert!(!verify_vss_shard(&deal.commitment, &bad));

        let rec_with_bad = reconstruct_vss(
            &deal.commitment,
            &[
                bad,
                deal.shards[2].clone(),
                deal.shards[3].clone(),
                deal.shards[5].clone(),
            ],
        )
        .expect("reconstruct ignoring bad shard");
        assert_eq!(rec_with_bad.as_slice(), secret);

        // Tampered check polynomial fails verification!
        let mut bad_comm = deal.commitment.clone();
        bad_comm.check_polys[0][0] ^= 0xDEAD;
        assert!(!verify_vss_shard(&bad_comm, &deal.shards[0]));
    }
}
