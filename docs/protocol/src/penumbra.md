# Penumbra v2

Penumbra is a fully private proof-of-stake network and decentralized exchange
for the Cosmos ecosystem. **Penumbra v2 (`penumbra-2`)** upgrades the protocol
in place to a **post-quantum cryptographic architecture** with **2-second
Simplex BFT finality**, eliminating elliptic curves, pairing-based SNARKs, and
trusted setup ceremonies from the shielded pool, validator signatures, and
peer-to-peer transport.

This specification documents both the **Penumbra v2 post-quantum protocol**
(new chapters below) and the complete **Penumbra v1 reference specification**
(preserved in full for historical accuracy and in-place state compatibility).

- **Live Testnet Frontend:** [`https://testnet.penumbra.fi`](https://testnet.penumbra.fi)
- **Live PQ RPC Status:** [`https://pq.penumbra2.rotko.net/status`](https://pq.penumbra2.rotko.net/status)
- **Rustdoc API Reference:** [`penumbra_pq_pool`](/rustdoc/penumbra_pq_pool/index.html) · [`penumbra_consensus_simplex`](/rustdoc/penumbra_consensus_simplex/index.html) · [`pd`](/rustdoc/pd/index.html)
- **Wallet:** Zafu Beta (`v29.15.0`) with embedded `817 KiB` constant-time Ligerito HVZK WASM prover
- **Security & Audit Kit:** `docs/audit/penumbra2-crypto-audit-brief.md` · `scripts/run-audit-suite.sh` · `scripts/soak-shadow-mainnet.sh`

Press `s` or use the magnifying glass icon for full-text search across the
protocol specification.

## What Changes in Penumbra v2

| Layer | Penumbra v1 (`penumbra-1`) | Penumbra v2 (`penumbra-2`) |
|---|---|---|
| Shielded Pool Arithmetic | `decaf377` / BLS12-377 + Poseidon377 | Binary field $\mathbb{F}_{2^{128}}$ + Vision-4 algebraic hash |
| Zero-Knowledge Proof System | Groth16 (trusted setup ceremony) | Ligerito PCS (`v0.9.0`) + masked-zerocheck HVZK + Binary-Jolt query grinding (no setup) |
| Spend / Output Proof Size | Fixed pairing proof | `85.1 KB` (`Classical100`), `104.5 KB` (`Qrom128`) at `grind = 12` (`817 KiB` WASM) |
| Side-Channel Resistance | Curve arithmetic | Constant-time SWAR + Itoh–Tsujii $\mathbb{F}_{2^{128}}$ inverse; volatile zeroization |
| Consensus & Finality | CometBFT (`~5s` slots) | Replicated Simplex BFT + ZODA DA (`2s` slots, stake-weighted quorum, `fsync`ed HWM) |
| Validator Consensus Sigs | Ed25519 | Uniform 160-bit Bonsai WOTS+ / `EpochTree` (with async epoch rollover) |
| P2P Transport | SecretConnection (X25519) | Mutually Bonsai-authenticated `ML-KEM-768 + X25519 + ChaCha20-Poly1305` (`PQ3`) |
| IBC Continuity | Native CometBFT | `07-tendermint` `CanonicalVote` bridge (`Header(H+1).app_hash == JMT(H)`) |
| Consensus Key Isolation | Local `priv_validator_key.json` | Standalone `pd kms-signer` with atomic anti-double-sign watermark + 64-entry cache |
| Bridge Custody | Single-key / future MPC | External 67-of-100 pinned-manifest `pd custody-node` + keyless `custody-coordinator` |
| State Commitment | Cnidarium JMT | Single-WriteBatch atomic JMT + canonical `BTreeSet` serialization |
| Programmable Shielded Escrow | Not present | Cooperative 0% P2P (`EscrowRelease`) + fail-closed R1CS settlement (`EscrowZkSettle`) |

## Security Parameters & Status

- `AdmissionPolicy::Release128` enforces `query_bits >= 127.0` per folding level
  and `total/avg >= 108.0` bits, reflecting the $k \cdot n / 2^{128}$
  proximity-gap loss across `log 16..=20` rather than assuming unconditional
  128-bit soundness.
- Native `UM` and shielded escrows have zero elliptic-curve assumptions.
  Bridged L1 assets depend on the quantum security of their source chains.
- Automated test suites and shadow-mainnet drills do not substitute for an
  independent third-party cryptography audit or multi-operator ceremonies.
