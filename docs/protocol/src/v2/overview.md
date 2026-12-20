# Penumbra v2 (Post-Quantum)

Penumbra v2 (`penumbra-2`) replaces the elliptic-curve and pairing-based
cryptography of `penumbra-1` with a transparent, post-quantum shielded pool and
consensus stack. All arithmetic in the shielded pool operates over the binary
field $\mathbb{F}_{2^{128}}$; all algebraic hashing uses the Vision-4
permutation; all zero-knowledge proofs use the Ligerito polynomial commitment
scheme with a masked-zerocheck honest-verifier zero-knowledge (HVZK) layer and
no trusted setup.

## Design Goals

1. **No trusted setup.** Every proof system parameter is derived deterministically
   from the field definition, the Vision-4 constants, and the verifier-synthesized
   R1CS constraint system.
2. **Post-quantum soundness and privacy.** Native `UM`, shielded transfers,
   governance votes, shielded escrows, validator consensus votes, and P2P
   transport contain zero discrete-logarithm or pairing assumptions.
3. **Verifiable admission.** Verifiers derive circuit matrices directly from
   public transaction data and enforce an explicit soundness floor via
   `AdmissionPolicy` before accepting any proof.
4. **Constant-time client proving.** Secret-dependent field operations (basis
   decomposition and Itoh–Tsujii inversion) run without secret-dependent
   branches, with volatile zeroization of intermediate witness buffers.
5. **Explicit trust boundaries.** Where `penumbra-2` interacts with external
   chains (`penumbra-1` migration, L1 custody bridges), the protocol isolates
   those assumptions behind fail-closed consensus policies and rolling turnstiles.

## Security Profiles & Admission Policies

Consensus enforces a minimum `SecurityProfile` on every submitted transaction
proof. The verifier maps each profile to a Ligerito `AdmissionPolicy` and
rejects proofs that fall below the policy's floors or exceed the maximum
serialized proof size for their configuration (`max_proof_bytes_for_config`)
prior to deserialization.

| `SecurityProfile` | `AdmissionPolicy` | Ungrinded Queries | Per-Level Floor | Union-Bound / Avg Floor |
|---|---|---:|---:|---:|
| `Classical100` | `Release100` | `121` | `>= 99.0` bits | `>= 97.0` bits |
| `Qrom128` | `Release128` | `155` | `query_bits >= 127.0` bits | `>= 108.0` bits |

Under `Release128`, the gap between the `127.0`-bit per-level query floor and
the `108.0`-bit union-bound and average-case floor reflects the conservative
$\frac{k \cdot n}{2^{128}}$ proximity-gap loss term over $\mathbb{F}_{2^{128}}$
for log sizes `16..=20`. Rather than assuming unconditional 128-bit soundness
from a 128-bit field alone, `AdmissionPolicy::Release128` states and enforces
that bound explicitly.

`Classical100` is permitted on development networks; `Qrom128` is the minimum
mainnet consensus profile. `AdmissionPolicy::Experimental` (`>= 80.0` bits) is
never used for consensus admission.

## Cryptographic Boundary

- **Native assets (`UM`) and shielded escrows** rely only on $\mathbb{F}_{2^{128}}$
  arithmetic, Vision-4, BLAKE3, Ligerito PCS, and Bonsai-160 hash-based
  signatures.
- **Migrated and bridged assets** inherit the cryptographic security of their
  source chain up to the point of finalized transfer into `penumbra-2`. For
  `penumbra-1` migration, the rolling turnstile limits how much value can enter
  within a single epoch while `penumbra-1` remains active.

## Chapter Map

- [Binary Fields & Vision-4](./binary_fields_vision.md) — $\mathbb{F}_{2^{128}}$ representation, multiplication, inversion, and the Vision-4 permutation and sponges.
- [Ligerito HVZK & Query Grinding](./ligerito_hvzk.md) — masked zerocheck, virtual blinding rows, `eval_rounds` blinding, Fiat-Shamir grinding, and soundness accounting.
- [R1CS Circuits & Shielded Escrow](./circuits.md) — invariants, justifications, witnesses, public inputs, and constraints for transactions, governance votes, and escrows.
- [Keys, Notes, Memos & Nullifiers](./keys_notes_nullifiers.md) — domain tags, address encoding, fee-tiered encrypted memos, commitment trees, and nullifier semantics.
- [Migration & Rolling Turnstile](./migration_turnstile.md) — `penumbra-1` migration notes, `TxApplyPolicy::mainnet()`, and velocity circuit breakers.
