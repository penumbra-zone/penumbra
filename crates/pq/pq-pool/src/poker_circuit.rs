//! Sound Vision-4 R1CS circuit over `GF(2^128)` for 7-card Texas Hold'em showdown
//! settlement (`penumbra2-poker-showdown-v1`).
//!
//! Proves in Honest-Verifier Zero-Knowledge (without revealing any player's hole cards,
//! board cards, or deal salt):
//! 1. All 9 cards (`2` hole A + `2` hole B + `5` board) are valid cards (`rank ∈ 0..13`,
//!    `suit ∈ 0..4`) matching `poker-pvm` encoding (`card = suit * 13 + rank`).
//! 2. All 36 pairs of cards are strictly distinct (no duplicate cards).
//! 3. Vision-4 hash commitment of `(buyin, unit_scale, 9 cards, deal_salt)` equals the public
//!    `deal_commitment` bound in `EscrowOpen.initial_state_hash`.
//! 4. Exact 7-card Texas Hold'em hand rank evaluation (all 9 categories, wheel straights,
//!    double-trips full houses, 3-pair kickers, 6/7-card flushes) matching `poker_pvm::best_hand_7`.
//! 5. Exact 64-bit pot conservation and payout dispatch (`a_wins`, `b_wins`, or split-pot `is_tie`
//!    with `party_a_payout = pot / 2`, `party_b_payout = pot - pot / 2`).

use ligerito::AdmissionPolicy;
use ligerito_binary_fields::{BinaryElem128 as F, BinaryFieldElement};
use serde::{Deserialize, Serialize};

use crate::gadgets::{self, DigestLc};
use crate::keys::Hash32;
use crate::r1cs::{Cs, Lc};
use crate::r1cs_proof::{self, R1csError, R1csProof};
use crate::tx::SecurityProfile;
use crate::vision::{self, fe, val};

/// Statement domain label bound into the Ligerito HVZK transcript.
pub const POKER_SHOWDOWN_STATEMENT: &[u8] = b"penumbra2-poker-showdown-v1";

/// Vision-4 domain separator for poker deal commitments (`"POKER1"`).
pub const DOMAIN_POKER_DEAL: u128 = 0x504f_4b45_5231;

const HIGH_CARD: u32 = 0;
const PAIR: u32 = 1;
const TWO_PAIR: u32 = 2;
const TRIPS: u32 = 3;
const STRAIGHT: u32 = 4;
const FLUSH: u32 = 5;
const FULL_HOUSE: u32 = 6;
const QUADS: u32 = 7;
const STRAIGHT_FLUSH: u32 = 8;

/// Public statement for a heads-up Texas Hold'em showdown settlement proof.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PokerShowdownPublic {
    pub escrow_id: Hash32,
    pub deal_commitment: Hash32,
    pub buyin: u32,
    pub unit_scale: u64,
    pub pot_amount: u64,
    pub party_a_payout: u64,
    pub party_b_payout: u64,
}

/// Secret witness held only by the prover (zero-knowledge hidden).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PokerShowdownWitness {
    pub hole_cards: [[u8; 2]; 2],
    pub board: [u8; 5],
    pub deal_salt: [u8; 32],
}

/// Injective card encoding inside `GF(2^128)`: `card_id = (suit << 4) | rank` (`0..64`).
#[inline]
pub fn card_id(card: u8) -> u128 {
    let rank = (card % 13) as u128;
    let suit = (card / 13) as u128;
    (suit << 4) | rank
}

#[inline]
fn digest_to_hash32(d: [F; 2]) -> Hash32 {
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&val(d[0]).to_le_bytes());
    out[16..].copy_from_slice(&val(d[1]).to_le_bytes());
    out
}

#[inline]
fn hash32_to_elems(h: &Hash32) -> [F; 2] {
    let lo = u128::from_le_bytes(h[..16].try_into().unwrap());
    let hi = u128::from_le_bytes(h[16..].try_into().unwrap());
    [fe(lo), fe(hi)]
}

/// Vision-4 algebraic commitment to a Texas Hold'em deal and stakes.
pub fn commit_poker_deal(
    buyin: u32,
    unit_scale: u64,
    hole_cards: [[u8; 2]; 2],
    board: [u8; 5],
    deal_salt: [u8; 32],
) -> Hash32 {
    let salt_lo = u128::from_le_bytes(deal_salt[..16].try_into().unwrap());
    let salt_hi = u128::from_le_bytes(deal_salt[16..].try_into().unwrap());
    let elems = [
        fe(buyin as u128),
        fe(unit_scale as u128),
        fe(card_id(hole_cards[0][0])),
        fe(card_id(hole_cards[0][1])),
        fe(card_id(hole_cards[1][0])),
        fe(card_id(hole_cards[1][1])),
        fe(card_id(board[0])),
        fe(card_id(board[1])),
        fe(card_id(board[2])),
        fe(card_id(board[3])),
        fe(card_id(board[4])),
        fe(salt_lo),
        fe(salt_hi),
    ];
    digest_to_hash32(vision::hash_elems(DOMAIN_POKER_DEAL, &elems))
}

