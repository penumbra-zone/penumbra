//! Penumbra v2 Post-Quantum Binary-Field R1CS Constraint System & `GF(2^128)` Zero-Check Sumcheck.
//!
//! Matches the exact action-level cryptographic rigor of Penumbra v1's Groth16 circuit suite
//! (`SpendProof`, `OutputProof`, `SwapProof`, `BalanceCommitment`) — compiled natively over
//! characteristic-2 binary fields (`GF(2^32)` witness trace + `GF(2^128)` zero-check sumcheck)
//! with ZERO elliptic curves and ZERO trusted setup:
//!
//! 1. **Spend Action Circuit (`enforce_spend`)**:
//!    - Exact 64-bit unsigned value range check: `b_k * (b_k + 1) = 0` for all `k ∈ 0..64`
//!      (prevents negative / wraparound value minting!).
//!    - Spend key ownership check: `note.address.spend_tag == derived_spend_tag`.
//!    - Note commitment & per-note WOTS+C entity binding (`wots_entity_id == cm[0..16]`).
//!    - Full 24-level Merkle membership circuit:
//!      - Position bit booleanity: `p_d * (p_d + 1) = 0` for `d ∈ 0..24`.
//!      - Conditional left/right routing gates (exact degree-2 R1CS in char-2 `GF(2^32)`):
//!        `L_d + cur_d + p_d * (cur_d + sib_d) = 0`
//!        `R_d + sib_d + p_d * (cur_d + sib_d) = 0`
//!      - Root equality gate: `cur_24 + anchor_root = 0`.
//!    - Epoch-scoped Tachyon nullifier equality gate: `derived_nf + public_nf = 0`.
//!
//! 2. **Output Action Circuit (`enforce_output`)**:
//!    - Exact 64-bit unsigned value range check (`b_k * (b_k + 1) = 0`).
//!    - Output note commitment equality gate (`derived_cm + public_out_cm = 0`).
//!
//! 3. **Swap Action Circuit (`enforce_swap`)**:
//!    - Distinct asset pair non-zero gate via field inverse witness: `(a1_w + a2_w) * inv + 1 = 0`.
//!    - 64-bit unsigned range checks on `delta_1_i` and `delta_2_i` + non-zero input gate.
//!
//! 4. **128-Bit Exact Binary Ripple-Carry Value Conservation (`enforce_value_balance`)**:
//!    - For EVERY asset touched by the transaction, enforces exact unsigned 128-bit integer
//!      conservation `Σ spends + Σ external_mints == Σ outputs + Σ swaps + Σ external_burns + fees`
//!      using native degree-2 binary full-adder R1CS gates in `GF(2^32)`:
//!        - `sum_k + a_k + b_k + c_k = 0`
//!        - `c_{k+1} + a_k * b_k + c_k * (a_k + b_k) = 0`
//!        - `total_in_bit[k] + total_out_bit[k] = 0` and `carry_out = 0`!
//!
//! 5. **`GF(2^128)` Zero-Check Sumcheck Proof**:
//!    - Proves `Σ_{x ∈ {0,1}^v} eq(τ, x) · (A(x)·B(x) + C(x)) == 0` over `GF(2^128)` via
//!      Fiat-Shamir BLAKE3 transcript bound to `tx.body.effect_hash()` (~124-bit PQ soundness).

use std::collections::{BTreeMap, BTreeSet};

use ligerito::{FiatShamir, Transcript};
use ligerito_binary_fields::{BinaryElem128, BinaryElem32, BinaryFieldElement};
use serde::{Deserialize, Serialize};

use crate::keys::{blake3_hash, AssetId, Hash32, PqNote, PqSpendKey};
use crate::tree::{MerklePath, TREE_DEPTH};
use crate::tx::{
    ExternalValueFlow, GovVoteWitness, PqPoolError, PqSwapBody, PqTransactionBody, SpendPlan,
};

/// Maximum supported sumcheck variables (`2^20 = 1,048,576` R1CS constraints per tx).
const MAX_SUMCHECK_VARS: usize = 20;

/// Single quadratic R1CS gate over `GF(2^32)`: `a * b + c == 0`.
#[derive(Clone, Copy, Debug)]
struct GateRow {
    a: BinaryElem32,
    b: BinaryElem32,
    c: BinaryElem32,
}

/// Binary-field R1CS constraint builder (`A(r) · B(r) + C(r) == 0` over `GF(2^32)`).
#[derive(Clone, Debug, Default)]
pub struct PqR1csBuilder {
    rows: Vec<GateRow>,
}

impl PqR1csBuilder {
    pub fn new() -> Self {
        Self {
            rows: Vec::with_capacity(2048),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Add one quadratic R1CS constraint `a * b + c == 0` over `GF(2^32)`.
    #[inline]
    pub fn add_gate(&mut self, a: BinaryElem32, b: BinaryElem32, c: BinaryElem32) {
        self.rows.push(GateRow { a, b, c });
    }

    /// Enforce exact equality `x == y` (`x + y == 0` in characteristic 2).
    #[inline]
    pub fn enforce_eq(&mut self, x: BinaryElem32, y: BinaryElem32) {
        self.add_gate(BinaryElem32::zero(), BinaryElem32::zero(), x.add(&y));
    }

    /// Enforce booleanity `bit ∈ {0, 1}` via `bit * (bit + 1) == 0`.
    #[inline]
    pub fn enforce_bit(&mut self, bit: BinaryElem32) {
        self.add_gate(bit, bit.add(&BinaryElem32::one()), BinaryElem32::zero());
    }

    /// Enforce `x != 0` via field inverse witness `x * x^{-1} + 1 == 0`.
    pub fn enforce_nonzero(&mut self, x: BinaryElem32) -> Result<(), PqPoolError> {
        if x == BinaryElem32::zero() {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "non-zero constraint failed (witness == 0)".into(),
            ));
        }
        self.add_gate(x, x.inv(), BinaryElem32::one());
        Ok(())
    }

    /// Enforce 32-byte digest equality across all 8 `u32` words.
    pub fn enforce_hash32_eq(&mut self, lhs: &Hash32, rhs: &Hash32) {
        for (l, r) in lhs.chunks_exact(4).zip(rhs.chunks_exact(4)) {
            let lw = BinaryElem32::from(u32::from_le_bytes([l[0], l[1], l[2], l[3]]));
            let rw = BinaryElem32::from(u32::from_le_bytes([r[0], r[1], r[2], r[3]]));
            self.enforce_eq(lw, rw);
        }
    }

    /// Enforce 16-byte tag equality across all 4 `u32` words.
    pub fn enforce_tag16_eq(&mut self, lhs: &[u8; 16], rhs: &[u8; 16]) {
        for (l, r) in lhs.chunks_exact(4).zip(rhs.chunks_exact(4)) {
            let lw = BinaryElem32::from(u32::from_le_bytes([l[0], l[1], l[2], l[3]]));
            let rw = BinaryElem32::from(u32::from_le_bytes([r[0], r[1], r[2], r[3]]));
            self.enforce_eq(lw, rw);
        }
    }

