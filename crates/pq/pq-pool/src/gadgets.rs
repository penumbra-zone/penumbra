//! Circuit gadgets over [`crate::r1cs::Cs`]. Every gadget mirrors a native function exactly;
//! tests check output equality, satisfaction, and that no witness variable is left free.

use ligerito_binary_fields::{BinaryElem128 as F, BinaryFieldElement};

use crate::r1cs::{Cs, Lc, Var, ONE};
use crate::vision::{self, fe, B_FWD_COEFFS, M, NUM_ROUNDS, RATE, ROUND_CONSTANTS};

/// `y = x⁻¹` (or 0 when x = 0). 3 constraints:
/// `x·y = p`, `x·(p + 1) = 0`, `y·(p + 1) = 0`.
/// x ≠ 0 forces p = 1 and so y = x⁻¹; x = 0 forces p = 0 and so y = 0.
pub fn inv_or_zero(cs: &mut Cs, x: &Lc) -> Var {
    let vx = cs.eval(x);
    let y = cs.witness(|| vision::inv_or_zero(vx));
    let p = cs.mul(x, &Lc::var(y));
    let p1 = Lc::var(p).add_term(ONE, F::one());
    cs.enforce(x.clone(), p1.clone(), Lc::zero());
    cs.enforce(Lc::var(y), p1, Lc::zero());
    y
}

/// `B_fwd(v) = c0 + c1·v + c2·v² + c3·v⁴` as a linear combination (2 constraints).
pub fn b_fwd(cs: &mut Cs, v: Var) -> Lc {
    let v2 = cs.square(&Lc::var(v));
    let v4 = cs.square(&Lc::var(v2));
    Lc::constant(fe(B_FWD_COEFFS[0]))
        .add_term(v, fe(B_FWD_COEFFS[1]))
        .add_term(v2, fe(B_FWD_COEFFS[2]))
        .add_term(v4, fe(B_FWD_COEFFS[3]))
}

/// `out = B_inv(v)`, checked as `B_fwd(out) = v` (B_fwd is a bijection). 3 constraints.
pub fn b_inv(cs: &mut Cs, v: Var) -> Lc {
    let vv = cs.eval(&Lc::var(v));
    let out = cs.witness(|| vision::b_inv(vv));
    let fwd = b_fwd(cs, out);
    cs.enforce_eq(fwd, Lc::var(v));
    Lc::var(out)
}

fn mds(s: &[Lc; M]) -> [Lc; M] {
    let x = fe(2);
    let sum = s[0].clone().add(&s[1]).add(&s[2]).add(&s[3]);
    let row = |i: usize, j: usize| s[i].clone().add(&sum).add(&s[i].clone().add(&s[j]).scale(x));
    [row(0, 1), row(1, 2), row(2, 3), row(3, 0)]
}

fn add_rc(s: &mut [Lc; M], k: usize) {
    for i in 0..M {
        s[i] = s[i].clone().add(&Lc::constant(fe(ROUND_CONSTANTS[k][i])));
    }
}

/// The Vision-4 permutation over linear combinations.
pub fn permutation(cs: &mut Cs, state: [Lc; M]) -> [Lc; M] {
    let mut s = state;
    add_rc(&mut s, 0);
    for r in 0..NUM_ROUNDS {
        let mut t: [Lc; M] = Default::default();
        for i in 0..M {
            let y = inv_or_zero(cs, &s[i]);
            t[i] = b_inv(cs, y);
        }
        s = mds(&t);
        add_rc(&mut s, 1 + 2 * r);
        for i in 0..M {
            let y = inv_or_zero(cs, &s[i]);
            t[i] = b_fwd(cs, y);
        }
        s = mds(&t);
        add_rc(&mut s, 2 + 2 * r);
    }
    s
}

pub type DigestLc = [Lc; 2];

