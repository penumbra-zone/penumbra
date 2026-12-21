//! Polkadot BEEFY (`sp-consensus-beefy`) commitment & secp256k1 authority-set proof verifier.

use std::collections::BTreeSet;

use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::scale;
use crate::{keccak256, keccak256_concat, Hash};

/// Standard Polkadot BEEFY payload ID for the Keccak256 MMR root (`b"mh"`).
pub const MMR_ROOT_ID: [u8; 2] = *b"mh";

/// Maximum supported BEEFY authority set size (guards against overflow and DoS).
pub const MAX_AUTHORITY_SET_LEN: u32 = 1_048_576;

/// Depth of a balanced binary Merkle tree with `len` leaves (`ceil(log2(len))`).
pub fn merkle_tree_depth(len: u32) -> usize {
    if len <= 1 {
        0
    } else {
        (len as u64)
            .checked_next_power_of_two()
            .map(|p| p.trailing_zeros() as usize)
            .unwrap_or(64)
    }
}

/// Verify a balanced Keccak256 binary Merkle proof for `leaf` at `index` among `len` leaves.
pub fn verify_binary_merkle_proof(
    leaf: &Hash,
    index: u32,
    len: u32,
    proof: &[Hash],
    root: &Hash,
) -> bool {
    if len == 0 || index >= len {
        return false;
    }
    let depth = merkle_tree_depth(len);
    if proof.len() != depth || depth >= 64 || ((index as u64) >> depth) != 0 {
        return false;
    }
    let mut cur = *leaf;
    let mut idx = index as u64;
    for sib in proof {
        cur = if idx & 1 == 0 {
            keccak256_concat(&[&cur, sib])
        } else {
            keccak256_concat(&[sib, &cur])
        };
        idx >>= 1;
    }
    cur == *root
}

/// Compute the 20-byte BEEFY/Ethereum address from an uncompressed secp256k1 verifying key.
pub fn eth_address_from_vk(vk: &VerifyingKey) -> [u8; 20] {
    let pt = vk.to_encoded_point(false);
    let raw = pt.as_bytes();
    let h = keccak256(&raw[1..65]);
    let mut addr = [0u8; 20];
    addr.copy_from_slice(&h[12..32]);
    addr
}

/// Derive the 20-byte BEEFY/Ethereum address from a 33-byte compressed secp256k1 public key.
pub fn eth_address_from_compressed(pk33: &[u8; 33]) -> Result<[u8; 20], Error> {
    let vk = VerifyingKey::from_sec1_bytes(pk33).map_err(|_| Error::InvalidSignature)?;
    Ok(eth_address_from_vk(&vk))
}

/// Decode a live Polkadot `VersionedFinalityProof::V1` (`b"BEEF"` justification) into
/// `(BeefyCommitment, Vec<(authority_index, signature65)>)`.
///
/// Exact Polkadot mainnet wire format (`sp_consensus_beefy::VersionedFinalityProof::V1`):
/// `tag(0x01) || Commitment || signatures_from: (validator_positions: Vec<u8>, total_validators: u32 LE, sigs: Vec<[u8; 65]>)`
/// where bit `i` of `validator_positions` (**MSB-first**, `7 - (i % 8)`, matching `beefy-crypto` / `snowbridge`)
/// marks whether authority `i` signed.
pub fn decode_beefy_justification_v1(
    raw: &[u8],
) -> Result<(BeefyCommitment, Vec<(u32, [u8; 65])>), Error> {
    if raw.first() != Some(&0x01) {
        return Err(Error::InvalidScale("expected VersionedFinalityProof::V1 tag 0x01"));
    }
    let mut pos = 1usize;

    let (payload_len, n) = scale::decode_compact_u32(&raw[pos..])?;
    pos += n;
    let mut payload = Vec::with_capacity(payload_len as usize);
    for _ in 0..payload_len {
        if pos + 2 > raw.len() {
            return Err(Error::InvalidScale("truncated BEEFY payload id"));
        }
        let id = [raw[pos], raw[pos + 1]];
        pos += 2;
        let (data, n) = scale::decode_bytes(&raw[pos..])?;
        pos += n;
        payload.push((id, data.to_vec()));
    }

    if pos + 12 > raw.len() {
        return Err(Error::InvalidScale("truncated BEEFY commitment header"));
    }
    let block_number = u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]);
    pos += 4;
    let validator_set_id = u64::from_le_bytes([
        raw[pos],
        raw[pos + 1],
        raw[pos + 2],
        raw[pos + 3],
        raw[pos + 4],
        raw[pos + 5],
        raw[pos + 6],
        raw[pos + 7],
    ]);
    pos += 8;

    // Decode `validator_positions` (SCALE byte vec — LSB-first bitfield) + `total_validators: u32 LE`.
    // Note: Polkadot's `BitBox` / `BitVec` encodes a compact byte length covering all authority bits.
    let (bit_bytes, n) = scale::decode_bytes(&raw[pos..])?;
    pos += n;
    if pos + 4 > raw.len() {
        return Err(Error::InvalidScale("truncated BEEFY total_validators"));
    }
    let total_validators = u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]);
    pos += 4;

    let (sig_count, n) = scale::decode_compact_u32(&raw[pos..])?;
    pos += n;

    // Collect set authority indices from the MSB-first bitfield up to `total_validators`.
    let mut signer_indices = Vec::with_capacity(sig_count as usize);
    for idx in 0..total_validators {
        let byte_i = (idx / 8) as usize;
        let bit_i = 7 - ((idx % 8) as u8);
        if let Some(&b) = bit_bytes.get(byte_i) {
            if ((b >> bit_i) & 1) == 1 {
                signer_indices.push(idx);
            }
        }
    }
    if signer_indices.len() != sig_count as usize {
        return Err(Error::InvalidScale("BEEFY bitfield popcount != signature count"));
    }

    let sig_bytes_total = (sig_count as usize)
        .checked_mul(65)
        .ok_or(Error::InvalidScale("BEEFY signature list overflow"))?;
    if pos + sig_bytes_total != raw.len() {
        return Err(Error::InvalidScale("BEEFY signature bytes length mismatch"));
    }
    let mut sigs = Vec::with_capacity(sig_count as usize);
    for idx in signer_indices {
        let mut sig = [0u8; 65];
        sig.copy_from_slice(&raw[pos..pos + 65]);
        pos += 65;
        sigs.push((idx, sig));
    }

    Ok((
        BeefyCommitment {
            payload,
            block_number,
            validator_set_id,
        },
        sigs,
    ))
}

