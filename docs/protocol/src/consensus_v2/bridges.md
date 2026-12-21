# Bridges & Cross-Chain Interoperability

Penumbra v2 (`penumbra-2`) keeps native post-quantum shielded assets (`UM`,
shielded governance, and shielded escrows) cryptographically isolated from
external chains. Every cross-chain asset enters and exits through an explicit,
fail-closed boundary with its own trust assumption, replay protection, and
circuit breaker.

## Overview & Trust-Boundary Matrix

| Bridge / Path | Example Assets | Inbound Verification | Outbound Proof / Signing | Trust Assumption | Guardrails & Kill Switches |
|---|---|---|---|---|---|
| **`penumbra-1` Migration Turnstile** | `UM`, legacy IBC denoms | Burn via v1 `Ics20Withdrawal` on consensus-only channel `18446744073709551615` → queued mint into `PqShieldedPool` | One-way migration (no v1 re-mint) | Legacy `penumbra-1` Groth16 / curve security up to migration point | `turnstile_caps`, per-epoch velocity breaker (`turnstile_window_bps`), `legacy_v1_frozen` kill switch, anti-squatting rejection |
| **Cosmos IBC v1 (`07-tendermint` + Native PQ ICS-20)** | `USDC` (`transfer/channel-2/uusdc`), Cosmos assets | Relayed via Hermes against `07-tendermint` light client → `IbcV1Mint` / `IbcV1TimeoutRefund` | `IbcV1Withdrawal` committed into Cnidarium JMT (`ICS-23`) + `CanonicalVote` Ed25519 KMS headers | Counterparty classical Ed25519 / Tendermint finality | Replay sets (`ibcv1_received_packets`, `ibcv1_refunded_packets`), KMS anti-double-sign watermark, `Header(H+1).app_hash == JMT(H)` |
| **67-of-100 Threshold L1 Custody** | `Zcash → opZEC`, `Bitcoin Taproot → pBTC` | Fail-closed L1 deposit watcher quorum (`watcher.rs`) → `FrostBridgeMint` | `FrostBridgeBurn` → keyless `custody-coordinator` + pinned `t`-of-`n` signer ledger | Honest `t`-of-`n` (`67/100`) operator quorum + L1 finality | Pinned `CustodyOperatorManifest`, epoch domain separation, `HTTP 409` anti-equivocation withdrawal ledger |
| **BNB Chain (`IBC v2` + `xx-bnbchain`)** | `BNB`, `USDT`, `USDC` | In-repo `penumbra-ibc-client-bnb` (`crates/util/ibc-client-bnb`) Parlia fast-finality + MPT proofs → `IbcV2EvmMint` | `IbcV2EvmBurn` → QMDB BLAKE3 MMR + BEP-736 Hooke PQ precompiles (`0x71` ML-DSA-65, `0x72` SLH-DSA-SHA2-128s) | Parlia consensus / BEP-736 precompiles | Byte-safe `ibc-data/` commitment keys, `ibcv2_received_packets` replay set, frozen-client fail-closed checks |
| **Ethereum L1 (`IBC v2` + Beacon Sync Committee)** | `ETH`, `USDC`, `USDT` | In-repo `penumbra-ibc-client-eth` (`crates/util/ibc-client-eth`) Deneb/Electra 512-member BLS12-381 + SSZ + RLP/MPT proofs | `IbcV2EvmBurn` → QMDB BLAKE3 MMR + PQ finality verification | Ethereum Beacon finalized checkpoint (`≥ 342/512` sync committee) | Trusting period, sync-committee rotation proofs, misbehaviour freeze, replay protection |
| **Arbitrum One (2-Hop L1-Settled + Stylus)** | `ETH`, `USDC` | 2-hop verification in `penumbra-ibc-client-eth`: `L1 finalized state_root → RollupCore confirmed L2 hash → L2 header → Vault MPT` | `#![no_std]` `penumbra-pq-bridge-verifier` + `penumbra-pq-bridge-contract` (`wasm32-unknown-unknown` for Arbitrum Stylus) | Ethereum L1 finality + Arbitrum RollupCore confirmation | Frozen-L1 guard, replay protection (`processed_packets`), `chain_id` pinning, Bonsai-160 epoch rotation |
| **Polkadot Asset Hub (`PolkaVM` / `pallet-revive`)** | `DOT`, `USDC`, `USDT` | In-repo `penumbra-ibc-client-polkadot` (`crates/util/ibc-client-polkadot`): BEEFY (`> 2/3` secp256k1, low-S) + Keccak256 MMR + `para_id = 1000` head + Substrate Blake2-256 Radix-16 trie (`V0`/`V1`) | Shared `#![no_std]` `penumbra-pq-bridge-verifier` + `penumbra-pq-bridge-contract` compiled for PolkaVM | Polkadot BEEFY finality / Penumbra `> 2/3` stake-weighted PQ finality | Low-S check, duplicate authority rejection, misbehaviour freeze, replay & `chain_id` pinning |

