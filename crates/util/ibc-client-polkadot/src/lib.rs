//! Polkadot BEEFY + MMR + Asset Hub parachain Blake2-256 state trie IBC light client verifier.

pub mod beefy;
pub mod error;
pub mod mmr;
pub mod scale;
pub mod trie;
pub mod verify;

pub use error::Error;

pub type Hash = [u8; 32];

/// Ethereum/BEEFY keccak256 (legacy padding).
pub fn keccak256(data: &[u8]) -> Hash {
    use tiny_keccak::{Hasher, Keccak};
    let mut k = Keccak::v256();
    k.update(data);
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

/// keccak256 over multiple slices without allocating.
pub fn keccak256_concat(parts: &[&[u8]]) -> Hash {
    use tiny_keccak::{Hasher, Keccak};
    let mut k = Keccak::v256();
    for p in parts {
        k.update(p);
    }
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

/// Substrate Blake2-256 hash used by Radix-16 state tries.
pub fn blake2_256(data: &[u8]) -> Hash {
    let out = blake2b_simd::Params::new().hash_length(32).hash(data);
    let mut h = [0u8; 32];
    h.copy_from_slice(out.as_bytes());
    h
}
