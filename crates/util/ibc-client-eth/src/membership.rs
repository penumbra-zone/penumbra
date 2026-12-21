//! Ethereum account & storage membership / non-membership verification (ERC-7201 IBC store).

use crate::error::Error;
use crate::mpt::verify_proof;
use crate::rlp;
use crate::types::{EthClientState, EthConsensusState, MembershipProof};
use crate::{keccak256, keccak256_concat, Address, Hash};

/// ERC-7201 `erc7201:ibc.commitment` slot.
pub const COMMITMENTS_SLOT: Hash = [
    0x1e, 0xe2, 0x22, 0x55, 0x49, 0x89, 0xdd, 0xa1, 0x20, 0xe2, 0x6e, 0xca, 0xcf, 0x75, 0x6f, 0xe1,
    0x23, 0x5c, 0xd8, 0xd7, 0x26, 0x70, 0x6b, 0x57, 0x51, 0x77, 0x15, 0xdd, 0xe4, 0xf0, 0xc9, 0x00,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub nonce: u64,
    pub balance: Vec<u8>,
    pub storage_root: Hash,
    pub code_hash: Hash,
}

/// Solidity mapping slot: `keccak256(key32 || slot32)`.
pub fn mapping_slot(key: &Hash, slot: &Hash) -> Hash {
    keccak256_concat(&[key, slot])
}

/// ERC-7201 commitment slot for an ICS-24 path.
pub fn commitment_slot(path: &[u8]) -> Hash {
    mapping_slot(&keccak256(path), &COMMITMENTS_SLOT)
}

pub fn verify_account(
    state_root: &Hash,
    address: &Address,
    proof: &[Vec<u8>],
) -> Result<Account, Error> {
    let v = verify_proof(state_root, &keccak256(address), proof)?.ok_or(Error::AccountMissing)?;
    let e = rlp::decode_list(&v)?;
    if e.len() != 4 {
        return Err(Error::Proof("account must have 4 fields"));
    }
    Ok(Account {
        nonce: e[0].u64()?,
        balance: e[1].uint_bytes(32)?.to_vec(),
        storage_root: e[2].fixed()?,
        code_hash: e[3].fixed()?,
    })
}

pub fn verify_storage(storage_root: &Hash, slot: &Hash, proof: &[Vec<u8>]) -> Result<Hash, Error> {
    let mut out = [0u8; 32];
    if let Some(v) = verify_proof(storage_root, &keccak256(slot), proof)? {
        let b = rlp::decode_exact(&v)?.uint_bytes(32)?;
        if b.is_empty() {
            return Err(Error::Proof("zero word stored"));
        }
        out[32 - b.len()..].copy_from_slice(b);
    }
    Ok(out)
}

pub fn verify_slot(
    state_root: &Hash,
    address: &Address,
    slot: &Hash,
    proof: &MembershipProof,
) -> Result<Hash, Error> {
    let acct = verify_account(state_root, address, &proof.account_proof)?;
    verify_storage(&acct.storage_root, slot, &proof.storage_proof)
}

pub enum Expect<'a> {
    KeccakOf(&'a [u8]),
    Raw(Hash),
    Absent,
}

pub fn check_word(word: &Hash, e: &Expect<'_>) -> Result<(), Error> {
    let want = match e {
        Expect::KeccakOf(v) => keccak256(v),
        Expect::Raw(w) => *w,
        Expect::Absent => [0u8; 32],
    };
    if *word != want {
        return Err(Error::ProofValueMismatch);
    }
    Ok(())
}

pub fn verify_membership(
    cs: &EthClientState,
    cons: &EthConsensusState,
    proof: &MembershipProof,
    path: &[u8],
    value: &[u8],
) -> Result<(), Error> {
    if cs.frozen {
        return Err(Error::ClientFrozen);
    }
    let w = verify_slot(
        &cons.state_root,
        &cs.ibc_handler_address,
        &commitment_slot(path),
        proof,
    )?;
    check_word(&w, &Expect::KeccakOf(value))
}

pub fn verify_non_membership(
    cs: &EthClientState,
    cons: &EthConsensusState,
    proof: &MembershipProof,
    path: &[u8],
) -> Result<(), Error> {
    if cs.frozen {
        return Err(Error::ClientFrozen);
    }
    let w = verify_slot(
        &cons.state_root,
        &cs.ibc_handler_address,
        &commitment_slot(path),
        proof,
    )?;
    check_word(&w, &Expect::Absent)
}