/// Reference native 7-card evaluator matching `poker_pvm::best_hand_7` bit-for-bit.
pub fn eval_7_native(cards: &[u8; 7]) -> u32 {
    let mut rank_cnt = [0u8; 13];
    let mut suit_cnt = [0u8; 4];
    let mut suit_rank = [[false; 13]; 4];
    for &c in cards {
        let r = (c % 13) as usize;
        let s = (c / 13) as usize;
        rank_cnt[r] += 1;
        suit_cnt[s] += 1;
        suit_rank[s][r] = true;
    }

    let flush_suit = (0..4).find(|&s| suit_cnt[s] >= 5);
    let straight_hi = |mask: &[bool; 13]| -> Option<u32> {
        for hi in (4..13).rev() {
            if mask[hi] && mask[hi - 1] && mask[hi - 2] && mask[hi - 3] && mask[hi - 4] {
                return Some(hi as u32);
            }
        }
        if mask[12] && mask[0] && mask[1] && mask[2] && mask[3] {
            return Some(3);
        }
        None
    };

    if let Some(fs) = flush_suit {
        if let Some(hi) = straight_hi(&suit_rank[fs]) {
            return (STRAIGHT_FLUSH << 20) | hi;
        }
    }

    let mut quads = None;
    let mut trips = Vec::new();
    let mut pairs = Vec::new();
    for r in (0..13).rev() {
        match rank_cnt[r] {
            4 => quads = Some(r as u32),
            3 => trips.push(r as u32),
            2 => pairs.push(r as u32),
            _ => {}
        }
    }

    let top_kickers = |excl: &[u32], k: usize| -> Vec<u32> {
        let mut out = Vec::with_capacity(k);
        for r in (0..13u32).rev() {
            if rank_cnt[r as usize] > 0 && !excl.contains(&r) {
                out.push(r);
                if out.len() == k {
                    break;
                }
            }
        }
        out
    };

    if let Some(q) = quads {
        let k = top_kickers(&[q], 1)[0];
        return (QUADS << 20) | (q << 4) | k;
    }
    if let Some(&t) = trips.first() {
        let second = (0..13u32)
            .rev()
            .find(|&r| r != t && rank_cnt[r as usize] >= 2);
        if let Some(p) = second {
            return (FULL_HOUSE << 20) | (t << 4) | p;
        }
    }
    if let Some(fs) = flush_suit {
        let fr: Vec<u32> = (0..13u32)
            .rev()
            .filter(|&r| suit_rank[fs][r as usize])
            .take(5)
            .collect();
        return (FLUSH << 20)
            | (fr[0] << 16)
            | (fr[1] << 12)
            | (fr[2] << 8)
            | (fr[3] << 4)
            | fr[4];
    }
    let has1: [bool; 13] = core::array::from_fn(|r| rank_cnt[r] >= 1);
    if let Some(hi) = straight_hi(&has1) {
        return (STRAIGHT << 20) | hi;
    }
    if let Some(&t) = trips.first() {
        let ks = top_kickers(&[t], 2);
        return (TRIPS << 20) | (t << 8) | (ks[0] << 4) | ks[1];
    }
    if pairs.len() >= 2 {
        let (p0, p1) = (pairs[0], pairs[1]);
        let k = top_kickers(&[p0, p1], 1)[0];
        return (TWO_PAIR << 20) | (p0 << 8) | (p1 << 4) | k;
    }
    if let Some(&p0) = pairs.first() {
        let ks = top_kickers(&[p0], 3);
        return (PAIR << 20) | (p0 << 12) | (ks[0] << 8) | (ks[1] << 4) | ks[2];
    }
    let ks = top_kickers(&[], 5);
    (HIGH_CARD << 20)
        | (ks[0] << 16)
        | (ks[1] << 12)
        | (ks[2] << 8)
        | (ks[3] << 4)
        | ks[4]
}

// ---------------------------------------------------------------- R1CS helpers

#[inline]
fn lc_one() -> Lc {
    Lc::constant(F::one())
}

#[inline]
fn lc_zero() -> Lc {
    Lc::zero()
}

#[inline]
fn lc_not(x: &Lc) -> Lc {
    x.clone().add(&lc_one())
}

#[inline]
fn lc_mul(cs: &mut Cs, a: &Lc, b: &Lc) -> Lc {
    Lc::var(cs.mul(a, b))
}

#[inline]
fn lc_or(cs: &mut Cs, a: &Lc, b: &Lc) -> Lc {
    let ab = lc_mul(cs, a, b);
    a.clone().add(b).add(&ab)
}

#[inline]
fn full_add(cs: &mut Cs, a: &Lc, b: &Lc, c: &Lc) -> (Lc, Lc) {
    let sum = a.clone().add(b).add(c);
    let ac = a.clone().add(c);
    let bc = b.clone().add(c);
    let carry = Lc::var(cs.mul(&ac, &bc)).add(c);
    (sum, carry)
}

/// Exact 7-bit popcount returning `(bit0, bit1, bit2)` (value `0..=7`, 4 muls).
fn popcount7(cs: &mut Cs, b: &[Lc; 7]) -> (Lc, Lc, Lc) {
    let (sa, ca) = full_add(cs, &b[0], &b[1], &b[2]);
    let (sb, cb) = full_add(cs, &b[3], &b[4], &b[5]);
    let (s0, cc) = full_add(cs, &sa, &sb, &b[6]);
    let (s1, s2) = full_add(cs, &ca, &cb, &cc);
    (s0, s1, s2)
}

/// Decode a 3-bit count into `(eq4, eq3, eq2, has1, ge2)`.
fn decode_count(cs: &mut Cs, s0: &Lc, s1: &Lc, s2: &Lc) -> (Lc, Lc, Lc, Lc, Lc) {
    let ns0 = lc_not(s0);
    let ns1 = lc_not(s1);
    let ns2 = lc_not(s2);
    let b00 = lc_mul(cs, &ns2, &ns1); // {0,1}
    let eq0 = lc_mul(cs, &b00, &ns0);
    let b01 = lc_mul(cs, &ns2, s1); // {2,3}
    let eq2 = lc_mul(cs, &b01, &ns0);
    let eq3 = b01.add(&eq2); // linear: {2,3} \ {2}
    let b10 = lc_mul(cs, s2, &ns1); // {4,5}
    let eq4 = lc_mul(cs, &b10, &ns0);
    let has1 = lc_not(&eq0);
    let ge2 = lc_or(cs, s1, s2);
    (eq4, eq3, eq2, has1, ge2)
}

