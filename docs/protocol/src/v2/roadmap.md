# Protocol Roadmap (`v2.0` → `v2.1+`)

This chapter defines the upgrade philosophy, `v2.0` mainnet launch gates, and
the concrete architecture for **Penumbra `v2.1`** — centered on a dual
**NOMT + QMDB** storage engine, bounded shielded state, commitment-tree
scaling, and block-level Ligerito proof aggregation.

---

## Versioning & Upgrade Philosophy

Penumbra v2 keeps its native L1 base layer **ossified and explicit** rather than
adopting forkless WASM/PVM runtime self-modification on a shielded privacy
chain:

1. **Continuous-height binary upgrades (no genesis resets):** Consensus rule,
   cryptographic, and state-machine changes ship via scheduled governance
   `UpgradePlan` halts and deterministic `pd migrate simplex-upgrade`
   transitions, preserving block height, Cnidarium/IBC history, and active
   shielded notes. See [Continuous Upgrades](../consensus_v2/upgrades.md).
2. **Governance-bounded numeric knobs:** Operational limits such as block
   transaction/byte caps, epoch length, and bridge turnstile velocity breakers
   move to clamped on-chain governance parameters so capacity can scale cleanly
   without hard-forking consensus code.
3. **Strict pool isolation:** `penumbra-1` remains feature-frozen and
   drain-only through the rolling turnstile; zero new Groth16 circuits are added
   to `penumbra-1`. All new protocol capabilities land exclusively in
   `penumbra-2`.

---

## Penumbra `v2.0` — Post-Quantum Foundation (Testnet → Mainnet Launch)

`penumbra-2` v2.0 replaces every elliptic-curve and pairing assumption in the
native shielded pool, consensus engine, and validator transport with
transparent, post-quantum constructions.

### Implemented & Live on `penumbra2-testnet`

- **Shielded pool & proofs:** $\mathbb{F}_{2^{128}}$ binary-field arithmetic,
  Vision-4 algebraic hashing, Ligerito PCS with masked-zerocheck HVZK and
  Binary-Jolt query grinding (`Classical100`/`Release100` for devnet;
  `Qrom128`/`Release128` minimum mainnet consensus profile).
- **Keys, notes & memos:** BIP-350 Bech32m `penumbra21...` addresses, per-note
  one-time WOTS+C spend authorization (eliminating cross-note stateful reuse),
  and fixed-bucket ML-KEM-768 + BLAKE3-AEAD encrypted memos (`0`/`512`/`2048` B).
- **Consensus & transport:** Simplex BFT with ZODA erasure-coded DA, uniform
  160-bit Bonsai validator identities, `EpochTree` rollover, verified
  `BlockSync`, objective equivocation fault proofs, and mutually Bonsai-authenticated
  `PQ3` streams (`ML-KEM-768 + X25519 + ChaCha20-Poly1305`).
- **Execution & storage pipeline:** `CheckTx` mempool pre-verification cache
  (`PreverifyCache`), batched parallel `PqStateTree` hashing, parallel ZODA
  encoding, Cnidarium JMT (`Header(H+1).app_hash == JMT(H)`) with atomic
  `nonverifiable_put_raw` pool snapshots, and conservative low-resource default
  caps (`64 tx / 8 MiB` per 2 s slot = `32 TPS` on 4–8 vCPUs; measured
  **`105.69 TPS`** at `256 tx / 32 MiB` on 32 EPYC vCPUs).
- **Four isolated bridge surfaces:** `penumbra-1` rolling turnstile, Cosmos
  IBC v1 + external `pd kms-signer`, external 67-of-100 `pd custody-node` +
  keyless `custody-coordinator`, and EVM/`xx-bnbchain` IBC v2 + QMDB BLAKE3
  MMR. See [Bridges & Cross-Chain](../consensus_v2/bridges.md).

### Pre-Mainnet Launch Gates (`v2.0`)

Before enabling real-value mainnet activation, four external gates remain:

1. **Registry releases:** **Completed for standalone `pd` builds** —
   `ligerito` / `ligerito-binary-fields` / `ligerito-wots` (`0.10.0`) and
   `frostito` (`0.9.0`) are published on crates.io, `penumbra-ibc-client-bnb`
   is vendored in-repo at `crates/util/ibc-client-bnb`, and non-core
   poker escrow (`poker-pvm` / `poker_circuit.rs`) is deferred out of the
   v2.0 L1 core scope so the audit surface stays focused. Only `cnidarium` /
   `ledger-lib` git pins remain before full `penumbra-sdk-*` crates.io
   publication.
2. **Multi-operator PQ3 P2P testnet:** Operate a geographically distributed,
   multi-operator PQ3 P2P testnet with continuous IBC relayers, realistic fault
   injection, and live continuous-height upgrade drills.
3. **Independent third-party audit:** Complete external cryptographic and
   distributed-systems audit sign-off covering Vision-4, Ligerito HVZK + query
   grinding soundness accounting, R1CS circuits, `PQ3` handshake, Simplex BFT,
   and external KMS/custody boundaries.
