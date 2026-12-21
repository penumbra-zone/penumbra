# User Turnstile Migration (`penumbra-1` → `penumbra-2`)

Penumbra v2 keeps `penumbra-1` and `penumbra-2` cleanly isolated behind a
**one-way rolling turnstile** so cold-wallet funds stay recoverable without a
forced migration deadline or genesis snapshot.

## How It Works

1. Generate a post-quantum `penumbra21...` address in your v2 wallet (48-byte
   BIP-350 Bech32m).
2. Withdraw legacy funds from `penumbra-1` targeting the reserved migration
   channel **`18446744073709551615`** (`u64::MAX`):

   ```bash
   pcli tx withdraw \
     --channel 18446744073709551615 \
     --to penumbra21... \
     1000000000upenumbra
   ```

3. Verify your migrated note position via RPC:

   ```bash
   curl -fsS https://pq.penumbra2.rotko.net/migrate/info | jq '.minted[:5]'
   ```

## Security Guardrails

- **No public minting:** Under `TxApplyPolicy::mainnet()`, any public
  transaction attempting to reference channel `18446744073709551615` or forge
  `PoolMigrateIn` is unconditionally rejected.
- **Velocity circuit breakers:** Per-asset `turnstile_caps` and per-epoch
  `turnstile_window_bps` bound how much legacy value can migrate in a single
  epoch while `penumbra-1` remains active.
- **Kill switch:** Governance can set `legacy_v1_frozen = true` if a
  discrete-log break on `penumbra-1` is ever suspected, freezing further legacy
  inflows immediately without affecting native `penumbra-2` `UM` balances.
