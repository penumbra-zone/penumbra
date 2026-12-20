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

## Poker Showdown Circuit (`poker_circuit.rs`) & `EscrowZkSettle`

- **Size:** `5,115` R1CS constraints, `4,575` witness variables (`log 16`).
- **Proof size & latency (`Release128`, `grind = 12`):** **`89,807 B`**,
  **`46.4 ms` prove**, **`6.9 ms` verify**.
- **Source:** `crates/pq/pq-pool/src/poker_circuit.rs` (1,032 LOC),
  `crates/pq/consensus-simplex/src/zkvm_escrow.rs` (847 LOC).

Earlier zkVM escrow prototypes only opened prover-chosen public words, which
allowed a losing player to forge a winning payout. Penumbra v2 replaces that
path with a fully constrained Vision-4 R1CS 7-card Texas Hold'em showdown
circuit:

- **36 card-pair distinctness constraints:** Ensures all 9 dealt cards
  (2 hole cards × 2 players + 5 community cards) are pairwise distinct valid
  indices in `0..52`.
- **All 9 hand-ranking categories:** High card, pair, two pair, trips,
  straight (including A-2-3-4-5 wheel), flush, full house, quads, and straight
  flush, with exact tie-breaking kickers.
- **64-bit pot conservation:** Output payouts sum identically to the locked
  escrow pot.
- **Parity check:** `200/200` bit-for-bit agreement with `poker-pvm::best_hand_7`.

### Fail-Closed Settlement Gate (`pool.rs`)

`ESCROW_ZK_SETTLE_ENABLED` is `true` **strictly** for verdicts carrying
`VerifiedZkVmVerdict::sound_r1cs_verified == true`. Legacy or unverified
verdicts are unconditionally rejected. In `zkvm_escrow.rs`,
`attack_loser_forges_settlement_and_takes_pot` fails directly inside
`verify_poker_pvm_escrow`, while honest showdowns settle real shielded notes.

## Note on General-Purpose `zkVM` Workloads

Separately, `/steam/rotko/ligerito/ligerito-vm` implements a sound 31-opcode
RV32I binary-field zkVM (`ZkMode::Fast` and `ZkMode::Hvzk`, 2-commit
multiplicative offline memory checking, 3 blinding rows per commitment) for
small verifiable programs (`fib-32`: `28,323` constraints, `148 ms` HVZK;
`poker-hvzk-64`: `321.9 ms`, `212 KiB`). Full software-rendered 1993 Doom on
CPU produces `~22 MiB` proofs per tic at `~427s` prove time and is explicitly
**out of scope** for Penumbra consensus.
