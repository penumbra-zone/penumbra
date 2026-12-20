# Binary Fields & Vision-4

All algebraic operations inside the Penumbra v2 shielded pool take place in
binary extension fields of characteristic $2$:

- Base commitment limbs: $\mathbb{F}_{2^{32}}$
- Sumcheck, R1CS witness, and Vision-4 state elements: $\mathbb{F}_{2^{128}}$

Using characteristic $2$ aligns field arithmetic directly with bitwise CPU
and WASM instructions (XOR for addition, carry-less multiplication for products)
while avoiding prime-field modular reduction and elliptic-curve group laws.

## Constant-Time $\mathbb{F}_{2^{128}}$ Inversion

Implementation: `ligerito-binary-fields/src/fast_inverse.rs` (274 LOC).

The Vision-4 S-box computes the multiplicative inverse $x \mapsto x^{-1}$ on
$\mathbb{F}_{2^{128}}$ with $0 \mapsto 0$. Early prototypes used a 57 KB
lookup table, which risks cache-timing side channels in browser WASM and
increases bundle size.

Penumbra v2 replaces table lookups with a **branchless SWAR + Itoh–Tsujii**
inversion chain:

$$\text{For } x \in \mathbb{F}_{2^{128}}:\quad x^{-1} = x^{2^{128}-2}$$

Since squaring is $\mathbb{F}_2$-linear in characteristic $2$, the exponent
$2^{128} - 2 = 2 \cdot (2^{127} - 1)$ decomposes cleanly via the standard
addition chain for $127 = 1 + 2 + 4 + 8 + 16 + 32 + 64$ using only repeated
squarings and multiplications in $\mathbb{F}_{2^{128}}$:

1. No secret-dependent branches (`if x == 0` is masked).
2. No secret-indexed table lookups or memory accesses.
3. Compiles compactly on both `x86_64` and `wasm32-unknown-unknown`
   (`wasm-opt`), keeping the full embedded Zafu prover at **`817 KiB`**.

The companion `decompose` helper used for range checks is also branchless, and
spend/blinding buffers are cleared via volatile zeroization before drop.

## The Vision-4 Permutation (`vision.rs`)

Implementation: `crates/pq/pq-pool/src/vision.rs` (243 LOC) and
`crates/pq/pq-pool/src/vision_constants.rs`.

Vision-4 is an arithmetization-friendly sponge permutation over
$\mathbb{F}_{2^{128}}^m$ designed specifically for binary fields (Aly et al.,
*Design of Symmetric-Key Primitives for Advanced Cryptographic Protocols*):

- **Inverse layer:** Apply $x \mapsto x^{-1}$ (with $0 \mapsto 0$) to each
  state word. In R1CS, this requires only a single multiplicative constraint
  per non-zero word (plus a zero-handling check via $x \cdot (1 - x \cdot y) = 0$
  and $y \cdot (1 - x \cdot y) = 0$ so $x = 0 \implies y = 0$ and
  $x \neq 0 \implies y = x^{-1}$ uniquely).
- **Linearized affine layer ($\mathbb{F}_2$-linear):** Apply the fixed
  Vision linearized polynomial $B(x)$ (or its inverse $B^{-1}(x)$), whose low
  algebraic degree in characteristic $2$ prevents low-degree Gröbner-basis
  attacks while remaining cheap in R1CS because squaring is linear over
  $\mathbb{F}_{2^{128}}$.
- **MDS mixing matrix:** Multiply the state vector by a fixed maximum
  distance separable matrix over $\mathbb{F}_{2^{128}}$ to achieve full
  diffusion across words in every round.
- **Round constant addition:** XOR fixed domain-separated round constants into
  the state.

### Domain Separation

Every hash call inside Penumbra v2 binds a distinct domain tag so key
derivation, note commitments, nullifiers, Merkle internal nodes, and vote
nullifiers can never collide:

| Purpose | Relation |
|---|---|
| Spend authorizing key | $\text{ak} = H_{\text{ak}}(\text{ask})$ |
| Incoming viewing key | $\text{ivk} = H_{\text{ivk}}(\text{ak} \parallel \text{nk})$ |
| Diversified transmission key | $\text{pk}_d = H_{\text{pk}_d}(\text{ivk} \parallel d)$ |
| Note commitment | $\text{cm} = H_{\text{cm}}(\text{asset}, \text{amount}, \text{pk}_d, \text{rseed})$ |
| Spend nullifier | $\text{nf} = H_{\text{nf}}(\text{nk} \parallel \text{cm})$ |
| Non-spending vote nullifier | $\text{nf}_{\text{vote}} = H_{\text{vote}}(\text{nk}, \text{scope}, \text{cm})$ |
| Merkle internal node | $p = H_{\text{node}}(\ell \parallel r)$ |

> **Audit focus:** External reviewers should independently verify the Vision-4
> round constants, MDS branch number, round count, and resistance to algebraic
> / interpolation attacks over $\mathbb{F}_{2^{128}}$.
