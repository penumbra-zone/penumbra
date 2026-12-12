//! Rank-1 constraint system over GF(2^128): `(A·z) ∘ (B·z) = (C·z)`.
//!
//! One synthesizer serves both prover and verifier. Circuit code calls the same functions in
//! both modes; the prover's mode carries witness values, the verifier's does not, and the shape
//! of the constraint system (variables, constraints, coefficients) never depends on witness
//! values. `z = (1, public inputs, witness)`: the verifier knows `z[0..1 + n_pub]`.

use ligerito_binary_fields::{BinaryElem128 as F, BinaryFieldElement};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Var(pub usize);

/// The constant-one variable `z[0]`.
pub const ONE: Var = Var(0);

/// Linear combination `Σ coeff·z[var]`.
#[derive(Clone, Debug, Default)]
pub struct Lc(pub Vec<(Var, F)>);

impl Lc {
    pub fn zero() -> Self {
        Lc(Vec::new())
    }
    pub fn constant(c: F) -> Self {
        if c == F::zero() {
            Lc::zero()
        } else {
            Lc(vec![(ONE, c)])
        }
    }
    pub fn var(v: Var) -> Self {
        Lc(vec![(v, F::one())])
    }
    pub fn add(mut self, o: &Lc) -> Self {
        self.0.extend_from_slice(&o.0);
        self.normalize();
        self
    }
    pub fn add_term(mut self, v: Var, c: F) -> Self {
        self.0.push((v, c));
        self.normalize();
        self
    }
    pub fn scale(mut self, c: F) -> Self {
        for t in &mut self.0 {
            t.1 = t.1.mul(&c);
        }
        self.normalize();
        self
    }
    /// Merge duplicate variables and drop zero coefficients (sorted by variable).
    fn normalize(&mut self) {
        self.0.sort_by_key(|t| t.0);
        let mut out: Vec<(Var, F)> = Vec::with_capacity(self.0.len());
        for &(v, c) in &self.0 {
            match out.last_mut() {
                Some(last) if last.0 == v => last.1 = last.1.add(&c),
                _ => out.push((v, c)),
            }
        }
        out.retain(|t| t.1 != F::zero());
        self.0 = out;
    }
}

impl From<Var> for Lc {
    fn from(v: Var) -> Lc {
        Lc::var(v)
    }
}

/// A constraint `a · b = c`.
#[derive(Clone, Debug)]
pub struct Constraint {
    pub a: Lc,
    pub b: Lc,
    pub c: Lc,
}

/// Constraint system under construction. `values` is `Some` in prover mode.
#[derive(Clone, Debug)]
pub struct Cs {
    pub n_pub: usize,
    pub n_wit: usize,
    pub constraints: Vec<Constraint>,
    /// `z` values in prover mode (index = variable number); `None` in verifier mode.
    pub values: Option<Vec<F>>,
    /// public input values, known in both modes (index = public slot)
    pub public: Vec<F>,
    /// witness variables are numbered after all public inputs; public inputs must all be
    /// allocated before the first witness variable
    sealed_public: bool,
    wit_vars: Vec<Var>,
}

impl Cs {
    pub fn new_prover() -> Self {
        Cs { n_pub: 0, n_wit: 0, constraints: Vec::new(), values: Some(vec![F::one()]), public: Vec::new(), sealed_public: false, wit_vars: Vec::new() }
    }
    pub fn new_verifier() -> Self {
        Cs { n_pub: 0, n_wit: 0, constraints: Vec::new(), values: None, public: Vec::new(), sealed_public: false, wit_vars: Vec::new() }
    }
    pub fn is_prover(&self) -> bool {
        self.values.is_some()
    }

    /// Allocate a public input; its value is known to the verifier.
    pub fn public_input(&mut self, value: F) -> Var {
        assert!(!self.sealed_public, "public inputs must be allocated before witnesses");
        self.n_pub += 1;
        self.public.push(value);
        if let Some(v) = &mut self.values {
            v.push(value);
        }
        Var(self.n_pub)
    }

