# R1CS Circuits & Sound `EscrowZkSettle`

Penumbra v2 enforces state-transition validity using a **single-synthesizer
R1CS constraint system** (`crates/pq/pq-pool/src/r1cs.rs`, 212 LOC) and
reusable binary-field gadgets (`crates/pq/pq-pool/src/gadgets.rs`, 265 LOC).
Prover and verifier execute the exact same constraint generator; tests enforce
**zero unconstrained witness variables** (`no_unconstrained_witness_variables`).

## Shielded Transfer Circuit (`tx_circuit.rs`)

- **Size:** `16,119` R1CS constraints, `13,348` witness variables (`log 17`).
- **Source:** `crates/pq/pq-pool/src/tx_circuit.rs` (642 LOC).

Every 1-in-2-out shielded transaction constrains **in-circuit**:

1. **Key derivation:**
   $$\text{ak} = H_{\text{ak}}(\text{ask}), \quad \text{ivk} = H_{\text{ivk}}(\text{ak} \parallel \text{nk}), \quad \text{pk}_d = H_{\text{pk}_d}(\text{ivk} \parallel d)$$
2. **Note commitment integrity:** Every input and output note commitment
   matches Vision-4 over $(\text{asset}, \text{amount}, \text{pk}_d, \text{rseed})$.
3. **24-level Merkle membership:** Every spent input note authenticates a
   depth-24 Vision-4 path terminating at the public `anchor` root.
4. **Canonical nullifier derivation:**
   $$\text{nf} = H_{\text{nf}}(\text{nk} \parallel \text{cm})$$
5. **72-bit integer value balance with carry-out = 0:** Prevents overflow and
   cross-asset value minting by enforcing bit-decomposed 72-bit addition with
   zero final carry per asset.
6. **Non-spending governance & LQT votes:** Proves note ownership at a snapshot
   `anchor` with `amount == voting_power`, `asset ∈ allowed_assets`, and an
   epoch-scoped nullifier $H_{\text{vote}}(\text{nk}, \text{scope}, \text{cm})$
   — zero spending and zero unbonding required.

### Adversarial Forgery Tests Rejected
All 8 forgery classes are rejected in `penumbra-pq-pool --lib`:
- forged input witness / all-zero witness
- forged balance / overflow attempt
- forged nullifier / split-commitment attack
- forged Merkle path / mismatched `anchor`

## Programmable Shielded Escrow (`EscrowOpen`, `EscrowRelease`, `EscrowZkSettle`)

Penumbra v2 supports shielded conditional escrow natively inside the pool
state machine (`crates/pq/pq-pool/src/pool.rs`):

- **`EscrowOpen`:** Spends a shielded note and locks its value inside a
  shielded escrow NFT committed to `(program_id, initial_state_hash,
  deadline_height)` and the two participant public keys.
- **`EscrowRelease`:** Cooperative 0%-fee peer-to-peer release or mutual
  split signed by the participants, minting fresh shielded output notes.
- **`EscrowZkSettle`:** Unilateral settlement without counterparty
  cooperation, conditioned on a verified zero-knowledge execution verdict
  matching the locked `program_id` and `initial_state_hash`.

### Fail-Closed Settlement Gate

`ESCROW_ZK_SETTLE_ENABLED` is strictly gated on
`VerifiedZkVmVerdict::sound_r1cs_verified == true`. Any verdict that is not
backed by a full R1CS constraint proof (including legacy spot-checked or
unverified transcripts) is unconditionally rejected before state transition.
Payout conservation is enforced so total released outputs equal the locked
escrow balance.
