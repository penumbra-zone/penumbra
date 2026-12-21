//! BNB Chain (Parlia + fast finality) IBC light client verifier for Penumbra.
//!
//! See README.md for design details, trust assumptions, and fork rules.
//!
//! References (all pinned):
//! - bnb-chain/bsc `4bd1c73016e31038a0ce9fdadce24d19d7128e25` (consensus/parlia, core/types)
//! - datachainlab/parlia-elc `dda8be7c661bca9f70d6d7ff6bb2e24782cab288` (read and audited, not ported verbatim)
//! - bnb-chain/bsc-genesis-contract `84641812a013eda1593e058aeed4dc116c7746eb` (StakeHub, SlashIndicator)

pub mod bls;
pub mod envelope;
pub mod error;
pub mod fork;
pub mod header;
pub mod membership;
pub mod misbehaviour;
pub mod mpt;
pub mod rlp;
#[cfg(feature = "rpc-json")]
pub mod rpc_json;
pub mod types;
pub mod validator_set;
pub mod verify;

pub use error::Error;

pub type Hash = [u8; 32];
pub type Address = [u8; 20];

/// keccak256 (Ethereum, legacy padding).
pub fn keccak256(data: &[u8]) -> Hash {
    use tiny_keccak::{Hasher, Keccak};
    let mut k = Keccak::v256();
    k.update(data);
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

/// keccak256 over several slices (no allocation).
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