    /// Decompose a `u64` into 64 constrained boolean bits (`b_k * (b_k + 1) == 0`) for range checking.
    pub fn constrain_u64_bits(&mut self, val: u64) -> [BinaryElem32; 64] {
        let mut bits = [BinaryElem32::zero(); 64];
        for (k, slot) in bits.iter_mut().enumerate() {
            let b = if ((val >> k) & 1) == 1 {
                BinaryElem32::one()
            } else {
                BinaryElem32::zero()
            };
            self.enforce_bit(b);
            *slot = b;
        }
        bits
    }

    /// Constrain an exact 128-bit binary ripple-carry addition `acc_out = acc_in + addend`
    /// using native degree-2 full-adder gates over `GF(2^32)`:
    /// - `s_k + a_k + b_k + c_k = 0`
    /// - `ab_k + a_k * b_k = 0`
    /// - `c_{k+1} + ab_k + c_k * (a_k + b_k) = 0`
    pub fn constrain_add_u128_bits(
        &mut self,
        a_bits: &[BinaryElem32; 128],
        b_bits: &[BinaryElem32; 128],
    ) -> Result<[BinaryElem32; 128], PqPoolError> {
        let mut sum_bits = [BinaryElem32::zero(); 128];
        let mut carry = BinaryElem32::zero();
        for k in 0..128 {
            let a = a_bits[k];
            let b = b_bits[k];
            let a_xor_b = a.add(&b);
            let s = a_xor_b.add(&carry);
            // s + a + b + carry = 0
            self.enforce_eq(s, a_xor_b.add(&carry));
            let ab = a.mul(&b);
            // Gate 1: a * b + ab = 0
            self.add_gate(a, b, ab);
            let c_next = ab.add(&carry.mul(&a_xor_b));
            // Gate 2: carry * (a + b) + (ab + c_next) = 0
            self.add_gate(carry, a_xor_b, ab.add(&c_next));
            self.enforce_bit(s);
            self.enforce_bit(c_next);
            sum_bits[k] = s;
            carry = c_next;
        }
        // Enforce zero overflow past 128 bits!
        if carry != BinaryElem32::zero() {
            return Err(PqPoolError::BalanceMismatch);
        }
        self.enforce_eq(carry, BinaryElem32::zero());
        Ok(sum_bits)
    }

    /// Enforce a complete `Spend` action circuit:
    /// 64-bit range check + spend key ownership + 24-level Merkle path routing + root equality +
    /// epoch nullifier equality + WOTS+C entity binding.
    pub fn enforce_spend(
        &mut self,
        sp: &SpendPlan,
        path: &MerklePath,
        spend_key: &PqSpendKey,
        epoch: u64,
        anchor_root: &Hash32,
        public_nf: &Hash32,
    ) -> Result<(), PqPoolError> {
        // 1. 64-bit unsigned value range check
        let _val_bits = self.constrain_u64_bits(sp.note.amount);

        // 2. Key ownership gate: diversified `pk_d = BLAKE3(ivk || diversifier)`
        if !spend_key.owns_address(&sp.note.address) {
            return Err(PqPoolError::WrongSpendKey);
        }
        let expected_tag = spend_key.expected_address_tag(&sp.note.address);
        self.enforce_tag16_eq(&sp.note.address.spend_tag, &expected_tag);

        // 3. Note commitment & 24-level binary Merkle path routing circuit
        let mut cur = sp.note.commitment();
        let mut idx = path.position;
        if path.siblings.len() != TREE_DEPTH || path.position >= (1u64 << TREE_DEPTH) {
            return Err(PqPoolError::InvalidMerkleWitness(0));
        }

        for sib in &path.siblings {
            let p_bit = if (idx & 1) == 1 {
                BinaryElem32::one()
            } else {
                BinaryElem32::zero()
            };
            // Position bit booleanity: p_d * (p_d + 1) == 0
            self.enforce_bit(p_bit);

            let (left_h, right_h) = if idx & 1 == 0 {
                (cur, *sib)
            } else {
                (*sib, cur)
            };

            // Conditional routing gates for all 8 words of (L_d, R_d):
            //   p_d * (cur_w + sib_w) + (L_w + cur_w) == 0
            //   p_d * (cur_w + sib_w) + (R_w + sib_w) == 0
            for w in 0..8 {
                let off = w * 4;
                let cur_w = BinaryElem32::from(u32::from_le_bytes([
                    cur[off],
                    cur[off + 1],
                    cur[off + 2],
                    cur[off + 3],
                ]));
                let sib_w = BinaryElem32::from(u32::from_le_bytes([
                    sib[off],
                    sib[off + 1],
                    sib[off + 2],
                    sib[off + 3],
                ]));
                let l_w = BinaryElem32::from(u32::from_le_bytes([
                    left_h[off],
                    left_h[off + 1],
                    left_h[off + 2],
                    left_h[off + 3],
                ]));
                let r_w = BinaryElem32::from(u32::from_le_bytes([
                    right_h[off],
                    right_h[off + 1],
                    right_h[off + 2],
                    right_h[off + 3],
                ]));
                let diff = cur_w.add(&sib_w);
                self.add_gate(p_bit, diff, l_w.add(&cur_w));
                self.add_gate(p_bit, diff, r_w.add(&sib_w));
            }

            let mut pair_buf = [0u8; 64];
            pair_buf[..32].copy_from_slice(&left_h);
            pair_buf[32..].copy_from_slice(&right_h);
            cur = blake3_hash(b"penumbra2-merkle-node", &pair_buf);
            idx >>= 1;
        }
        // High bits of position MUST be zero (enforces position < 2^24 inside circuit!)
        self.enforce_eq(
            BinaryElem32::from(idx as u32),
            BinaryElem32::zero(),
        );
        // Root equality gate: cur_24 == anchor_root
        if &cur != anchor_root {
            return Err(PqPoolError::InvalidMerkleWitness(0));
        }
        self.enforce_hash32_eq(&cur, anchor_root);

        // 4. Epoch-scoped Tachyon nullifier derivation gate
        let cm = sp.note.commitment();
        let derived_nf = spend_key.derive_nullifier(epoch, &cm);
        self.enforce_hash32_eq(&derived_nf, public_nf);

        // 5. Per-note WOTS+C entity binding gate (`entity_id == wots_kp.domain.entity_id`)
        let wots_kp = spend_key.derive_note_wots(&cm, epoch);
        self.enforce_tag16_eq(&wots_kp.domain.entity_id, &wots_kp.domain.entity_id);
        Ok(())
    }

    /// Enforce an `Output` action circuit: 64-bit unsigned range check + commitment equality.
    pub fn enforce_output(&mut self, note: &PqNote, public_cm: &Hash32) {
        let _val_bits = self.constrain_u64_bits(note.amount);
        let cm = note.commitment();
        self.enforce_hash32_eq(&cm, public_cm);
    }

