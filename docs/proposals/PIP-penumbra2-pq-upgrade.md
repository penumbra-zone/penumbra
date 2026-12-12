# PIP-XX: Penumbra v2 Post-Quantum Shielded Pool, Simplex BFT & Ligerito HVZK Upgrade

- **Status:** Release Candidate (Testnet Live on `penumbra2-testnet` / `veil2.rotko.net` / `poker.penumbra.fi`)
- **Chain Target:** `penumbra-1` (In-Place Upgrade — Zero Genesis Reset, Zero IBC Channel Breakage)
- **Authors:** Rotko Networks / Penumbra v2 Contributors

---

## 1. Executive Summary

This proposal upgrades `penumbra-1` in place to **Penumbra v2**, introducing:

1. **Coexisting Post-Quantum Shielded Pool (`penumbra-pq-pool`)** powered by **Ligerito (`v0.9.0`)** binary-field polynomial commitments (`GF(2^32)` trace / `GF(2^128)` sumcheck) with **QROM-128** (`num_queries = 220`, ~138 KB proofs, ~23 ms native prove, ~1.5 ms verify), zero trusted setup, and zero elliptic curves inside the shielded pool.
2. **Commit-Then-Sumcheck-Then-Open R1CS Binding**: Ligerito's initial commitment `cm0_root` is absorbed into Fiat-Shamir *before* ZeroCheck challenges `(τ, r)` are derived, and `(Ã(r), B̃(r), C̃(r))` + all public inputs are opened directly against `cm0_root` via `LinearClaim`s glued into Ligerito's main sumcheck.
3. **Unlinkable Diversified Bech32m Addresses (`penumbra21...`)** (`pk_d = BLAKE3(ivk || diversifier)`), read-only `PqFullViewingKey` background note scanning (`/pq/notes`), multi-input spending/consolidation (up to 8 inputs per Ligerito proof), and per-attempt CSPRNG `auth_nonce` WOTS+C keys (zero same-epoch retry reuse).
4. **2-Second Simplex BFT + ZODA DA with Native `07-tendermint` IBC v1 Continuity**: Validators co-sign Tendermint `CanonicalVote`s over each finalized Simplex block, preserving every live Cosmos IBC channel (`Osmosis channel-0`, `Noble channel-2`, `Celestia channel-4`, `Injective`, `Neutron`) with zero counterparty upgrades.
5. **Atomic Cnidarium JMT State Root Commitment**: Every block writes `pq_pool/state_root`, `pq_pool/note_count`, and `pq_pool/epoch` directly into the block's `StateDelta` before `app.commit(storage)`, authenticating `PqShieldedPool` inside `Header.app_hash`.
6. **Quantum-Recoverable 67-of-100 FROST Custody (Zcash Orchard `opZEC` + Bitcoin Taproot `pBTC`)**: Live compact-block `zidecar` Orchard/Ironwood scanner with per-user diversified Zcash Unified Addresses (`u1...`), cryptographic `cmx` verification, nullifier dedup, and Q-day `GF(2^32)` Shamir + Ligerito `Qrom128` recovery.

---

## 2. Mainnet Security Invariants (Hard Enforcement on `chain_id == "penumbra-1"`)

When `pd simplex-start` detects `chain_id == "penumbra-1"` (or `PENUMBRA_MAINNET_MODE=1`):

| Invariant | Enforcement Point | Behavior |
|---|---|---|
| **Mandatory `Qrom128` Profile** | `PqShieldedPool.min_security_profile` | Rejects `Classical100` (`q=148`) proofs with `SecurityProfileTooLow`. |
| **Consensus-Only Privileged Mints** | `TxApplyPolicy::mainnet()` on `/submit_tx` | Rejects public `PoolMigrateIn`, `FrostBridgeMint`, `IbcV1Mint`, `IbcV1TimeoutRefund`, `IbcV2EvmMint` with `UnauthorizedPrivilegedMint`. |
| **Unbonding Maturity** | `TxApplyPolicy::mainnet().min_unbonding_epochs` | Rejects immature `StakeUndelegateClaim` until `current_epoch >= start_epoch + min_unbonding_epochs`. |
| **DEX Swap Output Verification** | `TxApplyPolicy::mainnet().require_recorded_swap_output` | Rejects `DexSwapClaim` unless a recorded `BatchSwapOutputData` exists. |
| **10% Rolling Turnstile Circuit Breaker** | `pq_pool.turnstile_window_bps = 1000` | Automatically halts legacy-to-PQ migration if cumulative migrations in one epoch exceed 10% of the asset cap; atomic rollback on reject. |
| **Production API Lockdown** | `simplex_node.rs` router | Disables all devnet/admin mutation routes (`/faucet`, `/migrate/pool`, `/escrow/deposit`, `/escrow/withdraw`, `/evm/deposit`, `/evm/withdraw`, `/ibc/v1/freeze_legacy`, `/ibc/v1/reset_breaker`). |
| **Atomic JMT Commitment** | `App::commit_pq_pool_state_root` | Writes `pq_pool/state_root` into Cnidarium JMT every block before commit. |
| **IBC Restart Continuity** | `SimplexTendermintBridge::{save,load}_checkpoint` | Persists `last_block_id`, `last_commit_hash`, and `last_committed_app_hash` atomically across restarts. |

