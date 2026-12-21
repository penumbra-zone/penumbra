//! Substrate `LayoutV0` / `LayoutV1` Blake2-256 Radix-16 State Trie proof verifier.

use std::collections::BTreeMap;

use crate::error::Error;
use crate::scale;
use crate::{blake2_256, Hash};

pub const MAX_TRIE_NODES: usize = 128;

/// Value stored in a Substrate trie node (`V0` inline or `V1` Blake2-256 hashed value).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrieValue {
    Inline(Vec<u8>),
    Hashed(Hash),
}

struct DecodedNode<'a> {
    partial: Vec<u8>,
    value: Option<TrieValue>,
    children: [Option<&'a [u8]>; 16],
}

fn to_nibbles(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(b >> 4);
        out.push(b & 0x0f);
    }
    out
}

fn read_partial_nibbles(input: &[u8], first_byte_val: usize, base: usize) -> Result<(Vec<u8>, usize), Error> {
    let mut pos = 0usize;
    let nibble_count = if first_byte_val == base {
        let mut total = base;
        loop {
            let b = *input
                .get(pos)
                .ok_or(Error::InvalidTrieProof("truncated partial key length"))?;
            pos += 1;
            total = total
                .checked_add(b as usize)
                .ok_or(Error::InvalidTrieProof("partial key length overflow"))?;
            if b < 255 {
                break;
            }
        }
        total
    } else {
        first_byte_val
    };

    let nbytes = nibble_count.div_ceil(2);
    let raw = input
        .get(pos..pos + nbytes)
        .ok_or(Error::InvalidTrieProof("truncated partial key bytes"))?;
    pos += nbytes;

    let mut nibbles = Vec::with_capacity(nibble_count);
    if nibble_count % 2 == 1 {
        if (raw[0] >> 4) != 0 {
            return Err(Error::InvalidTrieProof("non-zero odd partial key padding"));
        }
        nibbles.push(raw[0] & 0x0f);
        for &b in &raw[1..] {
            nibbles.push(b >> 4);
            nibbles.push(b & 0x0f);
        }
    } else {
        for &b in raw {
            nibbles.push(b >> 4);
            nibbles.push(b & 0x0f);
        }
    }
    Ok((nibbles, pos))
}

fn decode_trie_node(raw: &[u8]) -> Result<DecodedNode<'_>, Error> {
    let hdr = *raw
        .first()
        .ok_or(Error::InvalidTrieProof("empty trie node"))?;
    let mut pos = 1usize;
    let empty_children: [Option<&[u8]>; 16] = [None; 16];

    // Empty node (0x00)
    if hdr == 0x00 {
        return Ok(DecodedNode {
            partial: Vec::new(),
            value: None,
            children: empty_children,
        });
    }

    // Header tags matching Substrate `trie-db` / `sp-trie`:
    // 0x40..=0x7f: V0/inline leaf (6-bit partial len, max 63)
    // 0x80..=0xbf: Branch without value (6-bit partial len, max 63)
    // 0xc0..=0xff: Branch with inline value (6-bit partial len, max 63)
    // 0x20..=0x3f: V1 hashed-value leaf (5-bit partial len, max 31)
    // 0x10..=0x1f: V1 hashed-value branch (4-bit partial len, max 15)
    let (partial_val, base, has_children, has_value, value_hashed) = match hdr {
        0x40..=0x7f => ((hdr & 0x3f) as usize, 63, false, true, false),
        0x80..=0xbf => ((hdr & 0x3f) as usize, 63, true, false, false),
        0xc0..=0xff => ((hdr & 0x3f) as usize, 63, true, true, false),
        0x20..=0x3f => ((hdr & 0x1f) as usize, 31, false, true, true),
        0x10..=0x1f => ((hdr & 0x0f) as usize, 15, true, true, true),
        _ => return Err(Error::InvalidTrieProof("unsupported trie node header")),
    };

    let (partial, n_part) = read_partial_nibbles(&raw[pos..], partial_val, base)?;
    pos += n_part;

    let mut children = empty_children;
    let mut bitmap = 0u16;
    if has_children {
        if pos + 2 > raw.len() {
            return Err(Error::InvalidTrieProof("truncated branch bitmap"));
        }
        bitmap = u16::from_le_bytes([raw[pos], raw[pos + 1]]);
        pos += 2;
    }

    let value = if has_value {
        if value_hashed {
            if pos + 32 > raw.len() {
                return Err(Error::InvalidTrieProof("truncated hashed value"));
            }
            let mut h = [0u8; 32];
            h.copy_from_slice(&raw[pos..pos + 32]);
            pos += 32;
            Some(TrieValue::Hashed(h))
        } else {
            let (vb, n) = scale::decode_bytes(&raw[pos..])?;
            pos += n;
            Some(TrieValue::Inline(vb.to_vec()))
        }
    } else {
        None
    };

    if has_children {
        for (i, slot) in children.iter_mut().enumerate() {
            if ((bitmap >> i) & 1) == 1 {
                let (child_bytes, n) = scale::decode_bytes(&raw[pos..])?;
                pos += n;
                *slot = Some(child_bytes);
            }
        }
    }

    if pos != raw.len() {
        return Err(Error::InvalidTrieProof("trailing bytes in trie node"));
    }

    Ok(DecodedNode {
        partial,
        value,
        children,
    })
}