/// 2-to-1 MMO compression (mirrors [`vision::compress`]).
pub fn compress(cs: &mut Cs, l: &DigestLc, r: &DigestLc) -> DigestLc {
    let s = permutation(cs, [l[0].clone(), l[1].clone(), r[0].clone(), r[1].clone()]);
    [s[0].clone().add(&l[0]), s[1].clone().add(&l[1])]
}

/// Domain-separated fixed-length hash (mirrors [`vision::hash_elems`]).
pub fn hash_elems(cs: &mut Cs, domain: u128, elems: &[Lc]) -> DigestLc {
    let mut s: [Lc; M] = [Lc::zero(), Lc::zero(), Lc::constant(fe(domain)), Lc::constant(fe(elems.len() as u128))];
    if elems.is_empty() {
        s = permutation(cs, s);
    }
    for chunk in elems.chunks(RATE) {
        s[0] = s[0].clone().add(&chunk[0]);
        if let Some(e) = chunk.get(1) {
            s[1] = s[1].clone().add(e);
        }
        s = permutation(cs, s);
    }
    [s[0].clone(), s[1].clone()]
}

// ---------------------------------------------------------------- integers as bits

/// `x^i` as a field element: packing bits `b_i` as `Σ b_i·x^i` gives the integer's bit pattern.
#[inline]
pub fn bit_weight(i: usize) -> F {
    fe(1u128 << i)
}

/// Allocate `n` boolean witness bits of `value` (prover) and return them with their packing
/// `Σ b_i·x^i` (equal to `fe(value)`). `n` booleanity constraints: the packed value is a range
/// proof `value < 2^n`.
pub fn alloc_bits(cs: &mut Cs, value: u128, n: usize) -> (Vec<Lc>, Lc) {
    let mut bits = Vec::with_capacity(n);
    let mut packed = Lc::zero();
    for i in 0..n {
        let b = cs.witness(|| if (value >> i) & 1 == 1 { F::one() } else { F::zero() });
        cs.enforce_bit(b);
        packed = packed.add_term(b, bit_weight(i));
        bits.push(Lc::var(b));
    }
    (bits, packed)
}

/// Constant bits of a public integer.
pub fn const_bits(value: u128, n: usize) -> Vec<Lc> {
    (0..n).map(|i| Lc::constant(if (value >> i) & 1 == 1 { F::one() } else { F::zero() })).collect()
}

/// Integer addition of boolean bit vectors (little-endian, equal length `n`); returns `n + 1`
/// bits (the last is the carry out). Ripple carry, 2 constraints per bit:
/// `t = a·b`, `u = c·(a + b)`, `c' = t + u`, `s = a + b + c`. Carries stay boolean because
/// `t` and `u` are never both 1.
pub fn add_bits(cs: &mut Cs, a: &[Lc], b: &[Lc]) -> Vec<Lc> {
    assert_eq!(a.len(), b.len());
    let mut carry = Lc::zero();
    let mut out = Vec::with_capacity(a.len() + 1);
    for i in 0..a.len() {
        let axb = a[i].clone().add(&b[i]);
        out.push(axb.clone().add(&carry));
        let t = cs.mul(&a[i], &b[i]);
        let u = cs.mul(&carry, &axb);
        carry = Lc::var(t).add_term(u, F::one());
    }
    out.push(carry);
    out
}

/// `s·x` for a boolean selector `s` (1 constraint).
pub fn select(cs: &mut Cs, s: &Lc, x: &Lc) -> Lc {
    Lc::var(cs.mul(s, x))
}

/// Zero-extend a bit vector to `n` bits.
pub fn extend(bits: &[Lc], n: usize) -> Vec<Lc> {
    let mut v = bits.to_vec();
    v.resize(n, Lc::zero());
    v
}

