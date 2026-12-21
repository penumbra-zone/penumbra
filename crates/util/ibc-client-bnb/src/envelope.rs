//! Transport envelope for `MembershipProof` inside classic IBC packet messages (I3, M2).
//!
//! Penumbra's `MsgRecvPacket` / `MsgAcknowledgement` / `MsgTimeout` (ibc-types 0.15.1,
//! `ibc-types-core-channel/src/msgs/*.rs`) decode the proof bytes as an ICS-23 `MerkleProof`
//! (`ibc.core.commitment.v1.MerkleProof { repeated cosmos.ics23.v1.CommitmentProof proofs = 1 }`)
//! before any client code runs. Raw `MembershipProof` bytes do not survive that decode, so a
//! BNB proof travels as exactly one `CommitmentProof` of the `exist` variant:
//!
//! ```text
//! MerkleProof {
//!   proofs: [ CommitmentProof { exist: ExistenceProof {
//!       key:   "/brinance.lightclients.bnb.v1.MembershipProof"   (ASCII, = MEMBERSHIP_PROOF_TYPE_URL)
//!       value: prost-encoded MembershipProof { account_proof, storage_proof }
//!       leaf:  unset,  path: []
//!   } } ]
//! }
//! ```
//!
//! Field numbers mirror ics23 0.12 `cosmos.ics23.v1` (`CommitmentProof.exist = 1`,
//! `ExistenceProof.key = 1, value = 2, leaf = 3, path = 4`) and ibc-proto 0.51
//! `MerkleProof.proofs = 1`. Decoding is strict: anything else is rejected.

use crate::error::Error;
use crate::types::{MembershipProof, MEMBERSHIP_PROOF_TYPE_URL};
use prost::Message;

#[derive(Clone, PartialEq, ::prost::Message)]
struct EnvExistenceProof {
    #[prost(bytes = "vec", tag = "1")]
    key: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    value: Vec<u8>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct EnvCommitmentProof {
    #[prost(message, optional, tag = "1")]
    exist: Option<EnvExistenceProof>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct EnvMerkleProof {
    #[prost(message, repeated, tag = "1")]
    proofs: Vec<EnvCommitmentProof>,
}

/// Encode `proof` as the bytes a relayer puts in `proof_commitment` / `proof_acked` /
/// `proof_unreceived` (and the handshake proof fields) of a classic IBC message.
pub fn encode_ibc_proof(proof: &MembershipProof) -> Vec<u8> {
    EnvMerkleProof {
        proofs: vec![EnvCommitmentProof {
            exist: Some(EnvExistenceProof { key: MEMBERSHIP_PROOF_TYPE_URL.as_bytes().to_vec(), value: proof.encode_to_vec() }),
        }],
    }
    .encode_to_vec()
}

/// Unwrap the envelope from the `(key, value)` of the single `exist` proof.
pub fn decode_exist(key: &[u8], value: &[u8]) -> Result<MembershipProof, Error> {
    if key != MEMBERSHIP_PROOF_TYPE_URL.as_bytes() {
        return Err(Error::Proof("envelope key is not the BNB MembershipProof type URL"));
    }
    let p = MembershipProof::decode(value).map_err(|_| Error::Proof("envelope value is not a MembershipProof"))?;
    // strict: reject trailing/unknown content by re-encoding
    if p.encode_to_vec() != value {
        return Err(Error::Proof("envelope value is not canonical"));
    }
    Ok(p)
}

/// Decode the full envelope bytes (as produced by `encode_ibc_proof`).
pub fn decode_ibc_proof(bytes: &[u8]) -> Result<MembershipProof, Error> {
    let m = EnvMerkleProof::decode(bytes).map_err(|_| Error::Proof("not a MerkleProof envelope"))?;
    if m.proofs.len() != 1 {
        return Err(Error::Proof("envelope must hold exactly one proof"));
    }
    let e = m.proofs[0].exist.as_ref().ok_or(Error::Proof("envelope proof is not `exist`"))?;
    // strict: no other fields (leaf, path, other oneof variants) anywhere in the envelope
    if m.encode_to_vec() != bytes {
        return Err(Error::Proof("envelope is not canonical"));
    }
    decode_exist(&e.key, &e.value)
}