/// Resolve `key` inside a Substrate Blake2-256 Radix-16 trie proof anchored at `state_root`.
/// Returns `Ok(Some(val))` for inclusion or `Ok(None)` for verified exclusion.
pub fn resolve_trie_key(
    state_root: &Hash,
    key: &[u8],
    proof: &[Vec<u8>],
) -> Result<Option<TrieValue>, Error> {
    if proof.len() > MAX_TRIE_NODES {
        return Err(Error::InvalidTrieProof("proof exceeds max nodes"));
    }
    let mut table: BTreeMap<Hash, &[u8]> = BTreeMap::new();
    for node in proof {
        table.insert(blake2_256(node), node.as_slice());
    }

    let nibbles = to_nibbles(key);
    let mut pos = 0usize;
    let mut cur_raw: &[u8] = match table.get(state_root) {
        Some(n) => n,
        None => {
            // Empty Substrate trie root equals blake2_256(&[0x00]).
            if *state_root == blake2_256(&[0x00]) {
                return Ok(None);
            }
            return Err(Error::InvalidTrieProof("missing root node in proof"));
        }
    };

    for _ in 0..=MAX_TRIE_NODES {
        let node = decode_trie_node(cur_raw)?;
        let rest = &nibbles[pos..];
        if !rest.starts_with(&node.partial) {
            // Diverging partial key proves absence.
            return Ok(None);
        }
        pos += node.partial.len();
        if pos == nibbles.len() {
            return Ok(node.value);
        }
        let next_nibble = nibbles[pos] as usize;
        let Some(child_ref) = node.children[next_nibble] else {
            return Ok(None);
        };
        pos += 1;
        if child_ref.len() == 32 {
            let mut h = [0u8; 32];
            h.copy_from_slice(child_ref);
            cur_raw = *table
                .get(&h)
                .ok_or(Error::InvalidTrieProof("missing child node in proof"))?;
        } else if child_ref.len() < 32 {
            cur_raw = child_ref;
        } else {
            return Err(Error::InvalidTrieProof("invalid child reference length"));
        }
    }
    Err(Error::InvalidTrieProof("trie depth exceeded"))
}

/// Verify membership of `expected_value` at `key` (supports both V0 inline and V1 hashed values).
pub fn verify_trie_membership(
    state_root: &Hash,
    key: &[u8],
    expected_value: &[u8],
    proof: &[Vec<u8>],
) -> Result<(), Error> {
    match resolve_trie_key(state_root, key, proof)? {
        Some(TrieValue::Inline(v)) if v.as_slice() == expected_value => Ok(()),
        Some(TrieValue::Hashed(h)) if h == blake2_256(expected_value) => Ok(()),
        _ => Err(Error::ProofValueMismatch),
    }
}

/// Verify non-membership (absence) of `key` under `state_root`.
pub fn verify_trie_non_membership(
    state_root: &Hash,
    key: &[u8],
    proof: &[Vec<u8>],
) -> Result<(), Error> {
    match resolve_trie_key(state_root, key, proof)? {
        None => Ok(()),
        Some(_) => Err(Error::ProofValueMismatch),
    }
}