4. **67-of-100 custody ceremony:** Execute independent multi-operator HSM-backed
   key generation and reshare ceremonies for the pinned
   `CustodyOperatorManifest` before lifting bridge deposit caps.

---

## Penumbra `v2.1` — NOMT + QMDB Storage Engine, Bounded State & Scaling

`v2.1` removes the remaining long-term state-growth and scalability bottlenecks
observed during `v2.0` benchmarking without resetting genesis or breaking
existing `penumbra-2` notes or Cosmos IBC v1 channels.

### Architecture Overview: `NOMT` + `QMDB` (+ Thin JMT Shim)

```mermaid
flowchart LR
    Exec["Simplex BFT Execution (pd)"] --> NOMT["NOMT (Beatree + Bitbox + io_uring)"]
    Exec --> QMDB["QMDB (Append-Only Log + BLAKE3 MMR)"]
    Exec --> JMT["Cnidarium JMT Shim (IBC v1 Only)"]
    NOMT --> NF["Nullifier Set + High-Churn DEX v2.1 State"]
    QMDB --> PKT["IBC v2 / EVM Outbound Packets + Epoch Logs + ZODA Retention"]
    JMT --> IBC1["ibc-data/ + Root Commitments (Header.app_hash)"]
```

| Storage Engine | Access Pattern | Responsibility in `v2.1` | Why It Fits |
|---|---|---|---|
| **NOMT** (`Beatree` + `Bitbox` + `io_uring`) | High-entropy **random-access KV** + authenticated multiproofs | Disk-backed `spent_canonical_nullifiers` and high-churn DEX v2.1 LP positions / tick state | Scales to billions of 32 B keys on NVMe with tiny RAM (~75k ops/s) and compact batch Merkle witnesses — removes unbounded snapshot bloat immediately |
| **QMDB** (`qmdb.rs`: sequential log + BLAKE3 MMR) | **Append-only sequential log** + `O(log N)` MMR proofs | Outbound IBC v2 / EVM packets (`ibcv2/packets/{evm_chain_id}/{sequence}`), append-only epoch/Tachyon accumulator logs, and rolling ZODA DA shard retention | Zero tree-rebalancing overhead for ordered logs/archives and compact MMR inclusion proofs for EVM & light clients |
| **Cnidarium JMT** *(thin compatibility shim)* | Small **ICS-23** verifiable roots | `ibc-data/` + root commitments (`pq_pool/state_root`, `nomt_root`, `qmdb_mmr_root`, `< 1 KB/blk`) | Preserves `07-tendermint` Cosmos IBC v1 (`Header(H+1).app_hash == JMT(H)`) seamlessly until counterparties migrate to PQ IBC light clients |

### `v2.1` Workstreams

#### 2.1.1 Dual Storage Engine (`NOMT` + `QMDB`)

- **NOMT-backed nullifiers:** Replace the serialized in-memory
  `spent_canonical_nullifiers` snapshot with a NOMT store using asynchronous
  Linux `io_uring` writes and batched Merkle witnesses, committing `nomt_root`
  into the block header and thin JMT root shim.
- **QMDB-backed append-only logs & retention:** Standardize outbound IBC v2
  packet commitments, epoch-root checkpoints, and rolling ZODA DA shard
  retention on `qmdb.rs` (sequential `ops.qmdb` log + BLAKE3 MMR with
  deterministic pruning past retention).
- **Zero-disruption migration:** Activate via continuous-height
  `pd migrate simplex-upgrade`, migrating existing `v2.0` state into NOMT/QMDB
  and verifying identical root commitments across all validators.

#### 2.1.2 Commitment Tree Scaling (`TREE_DEPTH = 24` → Depth 32 / Rolling Epoch Trees)

- `v2.0`'s `PqStateTree` uses `TREE_DEPTH = 24` (`16,777,216` leaves). At a
  sustained `100 TPS × 2 outputs/tx`, a depth-24 tree fills in roughly **23
  hours**.
- `v2.1` upgrades note storage to either a **depth-32** tree (`4.29B` leaves)
  or **rolling per-epoch subtrees** anchored into a QMDB epoch-root accumulator,
  preserving full backward spendability of every `v2.0` note commitment with no
  user migration step.

#### 2.1.3 Tachyon Bounded Nullifier State

- Replace permanent linear nullifier retention with **epoch-scoped PRF
  nullifiers** and cross-epoch absence proofs verified against QMDB/ZODA epoch
  roots.
- Active consensus nullifier state drops from `O(total_spends)` to
  `O(1 epoch)`. NOMT bridges multi-year disk-backed scaling smoothly while
  recursive Tachyon proof tooling matures.

#### 2.1.4 Block-Level Ligerito Proof Aggregation

- Retain **asymmetric proving**: wallets continue emitting flat, non-recursive
  Ligerito HVZK transaction proofs (`~99.5 KB`, fast client proving, zero
  proving-key downloads).
- Validators or dedicated block aggregators fold all verified transactions in a
  block into **one compact Ligerito block proof** (`~200–250 KB`, single-digit
  ms verify).
