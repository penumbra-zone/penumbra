//! Shared `#![no_std]` post-quantum bridge verifier for Arbitrum Stylus (WASM) and
//! Polkadot Asset Hub (PolkaVM / `pallet-revive`).
//!
//! Verifies:
//! 1. `ligerito-wots 0.10.0` Simplex BFT `> 2/3` stake-weighted finality certificates;
//! 2. `QmdbInclusionProof` BLAKE3 Merkle Mountain Range + active-location bitmap proofs;
//! 3. `Bonsai-160` threshold custody operator quorums.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod consensus;
pub mod hash;
pub mod qmdb;

pub use consensus::{
    verify_bonsai_quorum, verify_bridge_packet_against_app_root, verify_bridge_packet_bytes,
    verify_bridge_packet_with_qmdb_root, verify_simplex_finality, BonsaiOperator,
    BridgePacketProof, SimplexFinalityProof, SimplexHeader, ValidatorEntry,
    MAX_BRIDGE_PACKET_PROOF_BYTES,
};
pub use hash::{blake3_hash, Hash32};
pub use qmdb::{
    verify_qmdb_inclusion, verify_qmdb_inclusion_bytes, QmdbInclusionProof, QmdbOp,
    MAX_QMDB_PROOF_BYTES,
};

/// Errors returned by the `#![no_std]` bridge verifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyError {
    PayloadTooLarge,
    CodecError,
    InvalidMmrProof,
    InvalidBitmap,
    InactiveLocation,
    RootMismatch,
    EmptyValidatorSet,
    ValidatorOutOfBounds,
    DuplicateSigner,
    ViewOutOfEpoch,
    InvalidVoteBytes,
    InvalidNotarizeSignature,
    InvalidFinalizeSignature,
    InvalidBonsaiSignature,
    InsufficientQuorum,
}

impl core::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::PayloadTooLarge => f.write_str("proof payload exceeds maximum allowed size"),
            Self::CodecError => f.write_str("postcard encoding/decoding failed"),
            Self::InvalidMmrProof => f.write_str("invalid QMDB MMR inclusion proof"),
            Self::InvalidBitmap => f.write_str("invalid QMDB active bitmap proof"),
            Self::InactiveLocation => f.write_str("QMDB log location is not active (deleted/stale)"),
            Self::RootMismatch => f.write_str("QMDB root mismatch"),
            Self::EmptyValidatorSet => f.write_str("validator set is empty or has zero total stake"),
            Self::ValidatorOutOfBounds => f.write_str("signer index out of bounds"),
            Self::DuplicateSigner => f.write_str("duplicate signer index"),
            Self::ViewOutOfEpoch => f.write_str("vote view outside validator epoch registration"),
            Self::InvalidVoteBytes => f.write_str("malformed consensus vote bytes"),
            Self::InvalidNotarizeSignature => f.write_str("invalid WOTS+C notarize signature"),
            Self::InvalidFinalizeSignature => f.write_str("invalid finalize-fast vote proof"),
            Self::InvalidBonsaiSignature => f.write_str("invalid Bonsai-160 signature"),
            Self::InsufficientQuorum => f.write_str("insufficient quorum weight"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for VerifyError {}
