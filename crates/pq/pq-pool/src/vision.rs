//! Vision-4 hash (Binius) over GF(2^128) with the GHASH polynomial x^128 + x^7 + x^2 + x + 1.
//!
//! Permutation, 2-to-1 MMO compression and overwrite-mode byte sponge, ported from
//! `binius64/crates/hash/src/vision_4` (Copyright 2025 Irreducible Inc., Apache-2.0 / MIT).
//! `tests` check against binius64's reference vectors.

use ligerito_binary_fields::{BinaryElem128 as F, BinaryFieldElement};

pub use crate::vision_constants::{B_FWD_COEFFS, B_INV_COEFFS, ROUND_CONSTANTS};

pub const M: usize = 4;
pub const NUM_ROUNDS: usize = 8;
/// Sponge rate in field elements (32 bytes).
pub const RATE: usize = 2;

#[inline]
pub fn fe(v: u128) -> F {
    F::from(v)
}

#[inline]
pub fn val(x: F) -> u128 {
    x.poly().value()
}

/// Inversion with 0 ↦ 0.
#[inline]
pub fn inv_or_zero(x: F) -> F {
    if x == F::zero() {
        F::zero()
    } else {
        x.inv()
    }
}

/// `B_fwd(x) = c0 + c1·x + c2·x² + c3·x⁴`.
pub fn b_fwd(x: F) -> F {
    let x2 = x.mul(&x);
    let x4 = x2.mul(&x2);
    fe(B_FWD_COEFFS[0])
        .add(&fe(B_FWD_COEFFS[1]).mul(&x))
        .add(&fe(B_FWD_COEFFS[2]).mul(&x2))
        .add(&fe(B_FWD_COEFFS[3]).mul(&x4))
}

/// `B_inv(x) = c0 + Σ_{i<128} c_{i+1}·x^(2^i)`, the inverse of `B_fwd`.
pub fn b_inv(x: F) -> F {
    let mut acc = fe(B_INV_COEFFS[0]);
    let mut p = x;
    for i in 0..128 {
        acc = acc.add(&fe(B_INV_COEFFS[i + 1]).mul(&p));
        p = p.mul(&p);
    }
    acc
}

/// MDS matrix `[[2,3,1,1],[1,2,3,1],[1,1,2,3],[3,1,1,2]]` where `2 = x` and `3 = x + 1`.
pub fn mds(a: &mut [F; M]) {
    let x = fe(2);
    let sum = a[0].add(&a[1]).add(&a[2]).add(&a[3]);
    let n0 = a[0].add(&sum).add(&a[0].add(&a[1]).mul(&x));
    let n1 = a[1].add(&sum).add(&a[1].add(&a[2]).mul(&x));
    let n2 = a[2].add(&sum).add(&a[2].add(&a[3]).mul(&x));
    let n3 = a[3].add(&sum).add(&a[3].add(&a[0]).mul(&x));
    *a = [n0, n1, n2, n3];
}

pub fn add_round_constants(s: &mut [F; M], k: usize) {
    for i in 0..M {
        s[i] = s[i].add(&fe(ROUND_CONSTANTS[k][i]));
    }
}

/// The Vision-4 permutation.
pub fn permutation(s: &mut [F; M]) {
    add_round_constants(s, 0);
    for r in 0..NUM_ROUNDS {
        for x in s.iter_mut() {
            *x = b_inv(inv_or_zero(*x));
        }
        mds(s);
        add_round_constants(s, 1 + 2 * r);
        for x in s.iter_mut() {
            *x = b_fwd(inv_or_zero(*x));
        }
        mds(s);
        add_round_constants(s, 2 + 2 * r);
    }
}

/// Element from 16 little-endian bytes.
pub fn from_bytes(b: &[u8]) -> F {
    fe(u128::from_le_bytes(b[..16].try_into().expect("16 bytes")))
}

pub fn to_bytes(x: F) -> [u8; 16] {
    val(x).to_le_bytes()
}

/// A 256-bit digest as two field elements.
pub type Digest = [F; 2];

pub fn digest_to_bytes(d: Digest) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&to_bytes(d[0]));
    out[16..].copy_from_slice(&to_bytes(d[1]));
    out
}

pub fn digest_from_bytes(b: &[u8; 32]) -> Digest {
    [from_bytes(&b[..16]), from_bytes(&b[16..])]
}

/// 2-to-1 MMO compression: `Trunc_2(P(l‖r) + (l‖r))` (binius64 `VisionCompression`).
pub fn compress(l: Digest, r: Digest) -> Digest {
    let mut s = [l[0], l[1], r[0], r[1]];
    permutation(&mut s);
    [s[0].add(&l[0]), s[1].add(&l[1])]
}

pub fn compress_bytes(l: &[u8; 32], r: &[u8; 32]) -> [u8; 32] {
    digest_to_bytes(compress(digest_from_bytes(l), digest_from_bytes(r)))
}