/// Polkadot BEEFY validator authority set commitment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeefyAuthoritySet {
    pub id: u64,
    pub len: u32,
    pub root: Hash,
}

impl BeefyAuthoritySet {
    pub fn scale_encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.id.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.root);
    }
}

/// Polkadot BEEFY commitment signed by validators.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeefyCommitment {
    pub payload: Vec<([u8; 2], Vec<u8>)>,
    pub block_number: u32,
    pub validator_set_id: u64,
}

impl BeefyCommitment {
    pub fn scale_encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        scale::encode_compact_u32(self.payload.len() as u32, &mut out);
        for (id, data) in &self.payload {
            out.extend_from_slice(id);
            scale::encode_bytes(data, &mut out);
        }
        out.extend_from_slice(&self.block_number.to_le_bytes());
        out.extend_from_slice(&self.validator_set_id.to_le_bytes());
        out
    }

    pub fn hash(&self) -> Hash {
        keccak256(&self.scale_encode())
    }

    pub fn mmr_root(&self) -> Result<Hash, Error> {
        for (id, data) in &self.payload {
            if *id == MMR_ROOT_ID {
                let arr: Hash = data
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::MissingMmrRootPayload)?;
                return Ok(arr);
            }
        }
        Err(Error::MissingMmrRootPayload)
    }
}

/// One validator's secp256k1 recoverable signature + Merkle proof into `BeefyAuthoritySet::root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatorSignatureProof {
    pub authority_index: u32,
    #[serde(
        serialize_with = "ser_sig65",
        deserialize_with = "de_sig65"
    )]
    pub signature: [u8; 65],
    pub merkle_proof: Vec<Hash>,
}

fn ser_sig65<S: serde::Serializer>(arr: &[u8; 65], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_bytes(arr)
}

fn de_sig65<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 65], D::Error> {
    let bytes = Vec::<u8>::deserialize(d)?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| serde::de::Error::invalid_length(v.len(), &"65-byte signature"))
}

/// A BEEFY commitment accompanied by validator signature proofs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedBeefyCommitment {
    pub commitment: BeefyCommitment,
    pub signatures: Vec<ValidatorSignatureProof>,
}

/// Verify a `> 2/3` BEEFY secp256k1 supermajority over `signed.commitment`.
/// Rejects high-S malleable signatures, duplicate authority indices, out-of-bounds indices,
/// mismatched `validator_set_id`, and invalid authority Merkle proofs.
pub fn verify_beefy_commitment(
    signed: &SignedBeefyCommitment,
    set: &BeefyAuthoritySet,
) -> Result<(Hash, usize), Error> {
    if set.len == 0 || set.len > MAX_AUTHORITY_SET_LEN || signed.commitment.validator_set_id != set.id {
        return Err(Error::InvalidAuthoritySet);
    }
    let mmr_root = signed.commitment.mmr_root()?;
    let msg_hash = signed.commitment.hash();

    let mut seen = BTreeSet::new();
    for s in &signed.signatures {
        if s.authority_index >= set.len {
            return Err(Error::AuthorityOutOfBounds);
        }
        if !seen.insert(s.authority_index) {
            return Err(Error::DuplicateAuthority);
        }
        let sig = Signature::from_slice(&s.signature[..64]).map_err(|_| Error::InvalidSignature)?;
        // Reject malleable high-S signatures.
        if sig.normalize_s().is_some() {
            return Err(Error::InvalidSignature);
        }
        let rec_byte = match s.signature[64] {
            0 | 27 => 0u8,
            1 | 28 => 1u8,
            _ => return Err(Error::InvalidSignature),
        };
        let rid = RecoveryId::try_from(rec_byte).map_err(|_| Error::InvalidSignature)?;
        let vk = VerifyingKey::recover_from_prehash(&msg_hash, &sig, rid)
            .map_err(|_| Error::InvalidSignature)?;
        let addr = eth_address_from_vk(&vk);
        let leaf = keccak256(&addr);
        if !verify_binary_merkle_proof(
            &leaf,
            s.authority_index,
            set.len,
            &s.merkle_proof,
            &set.root,
        ) {
            return Err(Error::InvalidAuthorityMerkleProof);
        }
    }

    let verified = seen.len();
    let required = (2 * set.len as usize) / 3 + 1;
    if verified < required {
        return Err(Error::QuorumNotMet {
            votes: verified,
            required,
        });
    }
    Ok((mmr_root, verified))
}
