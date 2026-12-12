# PIP-XX: Penumbra v2 Post-Quantum Shielded Pool, Simplex BFT & Ligerito HVZK Upgrade

- **Status:** Draft Proposal / Testnet Release Candidate (Live on `penumbra2-testnet`: `https://pq.penumbra2.rotko.net`, `https://veil2.rotko.net`, `https://poker.penumbra.fi`)
- **Chain Target:** `penumbra-1` (In-Place Upgrade — Zero Genesis Reset, Zero IBC Channel Breakage)
- **Authors:** Rotko Networks / Penumbra v2 Contributors
- **Last Updated:** 2026-12-13

---

## 1. Executive Summary

This proposal upgrades `penumbra-1` in place to **Penumbra v2**, introducing:

1. **Coexisting Post-Quantum Shielded Pool (`penumbra-pq-pool`)** powered by a fully-arithmetized **Vision-4 algebraic-hash R1CS circuit over `GF(2^128)`** ([tx_circuit.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/tx_circuit.rs)) backed by **Ligerito (`v0.9.0`)** binary-field polynomial commitments (`GF(2^32)` limbs / `GF(2^128)` sumcheck), zero trusted setup, and zero elliptic curves inside the shielded pool.
   - **Every spend & output is constrained in-circuit** (no spot checks, zero unconstrained witness variables verified by `no_unconstrained_witness_variables`): Vision-4 key derivation (`ak = H(ask)`, `ivk = H(ak‖nk)`, `pk_d = H(ivk‖d)`), note commitment `cm = H(note)`, 24-level Merkle membership to public `anchor`, canonical nullifier `nf = H(nk‖cm)`, non-spending governance/LQT vote proofs (`amount == voting_power`, `asset ∈ allowed_assets`, `H_vote(nk, scope, cm)`), and 72-bit per-asset integer value balance with carry-out = 0 enforcement.
   - **Verifier-Synthesized Sparse Matrices + Ligerito Binding**: Prover and verifier run the exact same synthesizer from public transaction data only; Ligerito commits the witness `z` *before* sampling Fiat-Shamir challenges `(τ, ρ, r)` and verifies `(Az)~(r), (Bz)~(r), (Cz)~(r)` directly via verifier-derived dense `LinearClaim`s.
   - **Full Honest-Verifier Zero-Knowledge (`penumbra2-r1cs-v3-hvzk`, [r1cs_proof.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/r1cs_proof.rs))**:
     - Zerocheck rounds are masked by `H(X) = F(X) + ρ·R(X)` with characteristic-2 telescoping polynomial `R(X) = Σ_l P_l(X_l) · Π_{k>l}(1 + X_k)` (`P_l(0) + P_l(1) = 0`), opened via a 4th linear claim;
     - Final evaluations `(a_r, b_r, c_r)` are blinded to uniform `F^3` (`sd ≤ 3m/2^{128}`) via three virtual blinding rows `(b_a, 0, 0)`, `(0, b_b, 0)`, `(b_u, b_v, b_u·b_v)`;
     - Ligerito's `initial_k` column-folding `eval_rounds` are blinded to uniform by `num_groups ≥ 2` groups of 4 random `GF(2^32)` rows combined via `β_0..β_3` with independent Fiat-Shamir weights `γ_{g,col}` (verified full rank `2k + 1` over `GF(2^128)`).
   - **Measured Performance (1-in-2-out HVZK transfer, release):** `16,119` R1CS constraints, `13,348` witness variables, `log 16`, `165 KB` proof, `~211 ms` native prove, `~30 ms` native verify (`~1.7 s` browser WASM prove).
2. **Consensus-Only `penumbra-1` → `penumbra-2` Burn Migration Channel**: Value moves from v1 to v2 strictly by burning fungible assets on v1 via an ordinary `Ics20Withdrawal` to reserved channel `channel-18446744073709551615` (`PQ_MIGRATION_CHANNEL`), queued in Cnidarium (`pq_pool/ibc_v1_mints/recv/...`) and minted deterministically by consensus (`consensus_mint_ibc_note`). Public `PoolMigrateIn` is refused under both mainnet and devnet policies; governance controls the migration cutoff via `shieldedPoolParams.pqMigrationDeadlineHeight`.
3. **Unlinkable 48-Byte Diversified Addresses (`penumbra2_...` / Bech32m `penumbra21...`)**, read-only `PqFullViewingKey` note scanning (`/pq/notes`), multi-input consolidation (up to 8 inputs per proof), and per-attempt CSPRNG `auth_nonce` WOTS+C keys.
4. **Atomic Single-WriteBatch Cnidarium JMT State Commitment**: Every block rolls the Tachyon epoch *before* commit and writes `pq_pool/state_root`, `pq_pool/note_count`, `pq_pool/epoch`, `pq_pool/snapshot`, and `pq_pool/compute_snapshot` inside the exact same RocksDB `StateDelta` as `Header.app_hash`. On boot, `pd` hydrates directly from Cnidarium JMT and verifies `restored.state_commitment() == pq_pool/state_root`.
5. **2-Second Simplex BFT + ZODA DA with `07-tendermint` IBC v1 Continuity**: Validators co-sign Tendermint `CanonicalVote`s over finalized Simplex headers (`Header(H+1).app_hash == JMT(H)`), preserving live Cosmos IBC channels (`Osmosis channel-0`, `Noble channel-2`, `Celestia channel-4`, `Injective`, `Neutron`) with zero counterparty upgrades.
6. **Quantum-Recoverable 67-of-100 FROST Custody (Zcash Orchard `opZEC` + Bitcoin Taproot `pBTC`)**: Live compact-block `zidecar` Orchard/Ironwood scanner (`zcash_scanner.rs`) with per-user diversified Zcash Unified Addresses, cryptographic `cmx` verification, nullifier dedup, and Q-day `GF(2^32)` Shamir + Ligerito `Qrom128` recovery.

