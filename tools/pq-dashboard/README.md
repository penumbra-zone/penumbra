# Penumbra 2 Testing & Protocol Engineering Dashboard

Standalone developer & QA dashboard for `pd simplex-start`, intentionally kept separate from production `penumbra-web` (Veil).

## Includes
- **Simplex BFT · ZODA · Tape**: live block height/view/epoch, ZODA DA light-client verification, chain tape, and `/status` inspector.
- **PQ WASM · R1CS Prover**: client-side `penumbra-pq-wasm` proving (`Migrate`, `Spend`, `Swap`), standalone Binary-Field R1CS zero-check verification, and live `/submit_tx`.
- **67-of-100 Quantum-Recoverable Vaults & Q-Day Drills**: Zcash Orchard `BLAKE2b` & Bitcoin BIP-341 `TapLeaf` commitments, live Ligerito `Qrom128` Q-Day recovery drills, 2-of-3 escrow dispute rooms, and Validator Proxy Operator NFT rotation/slashing.
- **Multi-Chain EVM Bridge QA**: Ethereum Sepolia, Base Sepolia, Arbitrum Sepolia, and BNB Smart Chain Testnet deposits, replay rejection tests, and outbound QMDB BLAKE3 MMR inclusion proofs.
- **Launchpad Sniper-Race & Registry QA**: uniform batch auction sniper-race verification and `/registry.json` viewer.

## Run
```bash
# Ensure pd simplex-start is running (PQ RPC on 127.0.0.1:26657)
python3 -m http.server 3030 --bind 127.0.0.1 --directory tools/pq-dashboard
# Open http://127.0.0.1:3030
```
