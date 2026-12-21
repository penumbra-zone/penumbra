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
| **EVM & BNB Chain (`IBC v2` + `xx-bnbchain`)** | EVM/BSC ERC-20 & native assets | In-repo `xx-bnbchain` light client (`penumbra-ibc-client-bnb`) EVM account + storage proofs → `IbcV2EvmMint` | `IbcV2EvmBurn` → QMDB BLAKE3 MMR inclusion proofs (`ibcv2/packets/{evm_chain_id}/{sequence}`) | Source chain finality / consensus rules (e.g. Parlia fork rules) | Byte-safe `ibc-data/` commitment keys, `ibcv2_received_packets` replay set, frozen-client fail-closed checks |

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

## 4. EVM & BNB Chain Light-Client Bridge (`IBC v2` + `xx-bnbchain` + QMDB MMR)

For EVM counterparties, Penumbra v2 compiles in direct light-client
verification without relying on an external multisig:

- **`xx-bnbchain` light client (`penumbra-ibc-client-bnb`):** Vendored in-repo
  at `crates/util/ibc-client-bnb` and dispatched by protobuf type
  URL (`/brinance.lightclients.bnb.v1.*`), verifying BSC/Parlia headers,
  fork rules, and EVM account + storage membership proofs directly inside `pd`.
- **Byte-safe IBC v2 commitment keys:** Cnidarium stores non-UTF-8 IBC v2 keys
  (`clientId ‖ 0x01/0x02/0x03 ‖ u64_be(sequence)`) via `put_raw_bytes` /
  `get_raw_bytes` so membership and non-membership ICS-23 proofs match
  counterparty host encodings byte for byte.
- **Pool flows & outbound MMR proofs:** Inbound deposits execute `IbcV2EvmMint`
  with `(evm_chain_id, packet_seq)` replay protection. Outbound `IbcV2EvmBurn`
  packets are appended to the QMDB BLAKE3 Merkle Mountain Range under
  `ibcv2/packets/{evm_chain_id}/{sequence}` for compact inclusion verification
  on the target EVM chain.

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
3. **External deployment gates:** Production multi-operator DKG/reshare
   ceremonies, private WireGuard/mTLS links between `pd` / KMS / custody
   daemons, and independent third-party audit sign-off remain mandatory before
   raising bridge caps for mainnet funds.
