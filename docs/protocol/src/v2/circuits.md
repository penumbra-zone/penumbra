# R1CS Circuits & Shielded Escrow

This chapter specifies the shielded transaction circuit
(`STATEMENT = b"penumbra2-tx-v2"`), non-spending private governance and
liquidity-tournament voting, and programmable shielded escrow.

Constants:

- `TREE_DEPTH = 24` — depth of the Vision-4 note commitment Merkle tree.
- `SUM_BITS = 72` — bit width of per-asset integer balance accumulators (prevents
  overflow when summing up to 255 64-bit values).
- Domain separators `D_ASK..D_VOTE` are defined in
  [Keys, Notes, Memos & Nullifiers](./keys_notes_nullifiers.md).

## Shielded Transaction Circuit

The circuit shape depends **only** on `TxPublic`: the anchor, the count of
spends, the count and public metadata of votes, the count of outputs, the
public external value items, and the asset-slot count `n_slots`.

### Invariants

1. **Ownership.** Every spent note and every voting note is committed under a
   diversified public key `pk_d` derived from the prover's secret spending
   material `(ask, nk)`.
2. **Inclusion.** Every spent note and every voting note exists as a leaf in the
   depth-24 Vision-4 note commitment tree rooted at the public `anchor`.
3. **Uniqueness.** Each spend reveals a deterministic nullifier `nf` bound to
   `(nk, cm)`. Each vote reveals a deterministic proposal-scoped nullifier
   `nf_vote` bound to `(nk, scope, cm)`.
4. **Value conservation.** For every asset type appearing in spends, outputs, or
   public `external_flows`, the integer sum of inflows equals the integer sum of
   outflows with no 64-bit or 72-bit overflow.
5. **Privacy.** Note amounts, asset identifiers, note openings, Merkle paths,
   diversified keys, and asset-to-slot assignments remain private witnesses.

### Local Justification

- Bit constraints $b(b + 1) = 0$ ensure every amount lies in $[0, 2^{64})$ and
  every selector bit lies in $\{0, 1\}$.
- Every Merkle path bit $p_j \in \{0, 1\}$ orders children via
  $L = \text{cur} + p_j(\text{cur} + \text{sib})$ and
  $R = \text{cur} + \text{sib} + L$ before applying Vision-4 MMO compression.
- Per-slot integer addition checks that the carry-out bit at index `SUM_BITS`
  is zero, preventing wraparound modulo $2^{72}$.

### Global Justification

- The consensus pool rejects any `anchor` not present in the bounded FIFO window
  `anchor_history` (`MAX_VALID_ANCHORS = 256`).
- The consensus pool rejects duplicate spend nullifiers against
  `spent_canonical_nullifiers` and duplicate vote nullifiers against
  `used_vote_nullifiers`.
- Because `pk_d` is 256 bits (`[F; 2]`), binding `nf` to `(nk, cm)` prevents
  birthday collisions across distinct key sets from minting two nullifiers for
  the same note commitment.

### Public Inputs

1. `anchor: [F; 2]` — note commitment tree root.
2. `nullifiers: Vec<[F; 2]>` — one spend nullifier per spent note.
3. `outputs: Vec<[F; 2]>` — one note commitment per created output note.
4. Public external value items `items: Vec<{ asset, amount, inflow }>`, folded
   in as verifier-known constants.
5. Public vote descriptors `votes: Vec<{ power, scope, allowed_assets, nullifier }>`,
   whose nullifiers are folded in as verifier-known constants.
6. `n_slots: usize` — upper bound on distinct asset types balanced in the
   transaction.

### Private Witnesses

- For each spend and vote (`SpendWitness`):
  - Secret material: `ask: [F; 2]`, `nk: [F; 2]`.
  - Note fields: `asset: [F; 2]`, `amount` (64 bits), `d: F`, `rseed: [F; 2]`.
  - Merkle opening: `position` (24 bits), `siblings: [[F; 2]; 24]`.
- For each output (`NoteV2`):
  - `asset: [F; 2]`, `amount` (64 bits), `d: F`, `pk_d: [F; 2]`, `rseed: [F; 2]`.
- For value balance:
  - `slot_assets: [[F; 2]; n_slots]` — secret assignment of one asset ID per slot.
  - One-hot selector bits assigning each value item to exactly one slot.

### R1CS Statements

#### Owned Note Sub-Circuit (`owned_note`)

Given a note witness and public `anchor`:

