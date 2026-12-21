# Validator Mainnet Migration Guide (`penumbra-1` → `penumbra-2`)

Penumbra v2 uses **continuous-height, in-place upgrades** — preserving block
height, Cnidarium JMT history, active shielded notes, and `07-tendermint` IBC
v1 channels with **no genesis reset**.

> **Prerequisite:** Do not execute a mainnet migration until an independent
> third-party audit is complete, governance passes the `UpgradePlan` proposal,
> and the official release binary + `SHA256SUMS.txt` are published.

---

## Step 1: Pre-Migration Readiness (Before Halt Height)

1. **Confirm disk headroom:** Ensure at least `2×` your current RocksDB size
   is free on NVMe for the pre-upgrade backup.
2. **Stage the verified release binary:** Download the exact release tarball,
   verify `sha256sum -c SHA256SUMS.txt`, and place it at
   `/usr/local/bin/pd.next` (do **not** overwrite the running binary yet).
3. **Provision isolated keys:**
   - Generate your **Bonsai-160 consensus seed** (`pd pq-keygen`) with
     `chmod 0600`.
   - Provision your **external Ed25519 KMS signer** (`pd kms-signer`) on a
     loopback or private WireGuard/mTLS interface with a durable
     `kms.watermark` path. See
     [External KMS & 67-of-100 Custody](../custody/kms_and_threshold.md).
4. **Coordinate peer manifest:** Verify the SHA-256 digest of
   `validators-public.json` across validator operators before the halt height.

---

## Step 2: Governance Halt & Snapshot Backup

1. Monitor `GET /upgrade/status` as the chain approaches the `UpgradePlan`
   target height `H`:
   ```bash
   curl -fsS http://127.0.0.1:26657/upgrade/status | jq .
   ```
2. At height `H`, `pd` sets the persistent halt bit and stops consensus cleanly
   after committing block `H`. Confirm the process has exited cleanly.
3. **Take a cold backup** before touching state:
   ```bash
   sudo cp -a /var/lib/penumbra/data /var/lib/penumbra/data.bak-pre-v2
   ```
   *(On ZFS, prefer an instant `zfs snapshot`.)*

---

## Step 3: Run Deterministic In-Place Migration

Swap the binary and run `pd migrate simplex-upgrade`:

```bash
sudo install -m 0755 /usr/local/bin/pd.next /usr/local/bin/pd

pd migrate \
  --home /var/lib/penumbra/data \
  --force \
  simplex-upgrade \
  --target-app-version <TARGET_APP_VERSION>
```

What this command performs deterministically:
1. Reads `pq_pool/snapshot` (checking nonverifiable in-place key first, with
   fallback to legacy verifiable key) and verifies
   `restored.state_commitment() == pq_pool/state_root`.
2. Bumps `app_version` to `<TARGET_APP_VERSION>`.
3. Clears the persistent halt flag **without altering block height** (`H`).
4. Writes `/var/lib/penumbra/data/upgrade_receipt.json` containing
   `post_upgrade_root_hash`.

---

## Step 4: Verify Unanimous `post_upgrade_root_hash` Parity

**Do NOT start consensus until validators confirm identical state roots:**

```bash
cat /var/lib/penumbra/data/upgrade_receipt.json | jq '{height, app_version, post_upgrade_root_hash}'
```

Share `post_upgrade_root_hash` in the validator coordination channel. Every
honest validator **must** report the exact same 32-byte hex digest. If yours
differs:
- **Stop immediately** (do not start `pd simplex-start`).
- Restore `/var/lib/penumbra/data.bak-pre-v2`, verify your binary checksum,
  and investigate before retrying.

---

## Step 5: Start `pd simplex-start` & Confirm Post-Upgrade Invariants

1. Ensure `penumbra2-kms` is running and reachable over your private link.
2. Start `pd simplex-start` in replicated PQ3 P2P mode (matching the coordinated
   `--genesis-unix-ms`, `--peers`, `--validators-public-file`, and `--zoda-k`).
   *(Note: `replicated.rs` automatically grants a post-restart sync grace
   window `sync_grace_until_ms` so staggered validator startups rejoin cleanly
   without premature view nullification.)*
3. Confirm height advances past `H` with zero consensus faults:
   ```bash
   curl -fsS http://127.0.0.1:26657/status | jq '{height, epoch, app_version, max_block_pq_txs, nullified_slots}'
   ```
4. Verify **`07-tendermint` IBC v1 header continuity** (exact historical height
   lookup):
   ```bash
   H=$(curl -fsS http://127.0.0.1:26657/status | jq -r '.height')
   curl -fsS "http://127.0.0.1:26657/ibc/v1/signed_header?height=$((H - 1))" | jq '.header.height'
   ```
   The returned height must equal `$((H - 1))`, preserving
   `Header(H+1).app_hash == JMT(H)`.
5. Resume **Hermes** IBC relayers and confirm pending packets clear without
   client freeze.

---

## Step 6: Rollback & Incident Checklist

- **Never delete `kms.watermark` or `replicated_hwm.postcard`:** Deleting
  signing high-water marks after voting can cause equivocation and slashing.
- **If `post_upgrade_root_hash` diverges:** Halt before signing any post-upgrade
  vote, preserve logs + `upgrade_receipt.json`, and coordinate with peers.
- **If a peer lags behind:** Let `BlockSync` catch up automatically from
  verified quorum-certified archives; do **not** bypass HWM checks.
- **Keep `data.bak-pre-v2`** until at least one full epoch rollover completes
  cleanly across all IBC channels.