## 1. `penumbra-1 → penumbra-2` Shielded Migration & Rolling Turnstile

Legacy `penumbra-1` notes migrate into `penumbra-2` through a consensus-only
one-way turnstile without granting public callers mint privileges:

1. A user burns legacy funds on `penumbra-1` via `pcli tx withdraw` targeting
   the reserved migration channel **`PQ_MIGRATION_CHANNEL = 18446744073709551615`**
   and a `penumbra2_...` receiver address.
2. Consensus drains queued migration mints directly into `PqShieldedPool`
   (`consensus_mint_ibc_note`), assigning a shielded note position indexed at
   `GET /migrate/info`.
3. `TxApplyPolicy::mainnet()` unconditionally rejects any public transaction
   that names `PQ_MIGRATION_CHANNEL` or attempts a public `PoolMigrateIn`,
   blocking both privileged mint forgery and `(channel, seq)` slot squatting.
4. Per-asset `turnstile_caps`, the per-epoch velocity circuit breaker
   (`turnstile_window_bps`, `10%` in mainnet lockdown mode), and the governance
   kill switch (`legacy_v1_frozen`) cap blast radius if a discrete-log break on
   `penumbra-1` is ever suspected.

See [Migration & Rolling Turnstile](../v2/migration_turnstile.md) for full
policy details.

## 2. Cosmos IBC v1 (`07-tendermint` + Native PQ ICS-20)

Penumbra v2 maintains continuity with existing Cosmos IBC v1 channels (e.g.
Noble `USDC`) so Hermes and standard Cosmos counterparties work without
requiring legacy Groth16 proofs inside the PQ pool:

- **JMT & `07-tendermint` header bridge:** Cnidarium commits verifiable
  `ibc-data/` packet commitments and `pq_pool/state_root` into `Header.app_hash`
  preserving `Header(H+1).app_hash == JMT(H)`.
- **Historical header queries:** `GET /ibc/v1/signed_header?height=<H>` serves
  the exact historical signed header at height `H` (or the latest finalized
  header when `height` is omitted).
- **External KMS isolation:** In production mode, Ed25519 `CanonicalVote`
  signing runs inside standalone `pd kms-signer` daemons with atomic `fsync`ed
  anti-double-sign watermarks; `pd` verifies every returned signature before
  committing a `SignedHeader`.
- **Native PQ pool flows:** Inbound transfers execute `IbcV1Mint` /
  `IbcV1TimeoutRefund`; outbound transfers execute `IbcV1Withdrawal` directly
  from shielded PQ notes and emit standard ICS-04/ICS-20 `send_packet` events
  for Hermes.
- **Cryptographic caveat:** Cosmos counterparties remain classical Ed25519
  until upstream IBC transitions to post-quantum light clients.

See [IBC Continuity & External KMS](./ibc_kms.md) for KMS wiring and
checkpoint invariants.

