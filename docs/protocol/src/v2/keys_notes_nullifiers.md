# Keys, Notes, Memos & Tachyon Nullifiers

Implementation:
- `crates/pq/pq-pool/src/keys.rs`
- `crates/pq/pq-pool/src/memo.rs`
- `crates/pq/pq-pool/src/tree.rs` (498 LOC)
- `crates/pq/pq-pool/src/pool.rs` (1,894 LOC)

## Post-Quantum Key Hierarchy

Every `penumbra-2` account derives its keys purely from a 32-byte secret seed
using domain-separated Vision-4 hashes (zero elliptic curves):

1. **Spend authority:** $(\text{ask}, \text{nk})$ derived from the root seed.
2. **Public authorizing key:** $\text{ak} = H_{\text{ak}}(\text{ask})$.
3. **Incoming viewing key:** $\text{ivk} = H_{\text{ivk}}(\text{ak} \parallel \text{nk})$.
4. **Diversified address:** $\text{pk}_d = H_{\text{pk}_d}(\text{ivk} \parallel d)$,
   encoded with the `penumbra2_...` prefix.

In Zafu Beta, `pq_derive_wallet(secret_material, account_index)` deterministically
derives the PQ wallet from the existing vault mnemonic without storing a
separate unbacked seed.

## 512-Byte Padded Encrypted Memos

To enable cross-device note discovery (change notes, swap outputs, IBC mints,
escrow payouts) without leaking plaintext sizes:

- Every note output carries a fixed-size **512-byte padded `PqEncryptedMemo`**.
- Self-notes (change, LP/swap returns) are encrypted under the sender's private
  `ivk` (`pq_encrypt_note_memo(..., self_note = true)`).
- Peer notes are encrypted for the recipient's `PqAddress`
  (`pq_encrypt_note_memo(..., self_note = false)`).
- Wallet scanning calls `pq_try_decrypt_note_memo` locally; failed trials
  reveal nothing to the node.

## Commitment Tree & Tachyon Epoch-Pruned Nullifiers

Unlike unbounded append-only nullifier sets that grow forever, `tree.rs`
organizes nullifiers into **Tachyon pruning epochs** (`blocks_per_epoch`):

- Each note commitment sits in a depth-24 Vision-4 Merkle tree whose root
  forms the public `anchor` input to spend proofs.
- Nullifiers spent in epoch $e$ remain in the active double-spend set until
  epoch rollover, after which expired epochs are pruned while maintaining the
  pruned counter (`total_pruned_nullifiers`) and rolling epoch anchor.
- On-chain `/status` exposes `anchor_root`, `state_root`, `note_count`,
  `active_nullifiers`, `pruned_nullifiers`, and `epoch` live.

## Atomic Single-WriteBatch JMT Persistence & Canonical Determinism

A major source of subtle multi-validator divergence is storing shielded-pool
state in sidecar JSON files or serializing `HashSet`s whose iteration order
depends on per-process SipHash keys.

Penumbra v2 eliminates both risks:

1. **Canonical `BTreeSet` everywhere:** All 16 serialized `HashSet` fields across
   `pool.rs`, `tree.rs`, and `tx.rs` were replaced with `BTreeSet`, guaranteeing
   bit-for-bit identical `postcard` snapshots across independent processes and
   hosts.
2. **Same-WriteBatch Cnidarium JMT commit:** At every block, epoch rollover
   completes *before* commit, and all PQ state keys are written inside the
   **exact same RocksDB `StateDelta`** as `Header.app_hash`:
   - `pq_pool/state_root`
   - `pq_pool/note_count`
   - `pq_pool/epoch`
   - `pq_pool/snapshot`
   - `pq_pool/compute_snapshot`
   - `pq_pool/da_pins_snapshot`
3. **DA Blob Quotas:** Uploaded DA pin blobs enforce anti-reupload (`HTTP 409`)
   and a `256 MiB` storage quota (`HTTP 507`).
