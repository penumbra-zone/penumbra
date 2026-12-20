# `07-tendermint` IBC Continuity & External KMS (`pd kms-signer`)

Counterparty Cosmos chains (Osmosis, Noble, Celestia, Injective, Neutron,
Cosmos Hub) verify Penumbra state proofs using the standard **`07-tendermint`**
light client. Penumbra v2 preserves **100% compatibility** with live IBC v1
channels without requiring counterparty upgrades or `08-wasm` governance
proposals.

Implementation:
- `crates/bin/pd/src/simplex_ibc.rs` (1,192 LOC)
- `crates/bin/pd/src/kms_signer.rs` (688 LOC)

## ABCI Off-by-One App-Hash Contract

Per CometBFT ABCI & ICS-23 semantics:

$$\text{Header}(H + 1).\text{app\_hash} = \text{JMT}(H)$$

At every finalized Simplex block $H$, validators co-sign the deterministic
Tendermint `CanonicalVote` (`VoteType::Precommit`) committing to `chain_id`,
`height`, `time`, `validators_hash`, and `app_hash`, and expose standard
CometBFT JSON-RPC 2.0 endpoints (`/status`, `/abci_info`, `/header`, `/block`,
`/commit`, `/validators`, `/block_results`, `/tx`, `/tx_search`, `/genesis`,
`/health`) for `hermes`.

`simplex_ibc_checkpoint.json` persists `last_block_id`, `last_commit_hash`,
and `last_committed_app_hash` atomically across restarts so `Header(H+1)`
always chains cleanly onto `BlockId(H)`.

## Standalone External KMS Signer (`pd kms-signer`)

To ensure `pd simplex-start` holds **zero raw Ed25519 consensus keys** in
memory, `PENUMBRA_VALIDATOR_KEYS_FILE` accepts remote KMS specs:

```json
[
  {
    "kms_url": "http://10.0.0.10:26950",
    "pubkey_hex": "<32-byte-ed25519-pubkey-hex>",
    "voting_power": 100,
    "name": "validator-0"
  }
]
```

Each `pd kms-signer` daemon:
- Stores its `OsRng` Ed25519 seed in a `chmod 0600` file (`pd kms-keygen`
  prints **only** the public key hex to stdout).
- Authenticates requests with constant-time `Authorization: Bearer <PENUMBRA_KMS_RPC_TOKEN>`
  (run over WireGuard / mTLS in production).
- Persists an **atomic (`tmp` + `File::sync_all()` + `rename`)
  anti-double-sign watermark** (`KmsWatermark`) **before** returning any
  signature:
  - Wrong `chain_id` → `HTTP 400`.
  - Height, round, or `vote_type` regression below watermark → `HTTP 409 Conflict`.
  - Conflicting `blake3(sign_bytes)` at any already-signed `(height, round, vote_type)` → `HTTP 409 Conflict` (persists across restarts).
- Maintains a bounded **64-entry `recent_signed` cache** of exact
  already-signed `(height, round, vote_type) → (sign_bytes_hash, signature)`
  so lagging peers and short `BlockSync` replays safely retrieve the identical
  signature without creating a new one or triggering spurious `409`s.

## Mutex-Free Signing & `BlockSync` Continuity

In `simplex_ibc.rs`, `SignedHeader` assembly is split into three phases so
`pd` never holds `driver_bridge.lock()` across network I/O:

1. `prepare_finalized_block(...)` — builds `Header`, `BlockId`, and `CanonicalVote` synchronously under lock.
2. `sign_prepared_block(&prep, &http).await` — fans out concurrently to remote KMS daemons outside the lock and cryptographically verifies every returned Ed25519 signature against `expected_pk`.
3. `commit_signed_block(prep, sigs, last_app_hash)` — stores the verified `SignedHeader` and saves `simplex_ibc_checkpoint.json`.

If historical `BlockSync` replay receives `HTTP 409` from a KMS whose
watermark has already moved past a replayed height, `pd` invokes
`advance_header_chain_without_commit(prep, last_app_hash)` so `last_block_id`
and `last_commit_hash` stay **byte-for-byte identical to peers** when signing
resumes at the live tip.