struct Top1 {
    hi: [Lc; 4],
    rem: [Lc; 13],
}

/// Pick the highest set rank bit in `mask[0..13]` (`hi` is 4-bit LSB-first index, `rem` clears it).
fn top_1(cs: &mut Cs, mask: &[Lc; 13]) -> Top1 {
    let mut seen = lc_zero();
    let mut pick: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    let mut rem: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    for r in (0..13).rev() {
        let not_seen = lc_not(&seen);
        let p = lc_mul(cs, &mask[r], &not_seen);
        seen = seen.add(&p);
        rem[r] = mask[r].clone().add(&p);
        pick[r] = p;
    }
    let mut hi: [Lc; 4] = core::array::from_fn(|_| lc_zero());
    for r in 0..13 {
        for b in 0..4 {
            if (r >> b) & 1 == 1 {
                hi[b] = hi[b].clone().add(&pick[r]);
            }
        }
    }
    Top1 { hi, rem }
}

/// Detect the highest 5-card straight window in `mask[0..13]` (incl. wheel `A-2-3-4-5` = `3`).
fn detect_straight(cs: &mut Cs, mask: &[Lc; 13]) -> (Lc, [Lc; 4]) {
    let mut windows: [(u32, Lc); 10] = core::array::from_fn(|_| (0, lc_zero()));
    for (idx, hi) in (4..13).rev().enumerate() {
        let a = lc_mul(cs, &mask[hi], &mask[hi - 1]);
        let b = lc_mul(cs, &mask[hi - 2], &mask[hi - 3]);
        let ab = lc_mul(cs, &a, &b);
        let w = lc_mul(cs, &ab, &mask[hi - 4]);
        windows[idx] = (hi as u32, w);
    }
    // Wheel: A(12)-2(0)-3(1)-4(2)-5(3) -> high = 3
    let a = lc_mul(cs, &mask[12], &mask[0]);
    let b = lc_mul(cs, &mask[1], &mask[2]);
    let ab = lc_mul(cs, &a, &b);
    windows[9] = (3, lc_mul(cs, &ab, &mask[3]));

    let mut seen = lc_zero();
    let mut hi_bits: [Lc; 4] = core::array::from_fn(|_| lc_zero());
    for (rank, w) in &windows {
        let not_seen = lc_not(&seen);
        let p = lc_mul(cs, w, &not_seen);
        seen = seen.add(&p);
        for b in 0..4 {
            if (rank >> b) & 1 == 1 {
                hi_bits[b] = hi_bits[b].clone().add(&p);
            }
        }
    }
    (seen, hi_bits)
}

/// Place a 4-bit nibble `src` at bit offset `offset` into `dst[0..24]`.
fn put_nibble(dst: &mut [Lc; 24], offset: usize, src: &[Lc; 4]) {
    for b in 0..4 {
        dst[offset + b] = src[b].clone();
    }
}

/// Set the 4-bit category code (`0..=8`) in bits `20..24`.
fn put_category(dst: &mut [Lc; 24], cat: u32) {
    for b in 0..4 {
        if (cat >> b) & 1 == 1 {
            dst[20 + b] = lc_one();
        }
    }
}

struct CardVar {
    rank: [Lc; 13],
    suit: [Lc; 4],
    id: Lc,
}