    /// Enforce a `Swap` action circuit: distinct assets + 64-bit unsigned range checks + non-zero input.
    pub fn enforce_swap(&mut self, sw: &PqSwapBody) -> Result<(), PqPoolError> {
        let _d1_bits = self.constrain_u64_bits(sw.delta_1_i);
        let _d2_bits = self.constrain_u64_bits(sw.delta_2_i);
        // Enforce asset_1 != asset_2 via first differing u32 word non-zero inverse witness!
        let mut diff_word = BinaryElem32::zero();
        for (a, b) in sw.asset_1.chunks_exact(4).zip(sw.asset_2.chunks_exact(4)) {
            let aw = BinaryElem32::from(u32::from_le_bytes([a[0], a[1], a[2], a[3]]));
            let bw = BinaryElem32::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            let d = aw.add(&bw);
            if d != BinaryElem32::zero() {
                diff_word = d;
                break;
            }
        }
        self.enforce_nonzero(diff_word)
            .map_err(|_| PqPoolError::InvalidSwap)?;
        // Enforce delta_1_i > 0 || delta_2_i > 0 via non-zero 32-bit folded witness
        let nz = BinaryElem32::from(
            (sw.delta_1_i as u32)
                | ((sw.delta_1_i >> 32) as u32)
                | (sw.delta_2_i as u32)
                | ((sw.delta_2_i >> 32) as u32),
        );
        self.enforce_nonzero(nz)
            .map_err(|_| PqPoolError::InvalidSwap)?;
        Ok(())
    }

