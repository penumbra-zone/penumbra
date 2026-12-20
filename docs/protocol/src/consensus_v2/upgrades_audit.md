# Continuous-Height Upgrades, Audit Brief & Verification

Implementation:
- `crates/bin/pd/src/migrate/simplex_upgrade.rs` (240 LOC)
- `docs/audit/penumbra2-crypto-audit-brief.md`
- `scripts/run-audit-suite.sh`
- `scripts/soak-shadow-mainnet.sh`

## Governance `UpgradePlan` Halt & `pd migrate simplex-upgrade`

Penumbra v2 performs **in-place continuous-height upgrades** with zero genesis
reset and zero IBC channel breakage:

1. On startup, `pd simplex-start` checks `App::is_ready` and refuses to boot if
   the governance halt flag is set.
2. After every committed block, `pd` checks `is_chain_halted()` and stops
   consensus cleanly at the exact scheduled `UpgradePlan` height. Live status
   is exposed at `GET /upgrade/status`.
3. Every operator runs:
   ```bash
   pd migrate --home /var/lib/penumbra simplex-upgrade --target-app-version 13
   cat /var/lib/penumbra/upgrade_receipt.json
   ```
   The migration verifies `pq_pool/snapshot` against `pq_pool/state_root`,
   bumps `app_version`, clears the halt bit **without** resetting block height,
   and emits `upgrade_receipt.json` so operators verify bit-for-bit identical
   `post_upgrade_root_hash` before restarting.

## One-Command Offline Audit & Soak Verification

All tests run **100% offline** on pinned Rust `1.91.0` (`rust-toolchain.toml`):

```bash
# Run all Ligerito + Penumbra unit & adversarial forgery suites
bash scripts/run-audit-suite.sh

# Include the live 12-process shadow-mainnet soak & chaos drill
bash scripts/run-audit-suite.sh --with-soak
```

### Verified Results (2026-12-20)

| Suite / Drill | Result |
|---|---|
| `ligerito` (`postcard-serde`) | **55 / 55 PASSED** (`13s`) |
| `ligerito` (`--no-default-features --features verifier-only`) | **PASS** |
| `ligerito-binary-fields --lib` | **13 / 13 PASSED** |
| `ligerito-wots --lib` | **PASS** |
| `ligerito-vm` | **9 / 9 PASSED** |
| `penumbra-pq-pool --lib` | **41 / 41 PASSED** (1 ignored) |
| `penumbra-consensus-simplex --lib -- --test-threads=4` | **38 / 38 PASSED** |
| `pd --lib` (Rust `1.91.0`, incl. 67-of-100 custody + KMS + `ProdVerifier`) | **19 / 19 PASSED** (`5.00s`) |
| `soak-shadow-mainnet.sh` (4 `kms-signer` + 3 `custody-node` + 1 keyless `custody-coordinator` `--manifest` + 4 `pd simplex-start` `PENUMBRA_MAINNET_MODE=1`) | **PASSED (4/4 parity, `41s`)**: Phase 1 (`height=8`), Phase 2 `SIGKILL`+`BlockSync` (`height=16`), Phase 3 Bonsai rollover (`view=69, height=67`), Phase 4 4/4 `simplex-upgrade` (`post_root=0986d85d..., height=71, app_version=13, faults=0`) |

## Pre-Release External Checklist

Before putting significant real user value behind the network:
1. Complete an independent third-party review using `docs/audit/penumbra2-crypto-audit-brief.md`.
2. Run a multi-day multi-machine operator soak over WireGuard/mTLS with live Hermes IBC relayer continuity.
3. Conduct the multi-operator 67-of-100 threshold custody ceremony before enabling uncapped external bridge deposits.