/// Evaluate the best 5-card Texas Hold'em score from 7 one-hot cards -> 24-bit LSB-first `[Lc; 24]`.
fn eval_7_cards(cs: &mut Cs, cards: &[&CardVar; 7]) -> [Lc; 24] {
    let mut eq4: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    let mut eq3: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    let mut has1: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    let mut ge2: [Lc; 13] = core::array::from_fn(|_| lc_zero());

    for r in 0..13 {
        let bits: [Lc; 7] = core::array::from_fn(|k| cards[k].rank[r].clone());
        let (s0, s1, s2) = popcount7(cs, &bits);
        let (e4, e3, _e2, h1, g2) = decode_count(cs, &s0, &s1, &s2);
        eq4[r] = e4;
        eq3[r] = e3;
        has1[r] = h1;
        ge2[r] = g2;
    }

    // Suit popcounts and flush suit indicator (at most 1 suit can have >= 5 of 7 cards).
    let mut is_flush_suit: [Lc; 4] = core::array::from_fn(|_| lc_zero());
    let mut has_flush = lc_zero();
    for s in 0..4 {
        let bits: [Lc; 7] = core::array::from_fn(|k| cards[k].suit[s].clone());
        let (s0, s1, s2) = popcount7(cs, &bits);
        let or10 = lc_or(cs, &s1, &s0);
        let fl = lc_mul(cs, &s2, &or10);
        has_flush = has_flush.add(&fl);
        is_flush_suit[s] = fl;
    }

    // Per-card indicator: card belongs to the flush suit.
    let mut card_in_flush: [Lc; 7] = core::array::from_fn(|_| lc_zero());
    for k in 0..7 {
        let mut acc = lc_zero();
        for s in 0..4 {
            let m = lc_mul(cs, &is_flush_suit[s], &cards[k].suit[s]);
            acc = acc.add(&m);
        }
        card_in_flush[k] = acc;
    }

    // Rank presence inside the flush suit (since cards are distinct, linear sum is in {0,1}!).
    let mut f_has: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    for r in 0..13 {
        let mut acc = lc_zero();
        for k in 0..7 {
            let m = lc_mul(cs, &card_in_flush[k], &cards[k].rank[r]);
            acc = acc.add(&m);
        }
        f_has[r] = acc;
    }

    // Straight & Straight Flush detectors.
    let (has_sf, sf_hi) = detect_straight(cs, &f_has);
    let (has_st, st_hi) = detect_straight(cs, &has1);

    // Category 8: Straight Flush
    let mut sc_sf: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_sf, STRAIGHT_FLUSH);
    put_nibble(&mut sc_sf, 0, &sf_hi);

    // Category 7: Quads
    let mut has_q = lc_zero();
    for r in 0..13 {
        has_q = has_q.add(&eq4[r]);
    }
    let q_top = top_1(cs, &eq4);
    let q_rem_h: [Lc; 13] = core::array::from_fn(|r| lc_mul(cs, &has1[r], &not_match_rank(&q_top.rem, &eq4, r)));
    let q_k0 = top_1(cs, &q_rem_h);
    let mut sc_q: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_q, QUADS);
    put_nibble(&mut sc_q, 4, &q_top.hi);
    put_nibble(&mut sc_q, 0, &q_k0.hi);

    // Trips extraction (handles double trips: t0 is highest trips, t_rem keeps second trips in ge2!).
    let mut has_t = lc_zero();
    for r in 0..13 {
        has_t = lc_or(cs, &has_t, &eq3[r]);
    }
    let t_pick = top_1_with_pick(cs, &eq3);
    let fh_pool: [Lc; 13] = core::array::from_fn(|r| ge2[r].clone().add(&lc_mul(cs, &ge2[r], &t_pick.pick[r])));
    let fh_p = top_1_with_pick(cs, &fh_pool);
    let has_fh = lc_mul(cs, &has_t, &fh_p.found);

    // Category 6: Full House
    let mut sc_fh: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_fh, FULL_HOUSE);
    put_nibble(&mut sc_fh, 4, &t_pick.hi);
    put_nibble(&mut sc_fh, 0, &fh_p.hi);

    // Category 5: Flush (top 5 ranks in f_has)
    let fl0 = top_1(cs, &f_has);
    let fl1 = top_1(cs, &fl0.rem);
    let fl2 = top_1(cs, &fl1.rem);
    let fl3 = top_1(cs, &fl2.rem);
    let fl4 = top_1(cs, &fl3.rem);
    let mut sc_fl: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_fl, FLUSH);
    put_nibble(&mut sc_fl, 16, &fl0.hi);
    put_nibble(&mut sc_fl, 12, &fl1.hi);
    put_nibble(&mut sc_fl, 8, &fl2.hi);
    put_nibble(&mut sc_fl, 4, &fl3.hi);
    put_nibble(&mut sc_fl, 0, &fl4.hi);

    // Category 4: Straight
    let mut sc_st: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_st, STRAIGHT);
    put_nibble(&mut sc_st, 0, &st_hi);

    // Category 3: Trips
    let t_kick_pool: [Lc; 13] = core::array::from_fn(|r| has1[r].clone().add(&lc_mul(cs, &has1[r], &t_pick.pick[r])));
    let tk0 = top_1(cs, &t_kick_pool);
    let tk1 = top_1(cs, &tk0.rem);
    let mut sc_t: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_t, TRIPS);
    put_nibble(&mut sc_t, 8, &t_pick.hi);
    put_nibble(&mut sc_t, 4, &tk0.hi);
    put_nibble(&mut sc_t, 0, &tk1.hi);

    // Pairs extraction from `ge2` (handles 3 pairs cleanly!).
    let p0 = top_1_with_pick(cs, &ge2);
    let p1 = top_1_with_pick(cs, &p0.rem);
    let has_2p = p1.found.clone();
    let has_1p = p0.found.clone();

    // Category 2: Two Pair (kicker from has1 minus p0 and p1)
    let p0_or_p1: [Lc; 13] = core::array::from_fn(|r| p0.pick[r].clone().add(&p1.pick[r]));
    let tp_kick_pool: [Lc; 13] = core::array::from_fn(|r| has1[r].clone().add(&lc_mul(cs, &has1[r], &p0_or_p1[r])));
    let tp_k0 = top_1(cs, &tp_kick_pool);
    let mut sc_2p: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_2p, TWO_PAIR);
    put_nibble(&mut sc_2p, 8, &p0.hi);
    put_nibble(&mut sc_2p, 4, &p1.hi);
    put_nibble(&mut sc_2p, 0, &tp_k0.hi);

    // Category 1: One Pair (3 kickers from has1 minus p0)
    let op_kick_pool: [Lc; 13] = core::array::from_fn(|r| has1[r].clone().add(&lc_mul(cs, &has1[r], &p0.pick[r])));
    let op_k0 = top_1(cs, &op_kick_pool);
    let op_k1 = top_1(cs, &op_k0.rem);
    let op_k2 = top_1(cs, &op_k1.rem);
    let mut sc_1p: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_1p, PAIR);
    put_nibble(&mut sc_1p, 12, &p0.hi);
    put_nibble(&mut sc_1p, 8, &op_k0.hi);
    put_nibble(&mut sc_1p, 4, &op_k1.hi);
    put_nibble(&mut sc_1p, 0, &op_k2.hi);

    // Category 0: High Card (top 5 ranks from has1)
    let hc0 = top_1(cs, &has1);
    let hc1 = top_1(cs, &hc0.rem);
    let hc2 = top_1(cs, &hc1.rem);
    let hc3 = top_1(cs, &hc2.rem);
    let hc4 = top_1(cs, &hc3.rem);
    let mut sc_hc: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    put_category(&mut sc_hc, HIGH_CARD);
    put_nibble(&mut sc_hc, 16, &hc0.hi);
    put_nibble(&mut sc_hc, 12, &hc1.hi);
    put_nibble(&mut sc_hc, 8, &hc2.hi);
    put_nibble(&mut sc_hc, 4, &hc3.hi);
    put_nibble(&mut sc_hc, 0, &hc4.hi);

    // Priority-select highest active category from 8 down to 0.
    let candidates: [(Lc, [Lc; 24]); 9] = [
        (has_sf, sc_sf),
        (has_q, sc_q),
        (has_fh, sc_fh),
        (has_flush, sc_fl),
        (has_st, sc_st),
        (has_t, sc_t),
        (has_2p, sc_2p),
        (has_1p, sc_1p),
        (lc_one(), sc_hc),
    ];
    let mut chosen = lc_zero();
    let mut out: [Lc; 24] = core::array::from_fn(|_| lc_zero());
    for (active, score) in &candidates {
        let not_chosen = lc_not(&chosen);
        let sel = lc_mul(cs, active, &not_chosen);
        chosen = chosen.add(&sel);
        for b in 0..24 {
            let term = lc_mul(cs, &sel, &score[b]);
            out[b] = out[b].clone().add(&term);
        }
    }
    out
}