/// Enforce that a slice of boolean variables (`cs.enforce_bit` already applied to each)
/// is strictly **one-hot** (exact Hamming weight 1).
///
/// Over $\mathbb{F}_{2^{128}}$ (characteristic 2, where `+` is XOR), enforcing `Σ b_i = 1` alone
/// only enforces **odd parity** (e.g. `[1, 1, 1]` sums to `1`!), permitting silent multi-slot
/// inflation for `k >= 3`. For `k >= 3`, we enforce running prefix disjointness
/// `prefix_{i-1} · b_i = 0` before adding `b_i` into `prefix_i`, then enforce `prefix_{k-1} = 1`.
/// Zero extra witness variables; `k` constraints total.
pub fn enforce_one_hot(cs: &mut Cs, bits: &[Var]) {
    if bits.is_empty() {
        cs.enforce_eq(Lc::zero(), Lc::constant(F::one()));
        return;
    }
    if bits.len() <= 2 {
        let sum = bits
            .iter()
            .fold(Lc::zero(), |acc, &v| acc.add_term(v, F::one()));
        cs.enforce_eq(sum, Lc::constant(F::one()));
        return;
    }
    let mut prefix = Lc::var(bits[0]);
    for &b in &bits[1..] {
        cs.enforce(prefix.clone(), Lc::var(b), Lc::zero());
        prefix = prefix.add_term(b, F::one());
    }
    cs.enforce_eq(prefix, Lc::constant(F::one()));
}