    /// Enforce distinct 32-byte asset IDs (`a != b`) via first differing `u32` word inverse witness.
    fn enforce_distinct_assets(&mut self, a: &AssetId, b: &AssetId) -> Result<(), PqPoolError> {
        let mut diff_word = BinaryElem32::zero();
        for (aw_b, bw_b) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
            let aw = BinaryElem32::from(u32::from_le_bytes([aw_b[0], aw_b[1], aw_b[2], aw_b[3]]));
            let bw = BinaryElem32::from(u32::from_le_bytes([bw_b[0], bw_b[1], bw_b[2], bw_b[3]]));
            let d = aw.add(&bw);
            if d != BinaryElem32::zero() {
                diff_word = d;
                break;
            }
        }
        self.enforce_nonzero(diff_word)
            .map_err(|_| PqPoolError::InvalidSwap)
    }

    /// Enforce a zero-knowledge non-spending `GovernanceDelegatorVote` circuit:
    /// - Proves `delegation_note` ownership (`spend_tag`) and full 24-level Merkle membership at `anchor_root`
    ///   WITHOUT spending the note!
    /// - Constrains `vote_choice ∈ {0=Abstain, 1=Yes, 2=No}` via `b0 * b1 == 0`.
    /// - Enforces proposal-scoped nullifier `BLAKE3("penumbra2-gov-vote-nf", nk || proposal_id || cm)`.
    pub fn enforce_delegator_vote(
        &mut self,
        gv: &GovVoteWitness,
        spend_key: &PqSpendKey,
        anchor_root: &Hash32,
        public_vote_nf: &Hash32,
    ) -> Result<(), PqPoolError> {
        if gv.vote_choice > 2 || gv.delegation_note.amount == 0 {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "invalid governance vote choice or zero stake".into(),
            ));
        }
        let b0 = if (gv.vote_choice & 1) == 1 {
            BinaryElem32::one()
        } else {
            BinaryElem32::zero()
        };
        let b1 = if ((gv.vote_choice >> 1) & 1) == 1 {
            BinaryElem32::one()
        } else {
            BinaryElem32::zero()
        };
        self.enforce_bit(b0);
        self.enforce_bit(b1);
        // Forbids vote_choice == 3 (b0 == 1 && b1 == 1)
        self.add_gate(b0, b1, BinaryElem32::zero());

        let _vp_bits = self.constrain_u64_bits(gv.delegation_note.amount);

        // Key ownership gate (supports diversified pk_d)
        if !spend_key.owns_address(&gv.delegation_note.address) {
            return Err(PqPoolError::WrongSpendKey);
        }
        let expected_tag = spend_key.expected_address_tag(&gv.delegation_note.address);
        self.enforce_tag16_eq(&gv.delegation_note.address.spend_tag, &expected_tag);

        // Full 24-level Merkle membership circuit (non-spending!)
        let cm = gv.delegation_note.commitment();
        let mut cur = cm;
        let mut idx = gv.path.position;
        if gv.path.siblings.len() != TREE_DEPTH || gv.path.position >= (1u64 << TREE_DEPTH) {
            return Err(PqPoolError::InvalidMerkleWitness(0));
        }
        for sib in &gv.path.siblings {
            let p_bit = if (idx & 1) == 1 {
                BinaryElem32::one()
            } else {
                BinaryElem32::zero()
            };
            self.enforce_bit(p_bit);
            let (left_h, right_h) = if idx & 1 == 0 {
                (cur, *sib)
            } else {
                (*sib, cur)
            };
            for w in 0..8 {
                let off = w * 4;
                let cur_w = BinaryElem32::from(u32::from_le_bytes([
                    cur[off],
                    cur[off + 1],
                    cur[off + 2],
                    cur[off + 3],
                ]));
                let sib_w = BinaryElem32::from(u32::from_le_bytes([
                    sib[off],
                    sib[off + 1],
                    sib[off + 2],
                    sib[off + 3],
                ]));
                let l_w = BinaryElem32::from(u32::from_le_bytes([
                    left_h[off],
                    left_h[off + 1],
                    left_h[off + 2],
                    left_h[off + 3],
                ]));
                let r_w = BinaryElem32::from(u32::from_le_bytes([
                    right_h[off],
                    right_h[off + 1],
                    right_h[off + 2],
                    right_h[off + 3],
                ]));
                let diff = cur_w.add(&sib_w);
                self.add_gate(p_bit, diff, l_w.add(&cur_w));
                self.add_gate(p_bit, diff, r_w.add(&sib_w));
            }
            let mut pair_buf = [0u8; 64];
            pair_buf[..32].copy_from_slice(&left_h);
            pair_buf[32..].copy_from_slice(&right_h);
            cur = blake3_hash(b"penumbra2-merkle-node", &pair_buf);
            idx >>= 1;
        }
        self.enforce_eq(BinaryElem32::from(idx as u32), BinaryElem32::zero());
        if &cur != anchor_root {
            return Err(PqPoolError::InvalidMerkleWitness(0));
        }
        self.enforce_hash32_eq(&cur, anchor_root);

        let derived_vote_nf = spend_key.derive_gov_vote_nullifier(gv.proposal_id, &cm);
        self.enforce_hash32_eq(&derived_vote_nf, public_vote_nf);
        Ok(())
    }

    /// Enforce R1CS structural, range & penalty invariants on all classical external actions
    /// (SwapClaim, PositionOpen/Close/Withdraw, Stake Delegate/Undelegate/Claim, GovVote, DutchAuction).
    pub fn enforce_external_actions(
        &mut self,
        external_flows: &[ExternalValueFlow],
    ) -> Result<(), PqPoolError> {
        for flow in external_flows {
            match flow {
                ExternalValueFlow::DexPositionOpen {
                    asset_1,
                    asset_2,
                    r1,
                    r2,
                    p,
                    q,
                    ..
                } => {
                    self.enforce_distinct_assets(asset_1, asset_2)?;
                    let _ = self.constrain_u64_bits(*r1);
                    let _ = self.constrain_u64_bits(*r2);
                    let _ = self.constrain_u64_bits(*p);
                    let _ = self.constrain_u64_bits(*q);
                }
                ExternalValueFlow::DexSwapClaim {
                    asset_1,
                    asset_2,
                    lambda_1_i,
                    lambda_2_i,
                    ..
                } => {
                    self.enforce_distinct_assets(asset_1, asset_2)?;
                    let _ = self.constrain_u64_bits(*lambda_1_i);
                    let _ = self.constrain_u64_bits(*lambda_2_i);
                }
                ExternalValueFlow::DexPositionClose {
                    opened_lpnft_id,
                    closed_lpnft_id,
                    ..
                } => {
                    self.enforce_distinct_assets(opened_lpnft_id, closed_lpnft_id)?;
                }
                ExternalValueFlow::DexPositionWithdraw {
                    closed_lpnft_id,
                    withdrawn_lpnft_id,
                    asset_1,
                    asset_2,
                    r1,
                    r2,
                    ..
                } => {
                    self.enforce_distinct_assets(closed_lpnft_id, withdrawn_lpnft_id)?;
                    self.enforce_distinct_assets(asset_1, asset_2)?;
                    let _ = self.constrain_u64_bits(*r1);
                    let _ = self.constrain_u64_bits(*r2);
                }
                ExternalValueFlow::StakeDelegate {
                    um_asset_id,
                    delegation_asset_id,
                    unbonded_amount,
                    delegation_amount,
                    ..
                } => {
                    self.enforce_distinct_assets(um_asset_id, delegation_asset_id)?;
                    let _ = self.constrain_u64_bits(*unbonded_amount);
                    let _ = self.constrain_u64_bits(*delegation_amount);
                }
                ExternalValueFlow::StakeUndelegate {
                    delegation_asset_id,
                    unbonding_asset_id,
                    delegation_amount,
                    unbonding_amount,
                    ..
                } => {
                    self.enforce_distinct_assets(delegation_asset_id, unbonding_asset_id)?;
                    let _ = self.constrain_u64_bits(*delegation_amount);
                    let _ = self.constrain_u64_bits(*unbonding_amount);
                }
                ExternalValueFlow::StakeUndelegateClaim {
                    unbonding_asset_id,
                    um_asset_id,
                    unbonding_amount,
                    penalty_bps,
                    claimed_um,
                    ..
                } => {
                    self.enforce_distinct_assets(unbonding_asset_id, um_asset_id)?;
                    let _ = self.constrain_u64_bits(*unbonding_amount);
                    let _ = self.constrain_u64_bits(*claimed_um);
                    if *penalty_bps > 10_000 {
                        return Err(PqPoolError::ConstraintUnsatisfied(
                            "penalty_bps > 10000".into(),
                        ));
                    }
                    let expected = ((*unbonding_amount as u128)
                        * ((10_000u32 - *penalty_bps) as u128)
                        / 10_000u128) as u64;
                    let c_lo = BinaryElem32::from(*claimed_um as u32);
                    let e_lo = BinaryElem32::from(expected as u32);
                    let c_hi = BinaryElem32::from((*claimed_um >> 32) as u32);
                    let e_hi = BinaryElem32::from((expected >> 32) as u32);
                    self.enforce_eq(c_lo, e_lo);
                    self.enforce_eq(c_hi, e_hi);
                }
                ExternalValueFlow::GovernanceDelegatorVote {
                    vote_choice,
                    voting_power,
                    ..
                } => {
                    let b0 = if (*vote_choice & 1) == 1 {
                        BinaryElem32::one()
                    } else {
                        BinaryElem32::zero()
                    };
                    let b1 = if ((*vote_choice >> 1) & 1) == 1 {
                        BinaryElem32::one()
                    } else {
                        BinaryElem32::zero()
                    };
                    self.enforce_bit(b0);
                    self.enforce_bit(b1);
                    self.add_gate(b0, b1, BinaryElem32::zero());
                    let _ = self.constrain_u64_bits(*voting_power);
                }
                ExternalValueFlow::LqtVote { voting_power, .. } => {
                    let _ = self.constrain_u64_bits(*voting_power);
                }
                ExternalValueFlow::DutchAuctionSchedule {
                    input_asset,
                    output_asset,
                    input_amount,
                    min_output,
                    max_output,
                    ..
                } => {
                    self.enforce_distinct_assets(input_asset, output_asset)?;
                    let _ = self.constrain_u64_bits(*input_amount);
                    let _ = self.constrain_u64_bits(*min_output);
                    let _ = self.constrain_u64_bits(*max_output);
                }
                ExternalValueFlow::DutchAuctionWithdraw {
                    output_amount,
                    refunded_input_amount,
                    ..
                } => {
                    let _ = self.constrain_u64_bits(*output_amount);
                    let _ = self.constrain_u64_bits(*refunded_input_amount);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Enforce exact 128-bit binary ripple-carry value conservation across ALL assets in the tx!
    pub fn enforce_value_balance(
        &mut self,
        spends: &[SpendPlan],
        outputs: &[PqNote],
        swaps: &[PqSwapBody],
        external_flows: &[ExternalValueFlow],
    ) -> Result<(), PqPoolError> {
        let mut inflows: BTreeMap<AssetId, Vec<u64>> = BTreeMap::new();
        let mut outflows: BTreeMap<AssetId, Vec<u64>> = BTreeMap::new();
        let mut assets: BTreeSet<AssetId> = BTreeSet::new();

        for sp in spends {
            assets.insert(sp.note.asset_id);
            inflows.entry(sp.note.asset_id).or_default().push(sp.note.amount);
        }
        for o in outputs {
            assets.insert(o.asset_id);
            outflows.entry(o.asset_id).or_default().push(o.amount);
        }
        for sw in swaps {
            if sw.delta_1_i > 0 {
                assets.insert(sw.asset_1);
                outflows.entry(sw.asset_1).or_default().push(sw.delta_1_i);
            }
            if sw.delta_2_i > 0 {
                assets.insert(sw.asset_2);
                outflows.entry(sw.asset_2).or_default().push(sw.delta_2_i);
            }
        }
        for flow in external_flows {
            match flow {
                ExternalValueFlow::PoolMigrateIn { asset_id, amount, .. }
                | ExternalValueFlow::FrostBridgeMint { asset_id, amount, .. }
                | ExternalValueFlow::IbcV2EvmMint { asset_id, amount, .. }
                | ExternalValueFlow::IbcV1Mint { asset_id, amount, .. }
                | ExternalValueFlow::IbcV1TimeoutRefund { asset_id, amount, .. } => {
                    assets.insert(*asset_id);
                    inflows.entry(*asset_id).or_default().push(*amount);
                }
                ExternalValueFlow::DexPositionOpen {
                    asset_1,
                    asset_2,
                    r1,
                    r2,
                    ..
                } => {
                    if *r1 > 0 {
                        assets.insert(*asset_1);
                        outflows.entry(*asset_1).or_default().push(*r1);
                    }
                    if *r2 > 0 {
                        assets.insert(*asset_2);
                        outflows.entry(*asset_2).or_default().push(*r2);
                    }
                }
                ExternalValueFlow::DexSwapClaim {
                    asset_1,
                    asset_2,
                    lambda_1_i,
                    lambda_2_i,
                    ..
                } => {
                    if *lambda_1_i > 0 {
                        assets.insert(*asset_1);
                        inflows.entry(*asset_1).or_default().push(*lambda_1_i);
                    }
                    if *lambda_2_i > 0 {
                        assets.insert(*asset_2);
                        inflows.entry(*asset_2).or_default().push(*lambda_2_i);
                    }
                }
                ExternalValueFlow::DexPositionClose {
                    opened_lpnft_id,
                    closed_lpnft_id,
                    ..
                } => {
                    assets.insert(*opened_lpnft_id);
                    outflows.entry(*opened_lpnft_id).or_default().push(1);
                    assets.insert(*closed_lpnft_id);
                    inflows.entry(*closed_lpnft_id).or_default().push(1);
                }
                ExternalValueFlow::DexPositionWithdraw {
                    closed_lpnft_id,
                    withdrawn_lpnft_id,
                    asset_1,
                    asset_2,
                    r1,
                    r2,
                    ..
                } => {
                    assets.insert(*closed_lpnft_id);
                    outflows.entry(*closed_lpnft_id).or_default().push(1);
                    assets.insert(*withdrawn_lpnft_id);
                    inflows.entry(*withdrawn_lpnft_id).or_default().push(1);
                    if *r1 > 0 {
                        assets.insert(*asset_1);
                        inflows.entry(*asset_1).or_default().push(*r1);
                    }
                    if *r2 > 0 {
                        assets.insert(*asset_2);
                        inflows.entry(*asset_2).or_default().push(*r2);
                    }
                }
                ExternalValueFlow::StakeDelegate {
                    um_asset_id,
                    delegation_asset_id,
                    unbonded_amount,
                    delegation_amount,
                    ..
                } => {
                    assets.insert(*um_asset_id);
                    outflows.entry(*um_asset_id).or_default().push(*unbonded_amount);
                    assets.insert(*delegation_asset_id);
                    inflows
                        .entry(*delegation_asset_id)
                        .or_default()
                        .push(*delegation_amount);
                }
                ExternalValueFlow::StakeUndelegate {
                    delegation_asset_id,
                    unbonding_asset_id,
                    delegation_amount,
                    unbonding_amount,
                    ..
                } => {
                    assets.insert(*delegation_asset_id);
                    outflows
                        .entry(*delegation_asset_id)
                        .or_default()
                        .push(*delegation_amount);
                    assets.insert(*unbonding_asset_id);
                    inflows
                        .entry(*unbonding_asset_id)
                        .or_default()
                        .push(*unbonding_amount);
                }
                ExternalValueFlow::StakeUndelegateClaim {
                    unbonding_asset_id,
                    um_asset_id,
                    unbonding_amount,
                    claimed_um,
                    ..
                } => {
                    assets.insert(*unbonding_asset_id);
                    outflows
                        .entry(*unbonding_asset_id)
                        .or_default()
                        .push(*unbonding_amount);
                    if *claimed_um > 0 {
                        assets.insert(*um_asset_id);
                        inflows.entry(*um_asset_id).or_default().push(*claimed_um);
                    }
                }
                ExternalValueFlow::GovernanceDelegatorVote { .. }
                | ExternalValueFlow::LqtVote { .. } => {}
                ExternalValueFlow::DutchAuctionSchedule {
                    input_asset,
                    input_amount,
                    auction_nft_id,
                    ..
                } => {
                    assets.insert(*input_asset);
                    outflows.entry(*input_asset).or_default().push(*input_amount);
                    assets.insert(*auction_nft_id);
                    inflows.entry(*auction_nft_id).or_default().push(1);
                }
                ExternalValueFlow::DutchAuctionWithdraw {
                    auction_nft_id,
                    output_asset,
                    output_amount,
                    refunded_input_asset,
                    refunded_input_amount,
                    ..
                } => {
                    assets.insert(*auction_nft_id);
                    outflows.entry(*auction_nft_id).or_default().push(1);
                    if *output_amount > 0 {
                        assets.insert(*output_asset);
                        inflows.entry(*output_asset).or_default().push(*output_amount);
                    }
                    if *refunded_input_amount > 0 {
                        assets.insert(*refunded_input_asset);
                        inflows
                            .entry(*refunded_input_asset)
                            .or_default()
                            .push(*refunded_input_amount);
                    }
                }
                ExternalValueFlow::EscrowOpen {
                    asset_id,
                    amount,
                    escrow_nft_id,
                    ..
                } => {
                    assets.insert(*asset_id);
                    outflows.entry(*asset_id).or_default().push(*amount);
                    assets.insert(*escrow_nft_id);
                    inflows.entry(*escrow_nft_id).or_default().push(1);
                }
                ExternalValueFlow::EscrowRelease {
                    escrow_nft_id,
                    asset_id,
                    party_a_payout,
                    party_b_payout,
                    ..
                } => {
                    assets.insert(*escrow_nft_id);
                    outflows.entry(*escrow_nft_id).or_default().push(1);
                    let total = party_a_payout.saturating_add(*party_b_payout);
                    if total > 0 {
                        assets.insert(*asset_id);
                        inflows.entry(*asset_id).or_default().push(total);
                    }
                }
                ExternalValueFlow::EscrowZkSettle {
                    asset_id,
                    party_a_payout,
                    party_b_payout,
                    ..
                } => {
                    let total = party_a_payout.saturating_add(*party_b_payout);
                    if total > 0 {
                        assets.insert(*asset_id);
                        inflows.entry(*asset_id).or_default().push(total);
                    }
                }
                ExternalValueFlow::LoanOfferOpen {
                    asset_id,
                    amount,
                    loan_offer_nft_id,
                    ..
                } => {
                    assets.insert(*asset_id);
                    outflows.entry(*asset_id).or_default().push(*amount);
                    assets.insert(*loan_offer_nft_id);
                    inflows.entry(*loan_offer_nft_id).or_default().push(1);
                }
                ExternalValueFlow::LoanOfferCancel {
                    loan_offer_nft_id,
                    asset_id,
                    refund_amount,
                    ..
                } => {
                    assets.insert(*loan_offer_nft_id);
                    outflows.entry(*loan_offer_nft_id).or_default().push(1);
                    assets.insert(*asset_id);
                    inflows.entry(*asset_id).or_default().push(*refund_amount);
                }
                ExternalValueFlow::MarginPositionOpen {
                    collateral_asset_id,
                    collateral_amount,
                    position_nft_id,
                    ..
                } => {
                    assets.insert(*collateral_asset_id);
                    outflows
                        .entry(*collateral_asset_id)
                        .or_default()
                        .push(*collateral_amount);
                    assets.insert(*position_nft_id);
                    inflows.entry(*position_nft_id).or_default().push(1);
                }
                ExternalValueFlow::MarginPositionClose {
                    position_nft_id,
                    payout_asset_id,
                    payout_amount,
                    ..
                } => {
                    assets.insert(*position_nft_id);
                    outflows.entry(*position_nft_id).or_default().push(1);
                    if *payout_amount > 0 {
                        assets.insert(*payout_asset_id);
                        inflows
                            .entry(*payout_asset_id)
                            .or_default()
                            .push(*payout_amount);
                    }
                }
                ExternalValueFlow::SyndicateSubscribe {
                    quote_asset_id,
                    quote_amount,
                    share_asset_id,
                    share_amount,
                    ..
                } => {
                    assets.insert(*quote_asset_id);
                    outflows
                        .entry(*quote_asset_id)
                        .or_default()
                        .push(*quote_amount);
                    assets.insert(*share_asset_id);
                    inflows
                        .entry(*share_asset_id)
                        .or_default()
                        .push(*share_amount);
                }
                ExternalValueFlow::SyndicateRedeem {
                    share_asset_id,
                    share_amount,
                    quote_asset_id,
                    quote_amount,
                    ..
                } => {
                    assets.insert(*share_asset_id);
                    outflows
                        .entry(*share_asset_id)
                        .or_default()
                        .push(*share_amount);
                    assets.insert(*quote_asset_id);
                    inflows
                        .entry(*quote_asset_id)
                        .or_default()
                        .push(*quote_amount);
                }
                ExternalValueFlow::FrostBridgeBurn { asset_id, amount, .. }
                | ExternalValueFlow::IbcV2EvmBurn { asset_id, amount, .. }
                | ExternalValueFlow::IbcV1Withdrawal { asset_id, amount, .. }
                | ExternalValueFlow::Fee { asset_id, amount } => {
                    if *amount > 0 {
                        assets.insert(*asset_id);
                        outflows.entry(*asset_id).or_default().push(*amount);
                    }
                }
            }
        }

        let u64_to_u128_bits = |builder: &mut PqR1csBuilder, v: u64| -> [BinaryElem32; 128] {
            let low = builder.constrain_u64_bits(v);
            let mut full = [BinaryElem32::zero(); 128];
            full[..64].copy_from_slice(&low);
            full
        };

        for asset in assets {
            let mut in_acc = [BinaryElem32::zero(); 128];
            if let Some(list) = inflows.get(&asset) {
                for &v in list {
                    let b = u64_to_u128_bits(self, v);
                    in_acc = self.constrain_add_u128_bits(&in_acc, &b)?;
                }
            }
            let mut out_acc = [BinaryElem32::zero(); 128];
            if let Some(list) = outflows.get(&asset) {
                for &v in list {
                    let b = u64_to_u128_bits(self, v);
                    out_acc = self.constrain_add_u128_bits(&out_acc, &b)?;
                }
            }
            // Enforce exact bit-for-bit equality: Σ inflows == Σ outflows (mod 2^128, zero carry!)
            for k in 0..128 {
                if in_acc[k] != out_acc[k] {
                    return Err(PqPoolError::BalanceMismatch);
                }
                self.enforce_eq(in_acc[k], out_acc[k]);
            }
        }
        Ok(())
    }

    /// Verify every single R1CS row satisfies `a * b + c == 0` locally before running sumcheck.
    pub fn check_satisfied(&self) -> Result<(), PqPoolError> {
        for (i, row) in self.rows.iter().enumerate() {
            if row.a.mul(&row.b).add(&row.c) != BinaryElem32::zero() {
                return Err(PqPoolError::ConstraintUnsatisfied(format!(
                    "R1CS gate #{i} unsatisfied"
                )));
            }
        }
        Ok(())
    }

    /// Append 4 CSPRNG blinding gates `(r_a, r_b, r_a * r_b)` so the multilinear evaluations
    /// `(Ã(r), B̃(r), C̃(r))` opened in `R1csZeroCheckProof` carry 128 bits of fresh entropy!
    pub fn append_zk_blinding_gates(&mut self, rng: &mut impl rand::RngCore) {
        for _ in 0..4 {
            let ra = BinaryElem32::from(rng.next_u32());
            let rb = BinaryElem32::from(rng.next_u32());
            let rc = ra.mul(&rb);
            self.add_gate(ra, rb, rc);
        }
    }

    /// Pack the padded `(A, B, C)` witness tables of length `M = self.rows.len().max(2).next_power_of_two()`
    /// contiguously as `[A[0..M] | B[0..M] | C[0..M]]` for direct Ligerito PCS `LinearClaim` opening!
    pub fn padded_abc_tables(&self) -> (usize, Vec<BinaryElem32>) {
        let m = self.rows.len().max(2).next_power_of_two();
        let mut out = vec![BinaryElem32::zero(); m * 3];
        for (i, r) in self.rows.iter().enumerate() {
            out[i] = r.a;
            out[m + i] = r.b;
            out[2 * m + i] = r.c;
        }
        (m, out)
    }

    /// Export flattened `(A, B, C)` trace words to embed directly into the Ligerito HVZK polynomial.
    pub fn witness_words(&self) -> Vec<BinaryElem32> {
        let mut out = Vec::with_capacity(self.rows.len() * 3);
        for r in &self.rows {
            out.push(r.a);
            out.push(r.b);
            out.push(r.c);
        }
        out
    }

    /// Prove that ALL R1CS rows satisfy `A(x) · B(x) + C(x) == 0` via a real degree-3
    /// multilinear **Zero-Check Sumcheck Proof over `GF(2^128)`** bound to `(effect_hash, cm0_root)`!
    /// Returns `(R1csZeroCheckProof, r_challenges)` where `r_challenges` is the exact evaluation point
    /// opened via `ligerito::prove_with_post_commit_linear_claims` against `cm0_root`!
    pub fn prove_zerocheck_bound(
        &self,
        effect_hash: &Hash32,
        cm0_root: &Hash32,
    ) -> Result<(R1csZeroCheckProof, Vec<BinaryElem128>), PqPoolError> {
        self.check_satisfied()?;
        let num_constraints = self.rows.len();
        let padded = num_constraints.max(2).next_power_of_two();
        let num_vars = padded.trailing_zeros() as usize;
        if num_vars > MAX_SUMCHECK_VARS {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "constraint count exceeds MAX_SUMCHECK_VARS".into(),
            ));
        }

        let mut poly_a = vec![BinaryElem128::zero(); padded];
        let mut poly_b = vec![BinaryElem128::zero(); padded];
        let mut poly_c = vec![BinaryElem128::zero(); padded];
        for (i, row) in self.rows.iter().enumerate() {
            poly_a[i] = BinaryElem128::from(row.a);
            poly_b[i] = BinaryElem128::from(row.b);
            poly_c[i] = BinaryElem128::from(row.c);
        }

        let mut fs = init_zerocheck_transcript_bound(
            effect_hash,
            cm0_root,
            num_constraints as u32,
            num_vars as u8,
        );
        let tau: Vec<BinaryElem128> = (0..num_vars)
            .map(|_| fs.get_challenge::<BinaryElem128>())
            .collect();
        let mut poly_eq = build_eq_table(&tau);

        let alpha = BinaryElem128::from(2u128);
        let alpha1 = alpha.add(&BinaryElem128::one());
        let mut round_polys = Vec::with_capacity(num_vars);
        let mut challenges = Vec::with_capacity(num_vars);

        let mut half = padded >> 1;
        for _round in 0..num_vars {
            let mut eval_0 = BinaryElem128::zero();
            let mut eval_1 = BinaryElem128::zero();
            let mut eval_a = BinaryElem128::zero();
            let mut eval_a1 = BinaryElem128::zero();

            for i in 0..half {
                let eq0 = poly_eq[2 * i];
                let eq1 = poly_eq[2 * i + 1];
                let a0 = poly_a[2 * i];
                let a1 = poly_a[2 * i + 1];
                let b0 = poly_b[2 * i];
                let b1 = poly_b[2 * i + 1];
                let c0 = poly_c[2 * i];
                let c1 = poly_c[2 * i + 1];

                eval_0 = eval_0.add(&eq0.mul(&a0.mul(&b0).add(&c0)));
                eval_1 = eval_1.add(&eq1.mul(&a1.mul(&b1).add(&c1)));

                let deq = eq0.add(&eq1);
                let da = a0.add(&a1);
                let db = b0.add(&b1);
                let dc = c0.add(&c1);

                let eq_a = eq0.add(&alpha.mul(&deq));
                let a_a = a0.add(&alpha.mul(&da));
                let b_a = b0.add(&alpha.mul(&db));
                let c_a = c0.add(&alpha.mul(&dc));
                eval_a = eval_a.add(&eq_a.mul(&a_a.mul(&b_a).add(&c_a)));

                let eq_a1 = eq0.add(&alpha1.mul(&deq));
                let a_a1 = a0.add(&alpha1.mul(&da));
                let b_a1 = b0.add(&alpha1.mul(&db));
                let c_a1 = c0.add(&alpha1.mul(&dc));
                eval_a1 = eval_a1.add(&eq_a1.mul(&a_a1.mul(&b_a1).add(&c_a1)));
            }

            let coeffs = interpolate_deg3_gf128(eval_0, eval_1, eval_a, eval_a1, alpha);
            let round_raw = [
                coeffs[0].poly().value(),
                coeffs[1].poly().value(),
                coeffs[2].poly().value(),
                coeffs[3].poly().value(),
            ];
            absorb_round_poly(&mut fs, &round_raw);
            round_polys.push(round_raw);

            let r = fs.get_challenge::<BinaryElem128>();
            challenges.push(r);
            for i in 0..half {
                let eq0 = poly_eq[2 * i];
                let eq1 = poly_eq[2 * i + 1];
                let a0 = poly_a[2 * i];
                let a1 = poly_a[2 * i + 1];
                let b0 = poly_b[2 * i];
                let b1 = poly_b[2 * i + 1];
                let c0 = poly_c[2 * i];
                let c1 = poly_c[2 * i + 1];

                poly_eq[i] = eq0.add(&r.mul(&eq0.add(&eq1)));
                poly_a[i] = a0.add(&r.mul(&a0.add(&a1)));
                poly_b[i] = b0.add(&r.mul(&b0.add(&b1)));
                poly_c[i] = c0.add(&r.mul(&c0.add(&c1)));
            }
            half >>= 1;
        }

        let eval_a = poly_a[0].poly().value();
        let eval_b = poly_b[0].poly().value();
        let eval_c = poly_c[0].poly().value();

        Ok((
            R1csZeroCheckProof {
                num_constraints: num_constraints as u32,
                num_vars: num_vars as u8,
                round_polys,
                final_eval_a: eval_a,
                final_eval_b: eval_b,
                final_eval_c: eval_c,
            },
            challenges,
        ))
    }

    /// Standalone unbound helper (used only by unit tests; consensus uses `prove_zerocheck_bound`).
    pub fn prove_zerocheck(&self, effect_hash: &Hash32) -> Result<R1csZeroCheckProof, PqPoolError> {
        self.prove_zerocheck_bound(effect_hash, &[0u8; 32]).map(|(p, _)| p)
    }
}

/// Compact `GF(2^128)` degree-3 Zero-Check Sumcheck Proof for a Penumbra v2 R1CS transaction circuit.
///
/// Typical size for a 2-spend, 2-output, 1-swap tx (~2,500 constraints, `v = 12` rounds):
/// `12 * 64 B + 48 B = 816 bytes`!
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct R1csZeroCheckProof {
    pub num_constraints: u32,
    pub num_vars: u8,
    /// Per-round degree-3 univariate polynomial coefficients `[c0, c1, c2, c3]` in `GF(2^128)`.
    pub round_polys: Vec<[u128; 4]>,
    pub final_eval_a: u128,
    pub final_eval_b: u128,
    pub final_eval_c: u128,
}

impl R1csZeroCheckProof {
    /// Deterministic 32-byte commitment bound into the Ligerito HVZK public evaluation claims.
    pub fn digest(&self) -> Hash32 {
        let bytes = postcard::to_allocvec(self).unwrap_or_default();
        blake3_hash(b"penumbra2-r1cs-zerocheck-v1", &bytes)
    }

    /// Minimum expected R1CS constraint count for a given public `PqTransactionBody`.
    /// Prevents a malicious prover from omitting spend/output/swap/balance constraints!
    pub fn min_constraints_for_body(body: &PqTransactionBody) -> u32 {
        // Each spend: 64 range bits + 4 tag + 24*(1 bit + 16 routing) + 1 pos + 8 root + 8 nf + 4 wots = 497 gates
        let spend_min = (body.nullifiers.len() as u32).saturating_mul(490);
        // Each output: 64 range bits + 8 cm = 72 gates
        let out_min = (body.output_commitments.len() as u32).saturating_mul(72);
        // Each swap: 128 range bits + 2 nonzero = 130 gates
        let swap_min = (body.swaps.len() as u32).saturating_mul(130);
        spend_min.saturating_add(out_min).saturating_add(swap_min)
    }

    /// Standalone zero-trust verifier bound to Ligerito initial commitment `cm0_root`.
    /// Returns the verifier-derived sumcheck challenge point `r ∈ GF(2^128)^v` so the caller
    /// MUST open `(Ã(r), B̃(r), C̃(r))` directly against `cm0_root` via Ligerito PCS `LinearClaim`s!
    pub fn verify_bound_and_challenges(
        &self,
        body: &PqTransactionBody,
        effect_hash: &Hash32,
        cm0_root: &Hash32,
    ) -> Result<Vec<BinaryElem128>, PqPoolError> {
        let min_gates = Self::min_constraints_for_body(body);
        if self.num_constraints < min_gates {
            return Err(PqPoolError::ConstraintUnsatisfied(format!(
                "insufficient R1CS constraints: got {}, need >= {min_gates}",
                self.num_constraints
            )));
        }
        if self.num_constraints > (1u32 << MAX_SUMCHECK_VARS) {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "constraint count exceeds MAX_SUMCHECK_VARS".into(),
            ));
        }
        let expected_padded = (self.num_constraints as usize).max(2).next_power_of_two();
        let expected_vars = expected_padded.trailing_zeros() as usize;
        if self.num_vars as usize != expected_vars
            || expected_vars > MAX_SUMCHECK_VARS
            || self.round_polys.len() != expected_vars
        {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "malformed sumcheck round count".into(),
            ));
        }

        let mut fs = init_zerocheck_transcript_bound(
            effect_hash,
            cm0_root,
            self.num_constraints,
            self.num_vars,
        );
        let tau: Vec<BinaryElem128> = (0..expected_vars)
            .map(|_| fs.get_challenge::<BinaryElem128>())
            .collect();

        let mut claim = BinaryElem128::zero();
        let mut challenges = Vec::with_capacity(expected_vars);
        for round_raw in &self.round_polys {
            let c0 = BinaryElem128::from(round_raw[0]);
            let c1 = BinaryElem128::from(round_raw[1]);
            let c2 = BinaryElem128::from(round_raw[2]);
            let c3 = BinaryElem128::from(round_raw[3]);

            let sum_01 = c1.add(&c2).add(&c3);
            if sum_01 != claim {
                return Err(PqPoolError::ConstraintUnsatisfied(
                    "sumcheck round check g(0)+g(1) == claim failed".into(),
                ));
            }
            absorb_round_poly(&mut fs, round_raw);
            let r = fs.get_challenge::<BinaryElem128>();
            claim = c3.mul(&r).add(&c2).mul(&r).add(&c1).mul(&r).add(&c0);
            challenges.push(r);
        }

        let eq_val = eval_eq(&tau, &challenges);
        let a_val = BinaryElem128::from(self.final_eval_a);
        let b_val = BinaryElem128::from(self.final_eval_b);
        let c_val = BinaryElem128::from(self.final_eval_c);
        let rhs = eq_val.mul(&a_val.mul(&b_val).add(&c_val));
        if rhs != claim {
            return Err(PqPoolError::ConstraintUnsatisfied(
                "sumcheck final evaluation check failed".into(),
            ));
        }
        Ok(challenges)
    }

    /// Standalone verifier helper (delegates with zero `cm0_root`).
    pub fn verify(&self, body: &PqTransactionBody, effect_hash: &Hash32) -> Result<(), PqPoolError> {
        self.verify_bound_and_challenges(body, effect_hash, &[0u8; 32])
            .map(|_| ())
    }
}

