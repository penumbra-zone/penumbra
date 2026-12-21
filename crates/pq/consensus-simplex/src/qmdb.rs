//! Pure-Rust QMDB-style append-only authenticated KV store (`commonware-storage::qmdb::current`
//! model) backed by a sequential log, BLAKE3 Merkle Mountain Range (MMR), active-location bitmap,
//! and rolling ZODA DA shard retention — zero RocksDB, zero JMT pointer-chasing.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use penumbra_pq_pool::{blake3_hash, Hash32};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::zoda::ZodaShard;

#[derive(Debug, Error)]
pub enum QmdbError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Codec(String),
    #[error("corrupted QMDB log record at offset {0}")]
    CorruptedRecord(usize),
}

/// Append-only operation logged to `ops.qmdb` and committed into the BLAKE3 MMR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum QmdbOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

impl QmdbOp {
    fn leaf_hash(&self, location: u64) -> Result<Hash32, QmdbError> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&location.to_le_bytes());
        let encoded =
            postcard::to_allocvec(self).map_err(|e| QmdbError::Codec(format!("{e:?}")))?;
        payload.extend_from_slice(&encoded);
        Ok(blake3_hash(b"penumbra2-qmdb-mmr-leaf-v1", &payload))
    }
}

fn mmr_hash_parent(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left);
    buf[32..].copy_from_slice(right);
    blake3_hash(b"penumbra2-qmdb-mmr-node-v1", &buf)
}

/// Compact BLAKE3 Merkle Mountain Range with full level storage for O(log N) IBC v2 inclusion proofs.
#[derive(Clone, Debug, Default)]
struct Blake3Mmr {
    peaks: Vec<Option<Hash32>>,
    /// `levels[0]` holds leaf hashes, `levels[h]` holds level-`h` internal nodes.
    levels: Vec<Vec<Hash32>>,
    leaf_count: u64,
}

impl Blake3Mmr {
    fn push(&mut self, leaf: Hash32) {
        let mut cur = leaf;
        let mut h = 0usize;
        loop {
            if h == self.levels.len() {
                self.levels.push(Vec::new());
            }
            self.levels[h].push(cur);

            if h == self.peaks.len() {
                self.peaks.push(Some(cur));
                break;
            }
            if let Some(left) = self.peaks[h].take() {
                cur = mmr_hash_parent(&left, &cur);
                h += 1;
            } else {
                self.peaks[h] = Some(cur);
                break;
            }
        }
        self.leaf_count += 1;
    }

    fn non_empty_peaks(&self) -> Vec<(u8, Hash32)> {
        let mut out = Vec::new();
        for (h, peak) in self.peaks.iter().enumerate() {
            if let Some(p) = peak {
                out.push((h as u8, *p));
            }
        }
        out
    }

    fn root(&self) -> Hash32 {
        bag_mmr_peaks(self.leaf_count, &self.non_empty_peaks())
    }

    /// Generate an O(log N) Merkle branch proving `location` belongs to its exact MMR mountain peak.
    fn prove_leaf(&self, location: u64) -> Option<(u8, Vec<Hash32>, Vec<(u8, Hash32)>)> {
        if location >= self.leaf_count {
            return None;
        }
        // Peaks are ordered tallest -> shortest in leaf-offset order.
        let mut peaks_desc: Vec<(u8, Hash32)> = self.non_empty_peaks();
        peaks_desc.sort_by(|a, b| b.0.cmp(&a.0));

        let mut start = 0u64;
        let mut target_h = None;
        for (h, _) in &peaks_desc {
            let size = 1u64 << (*h as u32);
            if location < start + size {
                target_h = Some(*h);
                break;
            }
            start += size;
        }
        let peak_h = target_h?;
        let mut siblings = Vec::with_capacity(peak_h as usize);
        let mut idx = location as usize;
        for lvl in 0..(peak_h as usize) {
            let sib_idx = idx ^ 1;
            let sib = *self.levels.get(lvl)?.get(sib_idx)?;
            siblings.push(sib);
            idx >>= 1;
        }
        Some((peak_h, siblings, self.non_empty_peaks()))
    }
}

fn bag_mmr_peaks(leaf_count: u64, peaks_asc: &[(u8, Hash32)]) -> Hash32 {
    let mut bag = Vec::new();
    bag.extend_from_slice(&leaf_count.to_le_bytes());
    for (h, p) in peaks_asc {
        bag.push(*h);
        bag.extend_from_slice(p);
    }
    blake3_hash(b"penumbra2-qmdb-mmr-bag-v1", &bag)
}

