//! Minimal strict SCALE encoder/decoder helpers (no heavy macro deps).

use crate::error::Error;
use crate::Hash;

/// Encode a `u32` using canonical SCALE compact encoding.
pub fn encode_compact_u32(v: u32, out: &mut Vec<u8>) {
    if v < 0x40 {
        out.push((v as u8) << 2);
    } else if v < 0x4000 {
        let enc = ((v as u16) << 2) | 0x01;
        out.extend_from_slice(&enc.to_le_bytes());
    } else if v < 0x4000_0000 {
        let enc = (v << 2) | 0x02;
        out.extend_from_slice(&enc.to_le_bytes());
    } else {
        out.push(0x03);
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// Strictly decode a canonical SCALE compact `u32`, returning `(value, bytes_consumed)`.
pub fn decode_compact_u32(input: &[u8]) -> Result<(u32, usize), Error> {
    let first = *input.first().ok_or(Error::InvalidScale("empty compact"))?;
    match first & 0x03 {
        0 => Ok(((first >> 2) as u32, 1)),
        1 => {
            if input.len() < 2 {
                return Err(Error::InvalidScale("truncated 2-byte compact"));
            }
            let v = u16::from_le_bytes([input[0], input[1]]) >> 2;
            if v < 0x40 {
                return Err(Error::InvalidScale("non-canonical 2-byte compact"));
            }
            Ok((v as u32, 2))
        }
        2 => {
            if input.len() < 4 {
                return Err(Error::InvalidScale("truncated 4-byte compact"));
            }
            let v = u32::from_le_bytes([input[0], input[1], input[2], input[3]]) >> 2;
            if v < 0x4000 {
                return Err(Error::InvalidScale("non-canonical 4-byte compact"));
            }
            Ok((v, 4))
        }
        _ => {
            let nbytes = ((first >> 2) as usize) + 4;
            if nbytes != 4 || input.len() < 5 {
                return Err(Error::InvalidScale("invalid big-integer compact u32"));
            }
            let v = u32::from_le_bytes([input[1], input[2], input[3], input[4]]);
            if v < 0x4000_0000 {
                return Err(Error::InvalidScale("non-canonical big compact u32"));
            }
            Ok((v, 5))
        }
    }
}

pub fn encode_bytes(b: &[u8], out: &mut Vec<u8>) {
    let len = u32::try_from(b.len()).expect("SCALE byte vec exceeds u32");
    encode_compact_u32(len, out);
    out.extend_from_slice(b);
}

pub fn decode_bytes(input: &[u8]) -> Result<(&[u8], usize), Error> {
    let (len_u32, off) = decode_compact_u32(input)?;
    let len = len_u32 as usize;
    let end = off
        .checked_add(len)
        .ok_or(Error::InvalidScale("bytes length overflow"))?;
    let slice = input
        .get(off..end)
        .ok_or(Error::InvalidScale("truncated bytes"))?;
    Ok((slice, end))
}

/// Decoded Substrate block header prefix (`parent_hash`, `number`, `state_root`, `extrinsics_root`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubstrateHeader {
    pub parent_hash: Hash,
    pub number: u32,
    pub state_root: Hash,
    pub extrinsics_root: Hash,
}

impl SubstrateHeader {
    /// Canonical SCALE encoding of a header (with empty digest vector).
    pub fn scale_encode_empty_digest(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + 5 + 32 + 32 + 1);
        out.extend_from_slice(&self.parent_hash);
        encode_compact_u32(self.number, &mut out);
        out.extend_from_slice(&self.state_root);
        out.extend_from_slice(&self.extrinsics_root);
        encode_compact_u32(0, &mut out); // empty digest items
        out
    }
}

/// Strictly decode a Substrate header from SCALE bytes.
pub fn decode_substrate_header(bytes: &[u8]) -> Result<SubstrateHeader, Error> {
    if bytes.len() < 32 {
        return Err(Error::InvalidScale("header shorter than parent_hash"));
    }
    let mut parent_hash = [0u8; 32];
    parent_hash.copy_from_slice(&bytes[..32]);
    let mut pos = 32usize;

    let (number, consumed) = decode_compact_u32(&bytes[pos..])?;
    pos += consumed;

    if pos + 64 > bytes.len() {
        return Err(Error::InvalidScale("truncated header roots"));
    }
    let mut state_root = [0u8; 32];
    state_root.copy_from_slice(&bytes[pos..pos + 32]);
    pos += 32;

    let mut extrinsics_root = [0u8; 32];
    extrinsics_root.copy_from_slice(&bytes[pos..pos + 32]);
    pos += 32;

    // Validate digest length prefix exists (don't reject valid non-empty digests).
    let (digest_count, consumed) = decode_compact_u32(&bytes[pos..])?;
    pos += consumed;
    for _ in 0..digest_count {
        if pos >= bytes.len() {
            return Err(Error::InvalidScale("truncated digest item tag"));
        }
        let tag = bytes[pos];
        pos += 1;
        match tag {
            0x06 | 0x04 | 0x05 => {
                // PreRuntime / Consensus / Seal: 4-byte EngineId + compact Vec<u8>
                if pos + 4 > bytes.len() {
                    return Err(Error::InvalidScale("truncated digest engine id"));
                }
                pos += 4;
                let (_, n) = decode_bytes(&bytes[pos..])?;
                pos += n;
            }
            0x00 | 0x08 => {
                // Other / RuntimeEnvironmentUpdated (0x00 has Vec<u8>; 0x08 is empty)
                if tag == 0x00 {
                    let (_, n) = decode_bytes(&bytes[pos..])?;
                    pos += n;
                }
            }
            _ => return Err(Error::InvalidScale("unknown digest item tag")),
        }
    }
    if pos != bytes.len() {
        return Err(Error::InvalidScale("trailing bytes in header"));
    }

    Ok(SubstrateHeader {
        parent_hash,
        number,
        state_root,
        extrinsics_root,
    })
}
