# Simplex BFT & ZODA DA

Consensus in Penumbra v2 is implemented by `penumbra-consensus-simplex`, a
partially synchronous Simplex BFT protocol paired with ZODA erasure-coded data
availability (DA) and stateless hash-based validator votes.

## Block Header

A `SimplexBlockHeader` commits to the block position, application state, and DA
payload:

```rust
pub struct SimplexBlockHeader {
    pub height: u64,
    pub view: u64,
    pub parent_hash: Hash32,
    pub app_state_root: Hash32,
    pub zoda_root: Hash32,
    pub da_payload_bytes: u64,
    pub tx_count: u32,
}
```

The block digest is:

$$\mathsf{digest}(H) = \mathsf{BLAKE3}(\text{"penumbra2-simplex-header-v1"},\; \mathsf{postcard}(H))$$

## Vote Formats & Quorums

Consensus uses 2-level per-view Merkle WOTS+C signatures tied to each
validator's active `EpochRegistration`:

| Message | Size | Role |
|---|---:|---|
| `NotarizeVote` | `368 B` | Attests to a valid block digest and verified ZODA DA shard |
| `FinalizeFastVote` | `144 B` | Fast-path finalization commitment (pure preimage + Merkle path) |
| `NullifyVote` | `144 B` | Timeout vote to skip an unresponsive view |
| `NullifyFinalizeFault` | `144 B` | Slashing evidence proving both `NullifyVote` and `FinalizeFastVote` in the same view |

Both notarization and fast finalization certificates require strictly greater
than $\frac{2}{3}$ of total active stake voting uniquely for the same block
digest within the active epoch registration window.

`NotarizeVote` verification is batched across SIMD lanes; `FinalizeFastVote`
verification checks only hash preimages and Merkle inclusion paths.

## Data Availability Ordering Invariant

Every validator verifies its assigned ZODA DA shard against `header.zoda_root`
**before** casting a `NotarizeVote`. Because a notarization certificate
requires $> \frac{2}{3}$ stake, no block can finalize unless its encoded DA
payload is available across honest validators.

## Equivocation Evidence & High-Water Mark

A validator that signs both a `NullifyVote` and a `FinalizeFastVote` for the
same view produces a compact `NullifyFinalizeFault` (`144 B`) verifiable by any
node without interactive challenge.

Before emitting any vote, each validator persists its monotonic signing
high-water mark with `fsync`.

## State Commitment

Application state updates are serialized canonically (using deterministic
`BTreeSet` ordering) and committed to the Cnidarium Jellyfish Merkle Tree (JMT)
in a single atomic `WriteBatch`, producing the `app_state_root` recorded in the
header.

To keep block commits fast and prevent historical multi-megabyte snapshot bloat
in RocksDB:

- **Verifiable JMT keys (48 bytes/block):** `pq_pool/state_root`,
  `pq_pool/note_count`, and `pq_pool/epoch` are committed via verifiable JMT
  writes (`put_raw`), cryptographically binding the shielded pool state into
  `Header.app_hash`.
- **Nonverifiable atomic snapshots (in-place overwrite):** `pq_pool/snapshot`,
  `pq_pool/compute_snapshot`, and `pq_pool/da_pins_snapshot` are written inside
  the **exact same atomic RocksDB `WriteBatch`** using `nonverifiable_put_raw`,
  eliminating per-block JMT merklization of the full serialized pool while
  preserving crash-atomicity. On restart, `pd` reads the nonverifiable key
  (falling back to legacy verifiable `get_raw` keys for older data directories)
  and verifies `restored.state_commitment() == pq_pool/state_root` before
  accepting state.
- **Async sidecar persistence:** Legacy sidecar postcard files
  (`compute_market.postcard`, `pq_pool_state.postcard`) are flushed on a
  dedicated FIFO background thread so redundant disk `fsync` calls do not sit on
  the block finality reply path.

## Block Caps, Execution Pipeline & Measured Performance

### Protocol Block Caps & Congestion Handling