/// Compact BLAKE3 MMR + active-bitmap inclusion proof replacing legacy ICS-23 JMT proofs for IBC v2 EVM light clients.
///
/// Proves BOTH:
/// 1. `QmdbOp::Put { key, value }` is committed at `location` in the BLAKE3 MMR, AND
/// 2. bit `location` is currently `1` (live/not deleted or overwritten!) inside `ActiveBitmap`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QmdbInclusionProof {
    pub location: u64,
    pub leaf_count: u64,
    pub peak_height: u8,
    pub siblings: Vec<Hash32>,
    /// All non-empty MMR peaks in ascending height order (`<= 64` entries).
    pub peaks_asc: Vec<(u8, Hash32)>,
    pub bitmap_root: Hash32,
    /// Exact 64-bit active-bitmap word containing bit `location % 64` (proves key is still LIVE!).
    pub bitmap_word: u64,
    pub bitmap_word_count: u64,
    pub bitmap_active_count: u64,
    pub bitmap_siblings: Vec<Hash32>,
}

fn bitmap_leaf_hash(word_idx: u64, word: u64) -> Hash32 {
    let mut buf = [0u8; 16];
    buf[..8].copy_from_slice(&word_idx.to_le_bytes());
    buf[8..16].copy_from_slice(&word.to_le_bytes());
    blake3_hash(b"penumbra2-qmdb-bm-leaf-v1", &buf)
}

fn bitmap_node_hash(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left);
    buf[32..].copy_from_slice(right);
    blake3_hash(b"penumbra2-qmdb-bm-node-v1", &buf)
}

fn bitmap_empty_leaf() -> Hash32 {
    blake3_hash(b"penumbra2-qmdb-bm-empty-v1", &[])
}

fn bitmap_root_from_merkle(active_count: u64, word_count: u64, tree_root: &Hash32) -> Hash32 {
    let mut buf = [0u8; 48];
    buf[..8].copy_from_slice(&active_count.to_le_bytes());
    buf[8..16].copy_from_slice(&word_count.to_le_bytes());
    buf[16..48].copy_from_slice(tree_root);
    blake3_hash(b"penumbra2-qmdb-bitmap-v2", &buf)
}

/// Standalone zero-trust verifier for a `QmdbInclusionProof` against an authenticated `qmdb_root`.
pub fn verify_qmdb_inclusion(
    expected_qmdb_root: &Hash32,
    key: &[u8],
    value: &[u8],
    proof: &QmdbInclusionProof,
) -> bool {
    if proof.location >= proof.leaf_count
        || proof.peak_height >= 63
        || proof.siblings.len() != proof.peak_height as usize
        || proof.peaks_asc.len() > 63
    {
        return false;
    }
    // 1. Verify active-bitmap membership: bit `location` MUST be 1 (kills stale/deleted key forgery!)
    if proof.bitmap_word_count == 0 || proof.bitmap_word_count > (1u64 << 58) {
        return false;
    }
    let word_idx = proof.location / 64;
    let bit_idx = (proof.location % 64) as u32;
    if word_idx >= proof.bitmap_word_count || ((proof.bitmap_word >> bit_idx) & 1) == 0 {
        return false;
    }
    let Some(padded_words) = proof.bitmap_word_count.checked_next_power_of_two() else {
        return false;
    };
    let expected_bm_depth = padded_words.trailing_zeros() as usize;
    if proof.bitmap_siblings.len() != expected_bm_depth {
        return false;
    }
    let mut bm_cur = bitmap_leaf_hash(word_idx, proof.bitmap_word);
    let mut bm_idx = word_idx;
    for sib in &proof.bitmap_siblings {
        bm_cur = if bm_idx & 1 == 0 {
            bitmap_node_hash(&bm_cur, sib)
        } else {
            bitmap_node_hash(sib, &bm_cur)
        };
        bm_idx >>= 1;
    }
    if bitmap_root_from_merkle(proof.bitmap_active_count, proof.bitmap_word_count, &bm_cur)
        != proof.bitmap_root
    {
        return false;
    }

    // 2. Check peaks_asc strictly ascending & their sizes sum to leaf_count.
    let mut prev_h: Option<u8> = None;
    let mut total_leaves = 0u64;
    for &(h, _) in &proof.peaks_asc {
        if h >= 63 {
            return false;
        }
        if let Some(p) = prev_h {
            if h <= p {
                return false;
            }
        }
        prev_h = Some(h);
        total_leaves = total_leaves.saturating_add(1u64 << (h as u32));
    }
    if total_leaves != proof.leaf_count {
        return false;
    }

    // 3. Verify `location` actually lies in the mountain of height `peak_height`.
    let mut peaks_desc = proof.peaks_asc.clone();
    peaks_desc.sort_by(|a, b| b.0.cmp(&a.0));
    let mut start = 0u64;
    let mut expected_peak = None;
    for (h, p) in &peaks_desc {
        let size = 1u64 << (*h as u32);
        if proof.location < start + size {
            if *h == proof.peak_height {
                expected_peak = Some(*p);
            }
            break;
        }
        start += size;
    }
    let Some(expected_peak) = expected_peak else {
        return false;
    };

    // 4. Fold leaf hash up to the mountain peak.
    let Ok(mut cur) = (QmdbOp::Put {
        key: key.to_vec(),
        value: value.to_vec(),
    })
    .leaf_hash(proof.location) else {
        return false;
    };
    let mut idx = proof.location;
    for sib in &proof.siblings {
        cur = if idx & 1 == 0 {
            mmr_hash_parent(&cur, sib)
        } else {
            mmr_hash_parent(sib, &cur)
        };
        idx >>= 1;
    }
    if cur != expected_peak {
        return false;
    }

    // 5. Verify full QMDB root (`mmr_root || bitmap_root || leaf_count`).
    let mmr_root = bag_mmr_peaks(proof.leaf_count, &proof.peaks_asc);
    let mut buf = Vec::with_capacity(72);
    buf.extend_from_slice(&mmr_root);
    buf.extend_from_slice(&proof.bitmap_root);
    buf.extend_from_slice(&proof.leaf_count.to_le_bytes());
    blake3_hash(b"penumbra2-qmdb-root-v1", &buf) == *expected_qmdb_root
}