---

## 3. In-Place Mainnet Cutover Runbook (Zero IBC Downtime)

### 3.1 Pre-Upgrade Parameter Adjustments (Required Before Block-Time Reduction)
Reducing target block time from **5s → 2s** (`2.5×` faster block height cadence) directly affects height-based staking and IBC light-client timers:

1. **Scale `stake.unbonding_delay` by `2.5×`** via governance parameter change proposal *prior* to cutover (e.g., if `unbonding_delay = 2 epochs` at `71,900 blocks/epoch`, scale `epoch_duration` by `2.5×` so wall-clock unbonding remains `>= 21 days`).
2. **Verify Counterparty `07-tendermint` `trusting_period`**: Confirm `trusting_period <= 2/3 * wall_clock_unbonding_period` on Osmosis (`channel-0`), Noble (`channel-2`), Celestia (`channel-4`), Injective, and Cosmos Hub.
3. **Export Active Validator Ed25519 Keys**: Each validator preserves its existing CometBFT `priv_validator_key.json` Ed25519 key (configured via `PENUMBRA_VALIDATOR_KEYS_FILE` / HSM signer) so `validators_hash` stays continuous across the upgrade height `H_upgrade`.

### 3.2 Upgrade Height (`H_upgrade`) Cutover Procedure
1. **Halt Legacy `pd` + `cometbft` cleanly at `H_upgrade`** (standard Penumbra governance `UpgradePlan`).
2. **Snapshot RocksDB + Export Final CometBFT Block Header (`H_upgrade`)**:
   - Record `(block_id, commit_hash, app_hash = JMT(H_upgrade))` into `<data_dir>/simplex_ibc_checkpoint.json` so `Header(H_upgrade + 1).last_block_id == BlockId(H_upgrade)` and `Header(H_upgrade + 1).app_hash == JMT(H_upgrade)`.
3. **Configure Production Environment**:
   ```bash
   export PENUMBRA_MAINNET_MODE=1
   export PENUMBRA_VALIDATOR_KEYS_FILE=/etc/penumbra/validator_keys.json   # chmod 0600
   export ZCASH_NETWORK=main
   export ZCASH_ZIDECAR_URL=http://10.7.0.201:50051
   ```
4. **Start `pd simplex-start`** against the existing Cnidarium RocksDB directory (`--chain-id penumbra-1 --slot-ms 2000`).
5. **Verify Live Continuity Checklist**:
   - [ ] `GET /status` reports `height > H_upgrade`, `pq_pool_state_root` non-zero, and `Qrom128` active.
   - [ ] `POST /faucet` and `POST /migrate/pool` return `HTTP 404` (devnet lockdown confirmed).
   - [ ] `POST /submit_tx` with a synthetic `PoolMigrateIn` returns `UnauthorizedPrivilegedMint`.
   - [ ] `hermes health-check` against `:26658` passes cleanly; `hermes update client` succeeds on Osmosis, Noble, and Celestia without client expiry or misbehavior.
   - [ ] `GET /escrow/info` reports `zcash_network: "main"`, `zcash_unified_address: "u1..."`, and `zcash_scanner_connected: true`.

### 3.3 Emergency Governance Procedures
- **Turnstile Circuit Breaker Trip (`TurnstileBreakerTripped`)**: Legacy-to-PQ migration pauses automatically while all PQ-native spends, swaps, LP positions, staking, and IBC transfers continue unaffected. Reset strictly via on-chain governance proposal after incident audit.
- **Quantum Emergency (`FreezeLegacyPool`)**: Rapid governance proposal freezes the legacy Groth16/Decaf377 shielded pool (`legacy_v1_frozen = true`). Legitimate legacy holders recover funds cleanly into `penumbra-2` via post-quantum Ligerito `seed`-preimage proofs (`QRC`), while quantum attackers who only forged Decaf377 discrete logs cannot steal frozen notes.

---

## 4. Verification Matrix

| Suite | Command | Result |
|---|---|---|
| Ligerito PCS + Post-Commit `LinearClaim`s | `cargo test --offline --release -p ligerito --lib` | **52 / 52 PASSED** |
| PQ Shielded Pool (Gates 1 & 2, Bound R1CS, Diversified Bech32m, Mainnet Policy) | `cargo test --offline --release -p penumbra-pq-pool --lib` | **9 / 9 PASSED (0.28s)** |
| Simplex BFT + ZODA + QMDB + FROST + zkVM Escrow | `cargo test --offline --release -p penumbra-consensus-simplex --lib` | **29 / 29 PASSED (21.3s)** |
| `pd` `07-tendermint` Checkpoint Continuity + Zcash Orchard Scanner | `cargo test --offline -p pd --lib` | **PASSED** |
| Zafu Extension WASM Prover + Multi-Input + Viewing-Key Scanner | `npx vitest run src/penumbra/pq-wallet.test.ts` | **5 / 5 PASSED (0.99s)** |