    /// Allocate a witness variable. `f` is only called in prover mode.
    pub fn witness(&mut self, f: impl FnOnce() -> F) -> Var {
        self.sealed_public = true;
        self.n_wit += 1;
        let var = Var(self.n_pub + self.n_wit);
        if let Some(v) = &mut self.values {
            v.push(f());
        }
        self.wit_vars.push(var);
        var
    }

    /// Value of a linear combination (prover mode only; `F::zero()` for the verifier).
    pub fn eval(&self, lc: &Lc) -> F {
        match &self.values {
            Some(z) => lc.0.iter().fold(F::zero(), |acc, (v, c)| acc.add(&c.mul(&z[v.0]))),
            None => F::zero(),
        }
    }

    pub fn enforce(&mut self, a: Lc, b: Lc, c: Lc) {
        self.constraints.push(Constraint { a, b, c });
    }

    /// `lhs = rhs` as the constraint `1 · lhs = rhs`.
    pub fn enforce_eq(&mut self, lhs: Lc, rhs: Lc) {
        self.enforce(Lc::constant(F::one()), lhs, rhs);
    }

    /// `x ∈ {0, 1}`: `x · (x + 1) = 0`.
    pub fn enforce_bit(&mut self, x: Var) {
        self.enforce(Lc::var(x), Lc::var(x).add_term(ONE, F::one()), Lc::zero());
    }

    /// Allocate `x·y` as a new variable.
    pub fn mul(&mut self, x: &Lc, y: &Lc) -> Var {
        let (vx, vy) = (self.eval(x), self.eval(y));
        let p = self.witness(|| vx.mul(&vy));
        self.enforce(x.clone(), y.clone(), Lc::var(p));
        p
    }

    /// Allocate `x²` (squaring is GF(2)-linear but not GF(2^128)-linear, so it costs a constraint).
    pub fn square(&mut self, x: &Lc) -> Var {
        self.mul(x, x)
    }

    /// Materialize a linear combination as a variable (1 constraint).
    pub fn materialize(&mut self, x: &Lc) -> Var {
        let vx = self.eval(x);
        let v = self.witness(|| vx);
        self.enforce_eq(x.clone(), Lc::var(v));
        v
    }

    pub fn witness_vars(&self) -> &[Var] {
        &self.wit_vars
    }

    /// Number of variables in `z` (1 + public + witness).
    pub fn num_vars(&self) -> usize {
        1 + self.n_pub + self.n_wit
    }

    /// Check every constraint against `z` (prover mode). Returns the first failing index.
    pub fn first_unsatisfied(&self, z: &[F]) -> Option<usize> {
        let ev = |lc: &Lc| lc.0.iter().fold(F::zero(), |acc, (v, c)| acc.add(&c.mul(&z[v.0])));
        self.constraints.iter().position(|k| ev(&k.a).mul(&ev(&k.b)) != ev(&k.c))
    }

    pub fn is_satisfied(&self) -> bool {
        match &self.values {
            Some(z) => self.first_unsatisfied(z).is_none(),
            None => false,
        }
    }

    /// Structural fingerprint (independent of witness values), used to check that prover and
    /// verifier synthesize the identical system.
    pub fn shape_digest(&self) -> [u8; 32] {
        let mut h: Vec<u8> = Vec::new();
        h.extend_from_slice(&(self.n_pub as u64).to_le_bytes());
        h.extend_from_slice(&(self.n_wit as u64).to_le_bytes());
        for k in &self.constraints {
            for lc in [&k.a, &k.b, &k.c] {
                h.extend_from_slice(&(lc.0.len() as u64).to_le_bytes());
                for (v, c) in &lc.0 {
                    h.extend_from_slice(&(v.0 as u64).to_le_bytes());
                    h.extend_from_slice(&c.poly().value().to_le_bytes());
                }
            }
        }
        crate::keys::blake3_hash(b"penumbra2-r1cs-shape-v2", &h)
    }
}