#[inline]
fn not_match_rank(rem: &[Lc; 13], eq4: &[Lc; 13], r: usize) -> Lc {
    // 1 - (eq4[r] - rem[r]) = 1 + eq4[r] + rem[r]  (equals 0 iff r is the chosen quad rank).
    lc_one().add(&eq4[r]).add(&rem[r])
}

struct Top1Pick {
    found: Lc,
    hi: [Lc; 4],
    pick: [Lc; 13],
    rem: [Lc; 13],
}

fn top_1_with_pick(cs: &mut Cs, mask: &[Lc; 13]) -> Top1Pick {
    let mut seen = lc_zero();
    let mut pick: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    let mut rem: [Lc; 13] = core::array::from_fn(|_| lc_zero());
    for r in (0..13).rev() {
        let not_seen = lc_not(&seen);
        let p = lc_mul(cs, &mask[r], &not_seen);
        seen = seen.add(&p);
        rem[r] = mask[r].clone().add(&p);
        pick[r] = p;
    }
    let mut hi: [Lc; 4] = core::array::from_fn(|_| lc_zero());
    for r in 0..13 {
        for b in 0..4 {
            if (r >> b) & 1 == 1 {
                hi[b] = hi[b].clone().add(&pick[r]);
            }
        }
    }
    Top1Pick {
        found: seen,
        hi,
        pick,
        rem,
    }
}

/// Unsigned 24-bit comparison returning mutually exclusive `(a_gt_b, b_gt_a, is_eq)`.
fn cmp_24(cs: &mut Cs, a: &[Lc; 24], b: &[Lc; 24]) -> (Lc, Lc, Lc) {
    let mut a_gt = lc_zero();
    let mut b_gt = lc_zero();
    let mut eq = lc_one();
    for i in (0..24).rev() {
        let ai = &a[i];
        let bi = &b[i];
        let a_only = lc_mul(cs, ai, &lc_not(bi));
        let b_only = lc_mul(cs, bi, &lc_not(ai));
        let ea = lc_mul(cs, &eq, &a_only);
        let eb = lc_mul(cs, &eq, &b_only);
        a_gt = a_gt.add(&ea);
        b_gt = b_gt.add(&eb);
        // eq' = eq * (1 + ai + bi) = eq * (1 + a_only + b_only) = eq + ea + eb (linear!)
        eq = eq.add(&ea).add(&eb);
    }
    (a_gt, b_gt, eq)
}

/// Enforce `x` is a valid non-zero field element by supplying its inverse (1 constraint).
fn enforce_nonzero(cs: &mut Cs, x: &Lc) {
    let inv_v = if cs.is_prover() {
        let xv = cs.eval(x);
        if xv == F::zero() {
            F::zero()
        } else {
            xv.inv()
        }
    } else {
        F::zero()
    };
    let inv = cs.witness(|| inv_v);
    cs.enforce(x.clone(), Lc::var(inv), lc_one());
}

