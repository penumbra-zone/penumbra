# PIP-XX: Penumbra v2 Post-Quantum Shielded Pool, Simplex BFT & Ligerito HVZK Upgrade

- **Status:** Draft Proposal / Testnet Release Candidate (Live on `penumbra2-testnet`: `https://pq.penumbra2.rotko.net`, `https://veil2.rotko.net`, `https://poker.penumbra.fi`)
- **Chain Target:** `penumbra-1` (In-Place Continuous-Height Upgrade — Zero Genesis Reset, Zero IBC Channel Breakage)
- **Authors:** Rotko Networks / Penumbra v2 Contributors
- **Last Updated:** 2026-12-20

---

## 1. Executive Summary

This proposal upgrades `penumbra-1` in place to **Penumbra v2**, introducing:

1. **Coexisting Post-Quantum Shielded Pool (`penumbra-pq-pool`)** powered by a fully-arithmetized **Vision-4 algebraic-hash R1CS circuit over `GF(2^128)`** ([tx_circuit.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/tx_circuit.rs)) backed by **Ligerito (`v0.9.0`)** binary-field polynomial commitments (`GF(2^32)` limbs / `GF(2^128)` sumcheck), zero trusted setup, and zero elliptic curves inside the shielded pool.
   - **Every spend & output is constrained in-circuit** (no spot checks, zero unconstrained witness variables verified by `no_unconstrained_witness_variables`): Vision-4 key derivation (`ak = H(ask)`, `ivk = H(ak‖nk)`, `pk_d = H(ivk‖d)`), note commitment `cm = H(note)`, 24-level Merkle membership to public `anchor`, canonical nullifier `nf = H(nk‖cm)`, non-spending governance/LQT vote proofs (`amount == voting_power`, `asset ∈ allowed_assets`, `H_vote(nk, scope, cm)`), and 72-bit per-asset integer value balance with carry-out = 0 enforcement.
   - **Full Honest-Verifier Zero-Knowledge (`penumbra2-r1cs-v3-hvzk`, [r1cs_proof.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/r1cs_proof.rs))** with telescoping characteristic-2 zerocheck masking, 3 virtual blinding rows, and full-rank `eval_rounds` blinding.
   - **Constant-Time & Side-Channel Hardening**: Branchless SWAR `spread_bits_u64` + Itoh–Tsujii `GF(2^128)` inversion (removing the 57 KB secret-indexed lookup table; `penumbra_pq_wasm_bg.wasm` = `817 KiB` with grinding + `AdmissionPolicy` + pre-decode byte caps), `OsRng` everywhere, branchless `decompose`, volatile zeroization of spend/blinding secrets, and uniform 160-bit Bonsai signatures.
   - **Measured Performance (1-in-2-out HVZK transfer, release, Binary-Jolt query grinding + `AdmissionPolicy`):** `16,119` R1CS constraints, `13,348` witness variables, `log 17`:
     - `Classical100` (`Release100`): `grind=0` (`121Q`) `93.0 KB` → `grind=12` default (`108Q`) **`85.1 KB`** (`~117 ms` prove / `~20 ms` verify) → `grind=16` (`103Q`) **`82.7 KB`**.
     - `Qrom128` (`Release128`): `grind=0` (`155Q`) `112.5 KB` → `grind=12` default (`140Q`) **`104.5 KB`** (`~93 ms` prove / `~21 ms` verify) → `grind=16` (`135Q`) **`102.0 KB`**.
