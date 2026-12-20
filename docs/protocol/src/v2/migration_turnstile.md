# Migration & Rolling Turnstile

Penumbra v2 accepts value migrated from `penumbra-1` without requiring users to
expose their `penumbra-1` shielded history, while isolating `penumbra-2` from
any silent compromise of the legacy Groth16 pool.

## Dedicated Migration Channel

Migrations travel over the reserved logical channel identifier:

```text
PQ_MIGRATION_CHANNEL = "channel-18446744073709551615"
```

When a user executes an `Ics20Withdrawal` on `PQ_MIGRATION_CHANNEL` in
`penumbra-1`, `penumbra-1` verifies the legacy spend and queues a migration
record. The `penumbra-2` block driver mints the corresponding post-quantum note
via `migration_note(seq, denom, amount, receiver)`, which delegates to
`ibc_mint_note`:

```text
rseed = BLAKE3("penumbra2-ibc-mint-rseed", "{channel}:{seq}:{is_refund}:{amount}")
```

Because `rseed` is deterministically derived from public packet metadata, the
recipient can reconstruct and verify the minted note commitment independently
without an out-of-band memo.

## Fail-Closed Mainnet Admission Policy

Public transactions submitted to `/submit_tx` are validated against
`TxApplyPolicy`. Mainnet enforces `TxApplyPolicy::mainnet()`:

| Field | `mainnet()` | `devnet()` | Effect |
|---|---:|---:|---|
| `allow_privileged_mints` | `false` | `true` | Rejects public mint flows (`PoolMigrateIn`, `FrostBridgeMint`, `IbcV1Mint`, `IbcV1TimeoutRefund`, `IbcV2EvmMint`) |
| `min_unbonding_epochs` | `2` | `0` | Enforces unbonding delay between `StakeUndelegate` and `StakeUndelegateClaim` |
| `require_recorded_swap_output` | `true` | `false` | Requires `DexSwapClaim` to match an on-chain `BatchSwapOutputData` record |
| `allow_public_migration` | `false` | `false` | Disallows unverified public `PoolMigrateIn` claims |

A public transaction carrying any privileged mint flow is rejected at
admission; value enters exclusively through consensus-verified hooks.

## Cumulative Caps & Rolling Velocity Breaker

To defend against silent inflation or exploitation of the legacy `penumbra-1`
Groth16 circuit, the pool tracks two independent per-asset turnstile guards:

1. **Cumulative cap (`turnstile_caps` / `turnstile_migrated`).** Total value
   migrated for each asset may never exceed its audited `penumbra-1` supply cap.
2. **Per-epoch velocity cap (`turnstile_window_bps`).** When non-zero, this
   limits migrations within a single epoch to
   `turnstile_window_bps / 10000` of `turnstile_caps[asset]` (for example,
   `1000` bps = `10%` per epoch). Attempting to exceed the epoch window sets
   `turnstile_breaker_tripped = true` and halts further migrations until
   governance intervenes.
