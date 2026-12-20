# Binary Fields & Vision-4

All algebraic operations inside the Penumbra v2 shielded pool take place in the
binary extension field $\mathbb{F}_{2^{128}}$, and all in-circuit hashing uses
the Vision-4 permutation.

## The Field $\mathbb{F}_{2^{128}}$

$\mathbb{F}_{2^{128}}$ is defined as the quotient polynomial ring

$$\mathbb{F}_{2^{128}} = \mathbb{F}_2[X] / (X^{128} + X^7 + X^2 + X + 1)$$

using the GHASH irreducible polynomial. Addition and subtraction coincide with
bitwise XOR.

### Encoding

A field element $a = \sum_{i=0}^{127} a_i X^i \in \mathbb{F}_{2^{128}}$ with
$a_i \in \mathbb{F}_2$ is represented as a 128-bit unsigned integer in
little-endian bit order:

$$\text{enc}(a) = \sum_{i=0}^{127} a_i 2^i \in [0, 2^{128})$$

Thus $0 = \texttt{0x0}$, $1 = \texttt{0x1}$, $X = \texttt{0x2}$, and
$X + 1 = \texttt{0x3}$. Serialized field elements use little-endian byte order
(16 bytes).

### Multiplication and Inversion

Multiplication is carryless polynomial multiplication modulo
$X^{128} + X^7 + X^2 + X + 1$.

Multiplicative inversion computes $a^{-1} = a^{2^{128} - 2}$ via an
Itoh–Tsujii addition chain of squarings and multiplications, with $0^{-1}$
defined as $0$ (`inv_or_zero`) inside the Vision-4 S-box. Because the exponent
schedule is fixed and independent of $a$, inversion executes without
secret-dependent branches.

### Test Vectors

| Expression | Value (hex) |
|---|---|
| $a$ | `0x0123456789abcdef_fedcba9876543210` |
| $b$ | `0x1111222233334444_5555666677778888` |
| $a \cdot b$ | `0x15f455921c326beb_97e981c605aafdfc` |
| $a^{-1}$ | `0xac20a8a9f088c918_e7a4a93e6b40984a` |
| $X^{127} \cdot X$ | `0x87` |

## The Vision-4 Permutation

Vision-4 is a cryptographic permutation over $\mathbb{F}_{2^{128}}^M$ with the
following parameters:

| Parameter | Value | Description |
|---|---:|---|
| State width $M$ | `4` | 4 elements of $\mathbb{F}_{2^{128}}$ (64 bytes) |
| Rate $R$ | `2` | 2 elements of $\mathbb{F}_{2^{128}}$ (32 bytes) |
| Capacity $C$ | `2` | 2 elements of $\mathbb{F}_{2^{128}}$ (32 bytes) |
| Rounds `NUM_ROUNDS` | `8` | 16 half-rounds, 17 round-constant vectors `rc_0..rc_16` |

### Linearized Affine Polynomials

Each round applies two $\mathbb{F}_2$-linearized affine polynomials, $B_{\text{fwd}}$
and its functional inverse $B_{\text{inv}}$:

$$B_{\text{fwd}}(x) = c_0 + c_1 x + c_2 x^2 + c_3 x^4$$

with coefficients (`B_FWD_COEFFS`):

```text
c0 = 0xb0b849b207a0f1c74c29e4d892ca33dd
c1 = 0xf2240891aac3c3a5855eeb8ce24c9523
c2 = 0xb017e96797ef1fbe9d79908388dd768d
c3 = 0x2bf9f0b94c2b2ceb00dbb86a2cb472bb
```

The inverse linearized polynomial satisfies $B_{\text{inv}}(B_{\text{fwd}}(x)) = x$
and is evaluated as:

$$B_{\text{inv}}(x) = d_0 + \sum_{i=0}^{127} d_{i+1} x^{2^i}$$

where `d_0..d_128` are given in `B_INV_COEFFS`.

