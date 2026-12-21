# Penumbra v2 (Post-Quantum) — Public Testnet

I've been building and benchmarking **Penumbra v2 (`penumbra-2`)** — a
transparent, no-trusted-setup post-quantum shielded pool & consensus stack
(**Ligerito HVZK + Vision-4 over GF(2^128) + Simplex BFT + ZODA DA +
Bonsai-160/PQ3 transport**), keeping Cnidarium JMT + `07-tendermint` IBC v1
continuity and continuous-height upgrades (no genesis resets like v1).

## What's Live to Inspect & Test Today

- **Protocol Docs (updated):** https://protocol.penumbra.fi
  - Joining & Operating Testnet:
  https://protocol.penumbra.fi/consensus_v2/join_testnet.html
  - Simplex BFT, ZODA DA & Measured Benchmarks:
  https://protocol.penumbra.fi/consensus_v2/simplex_bft.html
  - Bridges & Cross-Chain (`penumbra-1` turnstile, IBC v1 + KMS, 67-of-100
  Zcash/BTC custody, EVM/BNB `xx-bnbchain` + IBC v2):
  https://protocol.penumbra.fi/consensus_v2/bridges.html
- **Testnet Web UI / Clients:** https://testnet.penumbra.fi ·
https://veil2.rotko.net
- **Live PQ RPC / Status / Faucet:** https://pq.penumbra2.rotko.net/status
- **Source Code:**
  - Node & PQ Pool (`penumbra2pqpool` branch):
  https://github.com/penumbrafi/penumbra/tree/penumbra2pqpool
  - Ligerito PCS / Binary Fields / WOTS+:
  https://github.com/rotkonetworks/ligerito
  - Threshold Custody (`frostito`): https://github.com/penumbrafi/frostito
  - Cryptography & Consensus Audit Brief:
  `docs/audit/penumbra2-crypto-audit-brief.md`

## Performance & Hardware Sizing (Real `~99.5 KB` Ligerito HVZK Proofs, 2 s
Slots)

- **Default low-resource block cap (`64 tx / 8 MiB` = `32 TPS`):** ~3–5× faster
than v1 with `2.5×` faster finality, running at **`~118–143 ms` (`7.2%` of
slot)** and comfortable for **4–8 vCPU / 100 Mbps** validators.
- **Scale-up headroom:** Raising the runtime cap (`256 tx / 32 MiB`) sustained
**`105.7 TPS`** (`2,145` txs, `0` errors, **`19.7%` of slot**) on 32 EPYC cores
— excess load spills cleanly into subsequent blocks rather than nullifying
views.

## For Validators Keen to Join

- The live testnet endpoint is currently running in single-host simulated
7-validator mode while we assemble the **multi-operator public PQ3 P2P testnet
genesis**. Portable Linux `pd` + `pcli` binaries (`testnet-2026-12-21` +
`SHA256SUMS.txt`) are available at
https://github.com/penumbrafi/penumbra/releases/tag/testnet-2026-12-21 (and
`ligerito 0.10.0` + `frostito 0.9.0` are published on crates.io, so
`cargo build --release -p pd` also works standalone from the branch).
- Operator &amp; Validator Migration Guide: https://guide.penumbra.fi ·
  Engineering Blog: https://blog.penumbra.fi
- Note: this is an **unaudited research/engineering testnet** (external
third-party crypto & consensus audit + multi-operator ceremonies are required
before any mainnet proposal).
- If you want to join the first multi-operator P2P testnet cohort (or review the
audit brief / circuits / consensus), drop your interest here and we'll
coordinate `pd pq-keygen` + `pd kms-keygen` pubkeys for the shared
`validators-public.json` genesis!