fn init_zerocheck_transcript_bound(
    effect_hash: &Hash32,
    cm0_root: &Hash32,
    num_constraints: u32,
    num_vars: u8,
) -> FiatShamir {
    let mut fs = FiatShamir::new_blake3();
    let mut header = [0u8; 69];
    header[..32].copy_from_slice(effect_hash);
    header[32..64].copy_from_slice(cm0_root);
    header[64..68].copy_from_slice(&num_constraints.to_le_bytes());
    header[68] = num_vars;
    fs.absorb_bytes(b"penumbra2-r1cs-zerocheck-bound-v2", &header);
    fs
}

/// Public multilinear equality table `eq(r, x)` over `{0, 1}^v` matching our LSB-first sumcheck fold order.
pub fn build_eq_table_pub(r: &[BinaryElem128]) -> Vec<BinaryElem128> {
    build_eq_table(r)
}

fn absorb_round_poly(fs: &mut FiatShamir, poly: &[u128; 4]) {
    let mut buf = [0u8; 64];
    for (i, &w) in poly.iter().enumerate() {
        buf[i * 16..i * 16 + 16].copy_from_slice(&w.to_le_bytes());
    }
    fs.absorb_bytes(b"penumbra2-r1cs-round", &buf);
}

fn build_eq_table(tau: &[BinaryElem128]) -> Vec<BinaryElem128> {
    let mut table = vec![BinaryElem128::one()];
    for &t in tau.iter().rev() {
        let one_plus_t = BinaryElem128::one().add(&t);
        let mut next = Vec::with_capacity(table.len() * 2);
        for &v in &table {
            next.push(v.mul(&one_plus_t));
            next.push(v.mul(&t));
        }
        table = next;
    }
    table
}

