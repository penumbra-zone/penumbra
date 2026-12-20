# Continuous Upgrades

Penumbra v2 supports in-place, continuous-height upgrades that preserve the
block height, Cnidarium JMT history, and IBC channel state without resetting
genesis.

## Governance Halt & Restart Flow

1. When a scheduled governance `UpgradePlan` reaches its target height, `pd`
   sets the persistent halt flag and stops consensus cleanly after committing
   that block. Live upgrade status is served at `GET /upgrade/status`.
2. On startup, `pd simplex-start` checks `App::is_ready` and refuses to resume
   while the halt flag remains set.
3. Each operator runs the deterministic migration command:

   ```bash
   pd migrate --home /var/lib/penumbra --force simplex-upgrade --target-app-version 13
   cat /var/lib/penumbra/upgrade_receipt.json
   ```

4. The migration verifies the stored `pq_pool/snapshot` against
   `pq_pool/state_root`, updates `app_version`, clears the halt bit without
   altering block height, and writes `upgrade_receipt.json` containing
   `post_upgrade_root_hash`.
5. Operators compare `post_upgrade_root_hash` across validators before
   restarting `pd simplex-start` on the upgraded binary.

## Invariants Across Upgrades

- Block height increases strictly across the upgrade boundary (no genesis
  reset).
- `pq_pool/snapshot` deserializes canonically and hashes to the recorded
  `pq_pool/state_root`.
- Active IBC clients and channels remain continuous under the `07-tendermint`
  `Header(H+1).app_hash == JMT(H)` invariant.
- Unanimous `post_upgrade_root_hash` parity confirms deterministic state
  migration across the validator set.

## Pre-Release Security Requirements

Before securing significant real-world value on mainnet, deployments require:

1. An independent third-party cryptographic audit covering the $\mathbb{F}_{2^{128}}$
   Vision-4 implementation, the Ligerito masked-zerocheck HVZK layer and query
   grinding soundness accounting, the `tx_circuit` R1CS constraints, and the
   `PQ3` handshake.
2. Multi-machine, multi-operator testnet operation with continuous IBC relayer
   activity and realistic network faults.
3. Independent multi-operator key generation ceremonies for the pinned
   67-of-100 `CustodyOperatorManifest` prior to enabling uncapped bridge
   deposits.