## 3. 67-of-100 Threshold L1 Custody (`Zcash → opZEC`, `Bitcoin → pBTC`)

For UTXO/shielded L1 chains without native light-client support on Penumbra:

- **Keyless coordinator:** `pd custody-coordinator` holds zero secret keys and
  enforces a pinned `CustodyOperatorManifest` (rejecting rogue/unpinned keys
  and epoch mismatches).
- **Subset-invariant deposit addresses:** Any `t`-of-`n` online subset derives
  the identical threshold deposit address under epoch domain separation.
- **Fail-closed deposit watching:** `watcher.rs` verifies source-chain deposit
  confirmations and requires threshold operator attestation before issuing
  `FrostBridgeMint`.
- **Anti-equivocation withdrawals:** Spending a PQ note via `FrostBridgeBurn`
  records a finalized withdrawal order. Each signer persists an atomic
  `fsync`ed withdrawal ledger and returns `HTTP 409` on any conflicting payload
  reusing a `withdrawal_id`.
- **PQ custody roadmap:** Production deployments begin with external
  multi-operator HSM-backed Zcash Orchard / Bitcoin Taproot FROST ceremonies,
  transitioning to native Zcash PQ Bonsai custody as upstream support matures.

See [67-of-100 Threshold Custody](./threshold_custody.md) for manifest pinning
and reshare mechanics.

## 4. Launch 4-Bridge Architecture (`BSC`, `Ethereum`, `Arbitrum`, `Polkadot Asset Hub`)

Penumbra v2 launches with direct light-client and `#![no_std]` PQ verifier
support across four target ecosystems — zero external multisigs on EVM/L2
routes:

- **BNB Chain (`xx-bnbchain`, `penumbra-ibc-client-bnb`):** Vendored in-repo at
  `crates/util/ibc-client-bnb` and dispatched natively inside `penumbra-sdk-ibc`
  via the unified `LightClientKind` enum (`/brinance.lightclients.bnb.v1.*`),
  verifying BSC/Parlia headers, fork rules, and EVM account + storage membership
  proofs directly inside `pd`.
- **Ethereum L1 (`xx-ethereum`, `penumbra-ibc-client-eth`):** In-repo at
  `crates/util/ibc-client-eth` and wired natively into `penumbra-sdk-ibc`
  (`src/component/eth.rs`, `/penumbra.ibc.lightclients.ethereum.v1.*`, and IBC
  v2 `ProofVerifierV2`), verifying Deneb/Electra Beacon `LightClientUpdate`
  proofs (`>= 342/512` BLS12-381 sync committee fast-aggregate signatures,
  exact SSZ Merkle branches, period rotation, and equivocation freeze) plus
  strict RLP/MPT `eth_getProof` membership and non-membership proofs.
- **Arbitrum One (2-hop L1-settled + Stylus WASM):** Inbound verification lives
  in `penumbra-ibc-client-eth::arbitrum` (`Ethereum L1 finalized state_root →
  RollupCore confirmed L2 block hash → strict L2 RLP header → Vault MPT`),
  dispatched via `EthProofEnvelope::Arbitrum` inside `xx-ethereum`. Outbound
  verification uses the shared `#![no_std]` `penumbra-pq-bridge-verifier` crate
  (`crates/pq/pq-bridge-verifier`), compiling cleanly to `wasm32-unknown-unknown`
  for **Arbitrum Stylus**.