Under Simplex BFT (`> 2/3` stake quorum), the chain advances at the pace of
the 67th-percentile validator by voting power. Without a block cap, a sudden
transaction spike could push block execution past `nullify_timeout_ms`, causing
validators to broadcast `NullifyVote` and repeatedly skip views.

To ensure excess load spills cleanly into subsequent blocks, both
`lead_proposal` (replicated P2P mode) and the standalone block driver enforce
conservative low-resource defaults that can be raised cleanly via configuration:

| Parameter | Default | Env Override | Purpose |
|---|---:|---|---|
| `MAX_BLOCK_PQ_TXS` | **`64`** (`32 TPS` @ 2 s slot) | `PENUMBRA_MAX_BLOCK_PQ_TXS` (`1..=1024`) | Max PQ transactions admitted per block |
| `MAX_BLOCK_PQ_BYTES` | **`8 MiB`** | `PENUMBRA_MAX_BLOCK_PQ_BYTES` (`512 KiB..=32 MiB`) | Max total PQ transaction bytes per block |

Overflow transactions remain queued (`pq_mempool` / `pq_overflow`) and roll
into the next block instead of triggering view nullification. Both active caps
are surfaced directly on `/status` (`max_block_pq_txs`, `max_block_pq_bytes`).

### Execution & DA Pipeline Optimizations

1. **`CheckTx` mempool pre-verification cache (`PreverifyCache`):**
   `handle_pq_submit_tx` verifies each incoming Ligerito HVZK proof
   continuously across the 2 s slot (`spawn_blocking`), rejecting forged or
   invalid proofs at the HTTP edge and caching decoded `(tx, metrics)` (bounded
   FIFO, `4096` entries). At block execution, cache hits valid for the current
   `(valid_anchors, min_security_profile)` skip re-verification (`verify_cache_hits`);
   any cache misses fall back to parallel `std::thread::scope` verification.
2. **Batched parallel `PqStateTree` hashing (`recompute_range`):**
   Transactions within a block append leaves via `push_leaf_deferred` and run
   `flush_deferred_state_tree` once at block end, hashing only unique dirty
   Vision-4 parent nodes bottom-up (in parallel across cores when a level has
   `>= 16` dirty parents) and recording **one** end-of-block anchor root so
   intra-block roots never evict `MAX_VALID_ANCHORS`.
3. **Bounded `select_layout` cache:**
   `r1cs_proof.rs` memoizes `(n_wit, m, queries, grind_bits) -> (log_size, VerifierConfig, ZkLayout)`
   (bounded to `4096` entries) to avoid rebuilding Ligerito verifier config
   tables on every transaction.
4. **Parallel ZODA DA encoding:**
   For large blocks (`shard_words >= 4096`), `encode_block_da` parallelizes
   parity shard computation across both shards and column chunks as well as
   BLAKE3 shard-leaf hashing, producing a bit-for-bit identical `zoda_root`.

### Measured Testnet Benchmarks (`bkk07` EPYC, Real `~99.5 KB` Ligerito HVZK Proofs, 2 s Slot)

All benchmarks used real shielded PQ transactions generated on `bkk07` `CT 977`
(64 EPYC cores) via `p2-arena tps-ramp` targeting live `CT 1120`
(`penumbra2-testnet`, 7-validator Simplex BFT + ZODA `k=3, n=7`), funded via
real `penumbra-1 → penumbra-2` consensus migration with zero privileged mints.