2. **Consensus-Only `penumbra-1` → `penumbra-2` Burn Migration Channel**: Value moves from v1 to v2 strictly by burning fungible assets on v1 via an ordinary `Ics20Withdrawal` to reserved channel `channel-18446744073709551615` (`PQ_MIGRATION_CHANNEL`), queued in Cnidarium (`pq_pool/ibc_v1_mints/recv/...`) and minted deterministically by consensus (`consensus_mint_ibc_note`). Governance controls the migration cutoff via `shieldedPoolParams.pqMigrationDeadlineHeight`.
3. **Atomic Single-WriteBatch Cnidarium JMT State Commitment & Canonical Determinism**: Every block rolls the Tachyon epoch *before* commit and writes `pq_pool/{state_root,note_count,epoch,snapshot,compute_snapshot,da_pins_snapshot}` inside the exact same RocksDB `StateDelta` as `Header.app_hash`. All 16 serialized `HashSet` fields in `PqShieldedPool` use canonical `BTreeSet` for bit-for-bit multi-process JMT determinism.
4. **Replicated Multi-Process 2-Second Simplex BFT + ZODA DA (`replicated.rs` + `pq_transport.rs`)**:
   - One isolated-secret validator per OS process (`pd pq-keygen` + `pd simplex-start --validator-index ... --validator-seed-file ... --validators-public-file ...`) communicating over persistent mutually Bonsai-authenticated `ML-KEM-768 + X25519 + ChaCha20-Poly1305` streams (`PQ3S`/`PQ3C`) with stake-weighted `> 2/3` quorum, dynamic `app.cometbft_validator_updates()` propagation into both Simplex & the `07-tendermint` IBC bridge, per-peer rate limits, and `GET /consensus/validators`.
   - Crash-safe `fsync`ed anti-equivocation high-water mark (`replicated_hwm.postcard`), async `spawn_blocking` Bonsai-signed `EpochAnnounce` epoch-tree rollover, cryptographically verified crash-restart `BlockSync`, and slashable equivocation fault evidence (`DoubleNotarize`, `NullifyAndFinalize` → `GET /consensus/faults`).
   - Validators co-sign Tendermint `CanonicalVote`s over finalized Simplex headers (`Header(H+1).app_hash == JMT(H)`), preserving live Cosmos IBC channels (`Osmosis`, `Noble`, `Celestia`, `Injective`, `Neutron`) with zero counterparty upgrades.
5. **Continuous-Height Governance Upgradeability (`pd migrate simplex-upgrade`)**:
   - `pd simplex-start` enforces `App::is_ready` on boot and halts consensus deterministically when Penumbra governance executes an `UpgradePlan` (`is_chain_halted() == true`), exposing live telemetry on `GET /upgrade/status`.
   - `pd migrate simplex-upgrade --home <data_dir>` verifies `pq_pool/snapshot` JMT integrity, bumps `app_version`, clears the halt bit *without* resetting block height or requiring a CometBFT genesis ceremony, and writes a cross-checkable `upgrade_receipt.json`.
6. **External Multi-Operator Threshold Custody Daemon (`pd custody-node`, `pd custody-keygen`, keyless `pd custody-coordinator`) & External `CanonicalVote` KMS (`pd kms-signer`, `pd kms-keygen`)**:
   - In `mainnet_mode` or `replicated-p2p` mode, `pd` refuses to load/create any single-process Zcash Orchard `sk` (`HTTP 503` when unconfigured) and delegates deposit-address derivation & status over authenticated HTTP (`PENUMBRA_CUSTODY_RPC_URL` + `PENUMBRA_CUSTODY_RPC_TOKEN`) to a stateless, keyless coordinator enforcing a **pinned `CustodyOperatorManifest`**, `custody_epoch` domain separation, subset-invariant threshold deposit addresses, bounded concurrent fan-out (`Semaphore(64)` — tested at **67-of-100**), and persisted (`fsync`ed) per-signer anti-equivocation withdrawal ledgers (`HTTP 409` on conflicting `withdrawal_id`).
   - Validators can offload Ed25519 `CanonicalVote` signing to standalone `pd kms-signer` daemons (`kms_url + pubkey_hex` in `PENUMBRA_VALIDATOR_KEYS_FILE`) with `chmod 0600` keys, constant-time Bearer auth, atomic `fsync`ed anti-double-sign watermarks, and a bounded 64-entry recent idempotent vote cache (so `pd` holds zero raw Ed25519 consensus keys in memory and `BlockSync` replay maintains deterministic `last_block_id` continuity).
   - **L1 Quantum-Upgrade Resilience Note:** Native Penumbra v2 assets (`UM`, PQ-native escrows/markets) have zero elliptic-curve dependencies. Zcash's shielded pool (`Ironwood`/hash-derived key tree) retains quantum-recoverability properties for single-seed keys, though any threshold bridge vault must preserve hash-based recovery commitments (`share_commitment_hex`) across backend transitions (`orchard-frost` → `zcash-pq-bonsai`). Legacy Bitcoin ECDSA/Taproot UTXOs have no built-in hash-preimage recovery and should remain capped or deferred until L1 PQ output sweeps activate.

