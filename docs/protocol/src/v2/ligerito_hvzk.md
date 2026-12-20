# Ligerito HVZK & Query Grinding

Penumbra v2 proves satisfaction of rank-1 constraint systems (R1CS) over
$\mathbb{F}_{2^{128}}$ using Ligerito as a transparent polynomial commitment
scheme (PCS), wrapped with a masked-zerocheck sumcheck and multi-layer blinding
for honest-verifier zero-knowledge (HVZK).

## R1CS Statement

A constraint system `Cs` defines sparse matrices $A, B, C \in \mathbb{F}_{2^{128}}^{M \times N}$
and a witness vector $z \in \mathbb{F}_{2^{128}}^N$ (with $z_0 = 1$ and public
inputs placed first) satisfying:

$$(A z) \circ (B z) = C z$$

where $\circ$ denotes elementwise (Hadamard) product.

Soundness rests on three properties:

1. **Verifier-synthesized matrices.** The verifier constructs $A, B, C$ solely
   from public transaction data; the prover never supplies circuit rows.
2. **PCS binding.** Ligerito binds the committed witness and masking polynomials
   to the five dense linear claims $(A, B, C, R, E)$.
3. **Zerocheck soundness.** The masked zerocheck sumcheck over
   $\mathbb{F}_{2^{128}}$ reduces row satisfaction to random-point evaluations.

The circuit layout reserves `PUBLIC_ROWS = 1` (public inputs are bound through
the Fiat-Shamir transcript and folded directly into the verifier's linear
claims) and accepts log sizes in `MIN_LOG = 16` to `MAX_LOG = 26`.

## Witness Embedding Over $\mathbb{F}_{2^{32}}$

Ligerito commits rows over the subfield $\mathbb{F}_{2^{32}}$. To embed a
witness element $x \in \mathbb{F}_{2^{128}}$ into four subfield limbs
$(t_0, t_1, t_2, t_3) \in \mathbb{F}_{2^{32}}^4$, Penumbra v2 uses the basis

$$\beta_j = X^j, \quad j \in \{0, 1, 2, 3\}$$

where $X$ has degree 128 over $\mathbb{F}_2$ and therefore lies in no proper
subfield. Decomposition writes:

$$x = \sum_{j=0}^{3} \mathsf{lift}(t_j) \cdot \beta_j$$

To avoid secret-dependent branches during proving, `decompose` runs a
constant-time masked Gaussian elimination pass against the precomputed
128-row echelon matrix of $\mathsf{lift}(2^i) \cdot \beta_j$. Intermediate
witness buffers are cleared with volatile writes (`zeroize_slice`) followed by
a `SeqCst` compiler fence.

## Honest-Verifier Zero-Knowledge Layers

The total HVZK statistical distance between real and simulated transcripts is
bounded by:

$$\mathrm{sd} \le (3m + 1) \cdot 2^{-128}$$

where $m$ is the number of zerocheck variables ($\log_2$ of padded row count).
Four mechanisms enforce zero-knowledge:

### 1. Masked Zerocheck Sumcheck

The prover masks the zerocheck polynomial $F(X)$ with a random polynomial
$R(X)$ weighted by a verifier challenge $\rho$:

$$H(X) = F(X) + \rho \cdot R(X)$$

where $R$ has the telescoping structure:

$$R(X_0, \dots, X_{m-1}) = \sum_{\ell=0}^{m-1} P_\ell(X_\ell) \prod_{k > \ell} (1 + X_k)$$

Each univariate mask $P_\ell$ has degree $\le 3$ and is sampled from three
uniform coefficients $(c_0, c_2, c_3) \in \mathbb{F}_{2^{128}}^3$ as:

$$P_\ell(x) = c_0 + (c_2 + c_3) x + c_2 x^2 + c_3 x^3$$

By construction in characteristic 2, $P_\ell(0) + P_\ell(1) = c_0 + (c_0 + c_2 + c_3 + c_2 + c_3) = 0$,
preserving the zero-sum invariant while making every round polynomial uniformly
distributed conditioned on $H_j(0) + H_j(1) = \text{claim}_j$.

Each round polynomial is transmitted as its evaluations at the four distinct
points $\{0, 1, X, X + 1\} \subset \mathbb{F}_{2^{128}}$.

### 2. Three Virtual Blinding Rows

To hide the final evaluations $(a_r, b_r, c_r)$ of $(A z, B z, C z)$ at the
sumcheck challenge point $r \in \mathbb{F}_{2^{128}}^m$, three virtual rows are
appended immediately after the circuit's $M$ constraints (`BLIND_ROWS = 3`,
`BLIND_VARS = 5`):