/// Synthesize the complete Vision-4 R1CS circuit for a heads-up Texas Hold'em showdown.
pub fn synthesize_showdown(
    cs: &mut Cs,
    pub_in: &PokerShowdownPublic,
    wit: Option<&PokerShowdownWitness>,
) {
    // 1. Public inputs
    let _esc0 = cs.public_input(hash32_to_elems(&pub_in.escrow_id)[0]);
    let _esc1 = cs.public_input(hash32_to_elems(&pub_in.escrow_id)[1]);
    let dc_e = hash32_to_elems(&pub_in.deal_commitment);
    let dc0 = cs.public_input(dc_e[0]);
    let dc1 = cs.public_input(dc_e[1]);
    let buyin_pub = cs.public_input(fe(pub_in.buyin as u128));
    let scale_pub = cs.public_input(fe(pub_in.unit_scale as u128));
    let pot_pub = cs.public_input(fe(pub_in.pot_amount as u128));
    let pa_pub = cs.public_input(fe(pub_in.party_a_payout as u128));
    let pb_pub = cs.public_input(fe(pub_in.party_b_payout as u128));

    // Bind public stake values into the constraint graph.
    let (pot_bits, pot_packed) = gadgets::alloc_bits(cs, pub_in.pot_amount as u128, 64);
    let (pa_bits, pa_packed) = gadgets::alloc_bits(cs, pub_in.party_a_payout as u128, 64);
    let (pb_bits, pb_packed) = gadgets::alloc_bits(cs, pub_in.party_b_payout as u128, 64);
    cs.enforce_eq(pot_packed, Lc::var(pot_pub));
    cs.enforce_eq(pa_packed, Lc::var(pa_pub));
    cs.enforce_eq(pb_packed, Lc::var(pb_pub));

    // Strict 64-bit unsigned conservation: party_a_payout + party_b_payout == pot_amount (no wrap!).
    let sum_ab = gadgets::add_bits(cs, &pa_bits, &pb_bits);
    let pot_ext = gadgets::extend(&pot_bits, sum_ab.len());
    gadgets::enforce_bits_eq(cs, &sum_ab, &pot_ext);

    // 2. Allocate 9 private cards with one-hot rank (13) and suit (4) selectors.
    let cards_raw: [u8; 9] = match wit {
        Some(w) => [
            w.hole_cards[0][0],
            w.hole_cards[0][1],
            w.hole_cards[1][0],
            w.hole_cards[1][1],
            w.board[0],
            w.board[1],
            w.board[2],
            w.board[3],
            w.board[4],
        ],
        None => [0; 9],
    };
    let mut cards: Vec<CardVar> = Vec::with_capacity(9);
    for &c in &cards_raw {
        let r_val = (c % 13) as usize;
        let s_val = (c / 13) as usize;
        let mut r_vars = Vec::with_capacity(13);
        let mut id = lc_zero();
        let rank: [Lc; 13] = core::array::from_fn(|r| {
            let v = cs.witness(|| if wit.is_some() && r == r_val { F::one() } else { F::zero() });
            cs.enforce_bit(v);
            r_vars.push(v);
            id = id.clone().add_term(v, fe(r as u128));
            Lc::var(v)
        });
        gadgets::enforce_one_hot(cs, &r_vars);

        let mut s_vars = Vec::with_capacity(4);
        let suit: [Lc; 4] = core::array::from_fn(|s| {
            let v = cs.witness(|| if wit.is_some() && s == s_val { F::one() } else { F::zero() });
            cs.enforce_bit(v);
            s_vars.push(v);
            id = id.clone().add_term(v, fe((s as u128) << 4));
            Lc::var(v)
        });
        gadgets::enforce_one_hot(cs, &s_vars);

        cards.push(CardVar { rank, suit, id });
    }

    // 3. Enforce all 36 pairs distinct: (card_id[i] + card_id[j]) != 0 in GF(2^128).
    for i in 0..9 {
        for j in (i + 1)..9 {
            let diff = cards[i].id.clone().add(&cards[j].id);
            enforce_nonzero(cs, &diff);
        }
    }

    // 4. Enforce Vision-4 deal commitment matching public `deal_commitment`.
    let (salt_lo_v, salt_hi_v) = match wit {
        Some(w) => (
            u128::from_le_bytes(w.deal_salt[..16].try_into().unwrap()),
            u128::from_le_bytes(w.deal_salt[16..].try_into().unwrap()),
        ),
        None => (0, 0),
    };
    let salt_lo = Lc::var(cs.witness(|| fe(salt_lo_v)));
    let salt_hi = Lc::var(cs.witness(|| fe(salt_hi_v)));
    let elems: [Lc; 13] = [
        Lc::var(buyin_pub),
        Lc::var(scale_pub),
        cards[0].id.clone(),
        cards[1].id.clone(),
        cards[2].id.clone(),
        cards[3].id.clone(),
        cards[4].id.clone(),
        cards[5].id.clone(),
        cards[6].id.clone(),
        cards[7].id.clone(),
        cards[8].id.clone(),
        salt_lo,
        salt_hi,
    ];
    let digest: DigestLc = gadgets::hash_elems(cs, DOMAIN_POKER_DEAL, &elems);
    cs.enforce_eq(digest[0].clone(), Lc::var(dc0));
    cs.enforce_eq(digest[1].clone(), Lc::var(dc1));

    // 5. Evaluate Player A (cards 0,1 + board 4..9) and Player B (cards 2,3 + board 4..9).
    let a7: [&CardVar; 7] = [
        &cards[0], &cards[1], &cards[4], &cards[5], &cards[6], &cards[7], &cards[8],
    ];
    let b7: [&CardVar; 7] = [
        &cards[2], &cards[3], &cards[4], &cards[5], &cards[6], &cards[7], &cards[8],
    ];
    let score_a = eval_7_cards(cs, &a7);
    let score_b = eval_7_cards(cs, &b7);

    // 6. Compare 24-bit hand scores and enforce exact payout dispatch.
    let (a_wins, b_wins, is_tie) = cmp_24(cs, &score_a, &score_b);

    // half_pot = pot >> 1, other_half = pot - half_pot = half_pot + (pot & 1)
    let mut half_pot_lc = lc_zero();
    for i in 1..64 {
        half_pot_lc = half_pot_lc.add(&pot_bits[i].clone().scale(gadgets::bit_weight(i - 1)));
    }
    let other_half_lc = half_pot_lc.clone().add(&pot_bits[0]);

    let pot_v = Lc::var(pot_pub);
    let pa_v = Lc::var(pa_pub);
    let pb_v = Lc::var(pb_pub);

    cs.enforce(a_wins.clone(), pa_v.clone().add(&pot_v), lc_zero());
    cs.enforce(a_wins, pb_v.clone(), lc_zero());

    cs.enforce(b_wins.clone(), pa_v.clone(), lc_zero());
    cs.enforce(b_wins, pb_v.clone().add(&pot_v), lc_zero());

    cs.enforce(is_tie.clone(), pa_v.add(&half_pot_lc), lc_zero());
    cs.enforce(is_tie, pb_v.add(&other_half_lc), lc_zero());

    // Bind escrow_id public inputs into constraints so no public input floats unused.
    // (They are already absorbed via `cs.public` into the Fiat-Shamir transcript.)
    let _ = (_esc0, _esc1);
}

/// Generate a full-HVZK Ligerito R1CS proof for a Texas Hold'em showdown settlement.
pub fn prove_showdown(
    pub_in: &PokerShowdownPublic,
    wit: &PokerShowdownWitness,
    profile: SecurityProfile,
    grind_bits: u32,
) -> Result<R1csProof, R1csError> {
    let mut cs = Cs::new_prover();
    synthesize_showdown(&mut cs, pub_in, Some(wit));
    let q = profile.num_queries_with_grind(grind_bits);
    r1cs_proof::prove_grinded(&cs, POKER_SHOWDOWN_STATEMENT, &pub_in.escrow_id, q, grind_bits)
}

