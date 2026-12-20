# Bonsai-160 Signatures & PQ3 Transport

Validator authentication and peer-to-peer encryption in Penumbra v2 rely on
**uniform 160-bit post-quantum hash-based signatures (`ligerito-wots`)** and
a **hybrid post-quantum authenticated transport (`PQ3`)**.

Implementation:
- `ligerito-wots` (uniform 160-bit Bonsai WOTS+ / `EpochTree` crate)
- `crates/pq/consensus-simplex/src/pq_transport.rs` (862 LOC)

## Isolated Validator Key Generation (`pd pq-keygen`)

Each validator generates its own 32-byte `OsRng` seed file (`chmod 0600`)
offline and publishes **only** its public `ValidatorPublicEntry` JSON:

```bash
pd pq-keygen --validator-id 0 --seed-out /etc/penumbra/val0.seed --epoch-upper-depth 4
```

The assembled `validators-public.json` holds zero private keys.

## Uniform 160-Bit Bonsai `EpochTree` Signatures

Hash-based one-time signatures (WOTS+) are bound into a Merkle `EpochTree`
with `views_per_epoch = 32 << epoch_upper_depth` (default depth `4` → `512`
views per epoch; depth `1` → `64` views in rapid soak tests):

- Every consensus vote, `EpochAnnounce`, and threshold custody attestation
  uses uniform 160-bit security (`ligerito-wots`).
- Before reaching the end of an epoch, validators derive the next epoch's
  `EpochTree` asynchronously via `spawn_blocking` (never stalling consensus
  ticks), sign an `EpochAnnounce` with the current epoch key, and broadcast it
  to peers.
- Peers verify the Bonsai-160 signature and atomically swap the validator's
  active `epoch_root` at the epoch boundary (`rolled over Simplex EpochTree via Bonsai-signed registrations`).

## Mutually Authenticated `PQ3` Transport (`PQ3S` / `PQ3C`)

Validator-to-validator TCP P2P streams do not use classical-only TLS or
unauthenticated Noise. Each persistent stream executes the `PQ3` handshake:

1. **Hybrid Key Agreement:** `ML-KEM-768` (FIPS 203 post-quantum KEM) combined
   with `X25519` (defense in depth against any future lattice weakness).
2. **Mutual Bonsai Authentication (`PQ3S` / `PQ3C`):** Both server and client
   bind their `ML-KEM-768 + X25519` transcript digest under their registered
   Bonsai-160 identity key from `validators-public.json`. Imposter or
   unregistered peers fail handshake immediately.
3. **AEAD Framing:** Subsequent frames are encrypted and authenticated with
   `ChaCha20-Poly1305` under directional session keys derived from the hybrid
   shared secret.
4. **DoS Rate Limiting:** Each peer stream enforces bounded frame/byte rate
   limits before decoding consensus payloads.