/// Overwrite-mode byte sponge with Keccak padding (binius64 `VisionHasherDigest`).
pub fn digest(data: &[u8]) -> [u8; 32] {
    let mut s = [F::zero(); M];
    let absorb = |s: &mut [F; M], block: &[u8]| {
        s[0] = from_bytes(&block[..16]);
        s[1] = from_bytes(&block[16..32]);
        permutation(s);
    };
    let mut chunks = data.chunks_exact(32);
    for c in &mut chunks {
        absorb(&mut s, c);
    }
    let rem = chunks.remainder();
    let mut last = [0u8; 32];
    last[..rem.len()].copy_from_slice(rem);
    last[rem.len()] |= 0x80;
    last[31] |= 0x01;
    absorb(&mut s, &last);
    digest_to_bytes([s[0], s[1]])
}

/// Domain-separated fixed-length hash of field elements, used for every shielded-state hash
/// (note commitment, nullifier, keys). Additive-absorb sponge: the domain tag and the input
/// length sit in the capacity, `RATE` elements are added into the rate per permutation.
/// This is the exact function the circuit gadget re-computes.
pub fn hash_elems(domain: u128, elems: &[F]) -> Digest {
    let mut s = [F::zero(), F::zero(), fe(domain), fe(elems.len() as u128)];
    if elems.is_empty() {
        permutation(&mut s);
    }
    for chunk in elems.chunks(RATE) {
        s[0] = s[0].add(&chunk[0]);
        if let Some(e) = chunk.get(1) {
            s[1] = s[1].add(e);
        }
        permutation(&mut s);
    }
    [s[0], s[1]]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex32(b: &[u8; 32]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn field_matches_binius_ghash() {
        let a = 0x0123456789abcdef_fedcba9876543210u128;
        let b = 0x1111222233334444_5555666677778888u128;
        assert_eq!(val(fe(a).mul(&fe(b))), 0x15f455921c326beb97e981c605aafdfc);
        assert_eq!(val(fe(1u128 << 127).mul(&fe(2))), 0x87);
        assert_eq!(val(fe(a).inv()), 0xac20a8a9f088c918e7a4a93e6b40984a);
    }

    #[test]
    fn b_inv_inverts_b_fwd() {
        let x = fe(0xdeadbeef_12345678_9abcdef0_0fedcba9);
        assert_eq!(b_inv(b_fwd(x)), x);
        assert_eq!(b_fwd(b_inv(x)), x);
    }

    #[test]
    fn permutation_matches_binius() {
        // binius64's own (Sage-derived) vectors
        let mut s = [F::zero(); 4];
        permutation(&mut s);
        assert_eq!(
            s.map(val),
            [
                0x5e9a7b63d8d1a93953d56ceb6dcf6a35,
                0xa3262c57f6cdd8c368639c1a4f01ab5a,
                0x1dc99e37723063c4f178826d2a6802e3,
                0xfdf935c9d9fae3d560a75026a049bf7c
            ]
        );
        let mut s = [fe(0xdeadbeef), fe(0), fe(0xdeadbeef), fe(0)];
        permutation(&mut s);
        assert_eq!(
            s.map(val),
            [
                0x1d02eaf6cf48c108a2ae1d9e27812364,
                0xc9bae4f4c782d46ed28245525f04fb3c,
                0xf4fea518a1e62f97748266e86acac536,
                0x22b25c68a52fef4b855f8862bdd418c4
            ]
        );
        // generated from binius64 for this port
        let mut s = [fe(0), fe(1), fe(2), fe(3)];
        permutation(&mut s);
        assert_eq!(
            s.map(val),
            [
                0x648282eeb12daac0863dd4c6ab27e512,
                0xd97ca0246d0cd57938746243e7049b9c,
                0x2c45412788be725698d080d8f77b2285,
                0x4ce40b0b0862ada240b79b54c7814738
            ]
        );
    }

    #[test]
    fn compression_and_digest_match_binius() {
        let l: [u8; 32] = core::array::from_fn(|i| i as u8);
        let r: [u8; 32] = core::array::from_fn(|i| (32 + i) as u8);
        assert_eq!(
            hex32(&compress_bytes(&l, &r)),
            "e2a6597344606f3fa73780de2d44d5ac2e9cd977cee021b269f954d4bec4cbf9"
        );
        assert_eq!(hex32(&digest(b"")), "1cff63b5aafc1ae5a7b07f4324585dd3dc9a97d00a24d6600662f5bf5b56c24c");
        assert_eq!(hex32(&digest(b"abc")), "5ba4b37e3aa5021d230561e422115194da19c9bc2bc32a7b800603413482e496");
        assert_eq!(
            hex32(&digest(&[7u8; 100])),
            "f9c3848351582d12aad016b659624ea509ddc5b765628ccdf45bb13dd8d70cc2"
        );
    }
}