---

## 2. Mainnet Security Invariants (Hard Enforcement on `chain_id == "penumbra-1"`)

When `pd simplex-start` detects `chain_id == "penumbra-1"` (or `PENUMBRA_MAINNET_MODE=1`):

| Invariant | Enforcement Point | Behavior |
|---|---|---|
| **Mandatory `Qrom128` Profile** | `PqShieldedPool.min_security_profile` | Rejects `Classical100` (`q=148`) proofs with `SecurityProfileTooLow`. |
| **Consensus-Only Privileged Mints** | `TxApplyPolicy::mainnet()` on `/submit_tx` | Rejects public `PoolMigrateIn`, `FrostBridgeMint`, `IbcV1Mint`, `IbcV1TimeoutRefund`, `IbcV2EvmMint` with `UnauthorizedPrivilegedMint`. |
| **Fail-Closed Validator Keys** | `simplex_node.rs` boot guard | Refuses to boot (`exit 1`) if `PENUMBRA_VALIDATOR_KEYS_FILE` is unset (unless `PENUMBRA_ALLOW_DEVNET_KEYS=1` for local rehearsals). |
| **Unbonding Maturity** | `TxApplyPolicy::mainnet().min_unbonding_epochs` | Rejects immature `StakeUndelegateClaim` until `current_epoch >= start_epoch + min_unbonding_epochs`. |
| **DEX Swap Output Verification** | `TxApplyPolicy::mainnet().require_recorded_swap_output` | Rejects `DexSwapClaim` unless a recorded `BatchSwapOutputData` exists. |
| **10% Rolling Turnstile Circuit Breaker** | `pq_pool.turnstile_window_bps = 1000` | Automatically halts legacy-to-PQ migration if cumulative migrations in one epoch exceed 10% of the asset cap; atomic rollback on reject. |
| **Production API Lockdown** | `simplex_node.rs` router | Disables all devnet/admin mutation routes (`/faucet`, `/migrate/pool`, `/escrow/deposit`, `/escrow/withdraw`, `/evm/deposit`, `/evm/withdraw`, `/ibc/v1/freeze_legacy`, `/ibc/v1/reset_breaker`). |
| **Atomic JMT Commitment & Recovery** | `App::commit_pq_pool_state_root` + boot verifier | Writes `pq_pool/{state_root,note_count,epoch,snapshot,compute_snapshot}` in one RocksDB WriteBatch before `app.commit()`; verifies `state_commitment() == pq_pool/state_root` on startup. |
| **`EscrowZkSettle` Disabled** | `ESCROW_ZK_SETTLE_ENABLED = false` | Stays disabled until backed by a real sound zkVM execution proof. |

---

## 3. Mandatory Pre-Mainnet Sign-Off Gates (Before On-Chain Governance Vote)

Before submitting this PIP to a live `penumbra-1` mainnet governance vote with real funds at risk, the following **3 external / multi-operator gates** MUST be completed:

