//! Fee-tiered post-quantum encrypted DA memos for `penumbra-2`.
//!
//! Memos ride in the ZODA DA payload (never in validator consensus state) and are padded to
//! fixed-size buckets (`0 B` / `512 B` / `2048 B`) so message length never leaks:
//! - `DaMemoTier::None` (0 B, 0 extra fee): Tachyon out-of-band / DEX swaps / high-frequency trading.
//! - `DaMemoTier::Standard512` (512 B padded, 500 uUM DA fee): standard shielded transfer memo.
//! - `DaMemoTier::Extended2048` (2048 B padded, 2000 uUM DA fee): rich receipts / invoices.
//!
//! Uses pure BLAKE3-CTR + Encrypt-then-MAC (256-bit post-quantum symmetric security, 100% WASM safe).

use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::keys::{blake3_hash, Hash32};

pub const MEMO_BUCKET_STANDARD: usize = 512;
pub const MEMO_BUCKET_EXTENDED: usize = 2048;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MemoError {
    #[error("memo plaintext ({got} bytes) exceeds tier capacity ({max} bytes)")]
    PlaintextTooLarge { got: usize, max: usize },
    #[error("cannot encrypt a memo with DaMemoTier::None")]
    TierIsNone,
    #[error("ciphertext length ({got}) does not match tier bucket ({expected})")]
    InvalidBucketSize { got: usize, expected: usize },
    #[error("memo authentication failed (wrong key, AAD, or tampered ciphertext)")]
    AuthFailed,
    #[error("corrupted padded memo length header")]
    CorruptedPadding,
}

/// Fixed-size DA memo fee tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaMemoTier {
    /// No DA memo (0 bytes on DA, 0 extra fee — out-of-band / Tachyon mode).
    None,
    /// Fixed 512-byte encrypted memo bucket (up to 510 plaintext bytes).
    Standard512,
    /// Fixed 2048-byte encrypted memo bucket (up to 2046 plaintext bytes).
    Extended2048,
}

impl DaMemoTier {
    pub const fn bucket_bytes(self) -> usize {
        match self {
            Self::None => 0,
            Self::Standard512 => MEMO_BUCKET_STANDARD,
            Self::Extended2048 => MEMO_BUCKET_EXTENDED,
        }
    }

    pub const fn max_plaintext_bytes(self) -> usize {
        match self {
            Self::None => 0,
            Self::Standard512 => MEMO_BUCKET_STANDARD - 2,
            Self::Extended2048 => MEMO_BUCKET_EXTENDED - 2,
        }
    }

    /// Deterministic extra DA fee in micro-UM (`uUM`) paid for DA storage & archive retention.
    pub const fn da_fee_micro_um(self) -> u64 {
        match self {
            Self::None => 0,
            Self::Standard512 => 500,
            Self::Extended2048 => 2_000,
        }
    }

    /// Pick the smallest tier that fits `plaintext_len`.
    pub fn fit(plaintext_len: usize) -> Result<Self, MemoError> {
        if plaintext_len == 0 {
            Ok(Self::None)
        } else if plaintext_len <= Self::Standard512.max_plaintext_bytes() {
            Ok(Self::Standard512)
        } else if plaintext_len <= Self::Extended2048.max_plaintext_bytes() {
            Ok(Self::Extended2048)
        } else {
            Err(MemoError::PlaintextTooLarge {
                got: plaintext_len,
                max: Self::Extended2048.max_plaintext_bytes(),
            })
        }
    }
}

/// Fixed-bucket post-quantum encrypted DA memo (`Encrypt-then-MAC` over BLAKE3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqEncryptedMemo {
    pub tier: DaMemoTier,
    pub nonce: [u8; 24],
    pub ciphertext: Vec<u8>,
    pub tag: Hash32,
}

fn derive_subkey(key: &[u8; 32], domain: &[u8]) -> [u8; 32] {
    blake3_hash(domain, key)
}

fn xor_keystream(key: &[u8; 32], nonce: &[u8; 24], data: &mut [u8]) {
    let k_enc = derive_subkey(key, b"penumbra2-pq-memo-kenc-v1");
    let mut block_input = [0u8; 64];
    block_input[..32].copy_from_slice(&k_enc);
    block_input[32..56].copy_from_slice(nonce);
    for (idx, chunk) in data.chunks_mut(32).enumerate() {
        block_input[56..64].copy_from_slice(&(idx as u64).to_le_bytes());
        let ks = blake3_hash(b"penumbra2-pq-memo-ks-v1", &block_input);
        for (b, k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= *k;
        }
    }
}

fn compute_mac(
    key: &[u8; 32],
    nonce: &[u8; 24],
    tier: DaMemoTier,
    aad: &[u8],
    ciphertext: &[u8],
) -> Hash32 {
    let k_mac = derive_subkey(key, b"penumbra2-pq-memo-kmac-v1");
    let mut buf = Vec::with_capacity(64 + aad.len() + ciphertext.len());
    buf.extend_from_slice(&k_mac);
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(&(tier.bucket_bytes() as u32).to_le_bytes());
    buf.extend_from_slice(&(aad.len() as u32).to_le_bytes());
    buf.extend_from_slice(aad);
    buf.extend_from_slice(ciphertext);
    blake3_hash(b"penumbra2-pq-memo-mac-v1", &buf)
}

