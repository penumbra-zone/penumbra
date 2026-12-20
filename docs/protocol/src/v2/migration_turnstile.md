# Migration & Rolling Turnstile Circuit Breaker

Value moves from the legacy `penumbra-1` shielded pool into `penumbra-2` via a
**consensus-only burn migration channel**, eliminating any privileged bridge
signer or public mint RPC.

## Consensus-Only `PQ_MIGRATION_CHANNEL`

1. A user submits an ordinary `penumbra-1` `Ics20Withdrawal` targeting the
   reserved channel `channel-18446744073709551615` (`PQ_MIGRATION_CHANNEL`),
   with their `penumbra2_...` destination address as `receiver`.
2. That withdrawal **burns** the fungible asset inside the v1 state machine and
   enqueues a deterministic mint record under `pq_pool/ibc_v1_mints/recv/...`
   in Cnidarium.
3. During block execution, consensus deterministically calls
   `consensus_mint_ibc_note` using the fixed randomness seed:
   ```text
   rseed = BLAKE3-sponge("penumbra2-ibc-mint-rseed", "<channel>:<seq>:false:<amount>")
   ```
4. The recipient's wallet (Zafu Beta / `pcli pq`) rebuilds the exact note via
   `pq_migration_note(receiver, denom, amount, seq, position)` and spends it
   normally inside the Vision-4 shielded pool.

### Mainnet Policy Enforcement

On `mainnet_mode` (`TxApplyPolicy::mainnet()`), any user-submitted transaction
on `/submit_tx` attempting to execute privileged mint flows directly
(`PoolMigrateIn`, `FrostBridgeMint`, `IbcV1Mint`, `IbcV1TimeoutRefund`,
`IbcV2EvmMint`) is unconditionally rejected with `UnauthorizedPrivilegedMint`.

## 10% Rolling Turnstile Circuit Breaker

To bound worst-case blast radius if an undiscovered bug ever affected either
pool during transition:

- `pq_pool.turnstile_window_bps = 1000` (10% of the asset cap per epoch).
- If cumulative migrations for an asset within a single epoch exceed 10% of its
  configured cap, migration automatically halts until governance intervenes.
- Governance also controls the migration cutoff height via
  `shieldedPoolParams.pqMigrationDeadlineHeight`.

## Unbonding & DEX Swap Claim Checks

Under `TxApplyPolicy::mainnet()`:
- Immature `StakeUndelegateClaim` actions are rejected before execution.
- Unrecorded `DexSwapClaim` actions are rejected.
