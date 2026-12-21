//! Minimal, strict RLP (Ethereum Yellow Paper appendix B).
//!
//! Decoding rejects every non-canonical form go-ethereum's `rlp` package rejects
//! (`rlp/decode.go`: ErrCanonSize, ErrCanonInt, "non-canonical size information"):
//! a single byte < 0x80 wrapped as a string, long-form lengths <= 55, length-of-length
//! with a leading zero, and trailing bytes where an exact decode is requested.
//! Integers are rejected with leading zero bytes.
//!
//! Header hashes are keccak(raw RLP bytes) and are checked against signed data, so a
//! non-canonical encoding could never match a real block anyway; strictness here is
//! defence in depth and keeps decoded values unambiguous.

use crate::error::Error;

/// A decoded item, borrowing from the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item<'a> {
    /// String payload.
    Bytes(&'a [u8]),
    /// List payload (concatenated encodings of the elements).
    List(&'a [u8]),
}

/// One item plus the exact raw bytes it was decoded from (prefix included).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Raw<'a> {
    pub item: Item<'a>,
    pub raw: &'a [u8],
}

fn be_len(b: &[u8]) -> Result<usize, Error> {
    if b.is_empty() || b[0] == 0 {
        return Err(Error::Rlp("non-canonical length-of-length"));
    }
    if b.len() > core::mem::size_of::<usize>() {
        return Err(Error::Rlp("length overflow"));
    }
    let mut v: usize = 0;
    for &x in b {
        v = (v << 8) | x as usize;
    }
    Ok(v)
}

/// Decode one item from the front of `buf`; returns it and the number of bytes consumed.
pub fn decode_one(buf: &[u8]) -> Result<(Raw<'_>, usize), Error> {
    let p = *buf.first().ok_or(Error::Rlp("empty input"))?;
    let (is_list, hdr, len) = match p {
        0x00..=0x7f => {
            return Ok((Raw { item: Item::Bytes(&buf[..1]), raw: &buf[..1] }, 1));
        }
        0x80..=0xb7 => (false, 1usize, (p - 0x80) as usize),
        0xb8..=0xbf => {
            let ll = (p - 0xb7) as usize;
            let lb = buf.get(1..1 + ll).ok_or(Error::Rlp("truncated length"))?;
            let l = be_len(lb)?;
            if l <= 55 {
                return Err(Error::Rlp("non-canonical long string"));
            }
            (false, 1 + ll, l)
        }
        0xc0..=0xf7 => (true, 1usize, (p - 0xc0) as usize),
        0xf8..=0xff => {
            let ll = (p - 0xf7) as usize;
            let lb = buf.get(1..1 + ll).ok_or(Error::Rlp("truncated length"))?;
            let l = be_len(lb)?;
            if l <= 55 {
                return Err(Error::Rlp("non-canonical long list"));
            }
            (true, 1 + ll, l)
        }
    };
    let end = hdr.checked_add(len).ok_or(Error::Rlp("length overflow"))?;
    let payload = buf.get(hdr..end).ok_or(Error::Rlp("truncated payload"))?;
    if !is_list && len == 1 && payload[0] < 0x80 {
        return Err(Error::Rlp("non-canonical single byte"));
    }
    let item = if is_list { Item::List(payload) } else { Item::Bytes(payload) };
    Ok((Raw { item, raw: &buf[..end] }, end))
}

/// Decode exactly one item spanning all of `buf`.
pub fn decode_exact(buf: &[u8]) -> Result<Raw<'_>, Error> {
    let (r, n) = decode_one(buf)?;
    if n != buf.len() {
        return Err(Error::Rlp("trailing bytes"));
    }
    Ok(r)
}

/// Split a list payload into its elements.
pub fn list_elems(mut payload: &[u8]) -> Result<Vec<Raw<'_>>, Error> {
    let mut out = Vec::new();
    while !payload.is_empty() {
        let (r, n) = decode_one(payload)?;
        out.push(r);
        payload = &payload[n..];
    }
    Ok(out)
}

/// Decode `buf` as exactly one list and return its elements.
pub fn decode_list(buf: &[u8]) -> Result<Vec<Raw<'_>>, Error> {
    match decode_exact(buf)?.item {
        Item::List(p) => list_elems(p),
        Item::Bytes(_) => Err(Error::Rlp("expected list")),
    }
}

