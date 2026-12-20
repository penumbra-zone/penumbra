# Bonsai-160 & PQ3 Transport

Validator peer-to-peer links replace X25519-only SecretConnection with a
hybrid post-quantum authenticated transport (`PQ3`) using FIPS 203 `ML-KEM-768`,
ephemeral `X25519`, `ChaCha20-Poly1305`, and 160-bit Bonsai hash-based validator
identities.

## Bonsai-160 Validator Identities

Each validator maintains a uniform 160-bit Bonsai WOTS+ identity keypair
(`BonsaiKeyPair` / `BonsaiPublicKey`, `BONSAI_PK_BYTES`) alongside its
consensus `EpochTree`. Validators register epoch trees asynchronously ahead of
expiration so key rollover proceeds without stalling consensus views.

Peer public keys are pinned per validator index in `peer_bonsai_pks`.

## Wire Handshake (`PQ3S` / `PQ3C`)

The `PQ3` handshake establishes a persistent bidirectional AEAD session with
mutual Bonsai authentication in 1.5 RTT:

### Message 1: ServerHello (`PQ3S`, `1,224 B`)

```text
magic("PQ3S", 4 B) || server_index(le32, 4 B) || ml_kem_768_ek(1184 B) || server_x25519_pk(32 B)
```

The server generates a fresh ephemeral `ML-KEM-768` keypair and ephemeral
`X25519` keypair for each connection.

### Key Derivation

After encapsulating to `server_ek` (`ct`, `ss_pq`) and computing the `X25519`
shared secret (`ss_x25519`), both parties compute:

```text
transcript = BLAKE3("penumbra2-pq-p2p-v3-transcript",
                    le32(server_index) || le32(client_index) ||
                    server_ek || server_x25519_pk || ct || client_x25519_pk)

ikm        = ss_pq || ss_x25519 || transcript
key_c2s    = BLAKE3("penumbra2-pq-p2p-v3-c2s", ikm)
key_s2c    = BLAKE3("penumbra2-pq-p2p-v3-s2c", ikm)
```

### Nonce & AAD Discipline

All frames use `ChaCha20-Poly1305` with:

- **Associated data (`AAD`):** `transcript` (32 bytes).
- **12-byte nonce:** `0x00000000 || le64(seq)`.
- `seq = 0` is reserved for encrypted mutual authentication signatures.
- Application stream frames (`PqAuthWriter` / `PqAuthReader`) start at `seq = 1`
  and fail closed if the 64-bit sequence counter would overflow.

### Message 2: ClientFinish (`PQ3C`)

```text
magic("PQ3C", 4 B) || client_index(le32, 4 B) || ml_kem_768_ct(1088 B) || client_x25519_pk(32 B) ||
enc_sig_len(le32, 4 B) || AEAD_{key_c2s, seq=0}(client_bonsai_sig)
```

where `client_bonsai_sig` deterministically signs:

```text
BLAKE3("penumbra2-pq-p2p-v3-client-auth", transcript)
```

The server rejects the connection unless `enc_sig_len == BONSAI_SIG_BYTES + 16`,
AEAD decryption succeeds, and `verify_bonsai` validates against
`peer_bonsai_pks[client_index]`.

### Message 3: ServerAuth

```text
enc_sig_len(le32, 4 B) || AEAD_{key_s2c, seq=0}(server_bonsai_sig)
```

where `server_bonsai_sig` deterministically signs:

```text
BLAKE3("penumbra2-pq-p2p-v3-server-auth", transcript)
```

The client rejects the connection unless `enc_sig_len == BONSAI_SIG_BYTES + 16`,
AEAD decryption succeeds, and `verify_bonsai` validates against
`peer_bonsai_pks[server_index]`.

### Legacy Anonymous Transport (`PQ2T` / `PQ2C`)

For unauthenticated bootstrap framing, the crate also provides the `PQ2T` /
`PQ2C` variant using domain tags `penumbra2-pq-p2p-transcript-v1`,
`penumbra2-pq-p2p-c2s-v1`, and `penumbra2-pq-p2p-s2c-v1`. Consensus validator
meshes use mutually authenticated `PQ3`.

## Per-Peer Rate Limiting

Persistent `PQ3` streams enforce a 1-second sliding window `PeerRateLimiter`
bounding both frame count and byte throughput per peer.
