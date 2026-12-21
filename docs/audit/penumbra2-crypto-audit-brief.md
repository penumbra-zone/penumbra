# Penumbra v2 (`penumbra-2`) Cryptography, Consensus & Protocol Audit Brief

> [!IMPORTANT]
> **Purpose:** Self-contained technical brief and reproducible offline verification guide for an **independent third-party cryptography and distributed-systems audit** prior to proposing mainnet activation with real user funds.
> **Toolchain:** Pinned Rust **`1.91.0`** (`/home/alice/rotko/penumbra/rust-toolchain.toml`, offline `Cargo.lock`). Sibling workspace: `/steam/rotko/ligerito`.
> **Status:** All single-repo engineering gaps documented in this brief are implemented and covered by offline adversarial tests. **External human auditor sign-off** and **multi-operator live ceremonies** remain required before mainnet funds.

---

## 1. Repository Snapshot & Scope

| Repository | Base Commit (before audit-kit commit) | Role |
|---|---|---|
| `/home/alice/rotko/penumbra` | `ee80ec050` | Penumbra v2 node (`pd`), PQ shielded pool (`penumbra-pq-pool`), Simplex BFT (`penumbra-consensus-simplex`), Zafu WASM (`penumbra-pq-wasm`) |
| `/steam/rotko/ligerito` | `62f0c4c` | Binary-field arithmetic (`GF(2^128)`), Ligerito PCS + Binary-Jolt query grinding + `AdmissionPolicy`, WOTS+/Bonsai (`ligerito-wots`), sound RV32I zkVM (`ligerito-vm`) |

### Primary Audit Targets (~18.8k LOC)

