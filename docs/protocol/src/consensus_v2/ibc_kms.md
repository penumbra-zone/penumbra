# IBC Continuity & External KMS

To remain compatible with existing Cosmos `07-tendermint` light clients and
relayers, Penumbra v2 emits CometBFT-compatible headers and canonical votes
committed by a validator's signing key — isolated inside a standalone
`pd kms-signer` process.

## The `07-tendermint` ABCI State-Root Invariant

Following standard ABCI semantics, block `H + 1` commits the application state
root produced by executing block `H`:

```text
Header(H + 1).app_hash == JMT(H)
```

When a node catches up via `BlockSync` without re-executing a committed height,
it advances the header chain continuity tracker (`last_block_id`) through
`advance_header_chain_without_commit` so subsequent `CanonicalVote` structures
remain valid for light-client verification.

## External KMS Signer (`pd kms-signer`)

Validator `07-tendermint` bridge signing keys are isolated from the main `pd`
networking process behind `pd kms-signer` (initialized with `pd kms-keygen`).

### Wire API

- `KmsPubkeyResp` — returns the signer's public key and `chain_id`.
- `KmsSignVoteReq` / `KmsSignVoteResp` — accepts canonical vote metadata and
  sign bytes, enforces monotonicity, persists the updated watermark, and returns
  the signature.

Remote KMS signing runs outside global consensus mutexes so slow or restarting
signers cannot deadlock P2P loops.

### Anti-Double-Sign Watermark State Machine

`KmsWatermark` is persisted atomically with `fsync` before any signature is
returned:

```rust
pub struct KmsWatermark {
    pub chain_id: String,
    pub last_height: u64,
    pub last_round: u32,
    pub last_vote_type: u8,
    pub last_sign_bytes_hash_hex: String,
    pub last_signature_hex: String,
    pub recent_signed: BTreeMap<String, CachedKmsVote>,
}
```

Key format: `"{height}:{round}:{vote_type}"`.

Decision rules on incoming `(height, round, vote_type, sign_bytes_hash)`:

1. **Chain ID mismatch:** reject immediately.
2. **Idempotent replay:** if `(height, round, vote_type)` exists in
   `recent_signed` (bounded to `MAX_RECENT_SIGNED_VOTES = 64`) and
   `sign_bytes_hash` matches the cached value, return the cached signature
   without re-signing.
3. **Equivocation:** if `(height, round, vote_type)` matches a cached entry or
   the watermark tuple with a **different** `sign_bytes_hash`, refuse to sign
   and return an error.
4. **Regression:** if `(height, round, vote_type)` is strictly lower than
   `(last_height, last_round, last_vote_type)`, refuse to sign.
5. **Advance:** update the watermark, insert into `recent_signed`, prune oldest
   entries above 64, atomically write and `fsync` to disk, and return the new
   signature.

This ensures safe restarts and idempotent `BlockSync` retries while strictly
preventing equivocation at any `(height, round, vote_type)`.