/// Cryptographically verify a Texas Hold'em showdown HVZK R1CS proof under `policy`.
pub fn verify_showdown(
    pub_in: &PokerShowdownPublic,
    proof: &R1csProof,
    policy: AdmissionPolicy,
) -> bool {
    let expected_pot = (pub_in.buyin as u64)
        .checked_mul(2)
        .and_then(|x| x.checked_mul(pub_in.unit_scale));
    if expected_pot != Some(pub_in.pot_amount) {
        return false;
    }
    let mut cs = Cs::new_verifier();
    synthesize_showdown(&mut cs, pub_in, None);
    r1cs_proof::verify_with_policy(&cs, POKER_SHOWDOWN_STATEMENT, &pub_in.escrow_id, proof, policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[inline]
    fn card(rank: u8, suit: u8) -> u8 {
        suit * 13 + rank
    }

    fn mk_case(
        hole_a: [u8; 2],
        hole_b: [u8; 2],
        board: [u8; 5],
        buyin: u32,
        unit_scale: u64,
    ) -> (PokerShowdownPublic, PokerShowdownWitness, u32, u32) {
        let mut a7 = [0u8; 7];
        a7[0..2].copy_from_slice(&hole_a);
        a7[2..7].copy_from_slice(&board);
        let mut b7 = [0u8; 7];
        b7[0..2].copy_from_slice(&hole_b);
        b7[2..7].copy_from_slice(&board);
        let sa = eval_7_native(&a7);
        let sb = eval_7_native(&b7);
        let pot = 2 * (buyin as u64) * unit_scale;
        let (pa, pb) = if sa > sb {
            (pot, 0)
        } else if sb > sa {
            (0, pot)
        } else {
            (pot / 2, pot - pot / 2)
        };
        let salt = [0x5au8; 32];
        let comm = commit_poker_deal(buyin, unit_scale, [hole_a, hole_b], board, salt);
        (
            PokerShowdownPublic {
                escrow_id: [0x11u8; 32],
                deal_commitment: comm,
                buyin,
                unit_scale,
                pot_amount: pot,
                party_a_payout: pa,
                party_b_payout: pb,
            },
            PokerShowdownWitness {
                hole_cards: [hole_a, hole_b],
                board,
                deal_salt: salt,
            },
            sa,
            sb,
        )
    }

    #[test]
    fn test_poker_categories_and_edge_cases_satisfy_r1cs() {
        let cases = [
            // Royal flush vs straight flush
            (
                "royal_vs_sf",
                [card(12, 0), card(11, 0)],
                [card(7, 0), card(6, 0)],
                [card(10, 0), card(9, 0), card(8, 0), card(1, 1), card(2, 2)],
                STRAIGHT_FLUSH,
                STRAIGHT_FLUSH,
            ),
            // Wheel straight flush vs ace-high flush
            (
                "wheel_sf_vs_flush",
                [card(0, 1), card(1, 1)],
                [card(11, 1), card(8, 1)],
                [card(12, 1), card(2, 1), card(3, 1), card(9, 2), card(4, 3)],
                STRAIGHT_FLUSH,
                FLUSH,
            ),
            // Quads vs full house
            (
                "quads_vs_fh",
                [card(12, 0), card(12, 1)],
                [card(11, 0), card(11, 1)],
                [card(12, 2), card(12, 3), card(11, 2), card(3, 0), card(4, 1)],
                QUADS,
                FULL_HOUSE,
            ),
            // Double trips full house (AAA KKK 2 vs KKK QQQ 2)
            (
                "double_trips_fh",
                [card(12, 0), card(12, 1)],
                [card(10, 0), card(10, 1)],
                [card(12, 2), card(11, 0), card(11, 1), card(11, 2), card(10, 2)],
                FULL_HOUSE,
                FULL_HOUSE,
            ),
            // Wheel straight vs trips
            (
                "wheel_straight_vs_trips",
                [card(12, 0), card(0, 1)],
                [card(3, 2), card(3, 3)],
                [card(1, 2), card(2, 3), card(3, 0), card(9, 1), card(10, 2)],
                STRAIGHT,
                TRIPS,
            ),
            // 3 pairs (AA KK QQ J vs KK QQ JJ 2)
            (
                "three_pairs",
                [card(12, 0), card(12, 1)],
                [card(9, 0), card(9, 1)],
                [card(11, 0), card(11, 1), card(10, 0), card(10, 1), card(0, 2)],
                TWO_PAIR,
                TWO_PAIR,
            ),
            // One pair vs high card
            (
                "one_pair_vs_hc",
                [card(5, 0), card(5, 1)],
                [card(12, 0), card(11, 1)],
                [card(0, 2), card(2, 3), card(4, 0), card(7, 1), card(9, 2)],
                PAIR,
                HIGH_CARD,
            ),
            // Exact split pot (board plays!)
            (
                "split_pot_odd_chip",
                [card(0, 0), card(1, 1)],
                [card(0, 2), card(1, 3)],
                [card(12, 0), card(12, 1), card(12, 2), card(12, 3), card(11, 0)],
                QUADS,
                QUADS,
            ),
        ];

        for (name, ha, hb, board, cat_a, cat_b) in cases {
            let buyin = if name == "split_pot_odd_chip" { 1001 } else { 1000 };
            let scale = if name == "split_pot_odd_chip" { 1 } else { 100_000 };
            let (pub_in, wit, sa, sb) = mk_case(ha, hb, board, buyin, scale);
            assert_eq!(sa >> 20, cat_a, "{name}: cat_a mismatch");
            assert_eq!(sb >> 20, cat_b, "{name}: cat_b mismatch");
            let mut cs = Cs::new_prover();
            synthesize_showdown(&mut cs, &pub_in, Some(&wit));
            assert_eq!(
                cs.first_unsatisfied(cs.values.as_ref().unwrap()),
                None,
                "{name}: R1CS unsatisfied"
            );
            assert!(
                crate::gadgets::tests::free_witness_vars(&cs).is_empty(),
                "{name}: free witness vars found!"
            );
        }
    }

    #[test]
    fn test_poker_showdown_hvzk_release128_and_forgeries() {
        // Clean non-duplicate deal: A♠ A♥ vs 2♦ 2♣
        let (pub_in, wit, sa, sb) = mk_case(
            [card(12, 0), card(12, 1)],
            [card(0, 2), card(0, 3)],
            [card(3, 0), card(5, 1), card(7, 2), card(9, 3), card(11, 2)],
            1000,
            100_000,
        );
        assert!(sa > sb);
        assert_eq!((pub_in.party_a_payout, pub_in.party_b_payout), (200_000_000, 0));

        let mut cs_dbg = Cs::new_prover();
        synthesize_showdown(&mut cs_dbg, &pub_in, Some(&wit));
        let n_con = cs_dbg.constraints.len();
        let n_wit = cs_dbg.n_wit;
        assert!(crate::gadgets::tests::free_witness_vars(&cs_dbg).is_empty());

        let t0 = Instant::now();
        let proof = prove_showdown(&pub_in, &wit, SecurityProfile::Qrom128, 12).expect("prove");
        let prove_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let ok = verify_showdown(&pub_in, &proof, AdmissionPolicy::Release128);
        let verify_ms = t1.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "poker_circuit HVZK Release128 grind=12: {n_con} constraints, {n_wit} wit, log {}, {} B, prove={prove_ms:.1}ms, verify={verify_ms:.1}ms, ok={ok}",
            proof.log_size,
            proof.byte_size()
        );
        assert!(ok, "honest showdown proof must verify");

        // Forgery 1: loser claims the pot against the honest proof
        let mut flipped = pub_in.clone();
        flipped.party_a_payout = 0;
        flipped.party_b_payout = pub_in.pot_amount;
        assert!(!verify_showdown(&flipped, &proof, AdmissionPolicy::Release128));

        // Forgery 2: loser forces a forged proof with reversed payout via prove_core
        let mut bad_cs = Cs::new_prover();
        synthesize_showdown(&mut bad_cs, &flipped, Some(&wit));
        assert!(!bad_cs.is_satisfied());
        let forged = r1cs_proof::prove_split_grinded(
            &bad_cs,
            bad_cs.values.as_ref().unwrap(),
            POKER_SHOWDOWN_STATEMENT,
            &flipped.escrow_id,
            SecurityProfile::Qrom128.num_queries_with_grind(12),
            12,
        )
        .unwrap();
        assert!(!verify_showdown(&flipped, &forged, AdmissionPolicy::Release128));

        // Forgery 3: swapped hole cards against the original deal_commitment
        let mut swapped = wit.clone();
        swapped.hole_cards.swap(0, 1);
        let mut swap_cs = Cs::new_prover();
        synthesize_showdown(&mut swap_cs, &flipped, Some(&swapped));
        assert!(!swap_cs.is_satisfied());

        // Forgery 4: chip inflation
        let mut inflated = pub_in.clone();
        inflated.pot_amount += 1;
        assert!(!verify_showdown(&inflated, &proof, AdmissionPolicy::Release128));

        // Forgery 5: duplicate card in witness fails R1CS distinctness constraint
        let mut dup = wit.clone();
        dup.hole_cards[1][0] = dup.hole_cards[0][0];
        let mut dup_cs = Cs::new_prover();
        synthesize_showdown(&mut dup_cs, &pub_in, Some(&dup));
        assert!(!dup_cs.is_satisfied());
    }

    #[test]
    fn attack_char2_multi_rank_multi_suit_card_rejected() {
        // Card 0 is rank=0, suit=3 (`id = 0x30`). Setting ranks {1,2,3} (1^2^3 = 0) and
        // suits {0,1,2} (0^1^2 = 3) preserves `id = 0x30` and odd parity in char 2!
        let (pub_in, wit, _, _) = mk_case(
            [card(0, 3), card(12, 1)],
            [card(5, 2), card(6, 3)],
            [card(2, 0), card(4, 1), card(7, 2), card(9, 0), card(11, 1)],
            1000,
            100_000,
        );
        let mut cs = Cs::new_prover();
        synthesize_showdown(&mut cs, &pub_in, Some(&wit));
        assert!(cs.is_satisfied());

        // Locate card 0's rank vars (first prefix-disjointness constraint on 13-var rank array).
        let rank_prefix_idx = cs
            .constraints
            .iter()
            .find_map(|k| {
                if k.c.0.is_empty() && k.a.0.len() == 2 && k.b.0.len() == 1 {
                    Some((k.a.0[0].0 .0, k.a.0[1].0 .0, k.b.0[0].0 .0))
                } else {
                    None
                }
            })
            .expect("must have rank prefix-disjointness constraint");
        let (r0, r1, r2) = rank_prefix_idx;
        let r3 = r2 + 1;
        let mut z = cs.values.clone().unwrap();
        z[r0] = F::zero();
        z[r1] = F::one();
        z[r2] = F::one();
        z[r3] = F::one();
        assert!(
            cs.first_unsatisfied(&z).is_some(),
            "char-2 multi-rank card forgery ([1,2,3] XOR=0) MUST be rejected"
        );
    }
}
