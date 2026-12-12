# penumbra-2 transaction circuit v2 (draft)

Status: **implemented** in `pq-pool` (2026-12-11):
- `vision.rs`, `r1cs.rs`, `gadgets.rs`, `r1cs_proof.rs`, `tx_circuit.rs`;
- `tx.rs` proves and verifies with them;
- the old `circuit.rs` (`PqR1csBuilder`) is removed.

Measured, 1-in-2-out transfer, release build: 16,119 constraints, 13,346 witness variables,
2^16 Ligerito layout, 164 KB proof, prove 95 ms, verify 12 ms. Vision-4 permutation: 352 constraints.

## Why

The current transaction proof is unsound. `PqR1csBuilder` commits prover-computed value triples
`(a, b, c)` and proves `a·b + c = 0` row by row, but no fixed circuit ties those rows to the
transaction. A cheating prover commits all-zero rows and the verifier accepts. Demonstrated by
`pq-pool/src/tx.rs::forgery_tests::attack_mint_from_nothing`, which mints 1M UM with no spends.
The same flaw makes the spend-auth binding a tautology: `circuit.rs:289` compares a value with itself.

## Design rules

1. **One synthesizer, no witness branching.** A single function builds the constraint matrices
   `A, B, C` from the public transaction body only. The prover calls it with witness values and
   the verifier calls it without. Constraint count and shape depend only on public data.
2. **Commit the witness `z`, not gate values.** `z = (1, x_pub, w)`. Public inputs `x_pub` are
   computed by the verifier from the body; only `w` is committed.
3. **The verifier derives the opening weights.** After the zerocheck reduces to `(Az)(r), (Bz)(r), (Cz)(r)`,
   the verifier computes `w_A[y] = Σ_x eq(r, x)·A[x, y]` from the sparse matrix (`O(nnz)`), subtracts
   the public part `Σ_{y∈pub} w_A[y]·x_pub[y]`, and checks the rest with a Ligerito linear claim
   against the committed `w`. Same for `B` and `C`.
4. **Field.** Constraints are over GF(2^128) (`BinaryElem128`). Each 128-bit witness variable is
   committed as 4 GF(2^32) limbs on a fixed basis, so the existing Ligerito `T = BinaryElem32`
   commitment and HVZK layout are reused. Opening weights become `A[x, y]·β_j` per limb.
5. **Versioned.** New domain separators (`penumbra2-tx-v2`) so old and new provers or verifiers fail
   with a clear version error instead of a sumcheck mismatch.

## Hash: Vision-4 (replaces the BLAKE3 sponge everywhere in shielded state)

The Vision-4 permutation (Binius) over GF(2^128)^4: 8 rounds, each with two S-box layers
(inversion, then the linearized `B_inv` or `B_fwd`), MDS and round constants. Constants are taken
from `binius64/crates/hash/src/vision_4/constants.rs` (Apache-2.0/MIT) and checked against
reference vectors produced by binius64 itself.

- **2-to-1 compression** (Merkle nodes): MMO, `h(L, R) = Trunc_2(P(L‖R) + (L‖R))`, as in binius64.
- **Sponge** (variable-length inputs): rate 2 elements, capacity 2, overwrite mode, Keccak-style padding,
  as binius64's `VisionHasherDigest`.
- **Domain separation:** a distinct initial capacity element per use (note commitment, nullifier,
  ivk, pk_d, Merkle node, asset id).