/// Active-location bitmap committing which append-only log locations are currently live.
#[derive(Clone, Debug, Default)]
struct ActiveBitmap {
    words: Vec<u64>,
    active_count: u64,
}

impl ActiveBitmap {
    fn set(&mut self, loc: u64) {
        let w = (loc / 64) as usize;
        let b = (loc % 64) as u32;
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        let mask = 1u64 << b;
        if self.words[w] & mask == 0 {
            self.words[w] |= mask;
            self.active_count += 1;
        }
    }

    fn clear(&mut self, loc: u64) {
        let w = (loc / 64) as usize;
        let b = (loc % 64) as u32;
        if w < self.words.len() {
            let mask = 1u64 << b;
            if self.words[w] & mask != 0 {
                self.words[w] &= !mask;
                self.active_count = self.active_count.saturating_sub(1);
            }
        }
    }

    fn build_layers(&self) -> Vec<Vec<Hash32>> {
        if self.words.is_empty() {
            return vec![vec![bitmap_empty_leaf()]];
        }
        let padded = self.words.len().next_power_of_two();
        let mut base = Vec::with_capacity(padded);
        for (i, &w) in self.words.iter().enumerate() {
            base.push(bitmap_leaf_hash(i as u64, w));
        }
        base.resize(padded, bitmap_empty_leaf());
        let mut layers = vec![base];
        while let Some(prev) = layers.last() {
            if prev.len() <= 1 {
                break;
            }
            let mut next = Vec::with_capacity(prev.len() / 2);
            for pair in prev.chunks_exact(2) {
                next.push(bitmap_node_hash(&pair[0], &pair[1]));
            }
            layers.push(next);
        }
        layers
    }

    fn root(&self) -> Hash32 {
        let layers = self.build_layers();
        let tree_root = layers
            .last()
            .and_then(|l| l.first())
            .copied()
            .unwrap_or_else(bitmap_empty_leaf);
        bitmap_root_from_merkle(self.active_count, self.words.len() as u64, &tree_root)
    }

    fn prove_active_bit(&self, loc: u64) -> Option<(u64, u64, u64, Vec<Hash32>)> {
        let w = (loc / 64) as usize;
        let b = (loc % 64) as u32;
        let word = *self.words.get(w)?;
        if ((word >> b) & 1) == 0 {
            return None;
        }
        let layers = self.build_layers();
        let mut siblings = Vec::with_capacity(layers.len().saturating_sub(1));
        let mut idx = w;
        for layer in &layers[..layers.len().saturating_sub(1)] {
            siblings.push(*layer.get(idx ^ 1)?);
            idx >>= 1;
        }
        Some((word, self.words.len() as u64, self.active_count, siblings))
    }
}