---

## 2. Mainnet Security Invariants (Hard Enforcement on `chain_id == "penumbra-1"`)

When `pd simplex-start` detects `chain_id == "penumbra-1"` (or `PENUMBRA_MAINNET_MODE=1`):

| Invariant | Enforcement Point | Behavior |
|---|---|---|
| **Mandatory `Qrom128` Profile** | `PqShieldedPool.min_security_profile` | Rejects `Classical100` (`q=148`) proofs with `SecurityProfileTooLow`. |
| **Consensus-Only Privileged Mints** | `TxApplyPolicy::mainnet()` on `/submit_tx` | Rejects public `PoolMigrateIn`, `FrostBridgeMint`, `IbcV1Mint`, `IbcV1TimeoutRefund`, `IbcV2EvmMint` with `UnauthorizedPrivilegedMint`. |
| **Fail-Closed Validator Keys & External Custody** | `simplex_node.rs` boot guards | Refuses to boot (`exit 1`) if `PENUMBRA_VALIDATOR_KEYS_FILE` is unset; disables single-process Zcash Orchard `sk` (`HTTP 503` on `/escrow/zcash-address`). |
| **Mutually Bonsai-Authenticated PQ3 P2P** | `pq_transport.rs` + `replicated.rs` | Rejects unauthenticated/imposter peers during `PQ3S`/`PQ3C` handshake; enforces per-peer frame/byte rate limits and `fsync`ed anti-equivocation HWM. |
| **Unbonding Maturity & DEX Swap Verification** | `TxApplyPolicy::mainnet()` | Rejects immature `StakeUndelegateClaim` and unrecorded `DexSwapClaim`. |
| **10% Rolling Turnstile Circuit Breaker** | `pq_pool.turnstile_window_bps = 1000` | Automatically halts legacy-to-PQ migration if cumulative migrations in one epoch exceed 10% of the asset cap. |
| **Production API Lockdown & DA Quotas** | `simplex_node.rs` router | Disables all devnet mutation routes (`/faucet`, `/migrate/pool`, `/escrow/deposit`, etc.); enforces DA anti-reupload (`409`) and 256 MiB quota (`507`). |
| **Governance `UpgradePlan` Halt Gate** | `simplex_node.rs` + `simplex_upgrade.rs` | Halts cleanly at governance `UpgradePlan` height and refuses restart until `pd migrate simplex-upgrade` clears the halt bit. |
| **`EscrowZkSettle` (Sound Vision-4 R1CS Gate)** | `pool.rs` + `poker_circuit.rs` + `zkvm_escrow.rs` | Enabled **only** for verdicts with `sound_r1cs_verified == true` backed by the Vision-4 R1CS 7-card Texas Hold'em showdown circuit (`5,115` constraints, `log 16`, `89.8 KB`, `46.4 ms` prove, `6.9 ms` verify under `Release128` + `grind=12`, zero free witness vars, `200/200` parity vs `poker-pvm`). Legacy/unverified verdicts are unconditionally rejected. |

---

## 3. Mandatory Pre-Mainnet Sign-Off Gates (Before On-Chain Governance Vote)

Before submitting this PIP to a live `penumbra-1` mainnet governance vote with real funds at risk, the following **3 external / multi-operator gates** MUST be completed:

