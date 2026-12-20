# Ligerito HVZK & Binary-Jolt Query Grinding

Penumbra v2 proves R1CS satisfiability using **Ligerito (`v0.9.0`)**, a
transparent, hash-based polynomial commitment scheme over binary extension
fields. There is **no trusted setup** and **no elliptic-curve pairing**.

Implementation:
- `ligerito` (`/steam/rotko/ligerito/ligerito`)
- `crates/pq/pq-pool/src/r1cs_proof.rs` (`penumbra2-r1cs-v3-hvzk`, 1,432 LOC)
- `crates/pq/pq-pool/src/tx.rs` (2,731 LOC)

## Honest-Verifier Zero-Knowledge (`penumbra2-r1cs-v3-hvzk`)

Standard sumcheck + Ligerito openings leak evaluations of the witness
polynomial unless masked at every interactive step. `r1cs_proof.rs` implements
full HVZK in characteristic $2$:

1. **Three virtual blinding rows per commitment:** Each committed witness
   table appends independent `OsRng`-sampled blinding rows so Merkle-opened
   queries reveal uniformly random combinations rather than raw witness limbs.
2. **Telescoping zerocheck masking:** The R1CS zerocheck sumcheck is masked by
   a random blinding polynomial of matching degree and variable count so every
   round univariate leaks zero information about the underlying constraint
   evaluations.
3. **Full-rank `eval_rounds` blinding:** Linear-claim reduction rounds are
   blinded at full rank so the final evaluation claims reveal only the masked
   inner products.
4. **ZK simulation tests:** The `ligerito` suite includes real-vs-simulated
   indistinguishability checks (`test_zk_prove_verify_and_simulate_16`,
   `test_zk_20_real_vs_simulated_indistinguishability`) and rejects private
   claim tampering.

## Binary-Jolt Query Grinding (`DEFAULT_GRIND_BITS = 12`)

To shrink proof sizes without weakening soundness, Ligerito applies
**Binary-Jolt query grinding** (proof-of-work on the Fiat–Shamir query seed):

- Domain separator: `QUERY_GRIND_DOMAIN` (keeping `grind = 0` legacy wire and
  transcript formats cleanly separated and backward compatible).
- The prover searches for a nonce such that the transcript hash has at least
  $g$ leading zero bits before deriving the query indices.
- Each bit of grinding reduces the number of Merkle-opened column queries
  required to hit the same query soundness target.

## Certified `AdmissionPolicy` (Explicitly Honest Bounds)

Verifier admission is enforced **before** accepting any proof via
`AdmissionPolicy`:

| Policy | Profile | Per-Level Query Floor | Total / Average Soundness Floor |
|---|---|---|---|
| `Release100` | `Classical100` (testnet / legacy opt-in) | $\ge 100$ bits | $\ge 100.0$ bits |
| `Release128` | `Qrom128` (**mandatory on mainnet**) | $\ge 127.0$ bits | $\ge 108.0$ bits |

> **Why `108.0` and not `128.0`?** Across table sizes `log 16..=20`, the
> Reed–Solomon proximity-gap soundness loss $k \cdot n / 2^{128}$ bounds
> total/average-case soundness to `108.4–111.6` bits over $\mathbb{F}_{2^{128}}$.
> Rather than claiming unconditional 128-bit soundness, `AdmissionPolicy::Release128`
> explicitly enforces `query_bits >= 127.0` at every folding level and
> `total/avg >= 108.0` bits.

## Pre-Decode DoS Protection

Before deserializing untrusted proof bytes from the network or mempool,
`tx.rs` checks `max_proof_bytes_for_config` against the expected table size,
security profile, and grind bits, preventing memory-exhaustion attacks from
oversized payloads.

## Measured Proof Sizes & Latency (`--release`)

Workload: **1-in-2-out full-HVZK shielded transfer** (`16,119` constraints,
`13,348` witness variables, `log 17`):

| Profile | `grind = 0` | `grind = 12` (default) | `grind = 16` | Prove / Verify (`grind = 12`) |
|---|---:|---:|---:|---:|
| `Classical100` (`Release100`) | `93.0 KB` (`121Q`) | **`85.1 KB`** (`108Q`) | **`82.7 KB`** (`103Q`) | `~117 ms` / `~20 ms` |
| `Qrom128` (`Release128`) | `112.5 KB` (`155Q`) | **`104.5 KB`** (`140Q`) | **`102.0 KB`** (`135Q`) | `~93 ms` / `~21 ms` |

Embedded Zafu WASM bundle (`crates/pq/pq-wasm/pkg/penumbra_pq_wasm_bg.wasm`):
**`817 KiB`** after `wasm-opt`.

On mainnet (`chain_id == "penumbra-1"` or `PENUMBRA_MAINNET_MODE=1`),
`PqShieldedPool.min_security_profile` rejects `Classical100` proofs with
`SecurityProfileTooLow`.