1. $\mathsf{ak} = \mathsf{Vision}_4(D_{\text{AK}},\; \mathsf{ask}_0, \mathsf{ask}_1)$
2. $\mathsf{ivk} = \mathsf{Vision}_4(D_{\text{IVK}},\; \mathsf{ak}_0, \mathsf{ak}_1, \mathsf{nk}_0, \mathsf{nk}_1)$
3. $\mathsf{pk}_d = \mathsf{Vision}_4(D_{\text{PKD}},\; \mathsf{ivk}_0, \mathsf{ivk}_1, d)$
4. $\mathsf{cm} = \mathsf{Vision}_4(D_{\text{CM}},\; \mathsf{asset}_0, \mathsf{asset}_1, \mathsf{amount}, d, \mathsf{pk}_{d,0}, \mathsf{pk}_{d,1}, \mathsf{rseed}_0, \mathsf{rseed}_1)$
5. Enforce $a_j \in \{0, 1\}$ for all 64 bits of $\mathsf{amount}$.
6. Starting from $\text{cur}_0 = \mathsf{cm}$, for each level $\ell = 0, \dots, 23$:
   - Enforce $p_\ell \in \{0, 1\}$.
   - $L_\ell = \text{cur}_\ell + p_\ell \cdot (\text{cur}_\ell + \text{sib}_\ell)$
   - $R_\ell = \text{cur}_\ell + \text{sib}_\ell + L_\ell$
   - $\text{cur}_{\ell+1} = \mathsf{Compress}(L_\ell, R_\ell)$
7. Enforce $\text{cur}_{24} = \mathsf{anchor}$.

#### Spend Check

For each spend $i$: execute `owned_note` and enforce

$$\mathsf{Vision}_4(D_{\text{NF}},\; \mathsf{nk}_0, \mathsf{nk}_1, \mathsf{cm}_0, \mathsf{cm}_1) = \mathsf{nf}_i$$

#### Output Check

For each output $i$: enforce 64-bit range check on $\mathsf{amount}$ and

$$\mathsf{Vision}_4(D_{\text{CM}},\; \mathsf{asset}_0, \mathsf{asset}_1, \mathsf{amount}, d, \mathsf{pk}_{d,0}, \mathsf{pk}_{d,1}, \mathsf{rseed}_0, \mathsf{rseed}_1) = \mathsf{cm}_i$$

#### Multi-Asset Value Balance

Collect all spends (`inflow = true`), outputs (`inflow = false`), and public
external items into `items`. For each item $j$ and slot $s \in \{0, \dots, k-1\}$:

1. Allocate selector bit $\text{sel}_{j,s} \in \{0, 1\}$ and enforce
   $\sum_{s=0}^{k-1} \text{sel}_{j,s} = 1$.
2. Enforce $\text{sel}_{j,s} \cdot (\text{asset}_{j,e} + \text{slot\_asset}_{s,e}) = 0$
   for $e \in \{0, 1\}$ (characteristic-2 equality).
3. Add $\text{sel}_{j,s} \cdot \text{amount}_j$ (zero-extended to `SUM_BITS`)
   into `sums_in[s]` or `sums_out[s]`, enforcing carry-out bit $= 0$.
4. For every slot $s$, enforce bit-for-bit equality `sums_in[s] == sums_out[s]`.

Note that distinct slots may hold the same asset ID only if the prover splits
balanced pairs across them; conservation still holds identically per asset.

## Private Governance & LQT Voting

Each entry in `TxPublic::votes` proves eligibility to vote with weight `power`
in domain `scope` without spending the underlying note:

1. Execute `owned_note` against the public `anchor`.
2. Enforce bit-for-bit equality between the note's 64-bit `amount` and public
   `power`.
3. Enforce membership of the note's `asset` in the non-empty public set
   `allowed_assets` using one-hot selectors $\text{sel}_k \in \{0, 1\}$:
   $$\sum_k \text{sel}_k = 1, \qquad \mathsf{asset}_e = \sum_k \text{sel}_k \cdot \text{allowed}_{k,e} \quad (e \in \{0, 1\})$$
4. Enforce equality with the public vote nullifier:
   $$\mathsf{Vision}_4(D_{\text{VOTE}},\; \mathsf{nk}_0, \mathsf{nk}_1, \mathsf{fe}(\mathsf{scope}), \mathsf{cm}_0, \mathsf{cm}_1) = \mathsf{nf\_vote}$$

Because the vote nullifier uses `D_VOTE` and binds `scope`, voting never
prevents spending the note later, and the same note cannot vote twice in the
same proposal or gauge epoch.

## Programmable Shielded Escrow

Penumbra v2 supports shielded escrow contracts backed directly by spent
post-quantum notes and tracked in `active_escrows` and `settled_escrows`.

### State Record (`ShieldedEscrowRecord`)

Each open escrow commits to:

- `escrow_id: Hash32` — unique identifier derived from the opening flow.
- `asset_id: AssetId`, `amount: u64` — locked collateral.
- `party_a_pk: Hash32`, `party_b_pk: Hash32` — counterparty identities.
- `program_id: Hash32`, `initial_state_hash: Hash32` — program binding for
  dispute settlement.
- `deadline_height: u64` — timeout height.
- `escrow_nft_id: AssetId` — receipt asset representing the escrow position.

### Settlement Paths

An active escrow settles at most once through either path:

1. **Cooperative release (`EscrowRelease`).** Mutual counterparty authorization
   releases the locked value into output notes with zero protocol fee.
2. **Verified program settlement (`EscrowZkSettle`).** When counterparties do
   not cooperate, settlement accepts a `VerifiedZkVmVerdict` whose
   `(escrow_id, program_id, initial_state_hash)` matches the on-chain
   `ShieldedEscrowRecord`. Settlement fails closed if any binding mismatches or
   if `escrow_id` is already present in `settled_escrows`.
