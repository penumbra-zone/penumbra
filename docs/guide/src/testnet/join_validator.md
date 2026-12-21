# Join the Testnet as a Validator

## 1. Hardware Sizing & Network Ports

| Profile | Throughput Target (2 s slot) | CPU | RAM | Disk | Bandwidth |
|---|---:|---|---|---|---|
| **Default caps (`64 tx / 8 MiB`)** | `32 TPS` (~3–5× v1) | `4–8 vCPU` | `8–16 GiB` | SSD / NVMe (100+ GB) | `100 Mbps` symmetric |
| **Raised caps (`256 tx / 32 MiB`)** | `100+ TPS` (`105.69 TPS` measured) | `16–32 modern cores` | `16–32 GiB` | NVMe (500+ GB) | `200+ Mbps` symmetric |

Firewall ports:
- `26660/tcp` — **PQ3 P2P consensus** (`ML-KEM-768 + X25519 + ChaCha20-Poly1305`, mutually Bonsai-authenticated). Open to peer validators.
- `26657/tcp` — **PQ HTTP RPC / Status** (bind to `127.0.0.1` or put behind a reverse proxy with TLS).
- `18080/tcp` — **gRPC / gRPC-Web** (optional public endpoint behind TLS).
- `26661/tcp` — **Tendermint-compatible JSON-RPC bridge** for Hermes / `07-tendermint` IBC relayers (keep private or rate-limited).
- **KMS port** — **never expose publicly**; restrict strictly to loopback or private WireGuard/mTLS.

## 2. Generate Isolated Keys

Generate your **Bonsai-160 validator consensus key** and your **external
Ed25519 KMS key** (used to sign `CanonicalVote` headers for `07-tendermint` IBC
v1 continuity):

```bash
mkdir -p /var/lib/penumbra2 && chmod 0700 /var/lib/penumbra2

# 1. Post-quantum Bonsai-160 validator consensus seed
pd pq-keygen \
  --validator-id <YOUR_ASSIGNED_INDEX> \
  --seed-out /var/lib/penumbra2/validator.seed \
  --epoch-upper-depth 1

chmod 0600 /var/lib/penumbra2/validator.seed

# 2. External Ed25519 KMS key (recommended even on testnet)
pd kms-keygen --key-file /var/lib/penumbra2/kms.key
chmod 0600 /var/lib/penumbra2/kms.key
```

Submit **only** your **public** identity outputs (never `.seed` or `.key`
files!) to the testnet coordinator to be assembled into the shared
`validators-public.json` genesis manifest.

## 3. Configure systemd Units

### External KMS Signer (`/etc/systemd/system/penumbra2-kms.service`)

```ini
[Unit]
Description=Penumbra v2 External Ed25519 KMS Signer
After=network-online.target

[Service]
Type=simple
User=penumbra
Environment=PENUMBRA_KMS_RPC_TOKEN=<LONG_RANDOM_SECRET>
ExecStart=/usr/local/bin/pd kms-signer \
  --key-file /var/lib/penumbra2/kms.key \
  --watermark-file /var/lib/penumbra2/kms.watermark \
  --listen 127.0.0.1:26690
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
```

### Validator Node (`/etc/systemd/system/penumbra2-pd.service`)

```ini
[Unit]
Description=Penumbra v2 Simplex BFT Validator
After=network-online.target penumbra2-kms.service
Wants=penumbra2-kms.service

[Service]
Type=simple
User=penumbra
Environment=PENUMBRA_MAX_BLOCK_PQ_TXS=64
Environment=PENUMBRA_MAX_BLOCK_PQ_BYTES=8388608
Environment=PENUMBRA_PQ_EPOCH_BLOCKS=1800
Environment=PENUMBRA_FAUCET_RPM=30
Environment=PENUMBRA_SUBMIT_RPS=256
Environment=PENUMBRA_KMS_RPC_TOKEN=<SAME_SECRET_AS_KMS>
ExecStart=/usr/local/bin/pd simplex-start \
  --home /var/lib/penumbra2/data \
  --chain-id penumbra2-testnet \
  --grpc-bind 127.0.0.1:18080 \
  --pq-rpc-bind 127.0.0.1:26657 \
  --slot-ms 2000 \
  --nullify-timeout-ms 1500 \
  --validator-index <YOUR_ASSIGNED_INDEX> \
  --p2p-bind 0.0.0.0:26660 \
  --peers "<ID0>@<HOST0>:26660,<ID1>@<HOST1>:26660,..." \
  --validator-seed-file /var/lib/penumbra2/validator.seed \
  --validators-public-file /var/lib/penumbra2/validators-public.json \
  --zoda-k 2 \
  --genesis-unix-ms <GENESIS_UNIX_MS> \
  --epoch-upper-depth 1
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

Start and enable both services:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now penumbra2-kms penumbra2-pd
```

## 4. Runtime Tuning Knobs

| Env Variable | Default | Allowed Range | Effect |
|---|---:|---|---|
| `PENUMBRA_MAX_BLOCK_PQ_TXS` | `64` | `1..=1024` | Max PQ transactions per block; excess rolls cleanly to the next block |
| `PENUMBRA_MAX_BLOCK_PQ_BYTES` | `8388608` (`8 MiB`) | `512 KiB..=32 MiB` | Max total PQ tx bytes per block |
| `PENUMBRA_PQ_EPOCH_BLOCKS` | `1800` (~1 h @ 2 s) | `>= 1` | Blocks per Tachyon epoch rollover |
| `PENUMBRA_FAUCET_RPM` | `30` | `>= 0` (`0` = off) | Sliding-window rate limit on `POST /faucet` |
| `PENUMBRA_SUBMIT_RPS` | `256` | `>= 0` (`0` = off) | Sliding-window rate limit on `POST /submit_tx` |

## 5. Health Check

```bash
curl -fsS http://127.0.0.1:26657/status | jq '{height, epoch, slot_ms, max_block_pq_txs, max_block_pq_bytes, pq_epoch_blocks, note_count, nullified_slots}'
```

Healthy indicators:
- `height` advances steadily every `slot_ms` (2 s).
- `nullified_slots` stays `0` (or near zero during transient peer restarts).
- `max_block_pq_txs`, `max_block_pq_bytes`, and `pq_epoch_blocks` match your cluster configuration.