/// Enforce `lhs = rhs` bitwise (linear, 1 constraint per bit).
pub fn enforce_bits_eq(cs: &mut Cs, lhs: &[Lc], rhs: &[Lc]) {
    assert_eq!(lhs.len(), rhs.len());
    for (l, r) in lhs.iter().zip(rhs) {
        cs.enforce_eq(l.clone(), r.clone());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Flip each witness variable of a satisfied system in turn; some constraint must break.
    /// Returns the variables that can be changed without violating any constraint.
    pub fn free_witness_vars(cs: &Cs) -> Vec<Var> {
        let z = cs.values.clone().expect("prover mode");
        assert!(cs.first_unsatisfied(&z).is_none(), "honest witness must satisfy the system");
        let mut free = Vec::new();
        for &v in cs.witness_vars() {
            let mut z2 = z.clone();
            z2[v.0] = z2[v.0].add(&fe(0x9e3779b97f4a7c15f39cc0605cedc835));
            if cs.first_unsatisfied(&z2).is_none() {
                free.push(v);
            }
        }
        free
    }

    fn inputs(cs: &mut Cs, vals: &[u128]) -> Vec<Lc> {
        vals.iter().map(|&v| Lc::var(cs.witness(|| fe(v)))).collect()
    }

    #[test]
    fn permutation_gadget_matches_native_and_is_tight() {
        for input in [[0u128; 4], [0xdeadbeef, 0, 0xdeadbeef, 0], [1, 2, 3, 4]] {
            let mut cs = Cs::new_prover();
            let x = inputs(&mut cs, &input);
            let out = permutation(&mut cs, [x[0].clone(), x[1].clone(), x[2].clone(), x[3].clone()]);
            let mut native = input.map(fe);
            vision::permutation(&mut native);
            for i in 0..M {
                assert_eq!(cs.eval(&out[i]), native[i]);
            }
            assert!(cs.is_satisfied());
            // no variable, not even an input, can change alone without breaking a constraint
            let free = free_witness_vars(&cs);
            assert!(free.is_empty(), "unconstrained witness variables: {free:?}");
            eprintln!(
                "vision-4 permutation: {} constraints, {} witness variables",
                cs.constraints.len(),
                cs.n_wit - 4
            );
        }
    }

    #[test]
    fn prover_and_verifier_synthesize_the_same_shape() {
        let run = |mut cs: Cs| {
            let x = inputs(&mut cs, &[5, 6, 7, 8]);
            let _ = hash_elems(&mut cs, 42, &x);
            cs.shape_digest()
        };
        assert_eq!(run(Cs::new_prover()), run(Cs::new_verifier()));
    }

    #[test]
    fn hash_and_compress_gadgets_match_native() {
        let vals = [11u128, 22, 33, 44, 55];
        let mut cs = Cs::new_prover();
        let x = inputs(&mut cs, &vals);
        let h = hash_elems(&mut cs, 7, &x);
        let native = vision::hash_elems(7, &vals.map(fe));
        assert_eq!([cs.eval(&h[0]), cs.eval(&h[1])], native);
        let c = compress(&mut cs, &[x[0].clone(), x[1].clone()], &[x[2].clone(), x[3].clone()]);
        let native_c = vision::compress([fe(11), fe(22)], [fe(33), fe(44)]);
        assert_eq!([cs.eval(&c[0]), cs.eval(&c[1])], native_c);
        assert!(cs.is_satisfied());
    }

    #[test]
    fn adder_matches_integers_and_is_tight() {
        for (x, y) in [(0u128, 0u128), (1, 1), (u64::MAX as u128, 1), (0xdead_beef, 0x1234_5678_9abc)] {
            let mut cs = Cs::new_prover();
            let (a, _) = alloc_bits(&mut cs, x, 64);
            let (b, _) = alloc_bits(&mut cs, y, 64);
            let s = add_bits(&mut cs, &a, &b);
            let got = s.iter().enumerate().fold(0u128, |acc, (i, l)| acc | ((cs.eval(l) == F::one()) as u128) << i);
            assert_eq!(got, x + y);
            assert!(cs.is_satisfied());
            assert!(free_witness_vars(&cs).is_empty());
        }
    }

    #[test]
    fn wrong_inverse_witness_is_rejected() {
        // a cheating prover sets y ≠ x⁻¹ in the S-box: constraints must break
        let mut cs = Cs::new_prover();
        let x = Lc::var(cs.witness(|| fe(12345)));
        let y = inv_or_zero(&mut cs, &x);
        let mut z = cs.values.clone().unwrap();
        z[y.0] = fe(777);
        assert!(cs.first_unsatisfied(&z).is_some());
        // claiming 0 for a nonzero x must also fail
        z[y.0] = F::zero();
        assert!(cs.first_unsatisfied(&z).is_some());
    }

    #[test]
    fn enforce_one_hot_blocks_char2_odd_parity_attack() {
        // Valid one-hot vectors pass for k in {1, 2, 3, 4, 13}.
        for k in [1usize, 2, 3, 4, 13] {
            for hot in 0..k {
                let mut cs = Cs::new_prover();
                let vars: Vec<Var> = (0..k)
                    .map(|i| {
                        let v = cs.witness(|| if i == hot { F::one() } else { F::zero() });
                        cs.enforce_bit(v);
                        v
                    })
                    .collect();
                enforce_one_hot(&mut cs, &vars);
                assert!(cs.is_satisfied(), "valid one-hot k={k} hot={hot} must satisfy");
            }
        }
        // Empty slice is UNSAT (does not panic).
        let mut empty_cs = Cs::new_prover();
        enforce_one_hot(&mut empty_cs, &[]);
        assert!(!empty_cs.is_satisfied());

        // Attack vectors for k=3 and k=5 (including exact odd-parity `[1, 1, 1]`).
        for (k, pattern) in [
            (3usize, vec![0u8, 0, 0]),
            (3, vec![1, 1, 0]),
            (3, vec![1, 1, 1]), // 1 ^ 1 ^ 1 == 1 in char 2!
            (5, vec![1, 1, 1, 1, 1]),
        ] {
            let mut cs = Cs::new_prover();
            let vars: Vec<Var> = pattern
                .iter()
                .map(|&b| {
                    let v = cs.witness(|| if b == 1 { F::one() } else { F::zero() });
                    cs.enforce_bit(v);
                    v
                })
                .collect();
            enforce_one_hot(&mut cs, &vars);
            assert!(!cs.is_satisfied(), "invalid one-hot {pattern:?} (k={k}) MUST be rejected");
        }
    }
}
