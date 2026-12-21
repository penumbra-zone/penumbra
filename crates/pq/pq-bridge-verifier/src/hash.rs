//! Pure `#![no_std]`, zero-dependency BLAKE3 sponge domain hash matching
//! `penumbra_pq_pool::blake3_hash` (`ligerito::FiatShamir::new_blake3()`) bit-for-bit.

pub type Hash32 = [u8; 32];

const B3_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];
const B3_FLAG_CHUNK_START: u32 = 1 << 0;
const B3_FLAG_CHUNK_END: u32 = 1 << 1;
const B3_FLAG_ROOT: u32 = 1 << 3;
const B3_FLAG_DERIVE_KEY_MATERIAL: u32 = 1 << 6;

const B3_MSG_SCHEDULE: [[usize; 16]; 7] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8],
    [3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1],
    [10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6],
    [12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4],
    [9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7],
    [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13],
];

const DEFAULT_TRANSCRIPT_DOMAIN: &[u8] = b"ligerito-v1";

#[inline(always)]
fn b3_g(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    s[a] = s[a].wrapping_add(s[b]).wrapping_add(mx);
    s[d] = (s[d] ^ s[a]).rotate_right(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_right(12);
    s[a] = s[a].wrapping_add(s[b]).wrapping_add(my);
    s[d] = (s[d] ^ s[a]).rotate_right(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_right(7);
}

#[inline(always)]
fn b3_compress(
    cv: &[u32; 8],
    m: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut s = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        B3_IV[0],
        B3_IV[1],
        B3_IV[2],
        B3_IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    for sched in &B3_MSG_SCHEDULE {
        b3_g(&mut s, 0, 4, 8, 12, m[sched[0]], m[sched[1]]);
        b3_g(&mut s, 1, 5, 9, 13, m[sched[2]], m[sched[3]]);
        b3_g(&mut s, 2, 6, 10, 14, m[sched[4]], m[sched[5]]);
        b3_g(&mut s, 3, 7, 11, 15, m[sched[6]], m[sched[7]]);
        b3_g(&mut s, 0, 5, 10, 15, m[sched[8]], m[sched[9]]);
        b3_g(&mut s, 1, 6, 11, 12, m[sched[10]], m[sched[11]]);
        b3_g(&mut s, 2, 7, 8, 13, m[sched[12]], m[sched[13]]);
        b3_g(&mut s, 3, 4, 9, 14, m[sched[14]], m[sched[15]]);
    }
    for i in 0..8 {
        s[i] ^= s[i + 8];
        s[i + 8] ^= cv[i];
    }
    s
}

#[inline(always)]
fn b3_words_64(bytes: &[u8; 64]) -> [u32; 16] {
    let mut out = [0u32; 16];
    for i in 0..16 {
        let o = i * 4;
        out[i] = u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    }
    out
}

#[inline(always)]
fn b3_bytes_16(words: &[u32; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..4 {
        let b = words[i].to_le_bytes();
        let o = i * 4;
        out[o..o + 4].copy_from_slice(&b);
    }
    out
}

struct Blake3Sponge {
    cv: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    block_counter: u64,
    squeeze_counter: u64,
}

impl Blake3Sponge {
    fn new(domain_label: &[u8]) -> Self {
        let mut s = Self {
            cv: B3_IV,
            buf: [0u8; 64],
            buf_len: 0,
            block_counter: 0,
            squeeze_counter: 0,
        };
        s.observe_u64(domain_label.len() as u64);
        s.observe_bytes(domain_label);
        s
    }

    #[inline]
    fn compress_block(&mut self, len: usize, extra_flags: u32) {
        for b in &mut self.buf[len..] {
            *b = 0;
        }
        let words = b3_words_64(&self.buf);
        let flags = if self.block_counter == 0 {
            B3_FLAG_CHUNK_START | extra_flags
        } else {
            extra_flags
        };
        let st = b3_compress(&self.cv, &words, self.block_counter, len as u32, flags);
        self.cv = [st[0], st[1], st[2], st[3], st[4], st[5], st[6], st[7]];
        self.block_counter += 1;
        self.buf_len = 0;
    }

    #[inline]
    fn observe_bytes(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let space = 64 - self.buf_len;
            let take = space.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                self.compress_block(64, 0);
            }
        }
    }

    #[inline]
    fn observe_u64(&mut self, v: u64) {
        self.observe_bytes(&v.to_le_bytes());
    }

    #[inline]
    fn absorb_labeled(&mut self, label: &[u8], data: &[u8]) {
        self.observe_u64(label.len() as u64);
        self.observe_bytes(label);
        self.observe_u64(data.len() as u64);
        self.observe_bytes(data);
    }

    fn ratchet_cv(&mut self) -> [u32; 8] {
        let mut tmp_buf = [0u8; 64];
        tmp_buf[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
        let words = b3_words_64(&tmp_buf);
        let st = b3_compress(
            &self.cv,
            &words,
            self.block_counter,
            self.buf_len as u32,
            B3_FLAG_CHUNK_END,
        );
        self.cv = [st[0], st[1], st[2], st[3], st[4], st[5], st[6], st[7]];
        self.buf_len = 0;
        self.block_counter += 1;

        let mut block = [0u32; 16];
        block[0] = self.squeeze_counter as u32;
        block[1] = (self.squeeze_counter >> 32) as u32;
        self.squeeze_counter += 1;
        let out = b3_compress(
            &self.cv,
            &block,
            0,
            8,
            B3_FLAG_CHUNK_START | B3_FLAG_CHUNK_END | B3_FLAG_DERIVE_KEY_MATERIAL,
        );
        [
            out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7],
        ]
    }

    fn squeeze_16(&mut self) -> [u8; 16] {
        let cv = self.ratchet_cv();
        let zero = [0u32; 16];
        let st = b3_compress(
            &cv,
            &zero,
            0,
            0,
            B3_FLAG_CHUNK_START | B3_FLAG_CHUNK_END | B3_FLAG_ROOT,
        );
        b3_bytes_16(&st)
    }
}

/// Bit-exact `#![no_std]` equivalent of `penumbra_pq_pool::blake3_hash(domain, data)`.
///
/// Matches `ligerito::FiatShamir::new_blake3()` (`Blake3Transcript::new(b"ligerito-v1")` +
/// `absorb_bytes(domain, data)` + two `get_challenge::<BinaryElem128>()` squeezes).
pub fn blake3_hash(domain: &[u8], data: &[u8]) -> Hash32 {
    let mut s = Blake3Sponge::new(DEFAULT_TRANSCRIPT_DOMAIN);
    s.absorb_labeled(domain, data);
    let c0 = s.squeeze_16();
    let c1 = s.squeeze_16();
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&c0);
    out[16..].copy_from_slice(&c1);
    out
}
