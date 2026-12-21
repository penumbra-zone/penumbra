# External KMS & 67-of-100 Threshold Custody

Penumbra v2 isolates classical and external-chain signing keys completely out
of the `pd` validator process.

## 1. External Ed25519 KMS Signer (`pd kms-signer`)

Used for signing `CanonicalVote` headers that preserve Cosmos `07-tendermint`
IBC v1 continuity:

- Key file stored `chmod 0600` outside `pd`'s data directory.
- Authenticated with `PENUMBRA_KMS_RPC_TOKEN` (constant-time check; always run
  over loopback, WireGuard, or mTLS — never plain public HTTP).
- Persists an atomic `fsync`ed anti-double-sign watermark before returning any
  signature (`HTTP 409` on any height/round/vote regression or equivocation,
  even across restarts).
- `pd` cryptographically verifies every returned signature before committing a
  `SignedHeader`.

## 2. 67-of-100 Threshold L1 Custody (`Zcash → opZEC`, `Bitcoin → pBTC`)

For UTXO / shielded L1 bridges without native light clients:

- **Keyless coordinator (`pd custody-coordinator`):** Holds zero secret share
  material, enforces the pinned `CustodyOperatorManifest`, fans out signing
  requests with bounded concurrency (`Semaphore(64)`), and aggregates `>= t`
  partial signatures.
- **Signer daemon (`pd custody-node`):** Holds a single operator share
  (`chmod 0600`), authenticates RPC callers via `PENUMBRA_CUSTODY_RPC_TOKEN`,
  and maintains an `fsync`ed anti-equivocation withdrawal ledger (`HTTP 409` on
  conflicting payload reusing a `withdrawal_id`).

Generate an operator share for a custody ceremony:

```bash
pd custody-keygen \
  --signer-index <INDEX> \
  --share-file /var/lib/penumbra2/custody.share \
  --url "https://custody-op-<INDEX>.example:26700" \
  --operator-name "<YOUR_ORG>" \
  --backend zcash-pq-bonsai \
  --network mainnet
```

Always protect coordinator ↔ signer traffic with WireGuard or mTLS, and back up
both `custody.share` and the withdrawal ledger securely.
