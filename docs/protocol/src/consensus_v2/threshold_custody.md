# 67-of-100 Threshold Custody

External L1 bridge custody in Penumbra v2 is separated from validator consensus
into independent `pd custody-node` signer daemons coordinated by a keyless
`pd custody-coordinator`.

## Architecture

- **Keyless coordinator (`pd custody-coordinator`).** Holds zero secret share
  material. Loads a pinned `CustodyOperatorManifest`, fans out signing requests
  with bounded concurrency (`Semaphore(64)`), collects at least `threshold`
  partial signatures (67 of 100 in production), and aggregates the final
  withdrawal signature.
- **Signer daemon (`pd custody-node`).** Holds a single operator's secret share
  (`chmod 0600`, initialized by `pd custody-keygen`), authenticates RPC callers
  via `PENUMBRA_CUSTODY_RPC_TOKEN`, and maintains an `fsync`ed
  anti-equivocation withdrawal ledger (`SignedWithdrawalRecord`).

## Pinned Operator Manifest

The coordinator refuses to operate against unpinned operator sets. Every
deployment binds to a `CustodyOperatorManifest`:

```rust
pub struct CustodyOperatorManifest {
    pub custody_epoch: u64,
    pub backend: String,
    pub network: String,
    pub threshold: usize,
    pub operators: Vec<CustodyOperatorEntry>,
}

pub struct CustodyOperatorEntry {
    pub signer_index: usize,
    pub operator_name: String,
    pub url: String,
    pub bonsai_pk_hex: String,
    pub share_commitment_hex: String,
}
```

Deposit address derivation is subset-invariant for a given `custody_epoch` and
manifest, so any qualifying threshold subset produces the same aggregated
signature under the shared group key.

## Anti-Equivocation Withdrawal Ledger

Before releasing a partial signature for a withdrawal request, each
`pd custody-node` checks its persistent `SignedWithdrawalRecord` ledger:

- An identical replay of a previously signed withdrawal ID returns the stored
  partial signature idempotently.
- A conflicting payload reusing the same withdrawal ID is rejected.
- New records are durably `fsync`ed before the response leaves the daemon.

## L1 Assumption Boundary

Threshold custody protects bridged deposits against compromise of fewer than
`threshold` independent operators. It does **not** eliminate the cryptographic
assumptions of the external L1 asset itself:

- While an external L1 relies on discrete-logarithm signatures, bridged
  representations of that asset remain bounded by the source chain's security
  and threshold signature scheme.
- Native `UM` and in-pool shielded escrows do not depend on `custody-node` or
  any threshold elliptic-curve key.
- Because custody identities, share commitments, and `custody_epoch` are
  versioned in `CustodyOperatorManifest`, threshold backends can be rotated as
  external L1 chains adopt post-quantum signature schemes.
