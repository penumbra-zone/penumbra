# Protocol Design: `penumbra-2` — Post-Quantum Shielded DEX with Ligerito HVZK, WOTS+C, ZODA DA, and Tachyon Pruning

Status: **Draft Specification** (2026-12-08)  
Builds directly on:
- [`docs/design-bounded-nullifier-state.md`](../design-bounded-nullifier-state.md) (coexisting `penumbra-2` pool + Tachyon bounded nullifiers)
- [`docs/design/penumbra-pq-roadmap-issue.md`](./penumbra-pq-roadmap-issue.md) (recoverability-first PQ roadmap)
- `rotkonetworks/ligerito` (`v0.9.0`: binary-field Ligerito PCS, True HVZK, `ligerito-wots` 128-bit BLAKE3 WOTS+C)

---

## 1. Executive Summary

`penumbra-1` relies on BLS12-377 Groth16 proofs, Decaf377 Pedersen value commitments, Decaf377-RDSA spend authorization, and Ed25519 CometBFT consensus. While Groth16 proofs are small (`192 B`) and cheap to verify (`~2 ms`), they suffer from three structural bottlenecks:

1. **Slow client proving & heavy keys**: Multi-action transactions take ~2–6 seconds in browser/mobile WASM and require ~30 MB of circuit-specific proving parameters.
2. **Quantum-broken soundness**: Breaking BLS12-377 / Decaf377 discrete log allows silent, unlimited shielded minting (and retroactive decryption of all historical note memos).
3. **Unbounded consensus state**: Permanent nullifiers, append-only `tct` history, and historical DEX `BatchSwapOutputData` grow monotonically (335 GB / ~34M keys observed on `penumbra.rotko.net`).

This specification defines **`penumbra-2`**, a **coexisting post-quantum shielded pool** launched on the existing Penumbra chain (no chain reset, no halt-and-snapshot) combining four mutually reinforcing primitives:

- **Ligerito HVZK (`GF(2^32) / GF(2^128)`, BLAKE3)** for fast, transparent, zero-trusted-setup **transaction-level** proofs (~4–15 ms native / ~150 ms browser WASM, zero proving-key downloads) that fold all Spends, Outputs, Swaps, SwapClaims, and value balance into one proof.
- **Per-Note One-Time BLAKE3 WOTS+C (`256–272 B`)** for spend authorization and validator consensus votes (`58 µs` sign / `27 µs` verify), eliminating cross-note stateful reuse hazards by binding each one-time key strictly to a single note commitment.
- **ZODA (Zero-Overhead Data Availability)** sharing the exact same binary-field Reed-Solomon machinery as Ligerito to absorb ephemeral user proofs (~90–145 KB) and encrypted note payloads off permanent consensus state.
- **Tachyon-Style Bounded State & Asymmetric Aggregation** where wallets emit flat, non-recursive Ligerito HVZK proofs, while validators/aggregators fold each block into **one ~238 KB Ligerito block proof (~2.5 ms verify)**, prune user proofs after the ZODA retention window, and bound validator state to the active epoch + O(1) accumulator roots.

```
┌────────────────────────────────────────────────────────────────────────────┐
│ CLIENT WALLET (Browser WASM / Mobile — Zero Proving Keys, ~150–300 ms)     │
│  • 1 flat Ligerito HVZK tx proof (2^16..2^18): Spends + Outputs + Swaps    │
│    + in-circuit value balance (NO Pedersen commitments, NO binding sig!)   │
│  • Per-note 256–272 B BLAKE3 WOTS+C spend auth (fresh 16 B pk per note)    │
│  • ML-KEM-768 + BLAKE3-AEAD note encryption                                │
└───────────────────────────────┬────────────────────────────────────────────┘
                                │ tx + ~90 KB ephemeral Ligerito proof
                                ▼
┌────────────────────────────────────────────────────────────────────────────┐
│ ZODA DA LAYER (Binary-Field RS Tensor Coding — Shared with Ligerito)       │
│  • Stores ephemeral user proofs + encrypted note payloads + DEX batch data │
│  • Zero commitment overhead beyond encoded shards; DAS in milliseconds     │
│  • 7-validator launch: k=3, n=7 RS (any 3 honest validators reconstruct)   │
│  • Pruned after DA retention window (e.g. 14 days)                         │
└───────────────────────────────┬────────────────────────────────────────────┘
                                │ 32 B ZODA root + verified actions
                                ▼
┌────────────────────────────────────────────────────────────────────────────┐
│ CONSENSUS & BLOCK AGGREGATOR (Validators + DEX Clearing + Tachyon Pruning) │
│  • Verifies user Ligerito proofs (~1 ms each on AVX-512)                   │
│  • Executes concentrated-liquidity DEX batch clearing (SwapExecution)      │
│  • Emits ONE aggregated Ligerito block proof (~238 KB, ~2.5 ms verify)     │
│  • Commits 7/7 PQ WOTS+C validator votes (1.9 KB total commit!)            │
│  • Prunes user proofs; keeps only active epoch + O(1) accumulator roots    │
└────────────────────────────────────────────────────────────────────────────┘
```