#[inline(never)]
fn ct_eq_32(a: &Hash32, b: &Hash32) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= core::hint::black_box(a[i] ^ b[i]);
    }
    core::hint::black_box(diff) == 0
}

impl PqEncryptedMemo {
    /// Encrypt `plaintext` into a fixed-size `tier` bucket bound to `aad` (e.g. `tx_effect_hash`).
    pub fn encrypt(
        key: &[u8; 32],
        tier: DaMemoTier,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Self, MemoError> {
        let mut nonce = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        Self::encrypt_with_nonce(key, nonce, tier, plaintext, aad)
    }

    pub fn encrypt_with_nonce(
        key: &[u8; 32],
        nonce: [u8; 24],
        tier: DaMemoTier,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Self, MemoError> {
        if tier == DaMemoTier::None {
            return Err(MemoError::TierIsNone);
        }
        let max = tier.max_plaintext_bytes();
        if plaintext.len() > max {
            return Err(MemoError::PlaintextTooLarge {
                got: plaintext.len(),
                max,
            });
        }
        let mut buf = vec![0u8; tier.bucket_bytes()];
        let len_u16 = plaintext.len() as u16;
        buf[..2].copy_from_slice(&len_u16.to_le_bytes());
        buf[2..2 + plaintext.len()].copy_from_slice(plaintext);

        xor_keystream(key, &nonce, &mut buf);
        let tag = compute_mac(key, &nonce, tier, aad, &buf);
        Ok(Self {
            tier,
            nonce,
            ciphertext: buf,
            tag,
        })
    }

    /// Authenticate (constant-time) and decrypt this fixed-bucket memo.
    pub fn decrypt(&self, key: &[u8; 32], aad: &[u8]) -> Result<Vec<u8>, MemoError> {
        let expected_len = self.tier.bucket_bytes();
        if expected_len == 0 || self.ciphertext.len() != expected_len {
            return Err(MemoError::InvalidBucketSize {
                got: self.ciphertext.len(),
                expected: expected_len,
            });
        }
        let expected_tag = compute_mac(key, &self.nonce, self.tier, aad, &self.ciphertext);
        if !ct_eq_32(&self.tag, &expected_tag) {
            return Err(MemoError::AuthFailed);
        }
        let mut plain = self.ciphertext.clone();
        xor_keystream(key, &self.nonce, &mut plain);
        let msg_len = u16::from_le_bytes([plain[0], plain[1]]) as usize;
        if msg_len > self.tier.max_plaintext_bytes() {
            return Err(MemoError::CorruptedPadding);
        }
        Ok(plain[2..2 + msg_len].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fee_tiered_pq_memo_padding_and_auth() {
        let key = [0x5Au8; 32];
        let aad = b"tx-effect-hash-01";

        let short = PqEncryptedMemo::encrypt(&key, DaMemoTier::Standard512, b"hi", aad).expect("enc");
        let med = PqEncryptedMemo::encrypt(
            &key,
            DaMemoTier::Standard512,
            b"Invoice #442: 45 USDC for GPU prover pass",
            aad,
        )
        .expect("enc");

        // Exact same ciphertext size (512 B) regardless of plaintext length!
        assert_eq!(short.ciphertext.len(), 512);
        assert_eq!(med.ciphertext.len(), 512);
        assert_eq!(DaMemoTier::Standard512.da_fee_micro_um(), 500);
        assert_eq!(DaMemoTier::Extended2048.da_fee_micro_um(), 2_000);

        assert_eq!(short.decrypt(&key, aad).expect("dec"), b"hi");
        assert_eq!(
            med.decrypt(&key, aad).expect("dec"),
            b"Invoice #442: 45 USDC for GPU prover pass"
        );

        // Wrong key, wrong AAD, or 1-bit tamper MUST fail authentication!
        assert_eq!(short.decrypt(&[0x00u8; 32], aad), Err(MemoError::AuthFailed));
        assert_eq!(short.decrypt(&key, b"other-tx"), Err(MemoError::AuthFailed));
        let mut tampered = short.clone();
        tampered.ciphertext[10] ^= 0x01;
        assert_eq!(tampered.decrypt(&key, aad), Err(MemoError::AuthFailed));

        // Oversized plaintext for Standard512 rejected cleanly; fits Extended2048!
        let big = vec![b'x'; 1200];
        assert!(PqEncryptedMemo::encrypt(&key, DaMemoTier::Standard512, &big, aad).is_err());
        let ext = PqEncryptedMemo::encrypt(&key, DaMemoTier::Extended2048, &big, aad).expect("ext");
        assert_eq!(ext.ciphertext.len(), 2048);
        assert_eq!(ext.decrypt(&key, aad).expect("dec ext"), big);
    }
}