/// Persistent QMDB-style append-only authenticated KV store + bounded ZODA shard store.
pub struct QmdbStore {
    dir: PathBuf,
    log_path: PathBuf,
    shards_dir: PathBuf,
    log_file: File,
    /// In-memory key -> (active log location, value) index.
    index: HashMap<Vec<u8>, (u64, Vec<u8>)>,
    mmr: Blake3Mmr,
    bitmap: ActiveBitmap,
    next_loc: u64,
    total_log_bytes: u64,
}

impl QmdbStore {
    /// Open or create a persistent QMDB directory, replaying `ops.qmdb` cleanly on restart.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, QmdbError> {
        let dir = dir.as_ref().to_path_buf();
        let shards_dir = dir.join("zoda_shards");
        fs::create_dir_all(&shards_dir)?;
        let log_path = dir.join("ops.qmdb");

        let mut index: HashMap<Vec<u8>, (u64, Vec<u8>)> = HashMap::new();
        let mut mmr = Blake3Mmr::default();
        let mut bitmap = ActiveBitmap::default();
        let mut next_loc = 0u64;
        let mut total_log_bytes = 0u64;

        if log_path.exists() {
            let raw = fs::read(&log_path)?;
            total_log_bytes = raw.len() as u64;
            let mut offset = 0usize;
            while offset < raw.len() {
                if offset + 36 > raw.len() {
                    return Err(QmdbError::CorruptedRecord(offset));
                }
                let len = u32::from_le_bytes([
                    raw[offset],
                    raw[offset + 1],
                    raw[offset + 2],
                    raw[offset + 3],
                ]) as usize;
                let mut expected_hash = [0u8; 32];
                expected_hash.copy_from_slice(&raw[offset + 4..offset + 36]);
                let start = offset + 36;
                let end = start.saturating_add(len);
                if end > raw.len() {
                    return Err(QmdbError::CorruptedRecord(offset));
                }
                let payload = &raw[start..end];
                if blake3_hash(b"penumbra2-qmdb-rec-v1", payload) != expected_hash {
                    return Err(QmdbError::CorruptedRecord(offset));
                }
                let op: QmdbOp = postcard::from_bytes(payload)
                    .map_err(|e| QmdbError::Codec(format!("{e:?}")))?;
                Self::apply_in_mem(&mut index, &mut mmr, &mut bitmap, &mut next_loc, op)?;
                offset = end;
            }
        }

        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;

