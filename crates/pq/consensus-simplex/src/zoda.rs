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

    for i in 0..cfg.n {
        if i < cfg.k {
            raw_shards.push(data_rows[i].iter().map(|e| e.poly().value()).collect());
        } else {
            let w = lagrange_weights(&sys_points, eval_point(i));
            let mut out = vec![0u32; shard_words];
            for col in 0..shard_words {
                let mut acc = BinaryElem32::zero();
                for j in 0..cfg.k {
                    acc = acc.add(&w[j].mul(&data_rows[j][col]));
                }
                out[col] = acc.poly().value();
            }
            raw_shards.push(out);
        }
    }

    let leaves: Vec<Hash32> = raw_shards
        .iter()
        .enumerate()
        .map(|(i, words)| shard_leaf_hash(i, original_len, cfg.k, cfg.n, words))
        .collect();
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