**In-circuit cost per permutation** (estimate, to be measured by the gadget's constraint counter):

- 64 S-boxes, each about 5 constraints:
  - inversion-or-zero: 3;
  - forward linearized polynomial `B_fwd(v) = c0 + c1·v + c2·v² + c3·v⁴`: 2 (`v²`, `v⁴`);
  - `B_inv` is checked as `B_fwd(out) = in`, also 2.
- MDS and constants are linear and free in R1CS.
- About 320 constraints per permutation, against about 25K for one BLAKE3 compression.

## Statement

All hashes below are Vision-4 with distinct domains.

**Keys:**
- `ak, nk` are derived from the spend seed;
- `ivk = H_ivk(ak, nk)`;
- address `(d, pk_d = H_pkd(ivk, d))`, where `pk_d` is the full 256-bit output (2 elements).
  The address is 48 bytes: 16-byte diversifier plus 32-byte `pk_d`, hex form `penumbra2_<96 hex>`.
  A 128-bit `pk_d` would let one owner find two key sets with the same `pk_d` in ~2^64 work, and so
  spend one note under two nullifiers.

**Note** `(asset, amount, d, pk_d, rseed)`, with `cm = H_cm(note)`.

### Spend (per input)

The witness is the note, `ak, nk`, the Merkle path and the position bits. It proves:

1. **Ownership:** `pk_d = H_pkd(H_ivk(ak, nk), d)`.
2. **Membership:** a 24-level Merkle path from `cm` to the public `anchor`, with boolean position bits
   and conditional swap (`L = cur + p·(cur + sib)`, `R = cur + sib + L`).
3. **Nullifier:** `nf = H_nf(nk, cm)`, equal to the public nullifier. This is the same as today's
   canonical nullifier (`derive_canonical_nullifier`, epoch ignored), checked against the permanent
   nullifier set.
4. **Spend authorization (decided):** the proof shows knowledge of `ask` (`ak = H(ask)` feeds
   `ivk` and so `pk_d`) and is bound to the effect hash through the transcript, so the proof itself
   authorizes the spend. Binding the WOTS key to the note would need WOTS key generation in-circuit,
   estimated at ~350K constraints. The WOTS signatures are still produced and checked, but they are
   not what makes a spend authorized.
5. **Range:** `amount` as 64 boolean bits.

### Output (per output)

The witness is the note. It proves `cm_out = H_cm(note)`, equal to the public commitment, and `amount`
as 64 bits.

### Value balance (hidden assets)

Each transaction has `k` asset slots (`k` public, chosen by the prover as the number of distinct
assets). Each slot holds a witness asset id `a_s`.

- Each input or output `j` has one-hot selector bits `sel[j][s]` with `sel·(asset_j + a_s) = 0`.
- Each public flow pins its slot to its public asset id.
- For each slot, `Σ selected input amounts + public inflows = Σ selected output amounts + public outflows`,
  computed as integers with ripple-carry adders over bits:
  - 2 constraints per bit;
  - masked amounts `sel·amount_bit`, 1 constraint per bit.
- Duplicate slots for the same asset only make the check stricter.

**Estimated size** (to be measured):
- spend: about 30 permutations (24 Merkle + commitment, nullifier, keys) ≈ 10K constraints, plus about 0.5K for bits and routing;
- output: about 4 permutations ≈ 1.5K;
- balance: about `(inputs + outputs)·k·64·3`.

A 1-in-2-out transaction is about 15K constraints. A witness of about 15K × 4 limbs needs a
Ligerito layout of 2^17 to 2^18, larger than today's 2^16.

## What changes

- `pq-pool`:
  - new `vision.rs` (native permutation, sponge, compression);
  - new `r1cs.rs` (variables, linear combinations, synthesizer, matrices);
  - rewritten `circuit.rs` gadgets;
  - `tx.rs` prove/verify;
  - note commitment, nullifier, address and Merkle node hashing switch to Vision-4.
- On-chain state format changes: testnet reset, wallet notes re-created.
- `pq-wasm` and the zafu wallet are rebuilt against the new format.

## Acceptance tests

These must pass before calling it fixed.

1. Vision-4 matches binius64 reference vectors: field multiply, permutation, compression, digest.
2. The gadget matches native: every hash gadget's output equals the native hash, and the constraint count is reported.
3. **Under-constraint check:** flip each witness variable of an honest `z` in turn; some constraint
   must break. Native, no proving. Catches free variables.
4. **Binding:** the Ligerito dense matrix-weight claim rejects a wrong `w` (a port of
   `ligerito_binds_dense_mle_claims` to the ZK layout).
5. **Forgeries rejected:**
   - mint from nothing (the existing test);
   - spend with a random nullifier;
   - spend with a wrong Merkle path;
   - spend of someone else's note;
   - asset swap inside a transaction;
   - amount wraparound;
   - duplicate nullifier;
   - output commitment mismatch.
6. The honest wallet flows still work: migrate, transfer, and the escrow open and release paths.

## Votes (implemented)

`GovernanceDelegatorVote` and `LqtVote` prove, without spending:
- an owned note in the tree;
- `amount == voting_power`;
- asset in an allowed set (governance: the validator's delegation token; LQT: UM or the delegation token);
- the vote nullifier `H_vote(nk, scope, cm)`.

The v1 circuit bound neither the power nor the asset.

## Migration from penumbra-1 (implemented, option A)

Value moves from v1 to v2 only by burning it on penumbra-1:

1. **Burn on v1.** The user submits an ordinary v1 `Ics20Withdrawal` on the reserved channel
   `channel-18446744073709551615` (`PQ_MIGRATION_CHANNEL`), with their `penumbra2_` address as the
   destination.
   - v1 checks the spends as for any transaction: Groth16 proofs and the binding signature.
   - The withdrawn value leaves v1; it is not escrowed for any channel.
   - No IBC packet is sent, and the outbound-ICS-20 switch does not apply.
   - CLI: `pcli tx withdraw --channel 18446744073709551615 --to penumbra2_... 1000upenumbra`.
     `pcli pq migrate` prints this command.
2. **Queue.** The v1 shielded pool queues a mint `(denom, amount, receiver)` under
   `pq_pool/ibc_v1_mints/recv/<channel>/<seq>`, with a per-migration sequence number. If a
   per-asset `penumbra1_turnstile_cap` is configured, it is enforced.
3. **Mint on v2.** The `pd` block driver drains the queue and calls `consensus_mint_ibc_note`,
   unique per `(channel, seq)`. The note uses
   `rseed = BLAKE3("penumbra2-ibc-mint-rseed", "<channel>:<seq>:false:<amount>")`, so the
   recipient's wallet can reconstruct it.
4. **Public `PoolMigrateIn` is refused** under the mainnet and devnet policies
   (`TxApplyPolicy::allow_public_migration = false`). Only `TxApplyPolicy::test_fixtures()` allows it.
   `pq_prove_migrate` in `pq-wasm` returns an error, and the devnet `/migrate/pool` route returns 410.

Safeguards:
- Only fungible assets migrate. `lpnft_*`, `udelegation_*`, `uunbonding_*` and `auctionnft_*` are
  refused: close or claim them on v1 first.
- Each migration emits `EventOutboundFungibleTokenTransfer` with the migration channel and `seq`, so
  wallets can rebuild `rseed`.
- Public `IbcV1Mint`, `IbcV1TimeoutRefund` and `IbcV1Withdrawal` naming the migration channel are refused,
  so nobody can squat a `(channel, seq)` slot.
- A migration mint that fails in the block driver is put back on the queue
  (`App::requeue_pq_ibc_v1_mint`) instead of being dropped, because its v1 value is already burned.

Security of a migration rests on penumbra-1's classical cryptography (BLS12-377 Groth16, decaf377).
A quantum adversary could forge v1 spends, so the migration window needs a deadline. After it, stop
accepting migration withdrawals.

Deadline: governance sets `shieldedPoolParams.pqMigrationDeadlineHeight` (`ShieldedPoolParameters.
pq_migration_deadline_height`) through an ordinary parameter-change proposal. Migration withdrawals are
refused after that height. The default 0 means no deadline.

`pd` publishes consensus migration mints in `/migrate/info` under `minted`:
`(channel, seq, denom, amount, receiver, position, height)`.

Wallet (zafu `feat/penumbra2-testnet-29.11`):
- **Upgrade button:** sends each fungible v1 balance through the `PenumbraSend` pipeline as a
  migration-channel `Ics20Withdrawal` (`penumbra/pq-migration.ts`). It keeps 0.1 UM for the fee and
  lists positions and delegations as "close on penumbra-1 first".
- **Sync:** `getPqWalletSnapshot` syncs `minted` entries for the wallet's address. `pq_migration_note`
  (pq-wasm) rebuilds each note exactly as the driver does.
- **Old flow:** `pqMigrateAsset` now throws.
- **Large amounts:** a v2 note holds at most `u64::MAX` base units, and pd rejects a larger migration
  withdrawal. zafu splits such a balance into several withdrawals in the same transaction
  (`splitForPqNotes`). This affects 18-decimal assets above ~18.4 tokens.
- **Note selection** never mixes two assets that share a display symbol, such as USDC from two
  channels. Change outputs keep the inputs' exact denom.

CLI: `pcli pq sync` picks up minted notes for every address the pq wallet has handed out. It checks
each rebuilt note against the node's Merkle path before recording it.

### Deploy runbook

1. Build: `cargo build --release -p pd -p pcli`. Rehearse locally:
   `MAINNET=1 deployments/scripts/pq-migration-rehearsal.sh`. It covers burn, mint, sync and spend, a
   pd restart, and a second migration.
2. All validators run the same pd build. The v2 pool state must be reset: the Vision-4 note
   commitments and 48-byte addresses do not match v2 notes made under the old scheme. Set
   `PENUMBRA_MAINNET_MODE=1` on mainnet.
3. Check after start:
   - `GET /status`: the height advances.
   - `GET /migrate/info`: the response has a `minted` array.
   - `POST /migrate/pool`: 404 on mainnet, 410 on devnet.
   - pd logs `penumbra-1 transaction rejected error=...` with the full cause for every refused v1 transaction.
4. Holders close and withdraw LP positions on v1 (`pcli tx position close-all`, then
   `withdraw-all`) and claim unbonding/auction tokens. Then they migrate with zafu's upgrade button
   or `pcli pq migrate`.
5. Governance (drafts in `docs/proposals/draft/pq-*.toml`):
   - `pq-migration-deadline.toml` sets the deadline.
   - `pq-freeze-public-bridge-mints.toml` is the optional freeze.
   - Submit each in its own block: two parameter changes enacted at the same height overwrite each other.

Measured proving (1-in-2-out): about 110 ms native, about 1.7 s in V8 WASM single-threaded,
70 ms verify. The `simd128` build is slower (3.3 s) and is not used.

## Out of scope / open

- **Migration deadline:** see above.
- **Zero-knowledge of the zerocheck (implemented 2026-12-13, `penumbra2-r1cs-v3-hvzk`):**
  1. Zerocheck rounds are masked by `H(X) = F(X) + ρ·R(X)` with characteristic-2 telescoping
     polynomial `R(X) = Σ_l P_l(X_l) · Π_{k>l}(1 + X_k)` where `P_l(0) + P_l(1) = 0`, committed in
     Ligerito's HVZK layout and opened via a 4th linear claim `R(r) = ρ^{-1}·(claim_m + eq(τ,r)·(a_r·b_r + c_r))`.
  2. Final evaluations `(a_r, b_r, c_r)` are blinded to uniform `F^3` (`sd ≤ 3m/2^{128}`) by three
     virtual blinding rows `(b_a, 0, 0)`, `(0, b_b, 0)`, `(b_u, b_v, b_u·b_v)` (`b_u ∈ F*`).
  3. Ligerito's `initial_k` column-folding `eval_rounds` are blinded to uniform by `num_groups >= 2`
     groups of 4 random `GF(2^32)` rows combined via `β_0..β_3` with independent Fiat-Shamir weights
     `γ_{g,col}` (verified full rank `2k + 1` over `GF(2^128)` in `eval_rounds_mask_map_has_full_rank`).
  Measured 1-in-2-out HVZK transfer (release): 16,119 constraints, 13,348 witness vars, `log 16`,
  `165 KB` proof, ~211 ms native prove, ~30 ms native verify. Formal external proof audit still
  required before mainnet cutover.
- **WOTS one-time key reuse:** already mitigated. Each signing attempt derives a fresh key from a
  random `auth_nonce` (`derive_note_wots_with_nonce`).
- **Custody:** keep a separate spend-auth signature (hardware-wallet signing without proving) or fold
  authorization into the proof.
- **`EscrowZkSettle`** stays disabled (`ESCROW_ZK_SETTLE_ENABLED = false`) until settlement is backed
  by a real execution proof.