- **Polkadot Asset Hub (`xx-polkadot`, `penumbra-ibc-client-polkadot` + `PolkaVM`):**
  Inbound verification lives in-repo at `crates/util/ibc-client-polkadot` and is
  wired natively into `penumbra-sdk-ibc` (`src/component/polkadot.rs`,
  `/penumbra.ibc.lightclients.polkadot.v1.*`, and IBC v2 `ProofVerifierV2`),
  binding `trie_key` strictly to the verified ICS-24 path bytes and deriving
  timeout timestamps from host-recorded verification times. Verifies Polkadot
  BEEFY commitments (`VersionedFinalityProof::V1`, MSB0 `validator_positions`
  bitfield, `> 2/3` low-S secp256k1 + Merkle authority proofs), right-to-left
  Keccak256 MMR leaves, Asset Hub (`para_id = 1000`) parachain head inclusion,
  and Substrate Blake2-256 Radix-16 state trie proofs (`LayoutV0` inline and
  `LayoutV1` hashed values). Verified against live **Polkadot mainnet block
  `#34,400,660`** (`214/320` real secp256k1 validator signatures,
  `set_id = 6215`, `70 ms`) and **Asset Hub mainnet block `#24,674,349`** (`5`
  present incl. `76 B` V1 hashed `System.Digest` + `1` absent across `14` trie
  nodes). Outbound verification reuses `#![no_std]`
  `penumbra-pq-bridge-verifier` + `penumbra-pq-bridge-contract` inside
  `crates/pq/pq-bridge-polkavm` (`pallet-revive-uapi 0.16.0`,
  `riscv64emac-unknown-none-polkavm`), linked via `polkavm-linker 0.38.0` with
  `TargetInstructionSet::ReviveV1` (`blob_version = 0`) into a **`69.12 KiB`**
  (`70,774 B`) `pallet-revive` `.polkavm` contract with real persistent storage
  (`deploy` / `call`). (Note: `polkatool 0.38.0 link` currently hardcodes
  `TargetInstructionSet::Latest`, so `ReviveV1` requires linking via
  `polkavm_linker::program_from_elf(..., TargetInstructionSet::ReviveV1, ...)`.)

### Live Polkadot Asset Hub Mainnet `pallet-revive` Weights (`statemint`, `specVersion 2007002`)

Measured via read-only `ReviveApi_instantiate` dry-runs directly against live
Asset Hub mainnet (`max_extrinsic` normal block weight: `1,599,875,000,000`
`ref_time` / `8,388,608` `proof_size`; contract blob `70,774 B`, `state = 316 B`,
`settle = 2,551 B`, `rotate = 23,700 B`):

| Dry-Run Case | Result | `ref_time` Consumed (`%` Block) | Delta vs Init (`%` Block) | `proof_size` Consumed (`%` Block) | Storage Deposit |
|---|---|---:|---:|---:|---:|
| **`0x00` Deploy + Init State** | `Ok` (`flags = 0`) | `119,512,910` (`0.007%`) | — | `10,262` (`0.122%`) | `1.658 DOT` |
| **`0x01` Full `settle_packet`** (WOTS `0.10.0` + Simplex + QMDB BLAKE3 MMR) | `Ok` (`flags = 0`, exact 32 B `packet_id`) | `348,944,358,049` (`21.811%`) | `348,824,845,139` (`21.803%`) | `10,262` (`0.122%`) | `1.658 DOT` |
| **`0x02` Full `rotate_epoch`** (3-of-4 Bonsai-160 threshold quorum) | `Ok` (`flags = 0`, exact `2u64` LE) | `484,135,605,705` (`30.261%`) | `484,016,092,795` (`30.253%`) | `10,262` (`0.122%`) | `1.658 DOT` |
| **`0x01` Corrupt 1-bit WOTS Sig** | `Ok` (`flags = 1`, **REVERT**) | `343,763,476,964` (`21.487%`) | — | `10,262` (`0.122%`) | `1.108 DOT` |

- **Native IBC handler integration:** All four light client kinds
  (`07-tendermint`, `xx-bnbchain`, `xx-ethereum`, `xx-polkadot`) share a single
  `LightClientKind` enum and `client_id_at_index` resolver in
  `crates/core/component/ibc/src/component/light_client.rs`, verified end-to-end
  through `IbcRelayWithHandlers` (`tests/eth_and_polkadot_clients.rs`,
  `tests/bnb_client.rs`, and `lib` unit tests).
