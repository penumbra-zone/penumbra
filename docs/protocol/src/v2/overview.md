# Penumbra v2 Design & Threat Model

Penumbra v1 achieves strong classical privacy using `decaf377`, BLS12-377,
Poseidon377, and Groth16. That construction has three structural limitations
under a long-horizon threat model:

1. **Quantum soundness & hiding:** Discrete-logarithm assumptions in
   `decaf377` and BLS12-377 break in polynomial time under Shor's algorithm.
   A harvest-now-decrypt-later adversary who records shielded transactions
   today could forge spends (breaking **value conservation**) once a
   cryptographically relevant quantum computer (CRQC) exists.
2. **Trusted setup:** Groth16 requires a circuit-specific ceremony whose
   toxic waste permanently threatens soundness if compromised.
3. **Finality latency & key-custody coupling:** CometBFT's `~5s` slot cadence
   and single-process `priv_validator_key.json` couple validator uptime to hot
   consensus keys and slow down shielded DEX batch auctions.

**Penumbra v2 (`penumbra-2`)** addresses all three simultaneously while
upgrading the existing chain in place (preserving state history, Cnidarium JMT
roots, and live Cosmos IBC channels).

## Design Principles

1. **Zero elliptic curves inside the shielded pool.** Every constraint in
   [`tx_circuit.rs`](https://github.com/penumbrafi/penumbra/blob/penumbra2pqpool/crates/pq/pq-pool/src/tx_circuit.rs)
   and [`poker_circuit.rs`](https://github.com/penumbrafi/penumbra/blob/penumbra2pqpool/crates/pq/pq-pool/src/poker_circuit.rs)
   is expressed purely over the binary extension field $\mathbb{F}_{2^{128}}$
   using the Vision-4 algebraic hash and Ligerito polynomial commitments.
2. **Single-synthesizer soundness.** Prover and verifier run the exact same
   R1CS synthesizer (`r1cs.rs`). No spot checks and no unconstrained witness
   variables are permitted; adversarial tests assert zero free witness slots.
3. **Honest concrete security bounds.** Security floors are stated directly
   from proximity-gap error terms (`AdmissionPolicy::Release100` /
   `Release128`), never rounded up to marketing numbers.
4. **Canonical multi-validator determinism.** Every serialized set in
   `PqShieldedPool` uses `BTreeSet` (never `HashSet`), and all PQ state is
   committed inside the same RocksDB `StateDelta` WriteBatch as the block's
   Cnidarium `app_hash`.
5. **Fail-closed operational isolation.** In `mainnet_mode` (`chain_id ==
   "penumbra-1"` or `PENUMBRA_MAINNET_MODE=1`):
   - `Qrom128` (`Release128`) is mandatory; `Classical100` proofs are rejected.
   - Privileged mints (`PoolMigrateIn`, `FrostBridgeMint`, `IbcV1Mint`,
     `IbcV1TimeoutRefund`, `IbcV2EvmMint`) are consensus-only.
   - Consensus `CanonicalVote` keys can live in isolated `pd kms-signer`
     daemons with persisted anti-double-sign watermarks.
   - Single-process bridge custody keys are disabled; threshold custody runs in
     isolated `pd custody-node` daemons behind a keyless `pd custody-coordinator`
     with a pinned `CustodyOperatorManifest`.

## Coexistence with `penumbra-1`

Penumbra v2 runs **alongside** the v1 state machine inside the same
Cnidarium JMT:

- Existing v1 balances, LPs, staking delegations, and IBC channels continue
  operating uninterrupted.
- Users opt into the post-quantum shielded pool via the consensus-only burn
  migration channel (`PQ_MIGRATION_CHANNEL`), bounded by a 10% rolling
  turnstile circuit breaker per epoch.
- Governance controls `shieldedPoolParams.pqMigrationDeadlineHeight`.

## What Is Covered by Automated Verification vs. External Sign-Off

| Property | Status |
|---|---|
| Vision-4 R1CS (`16,119` constraints) & Poker R1CS (`5,115` constraints) soundness tests | Verified offline (`penumbra-pq-pool` 41/41, `consensus-simplex` 38/38) |
| Full HVZK + Binary-Jolt grinding (`grind=12`/`16`) + `AdmissionPolicy` | Verified offline (`ligerito` 55/55, Zafu WASM `817 KiB`) |
| 67-of-100 pinned-manifest custody + anti-equivocation ledger | Verified offline (`pd --lib` 19/19 on Rust `1.91.0`) |
| 12-process mainnet-mode soak (4 KMS, 3 custody, 1 coord, 4 `pd`) | Verified (`4/4` `app_hash` parity, `SIGKILL` + `BlockSync`, epoch rollover, upgrade) |
| Independent third-party human cryptography audit | **Not yet completed** (audit brief prepared) |
| Multi-day multi-machine operator soak over WireGuard/mTLS | **Not yet completed** |
