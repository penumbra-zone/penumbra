//! Ethereum secure Hexary Merkle-Patricia Trie proof verification (`eth_getProof` format).

use crate::error::Error;
use crate::rlp::{self, Item, Raw};
use crate::{keccak256, Hash};

pub const MAX_PROOF_NODES: usize = 65;

fn nibbles(key: &Hash) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, b) in key.iter().enumerate() {
        out[2 * i] = b >> 4;
        out[2 * i + 1] = b & 0x0f;
    }
    out
}

fn hp_decode(b: &[u8]) -> Result<(Vec<u8>, bool), Error> {
    let first = *b.first().ok_or(Error::Proof("empty hex-prefix path"))?;
    let flag = first >> 4;
    if flag > 3 {
        return Err(Error::Proof("bad hex-prefix flag"));
    }
    let leaf = flag >= 2;
    let odd = flag & 1 == 1;
    let mut out = Vec::with_capacity(b.len() * 2);
    if odd {
        out.push(first & 0x0f);
    } else if first & 0x0f != 0 {
        return Err(Error::Proof("non-zero padding nibble"));
    }
    for x in &b[1..] {
        out.push(x >> 4);
        out.push(x & 0x0f);
    }
    Ok((out, leaf))
}

enum Ref<'a> {
    Hash(Hash),
    Inline(Raw<'a>),
    Empty,
}

fn child_ref<'a>(r: &Raw<'a>) -> Result<Ref<'a>, Error> {
    match r.item {
        Item::Bytes([]) => Ok(Ref::Empty),
        Item::Bytes(b) if b.len() == 32 => Ok(Ref::Hash(b.try_into().unwrap())),
        Item::Bytes(_) => Err(Error::Proof("bad child reference")),
        Item::List(_) => {
            if r.raw.len() >= 32 {
                return Err(Error::Proof("inline node >= 32 bytes"));
            }
            Ok(Ref::Inline(*r))
        }
    }
}

/// Verify an MPT proof for 32-byte path `key` under `root`.
/// Returns `Ok(Some(value))` for inclusion or `Ok(None)` for verified exclusion.
pub fn verify_proof(root: &Hash, key: &Hash, proof: &[Vec<u8>]) -> Result<Option<Vec<u8>>, Error> {
    if proof.len() > MAX_PROOF_NODES {
        return Err(Error::Proof("proof too long"));
    }
    let path = nibbles(key);
    let mut pos = 0usize;
    let mut i = 0usize;
    let mut want = Ref::Hash(*root);
    loop {
        let elems: Vec<Raw<'_>> = match want {
            Ref::Empty => {
                if i != proof.len() {
                    return Err(Error::Proof("extra proof nodes"));
                }
                return Ok(None);
            }
            Ref::Hash(h) => {
                let raw = proof.get(i).ok_or(Error::Proof("proof too short"))?;
                i += 1;
                if keccak256(raw) != h {
                    return Err(Error::Proof("node hash mismatch"));
                }
                rlp::decode_list(raw)?
            }
            Ref::Inline(r) => r.list()?,
        };
        match elems.len() {
            17 => {
                if pos == path.len() {
                    return Err(Error::Proof("path ends at a branch"));
                }
                let c = child_ref(&elems[path[pos] as usize])?;
                pos += 1;
                if let Ref::Empty = c {
                    if i != proof.len() {
                        return Err(Error::Proof("extra proof nodes after empty branch slot"));
                    }
                    return Ok(None);
                }
                want = c;
            }
            2 => {
                let (np, leaf) = hp_decode(elems[0].bytes()?)?;
                let rest = &path[pos..];
                if leaf {
                    if np.as_slice() != rest {
                        if np.len() != rest.len() {
                            return Err(Error::Proof("leaf path length mismatch"));
                        }
                        if i != proof.len() {
                            return Err(Error::Proof("extra proof nodes after diverging leaf"));
                        }
                        return Ok(None);
                    }
                    if i != proof.len() {
                        return Err(Error::Proof("extra proof nodes after leaf"));
                    }
                    let v = elems[1].bytes()?;
                    if v.is_empty() {
                        return Err(Error::Proof("empty leaf value"));
                    }
                    return Ok(Some(v.to_vec()));
                }
                if np.is_empty() {
                    return Err(Error::Proof("empty extension"));
                }
                if !rest.starts_with(&np) {
                    if i != proof.len() {
                        return Err(Error::Proof("extra proof nodes after diverging extension"));
                    }
                    return Ok(None);
                }
                pos += np.len();
                want = match child_ref(&elems[1])? {
                    Ref::Empty => return Err(Error::Proof("extension to empty")),
                    c => c,
                };
            }
            _ => return Err(Error::Proof("bad node arity")),
        }
    }
}
