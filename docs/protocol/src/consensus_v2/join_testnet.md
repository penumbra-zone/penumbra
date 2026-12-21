# Joining & Operating Testnet

> [!WARNING]
> **Unaudited Public Testnet:** `penumbra2-testnet` is an active research and
> engineering testnet for community testing and third-party audit preparation.
> Do **not** deposit real mainnet value. Devnet/testnet defaults permit the
> `Classical100` profile; mainnet activation requires `Qrom128`
> (`AdmissionPolicy::Release128`), independent third-party cryptography audit
> sign-off, and multi-operator ceremonies.

## 1. Live Public Endpoints & Three-Minute Quickstart

- **PQ RPC / Status / Faucet:** `https://pq.penumbra2.rotko.net`
- **Testnet Web UI:** `https://testnet.penumbra.fi`
- **Veil UI:** `https://veil2.rotko.net`
- **Protocol Docs:** `https://protocol.penumbra.fi`

Check live chain status, active block caps, and epoch interval:

```bash
curl -fsS https://pq.penumbra2.rotko.net/status | jq '{height, epoch, slot_ms, max_block_pq_txs, max_block_pq_bytes, pq_epoch_blocks, note_count}'
```

*(Against a local dev node, replace the base URL with `http://127.0.0.1:26657`.)*

1. **Request testnet funds (rate-limited):**
   ```bash
   curl -fsS -X POST https://pq.penumbra2.rotko.net/faucet \
     -H 'Content-Type: application/json' \
     -d '{"address":"penumbra1...","um":10000000000,"usdc":25000000000}'
   ```
2. **Migrate `penumbra-1` funds into the PQ shielded pool:**
   ```bash
   pcli tx withdraw \
     --channel 18446744073709551615 \
     --to penumbra2_... \
     1000000000upenumbra
   ```
3. **Confirm migrated note positions:**
   ```bash
   curl -fsS https://pq.penumbra2.rotko.net/migrate/info | jq '.minted[:5]'
   ```
4. **Submit shielded PQ transactions** (Ligerito HVZK proofs) via `POST /submit_tx`:
   `pd` pre-verifies each proof in `CheckTx` across the 2 s slot and rejects
   forgeries or malformed proofs immediately at the HTTP edge before entering
   the mempool.

## 2. Running a 4-Node Replicated PQ3 P2P Testnet

> [!NOTE]
> **Validator Onboarding Status:** The live `https://pq.penumbra2.rotko.net`
> endpoint currently runs in single-host simulated 7-validator mode while the
> multi-operator public PQ3 P2P testnet genesis and peer manifest are being
> prepared. Keen validators can test today by:
> 1. Inspecting the live RPC/UI endpoints listed above;
> 2. Pre-generating a Bonsai-160 validator key (`pd pq-keygen`) and external
>    Ed25519 KMS key (`pd kms-keygen`) ahead of the public P2P genesis ceremony;
> 3. Running a local 4-node replicated PQ3 P2P cluster via
>    `scripts/soak-shadow-mainnet.sh` (`cargo build --release -p pd` works
>    standalone directly from crates.io).

For real multi-process consensus (separate validator processes communicating
over mutually Bonsai-authenticated `ML-KEM-768 + X25519` streams), launch each
validator with explicit peer flags:

```bash
pd simplex-start \
  --home ./val0 \
  --chain-id penumbra2-testnet \
  --grpc-bind 0.0.0.0:18080 \
  --pq-rpc-bind 0.0.0.0:26657 \
  --slot-ms 2000 \
  --nullify-timeout-ms 1500 \
  --validator-index 0 \
  --p2p-bind 0.0.0.0:26660 \
  --peers "0@val0:26660,1@val1:26660,2@val2:26660,3@val3:26660" \
  --validator-seed-file ./val0.seed \
  --validators-public-file ./validators-public.json \
  --zoda-k 2 \
  --genesis-unix-ms <GENESIS_UNIX_MS> \
  --epoch-upper-depth 1
```

### One-Command 12-Process Shadow-Mainnet Soak Drill

To test 4 isolated `pd` validators + 4 external Ed25519 KMS signers + 3 custody
signers + 1 keyless coordinator (including `SIGKILL` + `BlockSync` catchup,
Bonsai epoch rollover, and 4/4 continuous-height upgrade parity):

```bash
bash scripts/soak-shadow-mainnet.sh --pd-bin ./target/release/pd
```

## 3. Runtime Tuning Knobs & Validator Sizing

All conservative defaults are tuned for low-resource validator nodes and can be
overridden via environment variables without recompiling:

| Env Variable | Default | Range | Purpose |
|---|---:|---|---|
| `PENUMBRA_MAX_BLOCK_PQ_TXS` | `64` (`32 TPS` @ 2 s) | `1..=1024` | Max PQ transactions admitted per block; excess carries cleanly into the next block |
| `PENUMBRA_MAX_BLOCK_PQ_BYTES` | `8388608` (`8 MiB`) | `512 KiB..=32 MiB` | Max total PQ transaction bytes per block |
| `PENUMBRA_PQ_EPOCH_BLOCKS` | `1800` (~1 h @ 2 s) | `>= 1` | Blocks per Tachyon epoch rollover (use lower values only for pruning drills) |
| `PENUMBRA_FAUCET_RPM` | `30` | `>= 0` (`0` = unlimited) | Sliding-window requests/minute cap on `POST /faucet` |
| `PENUMBRA_SUBMIT_RPS` | `256` | `>= 0` (`0` = unlimited) | Sliding-window requests/second cap on `POST /submit_tx` |

Active `max_block_pq_txs`, `max_block_pq_bytes`, and `pq_epoch_blocks` values
are reported on `GET /status`.

### Hardware Guidance

- **Default caps (`64 tx / 8 MiB`, `32 TPS`):** **4–8 vCPU**, **8–16 GiB RAM**,
  **100 Mbps** symmetric bandwidth, SSD/NVMe.
- **Raised caps (`256 tx / 32 MiB`, `100+ TPS`):** **16–32 modern vCPUs**,
  **16–32 GiB RAM**, **200+ Mbps** symmetric bandwidth, NVMe.

See [Simplex BFT & ZODA DA](./simplex_bft.md#block-caps-execution-pipeline--measured-performance)
for exact measured per-phase timings.

## 4. Building from Source & Published Dependencies

Penumbra v2 builds standalone on pinned Rust **`1.91.0`** (`rust-toolchain.toml`)
with zero sibling repo checkouts required:

```bash
git clone -b penumbra2pqpool https://github.com/penumbrafi/penumbra.git
cd penumbra
cargo build --release -p pd
```

| Dependency | Version / Location | Notes |
|---|---|---|
| `ligerito`, `ligerito-binary-fields`, `ligerito-wots` | **`0.10.0`** (crates.io) | `github.com/rotkonetworks/ligerito` (`v0.10.0`) |
| `frostito` | **`0.9.0`** (crates.io) | `github.com/penumbrafi/frostito` (`v0.9.0`) |
| `penumbra-ibc-client-bnb` | in-repo | `crates/util/ibc-client-bnb` (`xx-bnbchain` verifier) |
| `poker-pvm` *(optional)* | `--features poker-escrow` | Off by default; git rev pin to `rotkonetworks/zk.poker` |

Enable optional zkVM poker escrow routes with `cargo build --release -p pd --features poker-escrow`.
