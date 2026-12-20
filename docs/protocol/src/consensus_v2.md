# Consensus, Transport & Custody (v2)

Penumbra v2 replaces CometBFT, Ed25519 validator signatures, and
X25519-only SecretConnection with a post-quantum consensus and networking stack,
while preserving `07-tendermint` IBC compatibility with existing Cosmos chains.

- [Simplex BFT & ZODA DA](./consensus_v2/simplex_bft.md) — block header layout, stake-weighted quorums, 2-level per-view Merkle WOTS+C votes, and erasure-coded data availability.
- [Bonsai-160 & PQ3 Transport](./consensus_v2/bonsai_pq3.md) — 160-bit Bonsai validator identities and the mutually authenticated `ML-KEM-768 + X25519 + ChaCha20-Poly1305` wire handshake.
- [IBC Continuity & External KMS](./consensus_v2/ibc_kms.md) — the `07-tendermint` ABCI state-root bridge, `BlockSync` continuity, and `pd kms-signer` watermark isolation.
- [67-of-100 Threshold Custody](./consensus_v2/threshold_custody.md) — pinned operator manifests, anti-equivocation withdrawal ledgers, and L1 bridge assumptions.
- [Continuous Upgrades](./consensus_v2/upgrades.md) — in-place height-preserving upgrades via `pd migrate simplex-upgrade` and pre-release security requirements.