### MDS Diffusion Layer

The linear mixing layer multiplies the 4-element state vector by the circulant
$4 \times 4$ MDS matrix over $\mathbb{F}_{2^{128}}$:

$$M_{\text{MDS}} = \begin{pmatrix} 2 & 3 & 1 & 1 \\ 1 & 2 & 3 & 1 \\ 1 & 1 & 2 & 3 \\ 3 & 1 & 1 & 2 \end{pmatrix}$$

where $2 = X$ and $3 = X + 1$. Letting $S = a_0 + a_1 + a_2 + a_3$, this is
computed as:

$$\begin{aligned}
a'_0 &= a_0 + S + X (a_0 + a_1) \\
a'_1 &= a_1 + S + X (a_1 + a_2) \\
a'_2 &= a_2 + S + X (a_2 + a_3) \\
a'_3 &= a_3 + S + X (a_3 + a_0)
\end{aligned}$$

### Round Function

Given state $s = (s_0, s_1, s_2, s_3)$, let `add_rc(s, k)` compute
$s_i \leftarrow s_i + \text{rc}_{k,i}$ for $i \in \{0,1,2,3\}$, and let
`inv_or_zero` map each lane $s_i \mapsto s_i^{-1}$ (with $0 \mapsto 0$).
The permutation $P(s)$ executes:

1. `add_rc(s, 0)`
2. For $r = 0, \dots, 7$:
   1. First half-round: `inv_or_zero(s)` $\to$ `b_inv(s)` $\to$ `mds(s)` $\to$ `add_rc(s, 1 + 2r)`
   2. Second half-round: `inv_or_zero(s)` $\to$ `b_fwd(s)` $\to$ `mds(s)` $\to$ `add_rc(s, 2 + 2r)`

Notice that verifying $y = B_{\text{inv}}(x)$ inside an R1CS circuit requires
only checking the degree-4 polynomial $x = B_{\text{fwd}}(y)$, keeping the
in-circuit constraint cost symmetric across both half-rounds.

## Compression and Sponge Constructions

A digest in Penumbra v2 is a pair of field elements $h \in \mathbb{F}_{2^{128}}^2$
(256 bits).

### 2-to-1 Compression Function

For internal Merkle tree nodes, Penumbra v2 uses a Matyas–Meyer–Oseas (MMO)
compression function over two 256-bit digests $L, R \in \mathbb{F}_{2^{128}}^2$:

$$\mathsf{Compress}(L, R) = \mathsf{Trunc}_2\big(P(L \parallel R) + (L \parallel R)\big)$$

where $L \parallel R = (L_0, L_1, R_0, R_1)$ and $\mathsf{Trunc}_2$ returns the
first two state elements.

### Fixed-Length Algebraic Sponge (`hash_elems`)

For structured tuples with a domain separator `domain` $\in \mathbb{F}_{2^{128}}$
and element sequence $e = (e_0, \dots, e_{n-1}) \in \mathbb{F}_{2^{128}}^n$:

1. Initialize state $s = (0, 0, \text{domain}, n)$.
2. For each pair $(e_{2j}, e_{2j+1})$ (padding the final lane with $0$ if $n$ is odd):
   - XOR the pair into $(s_0, s_1)$: $s_0 \leftarrow s_0 + e_{2j}$, $s_1 \leftarrow s_1 + e_{2j+1}$.
   - Apply $s \leftarrow P(s)$.
3. Return $(s_0, s_1)$.

Binding both `domain` and the exact length $n$ in the capacity lanes prevents
cross-domain and length-extension collisions without extra padding blocks.

### Variable-Length Byte Sponge (`digest`)

For arbitrary byte strings, `digest(data)` uses overwrite-mode absorption into
$(s_0, s_1)$ with Keccak-style `0x80 ... 0x01` domain padding into 32-byte rate
blocks, returning the 32-byte little-endian encoding of $(s_0, s_1)$.
