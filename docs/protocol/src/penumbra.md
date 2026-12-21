# Penumbra

Penumbra is a shielded proof-of-stake network and decentralized exchange for the
Cosmos ecosystem. All transactions, balances, and positions are private by
default, with consensus verifying zero-knowledge proofs over a multi-asset
shielded pool rather than cleartext accounts.

**Penumbra v2 (`penumbra-2`)** replaces the elliptic-curve and pairing-based
cryptography of `penumbra-1` with a post-quantum construction requiring no
trusted setup, and replaces CometBFT with Simplex BFT and erasure-coded data
availability. The original `penumbra-1` specification is retained below as a
reference for historical compatibility and in-place state migration.

- **Testnet interface:** [`https://testnet.penumbra.fi`](https://testnet.penumbra.fi)
- **Roadmap:** [Protocol Roadmap (`v2.0` → `v2.1+`)](./v2/roadmap.md)
- **API documentation:** [`penumbra_pq_pool`](/rustdoc/penumbra_pq_pool/index.html) · [`penumbra_consensus_simplex`](/rustdoc/penumbra_consensus_simplex/index.html) · [`pd`](/rustdoc/pd/index.html)

Use the search icon (or press `s`) to search across both specifications.

## Cryptographic Layers

| Layer | Penumbra v1 (`penumbra-1`) | Penumbra v2 (`penumbra-2`) |
|---|---|---|
| Arithmetic & hash | `decaf377` / BLS12-377, Poseidon377 | $\mathbb{F}_{2^{128}}$, Vision-4 permutation |
| Proof system | Groth16 (trusted setup) | Ligerito PCS, masked-zerocheck HVZK, query grinding |
| Address format | 80-byte `penumbra1...` | 48-byte `penumbra21...` (BIP-350 Bech32m) |
| Encrypted memos | ChaCha20-Poly1305, fixed payload | Fixed-bucket BLAKE3-CTR + Encrypt-then-MAC (`0`/`512`/`2048` B) |
| Consensus | CometBFT | Simplex BFT with ZODA erasure-coded DA |
| Validator signatures | Ed25519 | 160-bit Bonsai WOTS+ / `EpochTree` |
| P2P transport | SecretConnection (X25519) | Mutually Bonsai-authenticated `ML-KEM-768` + `X25519` + `ChaCha20-Poly1305` (`PQ3`) |
| IBC continuity | Native CometBFT headers | `07-tendermint` bridge (`Header(H+1).app_hash == JMT(H)`) |
| Signing isolation | Local `priv_validator_key.json` | Standalone `pd kms-signer` with `fsync`ed watermark |
| Bridge custody | — | External 67-of-100 threshold custody (`pd custody-node`) |
| State commitment | Cnidarium JMT | Single-`WriteBatch` JMT with canonical `BTreeSet` encoding |
