# 67-of-100 Pinned-Manifest Threshold Custody

Bridge custody keys **never** live inside `pd` in mainnet or replicated-P2P
mode. Instead, `pd simplex-start` delegates deposit-address derivation and
status checks over authenticated HTTP (`PENUMBRA_CUSTODY_RPC_URL` +
`PENUMBRA_CUSTODY_RPC_TOKEN`) to a standalone two-tier daemon.

Implementation: `crates/bin/pd/src/custody_daemon.rs` (1,625 LOC).

## Architecture

- **`pd custody-keygen`:** Generates or loads an operator's `chmod 0600`
  `OsRng` 32-byte share file and emits **only** public JSON
  (`signer_index`, `operator_name`, `url`, `bonsai_pk_hex`,
  `share_commitment_hex`) for offline manifest assembly.
- **`pd custody-node`:** One isolated process per operator, holding only that
  operator's share. Signs partial Bonsai-160 attestations for
  `/derive-address` and `/partial-sign`.
- **`pd custody-coordinator`:** Stateless, **keyless** verifier holding zero
  secret keys. Fans out concurrently across `n` operator signers (bounded by
  `Semaphore(64)`), verifies `>= threshold` distinct pinned Bonsai-160
  signatures, and fails closed (`HTTP 503`) whenever quorum is unavailable.

## Security Properties Enforced

1. **Pinned Operator Manifest (`--manifest`):** Every response from every URL
   must match the pinned `signer_index`, `bonsai_pk_hex`,
   `share_commitment_hex`, `backend`, `network`, and `custody_epoch`. Rogue or
   substituted keys are rejected before counting toward quorum.
2. **Epoch Domain Separation (`custody_epoch`):** Address derivation,
   withdrawal signing, and group public key computation all hash
   `custody_epoch.to_le_bytes()`, preventing cross-epoch replay across reshares.
3. **Subset-Invariant Deposit Addresses:** When `--manifest` is loaded, the
   group key is computed over **all `n` pinned operators** rather than only
   whichever `t` happened to answer first. A `67/100` online subset derives the
   exact same `zpqtest1...` / `zpq1...` address as `100/100`.
4. **Persistent Anti-Equivocation Withdrawal Ledger:** Each `custody-node`
   persists signed `(withdrawal_id → digest_hex, bonsai_sig_hex)` records
   atomically (`tmp` + `File::sync_all()` + `rename`) **before** returning
   `HTTP 200`. Identical retries succeed idempotently; reusing a
   `withdrawal_id` for a different amount/destination returns `HTTP 409 Conflict`
   (and fails closed at coordinator with `HTTP 503`).
5. **Backend Versioning:** Explicitly tagged `orchard-frost` (`quantum_ready: false`)
   or `zcash-pq-bonsai` (`quantum_ready: true`).

## Verified 67-of-100 Scale Test

`pd::custody_daemon::tests::test_67_of_100_pinned_manifest_quorum_invariance_rogue_rejection_and_equivocation`
launches **100** live Bonsai-160 signer endpoints and asserts:

1. `100/100` `/deposit-address` succeeds with canonical `(addr_100, group_pk_100)`.
2. After gracefully stopping 33 signers (`67/100` online), `/deposit-address`
   succeeds with identical `addr_67 == addr_100` and `group_pk_67 == group_pk_100`.
3. Substituting 1 online signer with a rogue keypair drops verified count to
   `66 < 67` → coordinator fails closed with `HTTP 503`.
4. Restoring the honest 67th signer allows withdrawal signing (`67/100`) and
   idempotent retry, while mutating `amount` on the same `withdrawal_id`
   returns `HTTP 409` from signer 0 and `HTTP 503` from the coordinator.

## L1 Quantum-Upgrade Resilience Posture

A post-quantum Penumbra v2 shielded pool does **not** protect bridged IOUs if
their underlying L1 vault outputs are broken on L1:

- **Native `UM` & PQ-native escrows:** Zero elliptic-curve assumptions; fully
  independent of external L1 upgrade timelines.
- **Zcash (`opZEC`):** Zcash's shielded pool (`Ironwood` / hash-derived key
  tree) retains hash-preimage quantum recoverability for single-seed keys,
  though a threshold bridge vault must preserve hash-based recovery commitments
  across backend transitions (`orchard-frost` → `zcash-pq-bonsai`).
- **Bitcoin (`pBTC`):** Legacy ECDSA/Taproot UTXOs have no built-in
  hash-preimage recovery and require an on-chain sweep once PQ outputs
  activate; keep legacy BTC vaults disabled or strictly capped until then.