- **Byte-safe IBC v2 commitment keys & outbound MMR proofs:** Cnidarium stores
  non-UTF-8 IBC v2 keys (`clientId ‖ 0x01/0x02/0x03 ‖ u64_be(sequence)`) via
  `put_raw_bytes` / `get_raw_bytes`. Outbound `IbcV2EvmBurn` packets are
  appended to the QMDB BLAKE3 Merkle Mountain Range under
  `ibcv2/packets/{evm_chain_id}/{sequence}` with active-location bitmaps that
  kill stale/deleted key forgery.

### BNB Chain Post-Quantum Upgrade Path (`BEP-713` / `BEP-736` Hooke Hard Fork)

BNB Chain's **Hooke** hard fork (Chapel testnet Dec 2026, mainnet targeted
early 2027) implements **BEP-736** under the **BEP-713** Phase 0 roadmap,
adding native EVM precompiles for post-quantum signature verification:

| Precompile | Algorithm | Standard | Pure Verify Gas | Public Key / Signature Footprint |
|---|---|---|---:|---|
| `0x71` | `ML-DSA-65` | NIST FIPS 204 | `9,000 gas` | `1,952 B` pk / `3,309 B` sig |
| `0x72` | `SLH-DSA-SHA2-128s` | NIST FIPS 205 | `30,000 gas` | `32 B` pk / `7,856 B` sig |

How this maps to Penumbra v2 contract storage and cross-chain finality:

- **Compact `bytes32` contract storage:** Multi-kilobyte `ML-DSA-65` public
  keys are never written directly into EVM storage slots. Instead, bridge
  contracts store a 32-byte key commitment (`keccak256(ml_dsa_pk)`) — or a
  native 32-byte `SLH-DSA-SHA2-128s` public key — alongside QMDB MMR roots in
  single `bytes32` slots, while passing full keys and signatures in calldata.
  This keeps storage rent minimal and `eth_getProof` MPT membership proofs
  small.
- **Native PQ `Penumbra v2 → BSC` finality:** A pure-Solidity contract on BSC
  can verify a Penumbra validator PQ quorum directly via `0x71` / `0x72`
  (`5/7` `ML-DSA-65` ≈ `45k` verify gas, or `5/7` `SLH-DSA-SHA2-128s` ≈ `150k`
  verify gas) without Groth16 or elliptic-curve assumptions.
- **Reverse direction (`BSC → Penumbra`):** During BEP-713 Phase 0, BSC's
  Parlia fast finality itself still relies on BLS12-381 + secp256k1; full
  two-way PQ finality waits for BEP-713 Phases 2–3 to upgrade BSC validator
  consensus.

## 5. Isolation & Fail-Closed Security Invariants

1. **No dilution of native `UM`:** Bugs, governance freezes, or cryptographic
   breaks on any external chain are bounded strictly to that bridge's asset ID
   and turnstile caps; they cannot forge native `UM` or bypass Ligerito HVZK
   verification.
2. **Zero public privileged mints:** Under `TxApplyPolicy::mainnet()`, no
   public `POST /submit_tx` payload can execute `PoolMigrateIn`,
   `FrostBridgeMint`, `IbcV1Mint`, or `IbcV2EvmMint` without consensus
   authorization.
3. **Formal verification (`fv/`):** All **82/82** core theorems in the Lean 4
   verification suite (`fv/PenumbraV2/`) compile with zero `sorry`s and zero
   custom axioms (`TxCircuit`, `TxBinding`, `AdmissionPolicy`, `KmsCustody`,
   `PolkadotBridge`, `EthArbBridge`, `PqBridgeContract`, `PoolDeFi`,
   `QuantumRecovery`, `MarginSolvency`, `SimplexBft`, `PoolTurnstile`,
   `Gadgets`, `Field`, and `CrossCheck`).
4. **External deployment gates:** Production multi-operator DKG/reshare
   ceremonies, private WireGuard/mTLS links between `pd` / KMS / custody
   daemons, and independent third-party audit sign-off remain mandatory before
   raising bridge caps for mainnet funds.
