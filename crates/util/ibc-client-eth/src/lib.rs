//! Ethereum Beacon (Deneb/Electra BLS12-381 + SSZ) and Arbitrum One L1-settled
//! IBC light client verifier for Penumbra v2.

pub mod arbitrum;
pub mod bls;
pub mod error;
pub mod membership;
pub mod mpt;
pub mod rlp;
pub mod ssz;
pub mod types;
pub mod verify;

pub use error::Error;

pub type Hash = [u8; 32];
pub type Address = [u8; 20];

/// Ethereum keccak256 (legacy padding).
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