1. **Independent Cryptography Audit:** Formal third-party review using the self-contained audit brief ([penumbra2-crypto-audit-brief.md](file:///home/alice/rotko/penumbra/docs/audit/penumbra2-crypto-audit-brief.md)) and one-command offline reproduction suite ([run-audit-suite.sh](file:///home/alice/rotko/penumbra/scripts/run-audit-suite.sh)), covering the Vision-4 R1CS circuit ([vision.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/vision.rs), [gadgets.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/gadgets.rs), [tx_circuit.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/tx_circuit.rs), [poker_circuit.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/poker_circuit.rs)), the full-HVZK masked zerocheck ([r1cs_proof.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/r1cs_proof.rs)), constant-time `GF(2^128)` inversion, uniform 160-bit Bonsai signatures, and Ligerito v0.9.0 query grinding + `AdmissionPolicy`.
2. **Multi-Day Multi-Machine Validator Soak & Dynamic Staking Set Wiring:** Multi-operator shadow-mainnet rehearsal across independent machines (automated baseline in [soak-shadow-mainnet.sh](file:///home/alice/rotko/penumbra/scripts/soak-shadow-mainnet.sh)) exercising Bonsai epoch rollovers, live governance `UpgradePlan` halt + `pd migrate simplex-upgrade`, dynamic `app.cometbft_validator_updates()` validator-set transitions, external `pd kms-signer` HSM/KMS `CanonicalVote` signing over WireGuard/mTLS, and uninterrupted Osmosis/Noble/Celestia `07-tendermint` IBC relayer continuity.
3. **External Multi-Operator Threshold Custody Service:** Deploy the distributed 67-of-100 pinned-manifest threshold custody service across independent mainnet operators (`PENUMBRA_CUSTODY_RPC_URL` + `--manifest`) for Zcash & Bitcoin vaults (aligned with Zcash's post-quantum Bonsai/recoverability roadmap; keeping legacy Bitcoin ECDSA/Taproot vaults capped until L1 PQ outputs activate).

---

## 4. In-Place Continuous-Height Mainnet Cutover Runbook (Zero IBC Downtime)

### 4.1 Pre-Upgrade Parameter Adjustments (Required Before Block-Time Reduction)
Reducing target block time from **5s → 2s** (`2.5×` faster block height cadence) directly affects height-based staking and IBC light-client timers:

1. **Scale `stake.unbonding_delay` / `epoch_duration` by `2.5×`** via governance parameter-change proposal *prior* to cutover so wall-clock unbonding remains `>= 21 days`.
2. **Verify Counterparty `07-tendermint` `trusting_period`**: Confirm `trusting_period <= 2/3 * wall_clock_unbonding_period` on Osmosis (`channel-0`), Noble (`channel-2`), Celestia (`channel-4`), Injective, and Cosmos Hub.
3. **Generate Isolated Validator PQ Keys**: Each operator runs `pd pq-keygen --validator-id <idx> --seed-out /etc/penumbra/validator.secret` (`chmod 0600`) and shares only its public entry (`validator_id`, `epoch_root`, 40-byte `bonsai_pk_hex`) to assemble `validators-public.json`.
4. **Preserve Validator Ed25519 Keys**: Retain CometBFT Ed25519 consensus keys so `validators_hash` stays continuous across `H_upgrade`.

### 4.2 Upgrade Height (`H_upgrade`) Cutover Procedure
1. **Halt Legacy `pd` + `cometbft` cleanly at `H_upgrade`** (standard Penumbra governance `UpgradePlan`).
2. **Run In-Place Continuous-Height Migration**:
   ```bash
   pd migrate --home /var/lib/penumbra simplex-upgrade --target-app-version 13
   cat /var/lib/penumbra/upgrade_receipt.json
   ```
   All operators verify bit-for-bit identical `post_upgrade_root_hash` and `pre_upgrade_height == H_upgrade`.
3. **Export Final CometBFT Block Header (`H_upgrade`)** into `<data_dir>/simplex_ibc_checkpoint.json` so `Header(H_upgrade + 1).last_block_id == BlockId(H_upgrade)` and `Header(H_upgrade + 1).app_hash == JMT(H_upgrade)`.
4. **Start Replicated `pd simplex-start`** against the migrated RocksDB directory:
   ```bash
   export PENUMBRA_MAINNET_MODE=1
   export PENUMBRA_VALIDATOR_KEYS_FILE=/etc/penumbra/validator_keys.json   # chmod 0600
   export PENUMBRA_CUSTODY_RPC_URL=https://custody.internal.example
   pd simplex-start \
     --home /var/lib/penumbra \
     --chain-id penumbra-1 \
     --slot-ms 2000 \
     --validator-index <idx> \
     --p2p-bind 0.0.0.0:26656 \
     --peers <ordered_validator_p2p_addrs> \
     --validator-seed-file /etc/penumbra/validator.secret \
     --validators-public-file /etc/penumbra/validators-public.json
   ```
5. **Verify Live Continuity Checklist**:
   - [ ] `GET /status` and `GET /upgrade/status` advance `height > H_upgrade`, `chain_halted: false`, `Qrom128` active.
   - [ ] `GET /consensus/faults` reports `count: 0`.
   - [ ] `POST /faucet` returns `HTTP 404` and `GET /escrow/zcash-address?recipient=test` returns `HTTP 503` (devnet lockdown & external custody gate confirmed).
   - [ ] `hermes health-check` against `:26658` passes; `hermes update client` succeeds on Osmosis, Noble, and Celestia without expiry or misbehavior.

---

## 5. Verification Matrix (Measured 2026-12-20)

| Suite / Drill | Command / Target | Result |
|---|---|---|
| Ligerito PCS + Query Grinding + `AdmissionPolicy` + Constant-Time `GF(2^128)` | `ligerito --lib --features postcard-serde`, `no_std verifier-only`, `ligerito-binary-fields`, `ligerito-wots`, `ligerito-vm` | **55 / 55**, **`no_std` OK**, **`13 / 13`**, **`9 / 9`**, Zafu WASM = **`817 KiB`** (`wasm-opt`) |
| PQ Shielded Pool (Vision-4 R1CS, Grinded Full HVZK, `poker_circuit`, Canonical `BTreeSet`, Forgery Rejections) | `cargo test --offline --release -p penumbra-pq-pool --lib` | **41 / 41 PASSED** (1 ignored) |
| Replicated Simplex BFT (Stake-Weighted Quorum, PQ3 Bonsai Transport, Sound `EscrowZkSettle`, ZODA, QMDB) | `cargo test --offline --release -p penumbra-consensus-simplex --lib -- --test-threads=4` | **38 / 38 PASSED** |
| `pd` on Pinned Rust `1.91.0` (67-of-100 Pinned-Manifest Custody, Anti-Equivocation Ledger, `kms_signer` Watermark + Recent Cache, Remote KMS `07-tendermint` `ProdVerifier`, `simplex-upgrade`) | `cargo test --offline --release -p pd --lib` | **19 / 19 PASSED** (`5.00s`) |
| Live **12-OS-Process** Shadow-Mainnet Soak & Chaos Drill (`scripts/soak-shadow-mainnet.sh`) | 4 `pd kms-signer` + 3 `pd custody-node` + 1 keyless `pd custody-coordinator` (`--manifest`, `2-of-3 zcash-pq-bonsai`) + 4 isolated `pd simplex-start` (`PENUMBRA_MAINNET_MODE=1`) | **PASSED (4/4 BIT-FOR-BIT PARITY, `41s`)**: Phase 1 (`height=8, app_hash=8bf63748..., zpqtest1..., kms0_watermark=8, faults=0`), Phase 2 `SIGKILL` + `BlockSync` (`height=16, app_hash=f5e27b7d..., faults=0`), Phase 3 Bonsai `EpochTree` rollover (`view=69, height=67, app_hash=e6069b6d..., faults=0`), Phase 4 4/4 `pd migrate simplex-upgrade --target-app-version 13` (`post_root=0986d85d..., height=71, app_hash=f791f1df..., app_version=13, faults=0`) |
| Audit Readiness Package | `docs/audit/penumbra2-crypto-audit-brief.md` + `scripts/run-audit-suite.sh` | **READY** (one-command offline reproduction) |
| Live Testnet Deployment (`bkk07` CT 1120) | `penumbra2-{pd,veil,syndicate,poker,qa}` | **5/5 `active`**, height `107,227+`, all 18 public endpoints **HTTP 200** |