| Configuration | Cores | Workload | Peak `tx/blk` | Sustained TPS | `verify_par_ms` | `commit + flush` | `jmt_commit_ms` | `zoda_bft_ms` | `block_ms` avg/max | Slot Util |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Dec 14 serial `pd` | 8 | DEX LP | 32 | `14.23` | `~1,700 ms` | — | — | — | `1,535 ms` | `76.8%` |
| Dec 20 parallel `pq_batch` | 8 | DEX LP | 96 | `29.19` | `601–649 ms` | `641–667 ms` | — | — | `1,420 / 1,678 ms` | `83.9%` |
| + Batched `PqStateTree` + layout cache | 8 | DEX LP | 128 | `30.85` | `900–1,112 ms` | `15.9 ms` | — | — | `1,848 / 2,318 ms` | `115.9%` |
| + Parallel ZODA + 32 vCPUs | 32 | DEX LP | 192 | `55.39`* | `347–377 ms` | `18.5–19.7 ms` | `308–893 ms` | `186–195 ms` | `1,462 / 1,905 ms` | `95.3%` |
| **Default cap (`64 tx / 8 MiB`) + CheckTx + nonverifiable snapshot** | 32 | Transfer | **64** | **`31.37`** | **`12.3 ms`** (`64/64` hits) | **`8.6–9.1 ms`** | **`16–20 ms`** | **`63–68 ms`** | **`117.6 / 143.3 ms`** | **`7.2%`** |
| Raised cap (`256 tx / 32 MiB`) + CheckTx + nonverifiable snapshot | 32 | Transfer | **256** | **`105.69`** | **`49.5 ms`** (`256/256` hits) | **`15.2 ms`** | **`19–29 ms`** | **`244–271 ms`** | **`366.1 / 394.9 ms`** | **`19.7%`** |

*\*The un-staggered DEX LP run hit alternating empty blocks (workers waited for block N, then proved for ~750 ms and landed in N+2). With staggered waves, the pure transfer ramp filled every block cleanly with **0 errors across 2,145 transactions** at `105.69 TPS` sustained (`128 tx/s` peak block rate).*

Note that `128`-worker load against the default `64 tx/blk` cap held
`PeakTx/Bk = 64` cleanly (`171.5 / 415.5 ms`), demonstrating spillover into
subsequent blocks instead of view nullification.

### Validator Sizing, State Growth & Mainnet Scaling Notes

- **Proving vs. verification asymmetry:** Client-side proving (`~150–300 ms` per
  tx) scales embarrassingly across users/agents. Shared consensus throughput is
  governed by **validator verification CPU** (`~50 ms` CPU-time per Ligerito
  proof across the slot) plus **ZODA DA bandwidth** (`~100 KB/tx` raw, ~2× with
  erasure coding).
- **Validator hardware floor:**
  - At the conservative **`64 tx / 8 MiB`** default (`32 TPS`, ~2×–5× faster than
    `penumbra-1`'s `~6–10 TPS` on 5 s blocks), small **4–8 vCPU / 100 Mbps**
    validators comfortably keep up with the full slot.
  - Raising caps to **`100+ TPS`** (`256 tx / 32 MiB` per 2 s slot) requires
    roughly **16–32 modern cores**, **~200+ Mbps symmetric bandwidth**, and
    NVMe storage across `> 2/3` of stake.
- **State growth & remaining mainnet roadmap items:**
  - **ZODA DA & proofs:** Prunable after DA retention (`~864 GB/day` raw at
    100 TPS sustained; never kept in live consensus RAM).
  - **State tree depth:** `PqStateTree` currently uses `TREE_DEPTH = 24`
    (`16.7M` leaves). At 100 TPS × 2 outputs/tx, a depth-24 tree fills in
    ~23 hours; mainnet requires raising depth (e.g. `32` = `4.29B` leaves) or
    rolling epoch trees.
  - **Nullifier set:** `spent_canonical_nullifiers` currently grows linearly
    with spent notes until `v2.1` introduces disk-backed **NOMT** storage and
    recursive cross-epoch Tachyon non-membership proofs (`O(1 epoch)` active
    validator state). See [Protocol Roadmap (v2.0 → v2.1+)](../v2/roadmap.md).
  - **Epoch rollover:** `PENUMBRA_PQ_EPOCH_BLOCKS` defaults to **`1800` blocks
    (~1 h @ 2 s)** (vs. `penumbra-1`'s `17,280`-block / ~24 h epoch) and can be
    lowered only for targeted pruning drills. Mainnet uses multi-hour to 24 h
    epochs so rollover boundary drops are negligible.
