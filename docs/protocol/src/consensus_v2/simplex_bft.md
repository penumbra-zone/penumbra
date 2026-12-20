# Simplex BFT & ZODA Erasure-Coded DA

Penumbra v2 replaces CometBFT with **Commonware-style Simplex BFT** paired
with **ZODA erasure-coded data availability**, delivering **2-second
deterministic finality** with post-quantum validator signatures.

Implementation:
- `crates/pq/consensus-simplex/src/simplex.rs` (451 LOC)
- `crates/pq/consensus-simplex/src/replicated.rs` (3,098 LOC)
- `crates/pq/consensus-simplex/src/zoda.rs` (705 LOC)

## Consensus Flow per Slot

Each slot $v$ maps deterministically to a leader $L_v$ under a fair schedule
and executes in three compact phases:

1. **ZODA Erasure-Coded Dissemination (`zoda.rs`):** The block payload is
   encoded with a systematic $(k, n)$ Reed–Solomon code producing $n$ shards
   committed under `zoda_root`. Any $k$ valid shards reconstruct the full
   block payload; validators verify their shard against `zoda_root` **before**
   voting to notarize.
2. **Notarize / Nullify:**
   - If a validator receives a valid proposal header and valid ZODA shard
     before `nullify_timeout_ms`, it casts a Bonsai-160 `NotarizeVote`.
   - If the leader is offline or equivocates past `nullify_timeout_ms`,
     validators broadcast a stateless `NullifyVote` (`144 B`), skipping the
     dead slot cleanly once `> 2/3` stake weight nullifies.
3. **Finalize:** Upon observing a stake-weighted notarization quorum,
   validators cast `FinalizeVote` and commit the block directly to Cnidarium
   (`app.commit`) with exact `app_state_root` equality.

## Stake-Weighted Quorum & Dynamic Validator Updates

Quorums in `replicated.rs` require strictly greater than $\frac{2}{3}$ of
active **voting power** (not unweighted node count):

$$\sum_{i \in Q} w_i > \frac{2}{3} \sum_{j=0}^{n-1} w_j$$

After every block commit, `app.cometbft_validator_updates()` feeds staking
power changes directly into both:
- the live Simplex BFT quorum tracker (`p2p_handle.update_voting_powers(...)`),
- the `07-tendermint` IBC bridge (`tm_bridge.apply_validator_updates(...)`).

Live validator status and weights are exposed at `GET /consensus/validators`.

## Crash Safety, `BlockSync` & Objective Slashing

1. **`fsync`ed anti-equivocation high-water mark (`replicated_hwm.postcard`):**
   Every validator persists its highest voted/signed view atomically before
   broadcasting, preventing accidental self-equivocation after `SIGKILL`.
2. **Verified `BlockSync`:** A restarted or lagging validator fetches missed
   finalized blocks + certificates from peers, verifies quorum signatures and
   `app_state_root`, and replays them cleanly to rejoin tip.
3. **Objective equivocation fault proofs (`GET /consensus/faults`):**
   Transferable Bonsai-160 votes yield standalone cryptographic evidence of
   `DoubleNotarize` or `NullifyAndFinalize` in the same view, enabling
   objective slashing.

## Why Not Pure Signature-Free BFT (`Simple-IT`)?

Recent literature such as *Simple-IT* (`arXiv:2606.14404v2`) achieves low
latency over post-quantum authenticated MAC channels without per-message
public-key signatures. Penumbra v2 intentionally **retains transferable
Bonsai-160 signatures** in v2 because pure MAC-based consensus loses:

- **Objective slashing proofs** transferable to third parties (`DoubleNotarize`
  / `NullifyAndFinalize`),
- **Transferable `BlockSync` certificates** for lagging/restarting validators,
- **Standalone light-client verification** without trusting online peers.

Signature-free optimistic fast paths remain a candidate hybrid optimization
for future protocol iterations (`v2.1+`) over the existing `PQ3` channels.