| Row | Constraint $(A, B, C)$ |
|---|---|
| $M + 0$ | $(b_a,\; 0,\; 0)$ |
| $M + 1$ | $(0,\; b_b,\; 0)$ |
| $M + 2$ | $(b_u,\; b_v,\; b_u \cdot b_v)$ |

with $b_a, b_b, b_v \xleftarrow{\$} \mathbb{F}_{2^{128}}$ and
$b_u \xleftarrow{\$} \mathbb{F}_{2^{128}}^\times$. These rows satisfy the R1CS
identity $(A z) \circ (B z) = C z$ trivially while making $(a_r, b_r, c_r)$
statistically uniform over $\mathbb{F}_{2^{128}}^3$ (with
$\mathrm{sd} \le 3m / 2^{128}$).

### 3. Column-Folding (`eval_rounds`) Blinding

Ligerito's recursive column-folding sumcheck reveals $2k$ free elements. To
mask them, the prover appends `num_eval_groups` groups of four random
$\mathbb{F}_{2^{32}}$ blinding rows, lifts each group via $\beta_0, \dots, \beta_3$
into a uniform vector $U_g \in \mathbb{F}_{2^{128}}^{\text{data\_cols}}$, and
commits to the scalar inner product:

$$\texttt{eval\_mask} = \sum_{g, \text{col}} \gamma_{g,\text{col}} \cdot U_g[\text{col}]$$

using independent Fiat-Shamir weights $\gamma_{g,\text{col}}$.

### 4. PCS Commitment & Opening Blinding

The underlying Ligerito commitment layout (`ZkLayout`) reserves `q` blinding
rows and `8` blinding columns so that Merkle-opened query rows reveal zero
information about witness evaluations.

## Proof Wire Format

An `R1csProof` carries:

- `log_size: u32` — logarithm of the committed polynomial size.
- `queries: u32` — Ligerito query count (the verifier checks against its own policy).
- `rounds: Vec<[u128; 4]>` — masked zerocheck round evaluations at $\{0, 1, X, X+1\}$.
- `a_r, b_r, c_r: u128` — masked final R1CS evaluations.
- `eval_mask: u128` — scalar mask for Ligerito `eval_rounds`.
- `grind_bits: u32` — per-phase Fiat-Shamir grinding difficulty (`0` for ungrinded proofs).
- `grind_nonces: Vec<u64>` — per-phase grinding nonces (empty iff `grind_bits == 0`).
- `pcs: Vec<u8>` — serialized Ligerito PCS opening proof.

Before deserializing `pcs`, the verifier computes the exact upper bound
`max_proof_bytes_for_config` for the claimed `(log_size, queries, grind_bits)`
and rejects oversized payloads immediately.

## Fiat-Shamir Query Grinding

To trade a small amount of prover hashing work for fewer Merkle query openings
(and smaller proofs), each folding phase optionally binds a proof-of-work nonce
against the transcript under the domain separator:

```text
QUERY_GRIND_DOMAIN = b"ligerito-query-grind-v1"
```

At difficulty `grind_bits` $\in [0, \texttt{MAX\_GRIND\_BITS}]$, a valid nonce
reduces the required query count at each folding phase while preserving the
verifier's per-level `query_bits` target. Verifiers validate both the grinding
nonces and the resulting soundness report through `admit(vcfg, grind_bits, policy)`.

## Soundness Accounting

For a field of size $|\mathbb{F}| = 2^{128}$ and Reed–Solomon codeword length
$n = 2^{\log}$, proximity-gap soundness accounting includes an additive error
term scaling as:

$$\varepsilon_{\text{gap}} \approx \frac{k \cdot n}{2^{128}}$$

For log sizes `16..=20`, this term bounds conservative union-bound and
average-case soundness to approximately `108.4`–`111.6` bits even when the
query-opening soundness exceeds `127` bits at every level. `AdmissionPolicy`
reflects this directly:

- `AdmissionPolicy::Release128` requires `lvl.query_bits >= 127.0` at every
  folding level **and** `total_bits >= 108.0` and `average_case_bits >= 108.0`.
- `AdmissionPolicy::Release100` requires `lvl.bits() >= 99.0` at every level
  and `total_bits >= 97.0`.
- `AdmissionPolicy::Experimental` requires `total_bits >= 80.0` and is disabled
  for consensus admission.