        Ok(Self {
            dir,
            log_path,
            shards_dir,
            log_file,
            index,
            mmr,
            bitmap,
            next_loc,
            total_log_bytes,
        })
    }

    fn apply_in_mem(
        index: &mut HashMap<Vec<u8>, (u64, Vec<u8>)>,
        mmr: &mut Blake3Mmr,
        bitmap: &mut ActiveBitmap,
        next_loc: &mut u64,
        op: QmdbOp,
    ) -> Result<(), QmdbError> {
        let loc = *next_loc;
        let leaf = op.leaf_hash(loc)?;
        mmr.push(leaf);
        match op {
            QmdbOp::Put { key, value } => {
                if let Some((old_loc, _)) = index.insert(key, (loc, value)) {
                    bitmap.clear(old_loc);
                }
                bitmap.set(loc);
            }
            QmdbOp::Delete { key } => {
                if let Some((old_loc, _)) = index.remove(&key) {
                    bitmap.clear(old_loc);
                }
            }
        }
        *next_loc += 1;
        Ok(())
    }

    fn append_op(&mut self, op: QmdbOp) -> Result<(), QmdbError> {
        let payload =
            postcard::to_allocvec(&op).map_err(|e| QmdbError::Codec(format!("{e:?}")))?;
        let checksum = blake3_hash(b"penumbra2-qmdb-rec-v1", &payload);
        let len = u32::try_from(payload.len())
            .map_err(|_| QmdbError::Codec("QMDB record exceeds u32 length".into()))?
            .to_le_bytes();
        self.log_file.write_all(&len)?;
        self.log_file.write_all(&checksum)?;
        self.log_file.write_all(&payload)?;
        self.total_log_bytes += 36 + payload.len() as u64;
        Self::apply_in_mem(
            &mut self.index,
            &mut self.mmr,
            &mut self.bitmap,
            &mut self.next_loc,
            op,
        )
    }

    /// O(1) sequential append update.
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Result<(), QmdbError> {
        self.append_op(QmdbOp::Put {
            key: key.into(),
            value: value.into(),
        })
    }

    /// O(1) sequential append delete (marks prior log location inactive in the bitmap).
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> Result<(), QmdbError> {
        self.append_op(QmdbOp::Delete { key: key.into() })
    }

    /// O(1) in-memory lookup of current live value.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.index.get(key).map(|(_, v)| v.as_slice())
    }

    /// Generate a compact BLAKE3 MMR + active-bitmap inclusion proof for an active key (for IBC v2 EVM light clients).
    pub fn prove_inclusion(&self, key: &[u8]) -> Option<QmdbInclusionProof> {
        let &(loc, _) = self.index.get(key)?;
        let (peak_height, siblings, peaks_asc) = self.mmr.prove_leaf(loc)?;
        let (bitmap_word, bitmap_word_count, bitmap_active_count, bitmap_siblings) =
            self.bitmap.prove_active_bit(loc)?;
        Some(QmdbInclusionProof {
            location: loc,
            leaf_count: self.next_loc,
            peak_height,
            siblings,
            peaks_asc,
            bitmap_root: self.bitmap.root(),
            bitmap_word,
            bitmap_word_count,
            bitmap_active_count,
            bitmap_siblings,
        })
    }

    /// Flush appended operations to disk and return the authenticated QMDB root (`mmr || bitmap`).
    pub fn commit(&mut self) -> Result<Hash32, QmdbError> {
        self.log_file.flush()?;
        Ok(self.root())
    }

    /// Authenticated QMDB root committing both the BLAKE3 MMR peaks and the active-location bitmap.
    pub fn root(&self) -> Hash32 {
        let mut buf = Vec::with_capacity(72);
        buf.extend_from_slice(&self.mmr.root());
        buf.extend_from_slice(&self.bitmap.root());
        buf.extend_from_slice(&self.next_loc.to_le_bytes());
        blake3_hash(b"penumbra2-qmdb-root-v1", &buf)
    }

    pub fn active_keys(&self) -> usize {
        self.index.len()
    }

    pub fn total_ops(&self) -> u64 {
        self.next_loc
    }

    pub fn log_bytes(&self) -> u64 {
        self.total_log_bytes
    }

    /// Compact/prune all superseded & deleted log entries into a fresh sequential log file,
    /// keeping validator disk usage strictly bounded!
    pub fn prune_inactive(&mut self) -> Result<u64, QmdbError> {
        let mut live: Vec<(Vec<u8>, Vec<u8>)> = self
            .index
            .iter()
            .map(|(k, (_, v))| (k.clone(), v.clone()))
            .collect();
        live.sort_by(|a, b| a.0.cmp(&b.0));

        let tmp_path = self.dir.join("ops.qmdb.compact");
        let mut tmp_file = File::create(&tmp_path)?;
        let mut new_index = HashMap::with_capacity(live.len());
        let mut new_mmr = Blake3Mmr::default();
        let mut new_bitmap = ActiveBitmap::default();
        let mut new_loc = 0u64;
        let mut new_bytes = 0u64;

        for (k, v) in live {
            let op = QmdbOp::Put { key: k, value: v };
            let payload =
                postcard::to_allocvec(&op).map_err(|e| QmdbError::Codec(format!("{e:?}")))?;
            let checksum = blake3_hash(b"penumbra2-qmdb-rec-v1", &payload);
            let len = (payload.len() as u32).to_le_bytes();
            tmp_file.write_all(&len)?;
            tmp_file.write_all(&checksum)?;
            tmp_file.write_all(&payload)?;
            new_bytes += 36 + payload.len() as u64;
            Self::apply_in_mem(
                &mut new_index,
                &mut new_mmr,
                &mut new_bitmap,
                &mut new_loc,
                op,
            )?;
        }
        tmp_file.sync_all()?;
        drop(tmp_file);

        fs::rename(&tmp_path, &self.log_path)?;
        self.log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)?;
        let reclaimed = self.total_log_bytes.saturating_sub(new_bytes);
        self.index = new_index;
        self.mmr = new_mmr;
        self.bitmap = new_bitmap;
        self.next_loc = new_loc;
        self.total_log_bytes = new_bytes;
        Ok(reclaimed)
    }

    /// Persist this validator's verified ZODA shard for `height` and prune shards older than
    /// the rolling DA retention window (`max_retained_shards`).
    pub fn save_zoda_shard(
        &self,
        height: u64,
        shard: &ZodaShard,
        max_retained_shards: usize,
    ) -> Result<(), QmdbError> {
        let bytes =
            postcard::to_allocvec(shard).map_err(|e| QmdbError::Codec(format!("{e:?}")))?;
        let path = self.shards_dir.join(format!("{height:012}.shard"));
        fs::write(path, bytes)?;
        if max_retained_shards > 0 && height > max_retained_shards as u64 {
            let cutoff = height - max_retained_shards as u64;
            if let Ok(entries) = fs::read_dir(&self.shards_dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if let Some(stem) = name.strip_suffix(".shard") {
                            if let Ok(h) = stem.parse::<u64>() {
                                if h <= cutoff {
                                    let _ = fs::remove_file(entry.path());
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn load_zoda_shard(&self, height: u64) -> Result<Option<ZodaShard>, QmdbError> {
        let path = self.shards_dir.join(format!("{height:012}.shard"));
        if !path.exists() {
            return Ok(None);
        }
        let mut raw = Vec::new();
        File::open(path)?.read_to_end(&mut raw)?;
        let shard: ZodaShard =
            postcard::from_bytes(&raw).map_err(|e| QmdbError::Codec(format!("{e:?}")))?;
        Ok(Some(shard))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zoda::{encode_block_da, ZodaConfig};

    #[test]
    fn test_qmdb_persist_restart_prune_and_zoda_retention() {
        let tmp = std::env::temp_dir().join(format!(
            "penumbra2-qmdb-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);

        let root_before_restart;
        {
            let mut db = QmdbStore::open(&tmp).expect("open qmdb");
            for i in 0..50u32 {
                db.put(b"hot_key".to_vec(), format!("val-{i}").into_bytes())
                    .expect("put");
            }
            db.put(b"keep_key".to_vec(), b"stable-value".to_vec())
                .expect("put");
            db.put(b"temp_key".to_vec(), b"ephemeral".to_vec())
                .expect("put");
            db.delete(b"temp_key".to_vec()).expect("delete");
            root_before_restart = db.commit().expect("commit");
            assert_eq!(db.active_keys(), 2);
            assert_eq!(db.total_ops(), 53);

            // Verify rolling ZODA retention keeps only last 3 shards
            let da = encode_block_da(b"sample-zoda-da-block", ZodaConfig::validators_7())
                .expect("zoda");
            for h in 1..=6u64 {
                db.save_zoda_shard(h, &da.shards[0], 3).expect("save shard");
            }
            assert!(db.load_zoda_shard(1).expect("load1").is_none());
            assert!(db.load_zoda_shard(3).expect("load3").is_none());
            assert!(db.load_zoda_shard(4).expect("load4").is_some());
            assert!(db.load_zoda_shard(6).expect("load6").is_some());
        }

        // Crash/restart recovery: reopen and check bit-identical QMDB root & live values!
        {
            let mut db = QmdbStore::open(&tmp).expect("reopen qmdb");
            assert_eq!(db.root(), root_before_restart);
            assert_eq!(db.get(b"hot_key"), Some(b"val-49".as_slice()));
            assert_eq!(db.get(b"keep_key"), Some(b"stable-value".as_slice()));
            assert_eq!(db.get(b"temp_key"), None);

            // Compact inactive entries -> log shrinks substantially while live state stays intact!
            let proof_before = db.prove_inclusion(b"keep_key").expect("prove keep_key");
            assert!(verify_qmdb_inclusion(
                &root_before_restart,
                b"keep_key",
                b"stable-value",
                &proof_before
            ));
            assert!(
                !verify_qmdb_inclusion(
                    &root_before_restart,
                    b"keep_key",
                    b"tampered-val",
                    &proof_before
                ),
                "tampered value MUST fail QMDB MMR inclusion proof"
            );

            let bytes_before = db.log_bytes();
            let reclaimed = db.prune_inactive().expect("prune");
            assert!(reclaimed > 0);
            assert!(db.log_bytes() < bytes_before / 5);
            assert_eq!(db.active_keys(), 2);
            assert_eq!(db.get(b"hot_key"), Some(b"val-49".as_slice()));
            assert_eq!(db.get(b"keep_key"), Some(b"stable-value".as_slice()));
            let root_after_prune = db.root();
            let proof_after = db.prove_inclusion(b"hot_key").expect("prove hot_key after prune");
            assert!(verify_qmdb_inclusion(
                &root_after_prune,
                b"hot_key",
                b"val-49",
                &proof_after
            ));
        }

        let _ = fs::remove_dir_all(&tmp);
    }
}
