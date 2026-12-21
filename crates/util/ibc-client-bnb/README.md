# client-bnb-rs: BNB Chain light client for Penumbra (Agent 2)

This is a standalone Rust crate (`client-bnb`). It verifies BNB Chain (Parlia + fast finality) headers and `eth_getProof` storage proofs. At M2 it becomes a new IBC client type in Penumbra's `pd`. Target networks: Chapel (97) first, and mainnet (56) with the same code.

Everything here is tested against recorded real data in `/vectors/bsc/{chapel,mainnet}`. Anything not checked against real data is marked **UNVERIFIED**.

Pinned references:
- bnb-chain/bsc `4bd1c73016e31038a0ce9fdadce24d19d7128e25`: `consensus/parlia`, `core/types/{block,vote}.go`, `params/config.go`. All `file:line` refs below are at this commit.
- datachainlab/parlia-elc `dda8be7c661bca9f70d6d7ff6bb2e24782cab288` (2026-01-22): read and audited, not ported (see "parlia-elc audit notes").
- bnb-chain/bsc-genesis-contract `84641812a013eda1593e058aeed4dc116c7746eb`: StakeHub, SlashIndicator.
- Crates (exact): `blst =0.3.16` (same as the vector reference `integration/tools/bsc-bls-check`), `k256 =0.13.4`, `tiny-keccak =2.0.2`, `prost =0.13.5`. RLP and the MPT verifier are our own code, fuzzed.

## Run

```
cargo test --offline --all-features                  # 44 tests: 42 on recorded vectors, 2 schema/envelope (protoc)
cargo run --offline --release --example measure      # sizes + timings
cd fuzz && cargo fuzz run decode_header|verify_mpt|verify_update
```

## Messages (I3), `src/types.rs`

Identifiers (proposed at M2, part of I3/I6 once agreed): client type **`xx-bnbchain`** (ids
`xx-bnbchain-{n}`), protobuf package `brinance.lightclients.bnb.v1`, type URLs
`/brinance.lightclients.bnb.v1.{ClientState,ConsensusState,Header,Misbehaviour,MembershipProof}`
(`types::CLIENT_TYPE`, `types::*_TYPE_URL`). Schema: `proto/brinance/lightclients/bnb/v1/bnb.proto`,
checked against the prost structs byte for byte by `tests/proto_schema.rs` (via `protoc`).
ConsensusState tags: `active_validator_set_hash = 3`, `announced_validator_set_hash = 4` (I3 order).

**Proof envelope** (`src/envelope.rs`): classic IBC messages decode proof bytes as an ICS-23
`MerkleProof` before client code runs, so a `MembershipProof` travels as exactly one
`CommitmentProof.exist` with `key = "/brinance.lightclients.bnb.v1.MembershipProof"`,
`value = MembershipProof` bytes, no `leaf`, no `path`. `envelope::encode_ibc_proof` builds it.