impl<'a> Raw<'a> {
    pub fn bytes(&self) -> Result<&'a [u8], Error> {
        match self.item {
            Item::Bytes(b) => Ok(b),
            Item::List(_) => Err(Error::Rlp("expected string, got list")),
        }
    }
    pub fn list(&self) -> Result<Vec<Raw<'a>>, Error> {
        match self.item {
            Item::List(p) => list_elems(p),
            Item::Bytes(_) => Err(Error::Rlp("expected list, got string")),
        }
    }
    pub fn fixed<const N: usize>(&self) -> Result<[u8; N], Error> {
        let b = self.bytes()?;
        b.try_into().map_err(|_| Error::Rlp("wrong fixed length"))
    }
    /// Canonical unsigned integer (no leading zero), at most 8 bytes.
    pub fn u64(&self) -> Result<u64, Error> {
        let b = self.uint_bytes(8)?;
        Ok(b.iter().fold(0u64, |a, &x| (a << 8) | x as u64))
    }
    /// Canonical unsigned integer of at most `max` bytes; returns the minimal big-endian bytes.
    pub fn uint_bytes(&self, max: usize) -> Result<&'a [u8], Error> {
        let b = self.bytes()?;
        if b.len() > max {
            return Err(Error::Rlp("integer too large"));
        }
        if b.first() == Some(&0) {
            return Err(Error::Rlp("non-canonical integer (leading zero)"));
        }
        Ok(b)
    }
}

// ---------------------------------------------------------------- encoding

fn len_prefix(out: &mut Vec<u8>, len: usize, short: u8, long: u8) {
    if len <= 55 {
        out.push(short + len as u8);
    } else {
        let lb = len.to_be_bytes();
        let skip = lb.iter().take_while(|&&x| x == 0).count();
        out.push(long + (lb.len() - skip) as u8);
        out.extend_from_slice(&lb[skip..]);
    }
}

pub fn encode_bytes(b: &[u8]) -> Vec<u8> {
    if b.len() == 1 && b[0] < 0x80 {
        return vec![b[0]];
    }
    let mut out = Vec::with_capacity(b.len() + 9);
    len_prefix(&mut out, b.len(), 0x80, 0xb7);
    out.extend_from_slice(b);
    out
}

/// Encode a big-endian unsigned integer given as bytes (leading zeros are stripped).
pub fn encode_uint_bytes(b: &[u8]) -> Vec<u8> {
    let skip = b.iter().take_while(|&&x| x == 0).count();
    encode_bytes(&b[skip..])
}

pub fn encode_u64(v: u64) -> Vec<u8> {
    encode_uint_bytes(&v.to_be_bytes())
}

/// Encode a list from already-encoded elements.
pub fn encode_list(elems: &[Vec<u8>]) -> Vec<u8> {
    let len: usize = elems.iter().map(|e| e.len()).sum();
    let mut out = Vec::with_capacity(len + 9);
    len_prefix(&mut out, len, 0xc0, 0xf7);
    for e in elems {
        out.extend_from_slice(e);
    }
    out
}

/// Encode a list from raw encoded slices.
pub fn encode_list_raw(elems: &[&[u8]]) -> Vec<u8> {
    let len: usize = elems.iter().map(|e| e.len()).sum();
    let mut out = Vec::with_capacity(len + 9);
    len_prefix(&mut out, len, 0xc0, 0xf7);
    for e in elems {
        out.extend_from_slice(e);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_basic() {
        assert_eq!(encode_bytes(&[]), vec![0x80]);
        assert_eq!(encode_bytes(&[0x7f]), vec![0x7f]);
        assert_eq!(encode_bytes(&[0x80]), vec![0x81, 0x80]);
        assert_eq!(encode_u64(0), vec![0x80]);
        assert_eq!(encode_u64(1024), vec![0x82, 0x04, 0x00]);
        let long = vec![7u8; 60];
        let e = encode_bytes(&long);
        assert_eq!(&e[..2], &[0xb8, 60]);
        assert_eq!(decode_exact(&e).unwrap().bytes().unwrap(), &long[..]);
        let l = encode_list(&[encode_u64(1), encode_bytes(b"cat")]);
        let el = decode_list(&l).unwrap();
        assert_eq!(el[0].u64().unwrap(), 1);
        assert_eq!(el[1].bytes().unwrap(), b"cat");
    }

    #[test]
    fn rejects_non_canonical() {
        assert!(decode_exact(&[0x81, 0x05]).is_err()); // single byte wrapped
        assert!(decode_exact(&[0xb8, 0x05, 1, 2, 3, 4, 5]).is_err()); // long form for short
        assert!(decode_exact(&[0xb9, 0x00, 0x38]).is_err()); // leading zero in length
        assert!(decode_exact(&[0x82, 0x00, 0x01]).unwrap().u64().is_err()); // int leading zero
        assert!(decode_exact(&[0x80, 0x80]).is_err()); // trailing
        assert!(decode_exact(&[0x83, 1, 2]).is_err()); // truncated
        assert!(decode_exact(&[0xc2, 0x80]).is_err()); // truncated list
    }
}
