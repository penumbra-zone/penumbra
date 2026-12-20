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