---

## 2. Coexisting Shielded Pool (`penumbra-2`), Not a Chain Reset

Following [`docs/design-bounded-nullifier-state.md`](../design-bounded-nullifier-state.md) and the Zcash Sprout/Sapling/Orchard model, **`penumbra-2` MUST launch as a new shielded pool alongside `penumbra-1`**, not a genesis reset:

1. **Why no chain reset**: Validators never know shielded balances — only `(note_commitment, nullifier)`. Halting and snapshotting permanently destroys dormant cold-wallet funds.
2. **Coexistence lifecycle**:
   - Consensus runs both verifiers (`penumbra-1` Groth16 + `penumbra-2` Ligerito HVZK) on the same chain, validator set, DEX liquidity pools, and IBC channels.
   - New wallet defaults generate `penumbra-2` addresses; `penumbra-1` remains spendable for user-initiated migration (and can be frozen for new shields-in via governance).
3. **`PoolMigrate` action**:
   - Consumes a `penumbra-1` note (Groth16 `SpendProof` + Decaf377-RDSA) and mints an equivalent `penumbra-2` note (Ligerito HVZK `Output` inside the `penumbra-2` tx proof) with exact value conservation bridged transparently via a public `(asset_id, amount)` turnstile balance.
   - Because the turnstile amount is checked publicly between pools (just like Zcash's Sapling→Orchard turnstile), even a future discrete-log break on `penumbra-1` **cannot silently inflate `penumbra-2`** beyond the publicly audited `penumbra-1` turnstile cap (combined with per-asset circuit breakers).
4. **Solves Quantum Recovery Landing Zone** ([`penumbra-pq-roadmap-issue.md` §Open Questions](./penumbra-pq-roadmap-issue.md)):
   - If the Phase 1 emergency quantum-recovery path fires (`seed -> ask, nk -> ak`), recovered `penumbra-1` notes land **privately inside `penumbra-2`** instead of a transparent holding address.

### 2.1 Strict Feature Isolation: Freeze `penumbra-1`, Build Everything New Only in `penumbra-2`
To eliminate complexity and never run another Groth16 trusted-setup ceremony:
- **`penumbra-1` is feature-frozen** (maintenance + drain-only): existing spends, swap claims, and `PoolMigrate` continue to work; **zero** new Groth16 circuits or protocol features are added to `penumbra-1`.
- **All new capabilities live exclusively in `penumbra-2`**:
  - Ligerito HVZK unified transactions (no Pedersen commitments, no binding sigs, no 30 MB proving keys)
  - Per-note `256–272 B` BLAKE3 WOTS+C spend authorization
  - ML-KEM-768 + BLAKE3-AEAD note encryption
  - Tachyon epoch-bounded nullifiers & prunable `BatchSwapOutputRoot`
  - Optional future `eddy-pq` (Threshold Additive-Only RLWE private batch swap flows) and new DEX / PolkaVM features.
- This gives users a **natural, pull-based transition period**: nobody is forced off cold wallets, while active traders and wallets immediately move into `penumbra-2` for 10–20× faster proving, PQ security, and new DEX features.

---

## 3. Validator Set Sizing: Is 7 Validators Enough?

Current network size: **7 validators**.

### 3.1 Safety, Liveness, and ZODA DA with `n = 7`

| Property | Formula | At `n = 7` | Assessment |
|---|---|---|---|
| **BFT Safety & Liveness** | `n = 3f + 1` | `f = 2` Byzantine/offline tolerated (`5/7` quorum) | Sound for launch / early mainnet; 3 offline nodes stall liveness |
| **ZODA DA Reconstruction** | RS `(k, n)` | `k = 3, n = 7` (rate `3/7 ≈ 0.43`) | Any **3 of 7** honest validators reconstruct 100% of the DA block even if 2 are Byzantine + 2 are offline |
| **PQ Consensus Commit Size** | `n × 272 B` (`ligerito-wots`) | **`1.90 KB`** (or `1.79 KB` compact 256 B) | Negligible — **9× smaller** than ML-DSA-44 (`~16.8 KB` at `n=7`, `~240 KB` at `n=100`) |
| **Commit Verify Time** | `n × 27 µs` (AVX-512) | **`0.19 ms`** | Sub-millisecond full PQ finality verification |

### 3.2 Honest Assessment & Scaling Path
- **Cryptographically & operationally: YES, 7 validators is enough to launch `penumbra-2` + ZODA DA + PQ WOTS+C consensus.** In fact, `n = 7` makes ZODA shard distribution, PQ block aggregation, and WOTS+C consensus commits trivially fast (`< 2 KB` commits, `< 1 ms` verify).
- **Decentralization caveat**: With `n = 7`, **3 colluding operators** can censor/halt liveness and **5** can rewrite finality (and if threshold RLWE flow encryption is later enabled, `t = 5` of `7` could decrypt swap flows).
- **Design rule**: Parameterize ZODA `(k, n)` and `ligerito-wots` consensus trees dynamically per epoch so the exact same protocol scales cleanly from **7 → 21 → 64 → 100+ validators** (`100 × 272 B = 27.2 KB`, `< 3 ms` verify) as the validator set grows.

### 3.3 Ditching CometBFT: In-Process Commonware Simplex BFT + `ligerito-wots` + ZODA
CometBFT is a Go sidecar coupled over TCP/Unix-socket ABCI (`tower-abci`), hardcoded to Ed25519, with no native ZODA DA and slow multi-second block times. In `~/rotko/penumbra`, CometBFT coupling is tightly isolated to:
- `crates/core/app/src/server/{consensus,mempool,info,snapshot}.rs` (~300 lines of `BeginBlock / DeliverTx / EndBlock / Commit`)
- `crates/util/tendermint-proxy`
- `crates/core/component/ibc` (`tendermint-light-client-verifier`)

Replacing CometBFT in-place with an **in-process Rust Commonware Simplex BFT** engine (`commonware-consensus` + `commonware-p2p` + `ligerito-wots` + ZODA) preserves 100% of `cnidarium` RocksDB state across a coordinated `pd migrate` upgrade while unlocking:
1. **Single Rust binary (`pd`)**: drives `penumbra_app::App` directly in-process (zero Go sidecar, zero ABCI protobuf serialization overhead).
2. **Native PQ Simplex votes (`ligerito-wots`)**: directly uses the `commonwarexyz/monorepo#6022` 2-level per-view Merkle WOTS+C scheme already implemented in `ligerito-wots` (`EpochTree`, `NotarizeVote`, `FinalizeFastVote`, `FinalizeFullVote`, `NullifyVote`, `NullifyFinalizeFault`) — **`1.90 KB` per finality certificate at `n = 7`** (`0.19 ms` verify).
3. **ZODA-gated notarization**: validators verify their binary-field ZODA DA shard *before* emitting a `NotarizeVote`, guaranteeing data availability at the consensus layer (impossible cleanly in stock CometBFT).
4. **Sub-second (~300–500 ms) finality**: Simplex optimistic 2-step finality + immediate block-level DEX batch clearing.
5. **IBC cutover path**: External Cosmos chains using `07-tendermint` light clients transition via either:
   - an **`08-wasm` PQ Simplex/Ligerito light client** (verifying `7 × 272 B` WOTS+C finality certificates or a `~238 KB` Ligerito block proof inside CosmWasm), and/or
   - Penumbra's **IBC v2** ([`docs/design/ibc-v2.md`](./ibc-v2.md)) and **validator-custody-bridge** ([`docs/design/validator-custody-bridge.md`](./validator-custody-bridge.md)) paths.

---

## 4. `penumbra-2` Cryptographic Primitives

### 4.1 Field, Hashing, and Binary-Field State Tree (`pq-tct`)
- **PCS Fields**: `F = GF(2^32)` (witness/base field), `E = GF(2^128)` (folding/challenge extension field) — native to Ligerito `v0.9.0` with zero-cost hardware `VPCLMULQDQ` / `PMULL` / WASM `simd128`.
- **Transcript & Merkle Hash**: Bare-metal **BLAKE3** (128-bit collision / 256-bit preimage, ~126-bit Grover security).
- **In-Circuit Hash (for `pq-tct` & Note Commitments)**: Binary-field-native hash (e.g., **Vision Mark-32** / **Rijndael-128 Davies-Meyer** / **BLAKE3 with lookup tables in `GF(2^128)`**) so a 24-level Merkle inclusion proof consumes `< 4,000` binary constraints rather than ~300k prime-field ARX gates.

### 4.2 Keys, Notes, and Per-Note WOTS+C (Solving the Stateful Hazard!)
In [`penumbra-pq-roadmap-issue.md`](./penumbra-pq-roadmap-issue.md#L181-L185), account-level hash-based signatures (XMSS/WOTS) were flagged as dangerous because restoring from seed or using two devices risks reusing a one-time key index and forging the entire wallet.

**`penumbra-2` eliminates cross-note statefulness completely by binding WOTS+C strictly 1-to-1 to each UTXO note:**

```
Master Seed (32 B)
  ├─► spend_key  = BLAKE3_KDF("penumbra2-spend", seed)   [32 B, cold/hardware custody]
  ├─► nk         = BLAKE3_KDF("penumbra2-nk",    seed)   [32 B, nullifier PRF key]
  └─► kem_sk     = ML-KEM-768.KeyGen(BLAKE3_KDF("penumbra2-kem", seed))

Per-Note Spend Keypair (derived ONLY when spending note_cm):
  domain         = Domain { entity_id: note_cm[0..16], slot: epoch_u64 }
  (sk_n, pk_n)   = WotsKeyPair::derive(spend_key, domain)     // pk_n is 16 B!
```

Note commitment & address binding:
```
note_cm = H_cm(asset_id, amount, diversifier, pk_spend_root, rseed)
```
where `pk_spend_root = H_pk(spend_key_tag)` OR each note commits directly to a blinded tag proved equal to `WotsKeyPair::derive(spend_key, note_cm).pk` inside the spend proof, OR for cold-wallet separation (prover ≠ signer):
- The **viewing/proving device** holds `(nk, fvk, note_wots_pk)` and proves note inclusion + value balance + binds `tx_sighash` + commits to `pk_n`.
- The **hardware/custody device** holds ONLY `spend_key`, derives the single-use `WotsKeyPair` for `note_cm`, and signs `tx_sighash` in **58 µs** emitting **`272 B`** (`256 B` compact).

**Why this neutralizes the NIST SP 800-208 stateful hazard:**
1. Every note has a **unique 128-bit `entity_id = note_cm[0..16]`** — two different notes **never** share a WOTS+C keypair, even across seed restores or multiple devices.
2. Each note can only be spent **once** on-chain (nullifier enforcement). Signing two conflicting spends of the *same* note from two devices can only compromise that *single* note (which the user was already racing to spend), **never** any other note in the wallet.
3. Because every note gets a fresh `pk_n` (16 B) that appears on-chain at most once (at spend time), revealing `(pk_n, wots_sig_n)` leaks **zero linkability** between spends!

### 4.3 Note Encryption & Scanning
- **Note payload encryption**: **ML-KEM-768** (`1,184 B` pk, `1,088 B` ct) + **BLAKE3-AEAD** (replaces Decaf377 key agreement, stopping harvest-now-decrypt-later immediately).
- **Diversified / unlinkable addresses**: Pair a single ML-KEM-768 encapsulation key with a per-address diversifier tag (or oblivious-sync scanning over ZODA shards / PIR-based detection replacing Decaf377 S-FMD).

### 4.4 Ligerito v0.9.0 HVZK Proof System & QROM Security
- Uses `ligerito::zk::{ZkLayout, prove_zk_with_evaluations, verify_zk_with_evaluations}`:
  - First `q` rows blinded in the degree-`< q` Novel Polynomial Basis (`span{X_0..X_{q-1}}`, MDS-invertible on every `q`-subset).
  - Last `8` columns blinded (`4` surjectively blind `v_1 ∈ GF(2^128)` + `4` in `ker(e_mask)` give 128-bit ROM hiding on unopened Merkle leaves).
  - **Zero extra proof bytes** and **explicit zero-witness HVZK simulator** (`simulate_zk_with_evaluations`).
- **QROM parameter hardening**: Classical 100-bit soundness uses `q = 148` queries at rate `ρ = 1/4`. For post-quantum QROM soundness (Chiesa–Manohar–Spooner BCS bound, accounting for Grover speedup on Fiat-Shamir grinding), `penumbra-2` mainnet MUST increase `num_queries` (e.g., `q = 220–256` at `ρ = 1/4`, or `ρ = 1/8` with `q = 148`) — adding ~35% to ephemeral ZODA proof size while keeping verification under ~2 ms.

---

## 5. Unified Transaction Circuit & DEX Integration

### 5.1 One Proof Per Transaction (No Pedersen Commitments, No Binding Sig)
In `penumbra-1`, each Spend, Output, and Swap generates a separate Groth16 proof stitched together by homomorphic Decaf377 Pedersen commitments + a RedJubjub binding signature.

In `penumbra-2`, **one Ligerito HVZK proof** (`2^16`–`2^18` polynomial) proves the entire transaction atomically:

**Public Inputs (`tx_public`):**
- `anchor_root`: active `pq-tct` / Tachyon anchor root
- `epoch`: current epoch index
- `nullifiers[]`: epoch-scoped nullifiers `nf_i = PRF(nk, epoch, note_cm_i)`
- `spend_wots_pks[]`: fresh 16 B WOTS+C public keys for each spent note
- `output_cms[]`: newly created note commitments
- `swap_bodies[]`: `(trading_pair, delta_1_i, delta_2_i, swap_cm)` (transparent batch inputs, matching live [`crates/core/component/dex/src/swap/action.rs`](../../crates/core/component/dex/src/swap/action.rs))
- `visible_balance[]`: public net value flow (fees, IBC deposit/withdrawal, `PoolMigrate` turnstile)
- `tx_effect_hash`: 32 B BLAKE3 hash of all public transaction fields (prevents mempool redirection)

**In-Circuit Constraints (proven in HVZK):**
1. **Spends**: For each input note `i`:
   - `note_cm_i` opens to `(asset_i, amount_i, addr_i, rseed_i)` and is in `anchor_root` (plus Tachyon non-membership witness against historical nullifier accumulator).
   - `nf_i == PRF(nk, epoch, note_cm_i)`.
   - `spend_wots_pks[i]` matches the note's committed spend key derivation.
2. **Outputs**: For each output note `j`, `output_cms[j]` is well-formed and `0 <= amount_j < 2^64`.
3. **Swaps & SwapClaims**:
   - Each `Swap` binds `(delta_1_i, delta_2_i, claim_fee, claim_addr)` into `swap_cm`.
   - Each `SwapClaim` proves inclusion of `swap_cm` in `anchor_root` AND inclusion of `(delta_1_i, delta_2_i -> lambda_1_i, lambda_2_i)` in the pruned **`BatchSwapOutputRoot`** accumulator!
4. **Value Balance Conservation (per asset `a`)**:
   $$\sum_{i:\text{asset}_i = a} \text{amount}_i^{\text{spend}} + \sum_{k:\text{asset}_k = a} \lambda_k^{\text{claim}} - \sum_{j:\text{asset}_j = a} \text{amount}_j^{\text{out}} - \sum_{m:\text{asset}_m = a} \Delta_m^{\text{swap}} = \text{visible\_balance}[a]$$
   Checked directly inside the circuit — **Pedersen value commitments and binding signatures are deleted entirely.**

### 5.2 DEX Batch Clearing & Optional Future Flow Encryption (`eddy-pq`)
- **Live Penumbra DEX compatibility (Phase A)**: Because `Swap::Body` already submits `(delta_1_i, delta_2_i)` publicly for uniform-clearing-price batch execution (`BatchSwapOutputData`), the entire concentrated-liquidity DEX router in `crates/core/component/dex` works **unchanged** with `penumbra-2` shielded notes!
- **Optional Future Encrypted Batch Flows (Phase B — `eddy-pq`)**: If MEV-resistant encrypted batch swap totals are later activated, replace threshold Decaf377 ElGamal with **Threshold Additive-Only Ring-LWE (BFV-lite)** (`N = 2048`, `log q ≈ 56`, no bootstrapping, no ciphertext multiplication):
  - Client encrypts `(delta_1_i, delta_2_i)` in `< 0.5 ms` and proves small noise norm + plaintext consistency inside its Ligerito HVZK proof.
  - Validators sum up to 1,000 swap ciphertexts per pair in `< 2 ms` and execute a 1-round threshold decryption (`5/7` shares with noise smudging) in `< 5 ms` before running `SwapExecution`.

### 5.3 Validator-Set FROST Custody Bridge (`pZEC` & `pBTC`) — `penumbra-2` Exclusive
Following [`docs/design/validator-custody-bridge.md`](./validator-custody-bridge.md), native Zcash (`pZEC`, Orchard `FROST(Pallas, BLAKE2b-512)` via `frost-spend` + `osst`) and Bitcoin (`pBTC`, Taproot `FROST(secp256k1, BIP340)` via `schnorr_fun` + `osst`) validator-set custody bridges mint and burn **exclusively inside `penumbra-2`**:

- **Zero new circuits in `penumbra-1`**: Deposit mints (`pZEC`/`pBTC`) land directly as `penumbra-2` shielded notes (ZIP-302 Orchard memo or BTC Taproot deposit routing carries a `penumbra-2` address); withdrawal burns are ordinary `penumbra-2` Ligerito HVZK transactions whose public `visible_balance` + `tx_effect_hash` cryptographically bind the destination ZEC/BTC address (cannot be redirected in mempool).
- **Threshold aligned to active set**: Launches at **`5-of-7`** (`t = 5, n = 7`, matching BFT `2f + 1` quorum — 5 colluders to steal, 2 offline tolerated without stalling withdrawals) and reshares cleanly via `osst` epoch resharing to **`6-of-11` → `14-of-21`** as the validator set expands. Per-validator nested FROST v2 remains invisible to consensus.
- **Process split preserved (`pd` vs `pd custody-signer`)**: Nonce-bearing FROST signing state stays isolated in `pd custody-signer` (never restored from snapshots/state-sync), while **Commonware Simplex + `commonware-p2p`** gives validators an authenticated, Noise-encrypted transport and sub-second deterministic epoch/withdrawal ordering — replacing ad-hoc external relays.
- **Clean PQ boundary**: Everything inside Penumbra (`penumbra-2` pool, DEX, Simplex consensus, ZODA DA) is 100% post-quantum; the external L1 escrow legs use Pallas/secp256k1 FROST as required by Zcash and Bitcoin today and can upgrade cleanly inside `pd custody-signer` once those L1s adopt PQ spend auth.

---

## 6. ZODA DA Layer & Ephemeral Proof Pruning

Ligerito proofs are ~90–145 KB (classical `q=148`) or ~130–200 KB (QROM `q=220`). Storing them permanently on L1 would bloat chain history; **ZODA** makes them ephemeral:

1. **Block Construction (Proposer)**:
   - Collects valid `penumbra-2` transactions from mempool, verifies every user Ligerito HVZK proof (~1 ms each on AVX-512) and WOTS+C signature (`27 µs` each).
   - Packs the block's **DA Payload**:
     - Encrypted note payloads (ML-KEM-768 + BLAKE3-AEAD)
     - Individual user Ligerito HVZK proofs (for auditability/challengeability during the DA window)
     - Compact state diffs (new commitments, epoch nullifiers, DEX `BatchSwapOutputData`)
   - Encodes the DA Payload with **ZODA** (binary-field RS tensor encoding over `GF(2^32)/GF(2^128)` — reusing `ligerito-reed-solomon`!), yielding a 32-byte `zoda_root` and `n = 7` validator shards (`k = 3` reconstruction threshold).
2. **Block Aggregation Proof (Consensus)**:
   - Validator / block builder generates **one aggregated Ligerito block proof** (`2^22`–`2^24`, `~238 KB`, `~2.5 ms` verify) attesting to:
     - All included user Ligerito proofs verified validly under `anchor_root`,
     - All `272 B` WOTS+C spend signatures verified validly,
     - The DEX batch clearing (`SwapExecution`) and Tachyon state accumulator transitions (`prev_state_root -> next_state_root`) were computed faithfully.
   - Validators sign `(block_hash, next_state_root, zoda_root)` with **`272 B` WOTS+C consensus votes** (`1.9 KB` total for 7 validators).
3. **Pruning**:
   - **Consensus state** NEVER stores user Ligerito proofs — only `next_state_root`, `zoda_root`, and the single block proof (which itself can be pruned once finalized + checkpointed!).
   - **ZODA DA shards** expire after the configured retention window (e.g., 14 days), bounding archival disk requirements cleanly.

---

## 7. Tachyon-Style Bounded State & Asymmetric Proving

### 7.1 Bounded Validator State
Instead of unbounded JMT tables (`335 GB`), hot validator consensus state holds only:
1. **Active Epoch Nullifier Set** (current epoch only — bounded by `blocks_per_epoch × max_spends_per_block`).
2. **Historical Nullifier Accumulator Root (`32 B`)**: at each epoch boundary, the epoch's nullifiers are merged into a sorted binary-field non-membership Merkle tree (or Tachyon stamp chain), and the old raw nullifier table is **pruned** from hot validator state.
3. **Prunable `BatchSwapOutputRoot` (`32 B`)**: old `BatchSwapOutputData` entries are committed to a binary-field Merkle root and pruned from hot validator state; `SwapClaim` proves inclusion against the root.
4. **Frozen `penumbra-1` Archive** (bounded, zero new writes once shields-in are frozen).

### 7.2 Proving Tiers: Browser WASM vs Native 8-Core Mobile vs Server Aggregators
Tachyon on Zcash uses elliptic-curve folding (Pasta/Halo2) for lightweight recursive PCD steps. In hash-only post-quantum Ligerito, **verifying a Ligerito proof recursively inside another Ligerito proof** (148–220 BLAKE3 Merkle paths + `GF(2^128)` sumcheck) requires `~2^19–2^21` binary-field gates:

- **AVX-512 Validators / Aggregators**: `2^20 HVZK` in `~45 ms`, `2^24 HVZK` in `~690 ms` — easily aggregates hundreds of txs per block.
- **Native 8-Core ARM64 Phones (NEON `PMULL` + Rayon)**: Modern mobile chips (Apple A17/A18, Snapdragon 8 Gen 3/Elite) have hardware 64-bit carry-less multiply (`PMULL`) and 6–16 GB RAM. A `2^20 HVZK` recursive step takes **~150–250 ms**, and even a full **`2^24 HVZK`** proof (~500 MB peak RAM) is **~2–3.5 s** natively — meaning **native mobile wallets can execute self-sovereign client-side Tachyon recursion and `2^24` batch proofs directly on-device** without trusting an oblivious sync server!
- **Browser WASM Tabs (especially iOS Safari)**: Constrained by single-threaded WASM (without COOP/COEP) and strict tab memory limits (~1 GB Jetsam on iOS). Browser wallets default to **one flat, non-recursive `2^16–2^20` Ligerito HVZK proof** (~165 ms–2.8 s) + optional oblivious sync over ZODA DA.

So `penumbra-2` supports **both** modes cleanly:
1. **Self-sovereign native wallets (desktop & 8-core mobile)**: local `2^20–2^24` Ligerito HVZK + optional on-device Tachyon recursive witness updates.
2. **Lightweight browser wallets (Prax / iOS Safari)**: flat `2^16–2^20` Ligerito HVZK tx proofs (~165 ms) + ZODA oblivious sync.

---

## 8. Measured Performance Budget (Grounded in `ligerito v0.9.0`)

Measured on AMD Ryzen 9 7945HX (runtime AVX-512 + `VPCLMULQDQ`) and browser WASM (`+simd128`, single-threaded) from `rotkonetworks/zkdoom` (`zkdoom-bench`):

| Operation | Polynomial | Native AVX-512 (16C) | Native ARM64 Phone (8C `PMULL`, est.) | Browser WASM (1T) | Verify | Wire Size |
|---|---|---:|---:|---:|---:|---:|
| **Client Tx (1–2 actions)** | `2^16` HVZK | ~6 ms | ~20 ms | ~165 ms | ~0.9 ms (9 ms WASM) | ~97 KB *(ZODA ephemeral)* |
| **Client Tx / Recursive Step** | `2^20` HVZK | 45.5 ms | ~150–250 ms | ~2.8 s *(~350 ms MT)* | 1.21 ms (29 ms WASM) | ~164 KB *(ZODA ephemeral)* |
| **Block / Large Batch Proof** | `2^24` HVZK | 690–733 ms | **~2–3.5 s** (~500 MB RAM) | ~49 s *(~6–8 s MT)* | **2.57 ms** | **~238–261 KB** *(on-chain)* |
| **Per-Note WOTS+C Spend Auth** | `L=16, W=256` | **58.4 µs** | ~150 µs | ~2 ms | **27.4 µs** | **272 B** *(256 B compact)* |
| **7-Validator Consensus Commit** | `7 × WOTS+C` | 58.4 µs/val | ~150 µs/val | — | **0.19 ms** | **1.90 KB** |

*(Note: QROM query hardening from `q=148` to `q=220` scales proof size and verify time by ~1.45× while keeping prover time nearly unchanged.)*

---

## 9. Phased Rollout Plan (Integrating Existing Roadmaps)

1. **Phase 0 (Now — Zero Consensus Risk)**:
   - Execute Phase 0 of [`penumbra-pq-roadmap-issue.md`](./penumbra-pq-roadmap-issue.md) (seed backup guidance, threshold-custody gap fix, IBC outflow circuit breakers).
   - Prototype the standalone `penumbra2-tx` crate: 2-in/2-out + Swap Ligerito HVZK circuit + per-note `272 B` WOTS+C spend auth, benchmarked head-to-head against `~/rotko/penumbra`'s Groth16 provers.
2. **Phase 1 (PQ Consensus + ZODA DA on 7-Validator Network)**:
   - Add `ligerito-wots` (`272 B`) hybrid validator signatures (`ed25519 + WOTS+C`, `1.9 KB/block`) alongside CometBFT / ABCI++.
   - Stand up ZODA DA (`k=3, n=7` RS shards) for `penumbra-1` historical nullifier offload (Phase 1 of [`design-bounded-nullifier-state.md`](../design-bounded-nullifier-state.md)).
3. **Phase 2 (Launch Coexisting `penumbra-2` Pool + `PoolMigrate`)**:
   - Activate `penumbra-2` Ligerito HVZK verifier + `PoolMigrate` turnstile + ML-KEM-768 note encryption + epoch-bounded nullifier & `BatchSwapOutputRoot` accumulators.
   - Activate dormant Phase 1 Quantum Recovery path targeting `penumbra-2` as its private landing zone.
4. **Phase 3 (Block Aggregation + Optional `eddy-pq`)**:
   - Enable recursive Ligerito block proofs (`~238 KB`, `~2.5 ms` verify) so individual user proofs live exclusively on ZODA DA and prune after the DA window.
   - Optionally enable Threshold Additive-Only RLWE flow encryption for MEV-resistant encrypted batch swap totals.

---

## 10. Open Questions & Risks to Resolve Before Mainnet

1. **QROM Concrete Parameters**: Formalize the exact `(rate, num_queries)` pair for 128-bit post-quantum QROM soundness in `ligerito` (target `q=220..256` at `ρ=1/4` or `q=148` at `ρ=1/8`).
2. **In-Circuit Binary-Field Hash Selection**: Benchmark BLAKE3-with-lookup vs Vision Mark-32 / Rijndael-128 inside Ligerito `GF(2^128)` to minimize `pq-tct` Merkle proof polynomial degree.
3. **Recursive Ligerito Verifier Circuit**: Implement and benchmark the recursive Ligerito verifier (for block aggregators) in `ligerito` + `pvm2-prover` to confirm exact AVX-512 block-proving latency at `n = 100..500` tx/block.
4. **PQ Threshold Custody**: Per-note WOTS+C solves single-signer & hardware-wallet custody cleanly, but `t-of-n` threshold spend authorization without a trusted dealer remains an open research item (candidate: threshold hash-based signing via MPC over BLAKE3 or threshold lattice signatures).
5. **PQ Light-Client / Oblivious Scanning**: Choose between ZODA-backed oblivious sync servers (Tachyon model) vs RLWE Oblivious Message Retrieval (OMR) to replace Decaf377 S-FMD without leaking wallet access patterns.

---

## 11. Final End-State Stack: Dropping IBC v1 for IBC v2 (Ethereum / EVM) + FROST + Pure QMDB

The single largest legacy burden in Penumbra v1 is **Cosmos IBC v1** (ICS-23 JMT proofs, CometBFT light clients, and frequent `ibc-recovery` migrations for Cosmos chains). Because real crypto liquidity sits on **Ethereum / EVM L2s / BNB**, **Bitcoin**, and **Zcash**, `penumbra-2` **deprecates Cosmos IBC v1 entirely** after a finite 60–90 day unwind/exit window:

| Layer | Legacy Penumbra v1 | Final `penumbra-2` End-State |
|---|---|---|
| **Consensus** | Go CometBFT + `tower-abci` (~5 s) | **Commonware-style Simplex BFT** (`ligerito-wots` PQ votes: 368 B Notarize, 144 B Finalize/Nullify/Fault) + **3 s JAM-style deterministic slot clock** |
| **Validator P2P** | Classical Noise / Ed25519 | **1-RTT Hybrid `X25519 + ML-KEM-768 + ChaCha20-Poly1305`** (`aws-lc-rs` FIPS 203, zero X.509) |
| **Data Availability** | Unbounded `blockstore.db` | **Binary-field ZODA (`k=3, n=7`)**, pruned after 7–14 day DA/unbonding window |
| **State Database** | `cnidarium` JMT + C++ RocksDB (~25 GB pruned) | **Pure-Rust QMDB** (append-only log + BLAKE3 MMR + active-location bitmap + MMR inclusion proofs; **~1–3 GB bounded forever**, zero RocksDB/ICS-23) |
| **Shielded Pool & DEX** | Groth16 + decaf377 + unbounded nullifiers (~50 MB keys) | **Ligerito HVZK + per-note 272 B WOTS+C + Tachyon** (**568 KB** browser WASM prover, ~15–60 ms prove, ~0.94 ms verify) |
| **Bridges** | Cosmos IBC v1 (Cosmos Hub / Osmosis / Noble / Celestia) | **IBC v2 (Ethereum L1 / Base / Arbitrum / BNB Chain)** via QMDB MMR / ZK light-client proofs (`ETH`, `USDC`, `USDT`, `WBTC`) + **5-of-7 `frostito` Validator Custody** (`pZEC` Orchard & `pBTC` Taproot) |

### IBC v1 Sunset & Zero-Loss Migration Path
1. **60–90 Day Exit Window**: Legacy `penumbra-1` IBC v1 withdrawals stay open (while `penumbra-1` shielded outputs are frozen) so users can either withdraw Cosmos IBC v1 assets (`Noble USDC`, `ATOM`, `OSMO`, `TIA`) back to Cosmos OR swap directly into `ETH/EVM USDC`, `UM`, `pZEC`, or `pBTC` on the DEX.
2. **IBC v1 Retirement**: Once the exit window closes, IBC v1 channels, `tendermint-light-client-verifier`, `ics23`, and `cnidarium`/RocksDB are removed completely. All outbound IBC v2 EVM packets (`ibcv2/packets/<chain>/<seq>`) are authenticated directly via **QMDB BLAKE3 MMR inclusion proofs** (wrapped in a compact finality proof for the Ethereum/L2 IBC v2 Solidity light client).