- Unlocks aggressive pruning of ephemeral user proofs from ZODA DA, faster
  `BlockSync`, and succinct post-quantum light clients.

#### 2.1.5 DEX `v2.1` & Governance-Bounded Throughput Caps

- **Unified multi-action PQ circuit:** Fold multiple spends, outputs, `Swap`,
  and `SwapClaim` actions (checked against a pruned `BatchSwapOutputRoot`
  accumulator) into a single transaction proof.
- **NOMT-backed DEX state:** Move high-churn concentrated-liquidity positions
  and tick updates into NOMT if write amplification outgrows the thin JMT shim.
- **On-chain clamped throughput caps:** Graduate `MAX_BLOCK_PQ_TXS`,
  `MAX_BLOCK_PQ_BYTES`, and `PQ_EPOCH_BLOCKS` from operator environment
  overrides to governance-controlled parameters enforced inside hard protocol
  safety bounds.
- **Optional MEV-resistance research (`eddy-pq`):** Evaluate threshold
  additive-only Ring-LWE (BFV-lite) encrypted batch swap flows if privacy
  beyond uniform-clearing-price batch execution is warranted.

#### 2.1.6 Post-Quantum Bridges & Wallet UX

- **`08-wasm` PQ IBC light client:** Deploy a CosmWasm light client on Cosmos
  counterparties verifying Simplex WOTS+C finality certificates and aggregated
  block proofs, removing the classical Ed25519 assumption on IBC v1 paths.
- **Production IBC v2 / EVM relays & BSC Hooke PQ precompiles:** Operationalize
  live `xx-bnbchain` and EVM relays backed by QMDB BLAKE3 MMR inclusion proofs,
  and leverage BSC **BEP-736** (Hooke hard fork) precompiles `0x71`
  (`ML-DSA-65`, `9k gas`) and `0x72` (`SLH-DSA-SHA2-128s`, `30k gas`) with
  compact `bytes32` key-hash / pubkey storage slots for native PQ
  `Penumbra v2 → BSC` finality verification.
- **Zcash PQ custody rotation:** Rotate the pinned `CustodyOperatorManifest`
  (`custody_epoch` bump) to native post-quantum Zcash custody as upstream
  support matures.
- **Client proving & scanning:** Ship WASM `simd128` / WebGPU Ligerito client
  proving (`< 150–300 ms`), cold/hot hardware signing separation (`~58 µs`
  per-note WOTS+C signing), and PIR / oblivious scanning over ZODA shards to
  replace classical `decaf377` S-FMD.

---

## Penumbra `v2.2+` — Long-Term Horizon

- **Full RocksDB & JMT retirement:** Once Cosmos counterparties complete
  migration off `07-tendermint` IBC v1, retire the thin Cnidarium JMT shim so
  `pd` runs exclusively on a pure-Rust **NOMT + QMDB** storage engine.
- **Genesis-to-tip recursive chain proofs:** Enable near-instant browser and
  mobile light-client sync from genesis with post-quantum finality assurance.
- **Dynamic validator scaling (`21 → 64 → 100+`):** Dynamically adjust ZODA
  `(k, n)` erasure parameters and `EpochTree` bounds per epoch as the active
  validator set expands.
- **Legacy `penumbra-1` sunset:** Once the remaining turnstile balance on
  `penumbra-1` becomes negligible, govern a long-horizon sunset schedule for the
  frozen legacy pool.

---

## Summary Comparison

| Dimension | `v2.0` (Current / Launch) | `v2.1` (Next Major Milestone) | `v2.2+` (Horizon) |
|---|---|---|---|
| **Storage Engine** | Cnidarium JMT + RocksDB + atomic `nonverifiable_put_raw` snapshots | **NOMT + QMDB** (+ thin JMT shim for IBC v1) | Pure-Rust **NOMT + QMDB** (RocksDB/JMT retired) |
| **Commitment Tree** | `PqStateTree` depth `24` (`16.7M` leaves) | Depth `32` (`4.29B`) or rolling epoch trees | Rolling / recursively aggregated trees |
| **Nullifier State** | Linear `spent_canonical_nullifiers` | Disk-backed NOMT + Tachyon `O(1 epoch)` path | Full `O(1 epoch)` bounded state |
| **Proof Aggregation** | Per-tx Ligerito HVZK (`~99.5 KB`) | Single block-level Ligerito proof (`~200–250 KB`) | Recursive genesis-to-tip chain proofs |
| **Throughput Caps** | Default `64 tx / 8 MiB` (`32 TPS`), env-overridable (`105+ TPS` measured) | Governance-bounded on-chain caps + unified DEX circuit | Dynamically tuned for `100+` validators |
| **IBC Light Clients** | `07-tendermint` (external KMS) + compiled-in `xx-bnbchain` | + `08-wasm` PQ Simplex client & live EVM IBC v2 | Full PQ IBC across all counterparties |
| **Legacy `penumbra-1`** | Feature-frozen, rolling turnstile active | Feature-frozen, drain-only | Eventual governance-scheduled sunset |