1. **Independent Cryptography Audit:** Formal third-party review of the Vision-4 R1CS circuit ([vision.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/vision.rs), [gadgets.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/gadgets.rs), [tx_circuit.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/tx_circuit.rs)), the full-HVZK masked zerocheck ([r1cs_proof.rs](file:///home/alice/rotko/penumbra/crates/pq/pq-pool/src/r1cs_proof.rs)), and Ligerito v0.9.0 linear-claim opening.
2. **Distributed Multi-Node Validator Runtime Wiring:** While 7-node TCP P2P Simplex BFT + ZODA + offline-leader `NullifyVote` is implemented and tested in [p2p.rs](file:///home/alice/rotko/penumbra/crates/pq/consensus-simplex/src/p2p.rs), `pd simplex-start` currently executes the 7 validator signers in-process for testnet. Mainnet requires running 1 validator per node over the X25519+ML-KEM-768 P2P transport, syncing validator set changes dynamically from `app.cometbft_validator_updates()`, and signing `CanonicalVote`s from per-validator HSM/KMS keys.
3. **Multi-Operator FROST DKG Ceremony & Public Incentivized Testnet:** Live distributed 67-of-100 DKG across independent mainnet validators (replacing single-process devnet keygen for Zcash Orchard & Bitcoin Taproot vaults) plus a sustained multi-validator shadow-mainnet rehearsal preserving live Osmosis/Noble/Celestia `07-tendermint` clients.

---

## 4. In-Place Mainnet Cutover Runbook (Zero IBC Downtime)

### 4.1 Pre-Upgrade Parameter Adjustments (Required Before Block-Time Reduction)
Reducing target block time from **5s → 2s** (`2.5×` faster block height cadence) directly affects height-based staking and IBC light-client timers:

1. **Scale `stake.unbonding_delay` / `epoch_duration` by `2.5×`** via governance parameter-change proposal *prior* to cutover so wall-clock unbonding remains `>= 21 days`.
2. **Verify Counterparty `07-tendermint` `trusting_period`**: Confirm `trusting_period <= 2/3 * wall_clock_unbonding_period` on Osmosis (`channel-0`), Noble (`channel-2`), Celestia (`channel-4`), Injective, and Cosmos Hub.
3. **Preserve Validator Ed25519 Keys**: Each validator retains its CometBFT Ed25519 consensus key so `validators_hash` stays continuous across `H_upgrade`.
4. **Migration Deadline Proposal**: Prepare `docs/proposals/draft/pq-migration-deadline.toml` to set `shieldedPoolParams.pqMigrationDeadlineHeight` (each parameter-change proposal must enact in its own block).

### 4.2 Upgrade Height (`H_upgrade`) Cutover Procedure
1. **Halt Legacy `pd` + `cometbft` cleanly at `H_upgrade`** (standard Penumbra governance `UpgradePlan`).
2. **Snapshot RocksDB + Export Final CometBFT Block Header (`H_upgrade`)** into `<data_dir>/simplex_ibc_checkpoint.json` so `Header(H_upgrade + 1).last_block_id == BlockId(H_upgrade)` and `Header(H_upgrade + 1).app_hash == JMT(H_upgrade)`.
3. **Configure Production Environment**:
   ```bash
   export PENUMBRA_MAINNET_MODE=1
   export PENUMBRA_VALIDATOR_KEYS_FILE=/etc/penumbra/validator_keys.json   # chmod 0600
   export ZCASH_NETWORK=main
   export ZCASH_ZIDECAR_URL=http://10.7.0.201:50051
   ```
4. **Start `pd simplex-start`** against the existing Cnidarium RocksDB directory (`--chain-id penumbra-1 --slot-ms 2000`).
5. **Verify Live Continuity Checklist**:
   - [ ] `GET /status` advances `height > H_upgrade`, `pq_pool_state_root` non-zero, `Qrom128` active.
   - [ ] `POST /faucet` and `POST /migrate/pool` return `HTTP 404` (devnet lockdown confirmed).
   - [ ] Booting without `PENUMBRA_VALIDATOR_KEYS_FILE` exits non-zero (fail-closed verified).
   - [ ] `POST /submit_tx` with a synthetic `PoolMigrateIn` returns `UnauthorizedPrivilegedMint`.
   - [ ] `hermes health-check` against `:26658` passes; `hermes update client` succeeds on Osmosis, Noble, and Celestia without expiry or misbehavior.
   - [ ] `GET /escrow/info` reports `zcash_network: "main"`, `zcash_unified_address: "u1..."`, and `zcash_scanner_connected: true`.

---

## 5. Verification Matrix (Measured 2026-12-13)

| Suite | Command | Result |
|---|---|---|
| Ligerito PCS + Post-Commit `LinearClaim`s | `cargo test --offline --release -p ligerito --lib` | **52 / 52 PASSED** |
| PQ Shielded Pool (Vision-4 R1CS, Full HVZK Masked Zerocheck, Full-Rank `eval_rounds` Mask, 8 Forgery Rejections, Mainnet Policy, Compute Market) | `cargo test --offline --release -p penumbra-pq-pool --lib` | **36 / 36 PASSED (6.6s)** |
| Simplex BFT + 7-Node TCP P2P + ZODA + QMDB + FROST + Governance/Market/LQT | `cargo test --offline --release -p penumbra-consensus-simplex --lib` | **30 / 30 PASSED (19.4s)** |
| `pd` (`07-tendermint` `ProdVerifier` Continuity, Zcash Orchard Compact Trial Decryption, Migrations) | `cargo test --offline -p pd --lib` | **13 / 13 PASSED (0.12s)** |
| Zafu Extension (`826 KB` HVZK WASM Prover, Multi-Input, v1→v2 Migration, Viewing-Key Scanner) | `npx vitest run src/penumbra/` + `pnpm bundle:beta` | **54 / 54 PASSED (0.90s), bundle green** |
| Live Testnet Deployment (`bkk07` CT 1120) | `pd` atomic Cnidarium JMT restart recovery + fail-closed mainnet guard (`EXIT=1`) + all 13 public endpoints | **ALL HTTP 200 & VERIFIED LIVE** |