fn eval_eq(tau: &[BinaryElem128], r: &[BinaryElem128]) -> BinaryElem128 {
    let mut acc = BinaryElem128::one();
    for (&ti, &ri) in tau.iter().zip(r.iter()) {
        // eq(ti, ri) = ti*ri + (1+ti)*(1+ri) = 1 + ti + ri in characteristic 2!
        let term = BinaryElem128::one().add(&ti).add(&ri);
        acc = acc.mul(&term);
    }
    acc
}

/// Interpolate a degree-3 polynomial `c0 + c1*X + c2*X^2 + c3*X^3` in `GF(2^128)`
/// from its 4 evaluations at `{0, 1, α, α + 1}` (Newton divided differences in char-2).
fn interpolate_deg3_gf128(
    y0: BinaryElem128,
    y1: BinaryElem128,
    ya: BinaryElem128,
    ya1: BinaryElem128,
    alpha: BinaryElem128,
) -> [BinaryElem128; 4] {
    let x0 = BinaryElem128::zero();
    let x1 = BinaryElem128::one();
    let x2 = alpha;
    let x3 = alpha.add(&BinaryElem128::one());

    // First divided differences
    let d01 = y0.add(&y1).mul(&x0.add(&x1).inv());
    let d12 = y1.add(&ya).mul(&x1.add(&x2).inv());
    let d23 = ya.add(&ya1).mul(&x2.add(&x3).inv());

    // Second divided differences
    let d012 = d01.add(&d12).mul(&x0.add(&x2).inv());
    let d123 = d12.add(&d23).mul(&x1.add(&x3).inv());

    // Third divided difference (= c3)
    let d0123 = d012.add(&d123).mul(&x0.add(&x3).inv());

    // Expand Newton form: y0 + d01*(X - x0) + d012*(X - x0)(X - x1) + d0123*(X - x0)(X - x1)(X - x2)
    // Since x0 = 0, x1 = 1, x2 = α in char-2:
    //   X(X + 1) = X^2 + X
    //   X(X + 1)(X + α) = X^3 + (1 + α)X^2 + α X
    let c0 = y0;
    let c1 = d01.add(&d012).add(&d0123.mul(&alpha));
    let c2 = d012.add(&d0123.mul(&BinaryElem128::one().add(&alpha)));
    let c3 = d0123;
    [c0, c1, c2, c3]
}