| Subsystem | File | Lines | Primary Security Invariants |
|---|---|---:|---|
| Constant-time `GF(2^128)` inverse | [`ligerito-binary-fields/src/fast_inverse.rs`](file:///steam/rotko/ligerito/ligerito-binary-fields/src/fast_inverse.rs) | 274 | Branchless SWAR + Itoh–Tsujii inversion over `GF(2^128)`; no secret-dependent table lookups or memory accesses. |
| Vision-4 algebraic hash | [`crates/pq/pq-pool/src/vision.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/vision.rs) | 243 | Vision-4 permutation over `GF(2^128)` using constant-time inverse S-box (`x -> x^{-1}` with `0 -> 0`). |
| R1CS gadgets & wiring | [`crates/pq/pq-pool/src/gadgets.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/gadgets.rs) | 336 | Single prover/verifier constraint synthesizer; range checks, conditional muxes, algebraic hash gadgets, strict prefix-disjoint `enforce_one_hot` (blocking char-2 odd-parity `[1,1,1]` attacks). |
| R1CS constraint system | [`crates/pq/pq-pool/src/r1cs.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/r1cs.rs) | 212 | Fixed constraint structure; zero unconstrained witness variables permitted. |
| Shielded transfer circuit | [`crates/pq/pq-pool/src/tx_circuit.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/tx_circuit.rs) | 642 | 1-in-2-out Vision-4 R1CS (`16,119` constraints): Merkle inclusion, nullifier derivation, value balance conservation, commitment integrity. |
| Poker showdown R1CS circuit | [`crates/pq/pq-pool/src/poker_circuit.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/poker_circuit.rs) | 1,032 | 7-card Texas Hold'em showdown (`5,115` constraints, `4,575` witness vars, `log 16`): all 9 hand categories, 36 card-pair distinctness checks, 64-bit pot conservation, `200/200` parity with `poker-pvm`. |
| HVZK proof engine & admission | [`crates/pq/pq-pool/src/r1cs_proof.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/r1cs_proof.rs) | 1,432 | Ligerito R1CS HVZK: telescoping masked zerocheck, 3 virtual blinding rows, full-rank `eval_rounds` blinding, Binary-Jolt query grinding (`DEFAULT_GRIND_BITS = 12`), certified `AdmissionPolicy` (`Release100` / `Release128`), pre-decode byte caps. |
| Pool transactions & policy | [`crates/pq/pq-pool/src/tx.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/tx.rs) | 2,731 | Transaction decoding with `max_proof_bytes_for_config`, `grind=0` legacy compatibility, consensus `AdmissionPolicy` enforcement (`Qrom128` in mainnet mode). |
| Pool state machine & escrow gate | [`crates/pq/pq-pool/src/pool.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/pool.rs) | 1,894 | Canonical `BTreeSet` deterministic state serialization; `ESCROW_ZK_SETTLE_ENABLED = true` strictly gated on `VerifiedZkVmVerdict::sound_r1cs_verified == true`. |
| Commitment tree | [`crates/pq/pq-pool/src/tree.rs`](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/tree.rs) | 498 | Deterministic Vision-4 Merkle tree and epoch-pruned nullifier tracking. |
| Replicated Simplex BFT | [`crates/pq/consensus-simplex/src/replicated.rs`](file:///home/alice/rotko/penumbra/crates/pq/consensus-simplex/src/replicated.rs) | 3,098 | Stake-weighted `> 2/3` quorum, dynamic `cometbft_validator_updates()`, `fsync`ed anti-equivocation HWM, async Bonsai `EpochAnnounce` rollover, verified `BlockSync`, equivocation fault proofs. |
| PQ3 transport & Bonsai-160 | [`crates/pq/consensus-simplex/src/pq_transport.rs`](file:///home/alice/rotko/penumbra/crates/pq/consensus-simplex/src/pq_transport.rs) | 862 | Uniform 160-bit Bonsai signatures (`ligerito-wots`), mutually Bonsai-authenticated `ML-KEM-768 + X25519 + ChaCha20-Poly1305` streams (`PQ3S`/`PQ3C`), per-peer rate limiting. |
| ZODA erasure coding | [`crates/pq/consensus-simplex/src/zoda.rs`](file:///home/alice/rotko/penumbra/crates/pq/consensus-simplex/src/zoda.rs) | 705 | Reed–Solomon systematic DA shards with commitment verification before notarization. |
| zkVM escrow verifier | [`crates/pq/consensus-simplex/src/zkvm_escrow.rs`](file:///home/alice/rotko/penumbra/crates/pq/consensus-simplex/src/zkvm_escrow.rs) | 847 | `verify_poker_pvm_escrow` enforcing sound Vision-4 R1CS showdown verification. |
| Core Simplex consensus | [`crates/pq/consensus-simplex/src/simplex.rs`](file:///home/alice/rotko/penumbra/crates/pq/consensus-simplex/src/simplex.rs) | 451 | Block header digest, notarization/nullification/finalization certificate rules, fault detection. |
| External 67-of-100 custody | [`crates/bin/pd/src/custody_daemon.rs`](file:///home/alice/rotko/penumbra/crates/bin/pd/src/custody_daemon.rs) | 1,625 | Keyless coordinator, pinned `CustodyOperatorManifest`, epoch domain separation, subset-invariant group address derivation, concurrent bounded fan-out, persisted (`fsync`ed) anti-equivocation withdrawal ledger. |
| External Ed25519 KMS signer | [`crates/bin/pd/src/kms_signer.rs`](file:///home/alice/rotko/penumbra/crates/bin/pd/src/kms_signer.rs) | 583 | `tmkms`-style standalone Ed25519 `CanonicalVote` signer with `chmod 0600` key, Bearer auth, and atomic `fsync`ed anti-double-sign watermark blocking regression & equivocation across restarts. |
| `07-tendermint` IBC bridge | [`crates/bin/pd/src/simplex_ibc.rs`](file:///home/alice/rotko/penumbra/crates/bin/pd/src/simplex_ibc.rs) | 1,192 | Mutex-free `prepare_finalized_block` / `sign_prepared_block` / `commit_signed_block` supporting remote KMS endpoints with Ed25519 verification of every returned signature; checkpoint continuity. |
| Continuous-height upgrade | [`crates/bin/pd/src/migrate/simplex_upgrade.rs`](file:///home/alice/rotko/penumbra/crates/bin/pd/src/migrate/simplex_upgrade.rs) | 240 | Halted RocksDB verification (`pq_pool/snapshot` vs `state_root`), `app_version` bump, height-preserving `ready_to_start`, `upgrade_receipt.json` emission. |

---

## 2. Explicit Cryptographic & Security Claims

### 2.1 Post-Quantum Proof System (Ligerito + Vision-4 + Binary-Jolt Grinding)
- **Measured 1-in-2-out HVZK transfer (`--release`, `DEFAULT_GRIND_BITS = 12`):**
  - `Classical100` (`AdmissionPolicy::Release100`): **`85.1 KB`** (`~117 ms` prove, `~20 ms` verify); `grind=16` yields **`82.7 KB`**.
  - `Qrom128` (`AdmissionPolicy::Release128`): **`104.5 KB`** (`~93 ms` prove, `~21 ms` verify); `grind=16` yields **`102.0 KB`**.
- **Measured Poker Showdown (`poker_circuit.rs`, `Release128` + `grind=12`):**
  - `5,115` constraints, `4,575` witness variables, `log 16`, **`89,807 B`**, **`46.4 ms` prove**, **`6.9 ms` verify**.
- **`AdmissionPolicy::Release128` soundness floors (explicitly honest):**
  - Requires `query_bits >= 127.0` per folding level.
  - Requires `total/avg >= 108.0` bits, honestly reflecting the `k·n / 2^128` proximity-gap loss across `log 16..=20` (`108.4–111.6` bits) rather than overclaiming 128-bit unconditional soundness.
- **Specific Questions for Auditors:**
  1. Verify that telescoping masked zerocheck + 3 blinding rows + full-rank `eval_rounds` blinding in `r1cs_proof.rs` provides genuine Honest-Verifier Zero-Knowledge without leaking witness linear combinations over `GF(2^128)`.
  2. Verify Fiat–Shamir domain separation for `QUERY_GRIND_DOMAIN` (Binary-Jolt query grinding) and `grind=0` legacy transcript separation.
  3. Verify Vision-4 round constants, linear layer MDS properties, and resistance to algebraic/Gröbner-basis/linearization attacks over `GF(2^128)`.
  4. Verify `fast_inverse.rs` emits zero secret-dependent branches or memory accesses across `x86_64` and `wasm32-unknown-unknown` codegen (`wasm-opt`).
  5. Verify `poker_circuit.rs` has no under-constrained card rank, kicker, flush/straight, or pot-conservation paths.

### 2.2 Consensus, Transport & Key Isolation
- **Simplex BFT + ZODA DA (`replicated.rs`):** `> 2/3` stake-weighted quorum, deterministic `BTreeSet` serialization across validators, `fsync`ed anti-equivocation HWM, async Bonsai epoch rollover, verified `BlockSync`, and objective equivocation fault proofs (`DoubleNotarize`, `NullifyAndFinalize`).
- **PQ3 Transport (`pq_transport.rs`):** Hybrid `ML-KEM-768 + X25519` key agreement + `ChaCha20-Poly1305` AEAD, mutually authenticated with uniform 160-bit Bonsai signatures (`PQ3S`/`PQ3C`). Note: `Simple-IT` (`arXiv:2606.14404v2`) is intentionally NOT adopted for v2 because pure signature-free MACs lose objective slashing and transferable IBC/`BlockSync` proofs.
- **External 67-of-100 Threshold Custody (`custody_daemon.rs`):** Zero secret keys held by `pd` or `custody-coordinator`. Pinned `CustodyOperatorManifest` rejects unpinned/substituted pubkeys and epoch mismatches, derives identical threshold deposit addresses across any `t`-of-`n` online subset, fans out concurrently (`Semaphore(64)`), and persists an atomic anti-equivocation withdrawal ledger per signer (`HTTP 409` on conflicting `withdrawal_id`, idempotent retry on matching digest).
- **External `CanonicalVote` KMS (`kms_signer.rs`):** Zero raw Ed25519 consensus keys held in `pd` when configured with `kms_url + pubkey_hex`. Persists an atomic `fsync`ed watermark before returning any signature (`HTTP 409` on height/round/vote_type regression or equivocation, even after restart). `pd` cryptographically verifies every returned Ed25519 signature before committing a `SignedHeader`.
- **Characteristic-2 `one_hot` hardening (`gadgets.rs`, `tx_circuit.rs`, `poker_circuit.rs`):**
  Replaced naive `Σ b_i = 1` checks (which over $\mathbb{F}_{2^{128}}$ only enforce odd parity, allowing `[1, 1, 1]` to satisfy the constraint for `k >= 3`) with `gadgets::enforce_one_hot` (running prefix disjointness `prefix_{i-1} · b_i = 0`, zero extra witness variables, `k` constraints total). Applied to `tx_circuit.rs` balance-slot selectors (preventing multi-slot inflation at `n_slots >= 3`), vote `allowed_assets` selectors, and `poker_circuit.rs` rank/suit selectors.
- **Execution Pipeline, Block Caps & Storage Hardening (`replicated.rs`, `zoda.rs`, `tree.rs`, `r1cs_proof.rs`, `simplex_node.rs`):**
  - Hard protocol block caps (`MAX_BLOCK_PQ_TXS = 64`, `MAX_BLOCK_PQ_BYTES = 8 MiB` defaults; env-overridable via `PENUMBRA_MAX_BLOCK_PQ_TXS` / `PENUMBRA_MAX_BLOCK_PQ_BYTES`) prevent overflow spikes from triggering `NullifyVote` loops by rolling excess txs into subsequent blocks.
  - `CheckTx` `PreverifyCache` (bounded FIFO, `4096` entries) verifies incoming Ligerito proofs across the slot and rejects invalid proofs at the HTTP edge; block execution re-checks `(valid_anchors, min_security_profile)` and falls back to parallel verification on misses.
  - Deferred batched parallel `PqStateTree::recompute_range` hashes unique dirty Vision-4 parents once per block and records one end-of-block anchor root (avoiding intra-block `MAX_VALID_ANCHORS` eviction).
  - Bounded `select_layout` (`VerifierConfig` + `ZkLayout`) cache (`4096` entries) in `r1cs_proof.rs`.
  - Atomic in-place `nonverifiable_put_raw` persistence for `pq_pool/snapshot`, `compute_snapshot`, and `da_pins_snapshot` inside the same RocksDB `WriteBatch` as verifiable `pq_pool/state_root` (48 B/blk in JMT), verified against `state_commitment() == pq_pool/state_root` on restart with legacy `get_raw` fallback and dedicated FIFO async sidecar persistence.
  - Parallel ZODA DA parity shard, column-chunk, and leaf-hash encoding (`shard_words >= 4096`, bit-for-bit identical `zoda_root`).
  - Configurable Tachyon epoch length (`PENUMBRA_PQ_EPOCH_BLOCKS`, default `1800` blocks / ~1 h @ 2 s) and sliding-window HTTP rate limiters on `/faucet` (`PENUMBRA_FAUCET_RPM`, default `30`) and `/submit_tx` (`PENUMBRA_SUBMIT_RPS`, default `256`).

---

## 3. Adversarial Forgery & Regression Test Matrix

| Attack / Failure Scenario | Test / Verification | Expected Result |
|---|---|---|
| Forged R1CS transfer witness / balance / nullifier / Merkle path / all-zero witness | `penumbra-pq-pool --lib` | Rejected at prover/verifier |
| Char-2 odd-parity `[1,1,1]` multi-slot inflation / multi-rank card forgery | `enforce_one_hot_blocks_char2_odd_parity_attack`, `attack_char2_three_slot_inflation_rejected`, `attack_char2_multi_rank_multi_suit_card_rejected` | Rejected (UNSAT) |
| Forged poker showdown payout (loser claims pot) | `zkvm_escrow::tests::attack_loser_forges_settlement_and_takes_pot` | Rejected at `verify_poker_pvm_escrow` |
| Oversized proof DoS / below-floor `AdmissionPolicy` | `penumbra-pq-pool --lib` (`max_proof_bytes_for_config`, `AdmissionPolicy`) | Rejected pre-decode / pre-accept |
| Unpinned/rogue signer key substitution at 67-of-100 | `pd::custody_daemon::tests::test_67_of_100_pinned_manifest_quorum_invariance_rogue_rejection_and_equivocation` | Rejected (`66 < 67` -> `HTTP 503`) |
| Subset-dependent threshold deposit address (100/100 vs 67/100) | Same test above | Identical `zcash_unified_address` & `group_pubkey_hex` |
| Conflicting withdrawal payload reusing `withdrawal_id` | Same test above | Signer returns `HTTP 409`; coordinator fails closed `HTTP 503` |
| KMS height/round regression & double-sign across restart | `pd::kms_signer::tests::test_kms_signer_watermark_blocks_regression_double_sign_and_persists_across_restart` | `HTTP 409` before and after restart |
| Remote KMS `07-tendermint` headers vs real verifier | `pd::simplex_ibc::tests::remote_kms_simplex_headers_pass_real_07_tendermint_light_client_verifier` | `Verdict::Success` |
| `SIGKILL` crash + `BlockSync` + Bonsai epoch rollover + 4/4 continuous-height upgrade | `scripts/soak-shadow-mainnet.sh` | 4/4 bit-for-bit `app_hash` parity, `faults == 0`, `app_version == 13` |

---

## 4. Known Limitations & Non-Goals (Out of Audit Scope / External Gates)

1. **Software-rendered Doom (`zkdoom`):** Not part of Penumbra consensus or mainnet scope.
2. **External Custody Cryptographic Integration:** `custody_daemon.rs` enforces multi-operator Bonsai-160 partial attestation quorum, manifest pinning, epoch separation, and anti-equivocation ledgering. Wiring production HSM-backed Zcash Orchard FROST / future Zcash PQ Bonsai pool spending-key ceremonies remains an external multi-operator deployment ceremony.
3. **Production mTLS / WireGuard:** Local HTTP Bearer auth (`PENUMBRA_CUSTODY_RPC_TOKEN`, `PENUMBRA_KMS_RPC_TOKEN`) is constant-time and fail-closed; production validators MUST run coordinator↔signer and `pd`↔KMS traffic over private WireGuard/mTLS links (never unencrypted public internet).
4. **No Independent Audit Completed Yet:** Passing the test suite below confirms engineering conformance, NOT formal third-party cryptographic assurance.

---

## 5. One-Command Offline Reproduction

```bash
# Run all Ligerito + Penumbra unit & adversarial suites offline on pinned Rust 1.91.0
bash /home/alice/rotko/penumbra/scripts/run-audit-suite.sh

# Include the live 12-process shadow-mainnet soak & chaos drill (4 KMS + 3 custody + 1 coordinator + 4 pd)
bash /home/alice/rotko/penumbra/scripts/run-audit-suite.sh --with-soak

# Verify the zero-sorry Lean 4 formal verification suite (Penumbra v2, Lean 4.33.1, zero external deps)
cd /home/alice/rotko/penumbra/fv && lake build && lake env lean PenumbraV2/AxiomCheck.lean
```

Machine-checked Lean 4 capstone theorems in [`fv/PenumbraV2/`](file:///home/alice/rotko/penumbra/fv/PenumbraV2/) (standard axioms only, zero `sorry`):
- `GF128.packBits_injective`, `enforce_bit_sound`, `inv_or_zero_sound`, `char2_sum_eq_one_unsound`, `enforce_one_hot_sound`, `addBitsSpec_sound`, `merkle_swap_sound`
- `tx_circuit_value_conservation`, `vote_asset_membership_sound`, `poker_card_onehot_sound`
- `ValidatorSet.quorum_intersection_gt_one_third`, `ValidatorSet.simplex_accountable_safety`, `ValidatorSet.nullify_finalize_accountable_safety`, `restart_sync_grace_no_premature_nullify`
- `mainnet_policy_blocks_public_mint`, `double_spend_impossible`, `turnstile_cap_invariant`, `legacy_freeze_stops_inflow`