MSRV: Rust 1.83 (penumbra's pinned toolchain); feature `rpc-json` adds RPC-JSON -> RLP helpers
for tests and relayer tooling.

These are plain prost structs. Heights are BSC block numbers (IBC revision 0).

- **ClientState**: `chain_id` (56 or 97), `ibc_handler_address` (20 B), `latest_height`, `trusting_period_secs`, `max_clock_drift_secs`, `frozen`, `fork_rules_version` (must equal `fork::FORK_RULES_VERSION`).
- **ConsensusState** at height h:
  - `state_root`.
  - `timestamp_ms` = `Time*1000 + uint256(MixDigest)` (BEP-520, `block.go:167-173`). The decoder requires `MixDigest < 1000`.
  - `announced_validator_set_hash` = the set announced by the latest epoch block E ≤ h.
  - `active_validator_set_hash` = the set **in force** at h, i.e. the set in BSC `snapshot(h)`. That set signs attestations targeting h+1 and seals h+1. It is the set announced at E−1000 while h < E + check_len, and equals `announced` after that.
- **Header** (update message):
  - `trusted_height`.
  - `trusted_announced_validators` and `trusted_active_validators` (encoded sets; the hashes must match the trusted consensus state; `trusted_active_validators` is empty when it equals the announced set). Names are frozen I3 v1; they replace the M1 names `current` (= announced) and `previous` (= active).
  - `segments: [FinalizedSegment]`.
  - A **FinalizedSegment** is `headers: [raw RLP header]`: the head followed by consecutive descendants.
  - There is one segment per epoch block in (trusted_height, target], each headed by that epoch block. A final segment headed by the target follows if the target is not an epoch block.
  - The last segment's head is the new consensus height.
- **MembershipProof**: `account_proof` and `storage_proof` (RLP trie nodes from `eth_getProof`).
- **Misbehaviour**: `header_1` and `header_2` (`client_id` is added by Penumbra).

### Validator set hash (exact definition)

```
enc  = n (1 byte) || for i in 0..n: address_i (20 B) || bls_pubkey_i (48 B) || turnLength (1 byte)
hash = keccak256(enc)
```

`enc` is byte-for-byte the epoch header's `extraData[32 .. 32+1+68n+1]` (`parlia.go:380-410`, `snapshot.go:539-580`). Decoding requires:
- 1 ≤ n ≤ 64 (the vote bitset is a uint64);
- addresses strictly ascending (`prepareValidators` sorts them, `parlia.go:1020-1030`; bit i of `VoteAddressSet` is the i-th address in ascending order, `parlia.go:547-560`);
- turnLength ≥ 1.

The hash binds n and turnLength. Those two values fix the switch offset and the in-turn proposer.

## Verification (`src/verify.rs`)

1. **Basic checks.** Client not frozen, chain id known, fork-rules version equal, `now < trusted.ts + trusting_period`. The trusted sets hash to the consensus-state hashes.
2. **Header checks**, for each segment and each header in it:
   - Strict RLP decode, and `keccak(RLP)` is the hash.
   - Fork rules at `header.time`: era supported, item count 21 (incl. `requestsHash`, no `balHash`/`slotNumber`), empty uncle hash, difficulty ∈ {1, 2}, zero `parentBeaconRoot`, valid ms in `MixDigest`, extraData parses.
   - Consecutive numbers and parent-hash links.
   - Head heights strictly increasing, head timestamps strictly increasing.
   - Every epoch block in (previous head, head] must be the head itself. Otherwise `MissingEpochBoundary`.
3. **Finality of a block F in the segment** (BEP-126). Both attestations must be carried somewhere in the segment:
   - an attestation with `Target = (F, hash F)`, which justifies F; BLS against `snapshot(F−1)`;
   - an attestation with `Source = (F, hash F)`, `Target = (F+1, hash F+1)`, which finalizes F; BLS against `snapshot(F)`.

   This matches BSC: the finalized block only advances on `source+1 == target` (`snapshot.go:228-236`, `getFinalizedNumber` `:278-283`). Ancestors of F in the segment are final by hash linkage. Normally F is the head and the segment is 3 headers long (head, head+1, head+2), which all recorded data confirms.

   BLS details:
   - `FastAggregateVerify(voters' keys, keccak(rlp(VoteData)))`, DST `BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_`, `key_validate`, signature group check. Same as prysm v5.3.2 and the vector reference.
   - Quorum `votes ≥ ceil(2n/3)` of the snapshot's n.
   - Bits ≥ n are rejected. This is stricter than Go, which ignores them.
4. **Rotation.** The set in force for `snapshot(x)`, with E = x − x mod 1000 and *old* = the set in force before the switch, is:

   ```
   in_force(x) = announced(E)  if x ≥ E + check_len(old),  else old
   check_len(s) = (s.n/2 + 1) * s.turnLength − 1          (snapshot.go:243-245, :374)
   ```

   So the new set signs targets from E + (n_old/2+1)·tl_old: E+40 on Chapel (9 validators, tl 8) and E+88 on mainnet (21, tl 8). Nothing is hardcoded. n and tl come from the trusted set.
   - An epoch block's own list is trusted only after the epoch block is finalized by the old set. `check_len ≥ 1` is required, so `snapshot(E)` is always the old set; `check_len` = 0 or ≥ epoch length is rejected.
   - The test `switch_rule_matches_real_bls` verifies every recorded attestation in [E+1, E+100] at both boundaries on both chains with the rule's set. It also checks that none of them verifies with the set on the other side.
5. **Seal (kept as defense in depth).** For every supplied header:
   - `ecrecover(SealHash(header, chain_id))` == coinbase (`block.go:682-718`, `parlia.go:205-227`);
   - coinbase ∈ `in_force(number−1)`;
   - difficulty = 2 iff coinbase is `validators[(number / tl) mod n]` (`parlia.go:711-726`, `snapshot.go:462-471`).

   All recorded headers pass, which is an independent real-data check of the rotation rule.

   **Not checked:** the recency rule `SignRecently` (miner-history window, `snapshot.go:247-282`, `parlia.go:714-716`), because the client holds no block history. Also not checked: back-off timing and gas-limit cascading fields.

   **No trust argument rests on the seal**: finality comes only from BLS (see trust notes).
6. **New consensus state.** The target's `state_root` and `timestamp_ms`, `announced = announced(target)`, `active = in_force(target)`. Then `target.ts ≤ now + max_clock_drift`.

**Partial catch-up** is native: the relayer may stop after any epoch segment, and that epoch block becomes the new trusted height. `multi_step_catch_up_equals_one_shot` steps E1−5 → E1 → E1+20 (before the switch) → E1+95 (after) → E2 → T on both chains and gets the same state as the one-shot update.

### Fork rules (`src/fork.rs`)

The table is keyed by (chain_id, header time). It has rows for Luban … Jenner on both chains, with `params/config.go` line cites (mainnet `:234-256`, Chapel `:289-311`) and parlia constants (`parlia.go:56-64,89`). It fails closed:
- unknown chain;
- time before the first supported era (only Fermi and later is supported; the pre-Fermi rows are informational, and the 200→500→1000 epoch-length transition is not implemented);
- `time ≥ RULES_VALID_UNTIL` = 2027-06-01T00:00:00Z. This horizon is a **policy value that needs human sign-off**. A BNB fork scheduled after the pinned commit only appears in a later bsc release, so the horizon forces a re-review and a `FORK_RULES_VERSION` bump (= a Penumbra upgrade) before it.
- The verifier also rejects an update in which the epoch length changes.

### Membership (`src/membership.rs`, `src/mpt.rs`)

1. Account proof for `ibc_handler_address` under `state_root`; a missing account is `AccountMissing`.
2. Storage proof for `slot = keccak256(abi.encode(keccak256(path), COMMITMENTS_SLOT))`, with `COMMITMENTS_SLOT = 0x1ee2…c900`. The test derives it independently from ERC-7201 `ibc.commitment`.
3. Membership means the stored word equals `keccak256(value)` (I4). Non-membership means a proven-absent slot.

The MPT verifier is our own code and mirrors `integration/tools/vlib.py:mpt_verify`: inline nodes, empty-slot and diverging-path exclusion, no unused nodes, 64-nibble keys. It is tested with the WBNB `balanceOf` vectors (address key, slot 3) on both chains: inclusion, exclusion, wrong address, tampered root/value, truncated and extra nodes, and 512 random byte flips.

## Trust assumptions

1. **≥ 2/3 of each BSC validator set is honest.** In particular, they don't sign BLS votes for two conflicting blocks. This is the only thing finality rests on.
2. **No automatic economic penalty backs (1) today.** Live reads on 2026-11-19 (mainnet block 134348156, Chapel 143484077):
   - `SlashIndicator.enableMaliciousVoteSlash() = false` on **both** chains (`SlashIndicator.sol:40,211`). Finality-vote equivocation is not slashable on chain unless governance flips it.
   - Seal double-signing *is* slashable, but only within `felonySlashScope` = 192000 blocks ≈ 24 h at 450 ms (`SlashIndicator.sol:42,270-300`).

   So (1) is an honesty assumption, not a bonded one.
3. **Proof-of-possession of BLS vote keys.** `StakeHub._checkVoteAddress` (`StakeHub.sol:1191-1215`, called at `:365` createValidator and `:464` editVoteAddress) requires a BLS signature by the vote key over `keccak256(operator ‖ voteAddress ‖ chainid)`, checked by precompile `0x66`. We rely on it against rogue-key aggregation, as BSC does. UNVERIFIED: the precompile's DST and its subgroup checks.
4. **Trusting period < unbonding period.** Validators who unbonded more than `unbondPeriod` ago could sign a fake history at no cost (long-range).
5. **The bootstrap trust root** (create-client consensus state and validator sets) comes from governance, as for any IBC client.
6. **Fork table completeness up to `RULES_VALID_UNTIL`** (policy). Mainnet Jenner (2026-12-08) is accepted with Pasteur's rules (BEP-718: no change found) but is UNVERIFIED on mainnet data.
7. **Seal verification adds no security beyond (1).** Honest validators validate a block, seal included, before voting. A ≥ 2/3 BLS finalization of a hash therefore already commits to a validly sealed header, and a seal is one key. We verify it anyway because it is cheap (one ECDSA recovery per header, included in the timings below) and checks the rotation rule independently on real data.

## N1: unbonding window and trusting period

Read twice with live `eth_call`, with identical values both times:
- mainnet: `bsc-rpc.publicnode.com` at block 134348156 (`0x29f462f1…8d6ed`) and block 134351916 (`0x82ccb212…fb443e`);
- Chapel: `bsc-testnet-rpc.publicnode.com` at block 143484077 (`0x113fb045…ef751`) and block 143487829 (`0xd687445a…a677a2`).

Raw results, selectors and fetch time are in `n1_live_reads.json`. StakeHub is `0x…2002` (`SystemV2.sol:17`, `System.sol:23`); SlashIndicator is `0x…1001` (`SystemV2.sol:7`). Selectors: `unbondPeriod()` `0xfc0c5ff1`, `felonySlashScope()` `0x9f804f5f`, `enableMaliciousVoteSlash()` `0x22d1e80b`.

| Parameter | Mainnet 56 | Chapel 97 | Source |
| --- | --- | --- | --- |
| `StakeHub.unbondPeriod()` | 604800 s (7 d) | 259201 s (3 d + 1 s) | `StakeHub.sol:104,273,788-792` |
| `StakeHub.felonyJailTime()` | 2592000 s | 432000 s | `StakeHub.sol:111` |
| `StakeHub.downtimeJailTime()` | 172800 s | 172800 s | `StakeHub.sol:110` |
| `StakeHub.maxElectedValidators()` | 45 | 10 | `StakeHub.sol:103` |
| `SlashIndicator.felonySlashScope()` | 192000 blocks (~24 h) | 192000 blocks | `SlashIndicator.sol:42-44` |
| `SlashIndicator.enableMaliciousVoteSlash()` | **false** | **false** | `SlashIndicator.sol:40,211` |

**Proposed `trusting_period`**: ⅔ × unbondPeriod, i.e. **403200 s (4.67 d) mainnet** and **172800 s (2 d) Chapel** (`verify::proposed_trusting_period_secs`). `max_clock_drift` 15 s is used in tests; that value is a proposal. **Needs human sign-off** (immutable client parameter). Read live, not from code: whether the deployed bytecode matches the source at `84641812` is UNVERIFIED.

Note: `maxElectedValidators` = 45 on mainnet, but epoch headers list 21. The epoch header list is what consensus uses, and we read only that.

## Sizes and timings (`examples/measure.rs`, release build, this machine)

| Chain | Update | Headers | Bytes (prost) | Verify (ms) |
| --- | --- | --- | --- | --- |
| Chapel | 1 epoch (E1−5 → E1) | 3 | 3927 | 2.4 |
| Chapel | 2 boundaries (E1−5 → E1 → E2 → E2+200) | 9 | 9931 | 7.2 |
| Mainnet | 1 epoch | 3 | 5571 | 3.0 |
| Mainnet | 2 boundaries | 9 | 12410 | 9.2 |

Extrapolated from the measured per-epoch segment (3 headers) at 450 ms and 1000-block epochs, i.e. 8 epochs per hour:

| Chain | Gap | Epoch segments | KiB | 96 KiB txs | Verify (ms) |
| --- | --- | --- | --- | --- | --- |
| Chapel | 1 h | 8 | 29.1 | 1 | ~19 |
| Chapel | 24 h | 192 | 623 | 7 | ~460 |
| Mainnet | 1 h | 8 | 36.4 | 1 | ~25 |
| Mainnet | 24 h | 192 | 779 | 9 | ~600 |

## UNVERIFIED (in code and here)

- Real conflicting finalized blocks for misbehaviour: none exist to record, and they can't be made without keys. Detection logic is tested with real non-conflicting data plus synthetic consensus states.
- I4 with a bytes32 mapping key (the IBC case): same rule as the verified address-key case, but no recorded vector.
- Resolved at M2: the getproof block 143481838 is now reached by a verified update (finality headers fetched read-only from Chapel RPC, stored in the pd fork at `crates/core/component/ibc/tests/data/bnb_chapel/headers_143481838_143488004.json`); its verified state root equals the getproof header's, and the WBNB proof verifies under it (pd tests `bnb_create_update_two_steps_and_storage_proof`, `bnb_client_e2e_chapel`).
- Fork eras Fermi and Osaka/Mendel on both chains, and Pasteur on Chapel: no recorded header in those eras (rules identical by source). Mainnet Jenner is not active yet.
- Pre-Fermi `header_items` values (informational only).
- Being stricter than Go (vote bits ≥ n, trailing bytes after the attestation RLP, the high 24 bytes of `MixDigest`) could reject a block an honest node accepts. This was never observed in the ~450 recorded headers (both chains).
- Deployed system-contract bytecode = source at `84641812` (values read live).
- `RULES_VALID_UNTIL`, the trusting periods and `max_clock_drift` are proposals.

## parlia-elc audit notes (`dda8be7c`)

1. **Finality condition looser than BSC's.**
   - `eth_headers.rs:120-170` (`verify_finalized`) together with `eth_header.rs:254-290` accept a "grandchild" vote with `Source = F, Target = C` where C is any justified descendant within `k_ancestor_generation_depth`. That means up to F+3 after Fermi, as their own doc example `72486608 → 72486610` shows.
   - BSC only advances the finalized block on `Source+1 == Target` (`snapshot.go:228-236`, `:278-283`). Under Casper FFG a link that skips F+1 does not finalize F.
   - We require `Target = F+1`. **Report upstream.**
2. **BLS set chosen by carrier height, not target.**
   - `eth_headers.rs:62-76` picks the validator set by `h.number > checkpoint`, where h is the header *carrying* the vote.
   - BSC uses `snapshot(target−1)` (`parlia.go:539-545`). After Fermi a carrier can be up to 3 blocks after its target, so near the switch the wrong set is chosen. This is a liveness issue: BLS still has to verify.
3. **Skipping epochs.** parlia-elc allows skipping epochs with a ≥1/3 overlap (`epoch.rs:60-90`). We require every epoch block to be finalized by the previous set, which costs ~3.3–4.1 KB per epoch.

## M2: Penumbra `pd` integration (done; fork `brinance-pd` branch `brinance/bnb-client`)

Design and seams: `brinance-pd/docs/brinance-bnb-client.md`. Summary:
- Client type `xx-bnbchain`, states stored as `Any`; create / update (partial catch-up) /
  misbehaviour / status (Active, Frozen, Expired at `now >= latest.ts + trusting_period`).
- Proofs: recv / ack / unordered-timeout absence / channel and connection ends via the I4 slot of
  the bare ICS-24 path; counterparty prefix must be `ibc`; `proof_height = h` (state root of h).
- Penumbra transaction size of a real Chapel `MsgUpdateClient`: **1 epoch segment 4180 B, 7 epoch
  segments 24039 B** (`MAX_TRANSACTION_SIZE_BYTES` = 98304), both executed on the mock-consensus node.

### Original M2 notes (M1)


- New client type (e.g. `07-bnb`) in `crates/core/component/ibc`. Map the prost messages to Penumbra protos (`penumbra.core.component.ibc.v1` or a new package).
- Wire `verify_header`, `verify_misbehaviour`, `verify_membership`, `verify_non_membership` into the ICS-02 handlers:
  - pass `now_ms` from the Penumbra block time;
  - look up the trusted consensus state by `msg.trusted_height` (the verifier trusts this pairing);
  - store the new state (`apply_update`);
  - on an existing height, call `on_existing_height`, and freeze on `Conflict`.
- Packet proofs (I2-side counterpart): the counterparty's proof bytes = prost `MembershipProof`. The IBC `value` is hashed with keccak256 before comparison (I4). The membership height maps to a consensus state whose `state_root` is that block's post-state; no +1 offset, unlike Penumbra/CometBFT.
- Every BNB hard fork needs a table review, and probably a Penumbra upgrade (human decision 2). `FORK_RULES_VERSION` fails closed on mismatch.
- Determinism: no floats, no host time except `now_ms`. blst and k256 are deterministic, and the key cache is only a cache.
- The relayer (Agent 4) builds segments from `eth_getHeaderByNumber` raw RLP (or `debug_getRawHeader`) and sends 3 headers per epoch boundary plus 3 for the target. To stay under 30 KiB per tx, cut at ≤ 7 epoch segments (mainnet).
