//! Hybrid Post-Quantum Validator P2P Transport: **FIPS 203 `ML-KEM-768` + `X25519` + `ChaCha20-Poly1305`**.
//!
//! Replaces plaintext TCP between Simplex validators with a zero-X.509 1-RTT Noise-style PQ
//! handshake powered by `aws-lc-rs` (`ML_KEM_768` + `X25519`) and `chacha20poly1305`:
//! - Server -> Client (`1,220 B`): `magic("PQ2T") || ml_kem_768_ek(1184 B) || x25519_pk(32 B)`
//! - Client -> Server (`1,124 B`): `magic("PQ2C") || ml_kem_768_ct(1088 B) || x25519_pk(32 B)`
//! - Directional 256-bit AEAD keys derived via BLAKE3 from `ss_mlkem768 || ss_x25519 || transcript`
//! - Every `P2pMessage` frame is authenticated & encrypted with `ChaCha20Poly1305` (AAD = transcript)

use std::time::Instant;

use aws_lc_rs::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use aws_lc_rs::rand::SystemRandom;
use chacha20poly1305::aead::{Aead, NewAead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
pub use ligerito_wots::bonsai::{
    verify_bonsai, BonsaiKeyPair, BonsaiPublicKey, BonsaiSignature, BONSAI_PK_BYTES,
    BONSAI_SIG_BYTES,
};
use penumbra_pq_pool::{blake3_hash, Hash32};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

const MAGIC_SERVER_HELLO: [u8; 4] = *b"PQ2T";
const MAGIC_CLIENT_FINISH: [u8; 4] = *b"PQ2C";
const MAGIC_AUTH_SERVER_HELLO: [u8; 4] = *b"PQ3S";
const MAGIC_AUTH_CLIENT_FINISH: [u8; 4] = *b"PQ3C";
const ML_KEM_768_EK_LEN: usize = 1184;
const ML_KEM_768_CT_LEN: usize = 1088;
const X25519_PK_LEN: usize = 32;
const SERVER_HELLO_LEN: usize = 4 + ML_KEM_768_EK_LEN + X25519_PK_LEN;
const CLIENT_FINISH_LEN: usize = 4 + ML_KEM_768_CT_LEN + X25519_PK_LEN;
const AUTH_SERVER_HELLO_LEN: usize = 4 + 4 + ML_KEM_768_EK_LEN + X25519_PK_LEN;
const AUTH_CLIENT_FINISH_HDR_LEN: usize = 4 + 4 + ML_KEM_768_CT_LEN + X25519_PK_LEN;

fn derive_session_keys(
    ss_pq: &[u8],
    ss_x25519: &[u8],
    server_ek: &[u8],
    server_x25519: &[u8],
    client_ct: &[u8],
    client_x25519: &[u8],
) -> (Hash32, Hash32, Hash32) {
    let mut t_in = Vec::with_capacity(
        server_ek.len() + server_x25519.len() + client_ct.len() + client_x25519.len(),
    );
    t_in.extend_from_slice(server_ek);
    t_in.extend_from_slice(server_x25519);
    t_in.extend_from_slice(client_ct);
    t_in.extend_from_slice(client_x25519);
    let transcript = blake3_hash(b"penumbra2-pq-p2p-transcript-v1", &t_in);

    let mut ikm = Vec::with_capacity(ss_pq.len() + ss_x25519.len() + 32);
    ikm.extend_from_slice(ss_pq);
    ikm.extend_from_slice(ss_x25519);
    ikm.extend_from_slice(&transcript);

    let key_c2s = blake3_hash(b"penumbra2-pq-p2p-c2s-v1", &ikm);
    let key_s2c = blake3_hash(b"penumbra2-pq-p2p-s2c-v1", &ikm);
    (transcript, key_c2s, key_s2c)
}

fn seq_nonce(seq: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..12].copy_from_slice(&seq.to_le_bytes());
    n
}

/// Perform the client side of the `X25519 + ML-KEM-768` PQ handshake and transmit one
/// `ChaCha20-Poly1305` encrypted frame to a validator peer.
pub async fn send_pq_encrypted_frame(stream: &mut TcpStream, plaintext: &[u8]) -> Result<(), String> {
    // 1. Read ServerHello (`PQ2T || ml_kem_768_ek || x25519_pk`)
    let mut hello = vec![0u8; SERVER_HELLO_LEN];
    stream
        .read_exact(&mut hello)
        .await
        .map_err(|e| format!("read PQ ServerHello: {e}"))?;
    if hello[..4] != MAGIC_SERVER_HELLO {
        return Err("invalid PQ transport magic".to_string());
    }
    let server_ek = &hello[4..4 + ML_KEM_768_EK_LEN];
    let server_x25519 = &hello[4 + ML_KEM_768_EK_LEN..];

    // 2. ML-KEM-768 encapsulate + ephemeral X25519 agreement
    let ek = EncapsulationKey::new(&ML_KEM_768, server_ek)
        .map_err(|_| "invalid peer ML-KEM-768 encapsulation key".to_string())?;
    let (ct, ss_pq) = ek
        .encapsulate()
        .map_err(|_| "ML-KEM-768 encapsulate failed".to_string())?;
    let ct_bytes = ct.as_ref();
    if ct_bytes.len() != ML_KEM_768_CT_LEN {
        return Err("unexpected ML-KEM-768 ciphertext length".to_string());
    }

    let rng = SystemRandom::new();
    let client_x_priv = EphemeralPrivateKey::generate(&X25519, &rng)
        .map_err(|_| "X25519 keygen failed".to_string())?;
    let client_x_pub = client_x_priv
        .compute_public_key()
        .map_err(|_| "X25519 pubkey failed".to_string())?;
    let client_x_bytes = client_x_pub.as_ref().to_vec();
    if client_x_bytes.len() != X25519_PK_LEN {
        return Err("unexpected client X25519 public key length".to_string());
    }
    let ss_x25519: Vec<u8> = agree_ephemeral(
        client_x_priv,
        &UnparsedPublicKey::new(&X25519, server_x25519),
        "X25519 agreement failed".to_string(),
        |km| Ok(km.to_vec()),
    )?;

    let (transcript, key_c2s, _key_s2c) = derive_session_keys(
        ss_pq.as_ref(),
        &ss_x25519,
        server_ek,
        server_x25519,
        ct_bytes,
        &client_x_bytes,
    );

    // 3. Encrypt payload with ChaCha20-Poly1305 (AAD = handshake transcript)
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_c2s));
    let nonce_bytes = seq_nonce(0);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext,
                aad: &transcript,
            },
        )
        .map_err(|_| "PQ AEAD encrypt failed".to_string())?;

    // 4. Send ClientFinish + encrypted frame in a single buffered write!
    let ct_len_u32 = u32::try_from(ciphertext.len())
        .map_err(|_| "PQ ciphertext exceeds u32 wire frame length".to_string())?;
    let mut out = Vec::with_capacity(CLIENT_FINISH_LEN + 4 + ciphertext.len());
    out.extend_from_slice(&MAGIC_CLIENT_FINISH);
    out.extend_from_slice(ct_bytes);
    out.extend_from_slice(&client_x_bytes);
    out.extend_from_slice(&ct_len_u32.to_le_bytes());
    out.extend_from_slice(&ciphertext);

    stream
        .write_all(&out)
        .await
        .map_err(|e| format!("write PQ frame: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("flush PQ frame: {e}"))?;
    Ok(())
}

/// Perform the server side of the `X25519 + ML-KEM-768` PQ handshake and decrypt incoming
/// `ChaCha20-Poly1305` authenticated frames.
pub async fn accept_pq_encrypted_frame(
    stream: &mut TcpStream,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, String> {
    // 1. Generate ephemeral ML-KEM-768 + X25519 keypairs and send ServerHello
    let dk = DecapsulationKey::generate(&ML_KEM_768)
        .map_err(|_| "ML-KEM-768 keygen failed".to_string())?;
    let ek = dk
        .encapsulation_key()
        .map_err(|_| "ML-KEM-768 ek failed".to_string())?;
    let ek_bytes = ek
        .key_bytes()
        .map_err(|_| "ML-KEM-768 ek_bytes failed".to_string())?;

    let rng = SystemRandom::new();
    let server_x_priv = EphemeralPrivateKey::generate(&X25519, &rng)
        .map_err(|_| "X25519 keygen failed".to_string())?;
    let server_x_pub = server_x_priv
        .compute_public_key()
        .map_err(|_| "X25519 pubkey failed".to_string())?;
    let server_x_bytes = server_x_pub.as_ref().to_vec();
    if ek_bytes.as_ref().len() != ML_KEM_768_EK_LEN || server_x_bytes.len() != X25519_PK_LEN {
        return Err("unexpected server PQ handshake key length".to_string());
    }

    let mut hello = Vec::with_capacity(SERVER_HELLO_LEN);
    hello.extend_from_slice(&MAGIC_SERVER_HELLO);
    hello.extend_from_slice(ek_bytes.as_ref());
    hello.extend_from_slice(&server_x_bytes);
    stream
        .write_all(&hello)
        .await
        .map_err(|e| format!("write PQ ServerHello: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("flush PQ ServerHello: {e}"))?;

    // 2. Read ClientFinish (`PQ2C || ml_kem_768_ct || client_x25519`)
    let mut finish = vec![0u8; CLIENT_FINISH_LEN];
    stream
        .read_exact(&mut finish)
        .await
        .map_err(|e| format!("read PQ ClientFinish: {e}"))?;
    if finish[..4] != MAGIC_CLIENT_FINISH {
        return Err("invalid PQ ClientFinish magic".to_string());
    }
    let client_ct = &finish[4..4 + ML_KEM_768_CT_LEN];
    let client_x25519 = &finish[4 + ML_KEM_768_CT_LEN..];

    let ss_pq = dk
        .decapsulate(Ciphertext::from(client_ct))
        .map_err(|_| "ML-KEM-768 decapsulate failed".to_string())?;
    let ss_x25519: Vec<u8> = agree_ephemeral(
        server_x_priv,
        &UnparsedPublicKey::new(&X25519, client_x25519),
        "X25519 server agreement failed".to_string(),
        |km| Ok(km.to_vec()),
    )?;

    let (transcript, key_c2s, _key_s2c) = derive_session_keys(
        ss_pq.as_ref(),
        &ss_x25519,
        ek_bytes.as_ref(),
        &server_x_bytes,
        client_ct,
        client_x25519,
    );

    // 3. Read length-prefixed ChaCha20-Poly1305 ciphertext and decrypt/authenticate
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("read PQ frame len: {e}"))?;
    let ct_len = u32::from_le_bytes(len_buf) as usize;
    if ct_len < 16 || ct_len > max_frame_bytes {
        return Err(format!("invalid PQ ciphertext length: {ct_len}"));
    }
    let mut ct_buf = vec![0u8; ct_len];
    stream
        .read_exact(&mut ct_buf)
        .await
        .map_err(|e| format!("read PQ ciphertext: {e}"))?;

    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_c2s));
    let nonce_bytes = seq_nonce(0);
    cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: ct_buf.as_slice(),
                aad: &transcript,
            },
        )
        .map_err(|_| "PQ AEAD authentication failed (tampered frame)".to_string())
}

// -----------------------------------------------------------------------------
// v3 Persistent Mutually Bonsai-Authenticated Multiplexed PQ Transport (`PQ3S`/`PQ3C`)
// -----------------------------------------------------------------------------

fn derive_auth_session_keys(
    server_index: u32,
    client_index: u32,
    ss_pq: &[u8],
    ss_x25519: &[u8],
    server_ek: &[u8],
    server_x25519: &[u8],
    client_ct: &[u8],
    client_x25519: &[u8],
) -> (Hash32, Hash32, Hash32) {
    let mut t_in = Vec::with_capacity(
        8 + server_ek.len() + server_x25519.len() + client_ct.len() + client_x25519.len(),
    );
    t_in.extend_from_slice(&server_index.to_le_bytes());
    t_in.extend_from_slice(&client_index.to_le_bytes());
    t_in.extend_from_slice(server_ek);
    t_in.extend_from_slice(server_x25519);
    t_in.extend_from_slice(client_ct);
    t_in.extend_from_slice(client_x25519);
    let transcript = blake3_hash(b"penumbra2-pq-p2p-v3-transcript", &t_in);

    let mut ikm = Vec::with_capacity(ss_pq.len() + ss_x25519.len() + 32);
    ikm.extend_from_slice(ss_pq);
    ikm.extend_from_slice(ss_x25519);
    ikm.extend_from_slice(&transcript);

    let key_c2s = blake3_hash(b"penumbra2-pq-p2p-v3-c2s", &ikm);
    let key_s2c = blake3_hash(b"penumbra2-pq-p2p-v3-s2c", &ikm);
    (transcript, key_c2s, key_s2c)
}

/// Write half of a persistent Bonsai-authenticated PQ stream.
pub struct PqAuthWriter {
    pub peer_index: usize,
    writer: OwnedWriteHalf,
    transcript: Hash32,
    cipher: ChaCha20Poly1305,
    seq: u64,
}

impl PqAuthWriter {
    pub async fn send_frame(&mut self, plaintext: &[u8]) -> Result<(), String> {
        let seq = self.seq;
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| "PQ stream tx nonce exhausted".to_string())?;
        let nonce_bytes = seq_nonce(seq);
        let ciphertext = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &self.transcript,
                },
            )
            .map_err(|_| "PQ stream AEAD encrypt failed".to_string())?;
        let ct_len = u32::try_from(ciphertext.len())
            .map_err(|_| "PQ frame exceeds u32 length".to_string())?;
        self.writer
            .write_all(&ct_len.to_le_bytes())
            .await
            .map_err(|e| format!("write PQ stream len: {e}"))?;
        self.writer
            .write_all(&ciphertext)
            .await
            .map_err(|e| format!("write PQ stream body: {e}"))?;
        self.writer
            .flush()
            .await
            .map_err(|e| format!("flush PQ stream: {e}"))?;
        Ok(())
    }
}

/// Read half of a persistent Bonsai-authenticated PQ stream.
pub struct PqAuthReader {
    pub peer_index: usize,
    reader: OwnedReadHalf,
    transcript: Hash32,
    cipher: ChaCha20Poly1305,
    seq: u64,
}

impl PqAuthReader {
    pub async fn recv_frame(&mut self, max_frame_bytes: usize) -> Result<Vec<u8>, String> {
        let mut len_buf = [0u8; 4];
        self.reader
            .read_exact(&mut len_buf)
            .await
            .map_err(|e| format!("read PQ stream len: {e}"))?;
        let ct_len = u32::from_le_bytes(len_buf) as usize;
        if ct_len < 16 || ct_len > max_frame_bytes.saturating_add(16) {
            return Err(format!("invalid PQ stream frame length: {ct_len}"));
        }
        let mut ct_buf = vec![0u8; ct_len];
        self.reader
            .read_exact(&mut ct_buf)
            .await
            .map_err(|e| format!("read PQ stream body: {e}"))?;
        let seq = self.seq;
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| "PQ stream rx nonce exhausted".to_string())?;
        let nonce_bytes = seq_nonce(seq);
        self.cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: ct_buf.as_slice(),
                    aad: &self.transcript,
                },
            )
            .map_err(|_| "PQ stream AEAD authentication failed".to_string())
    }
}

/// Mutually Bonsai-authenticated persistent `ML-KEM-768 + X25519 + ChaCha20-Poly1305` session.
pub struct PqAuthSession {
    pub peer_index: usize,
    pub writer: PqAuthWriter,
    pub reader: PqAuthReader,
}

impl PqAuthSession {
    /// Client-side handshake: authenticates server against `peer_bonsai_pks[expected_peer_index]`
    /// and proves our own identity with `my_bonsai_kp`.
    pub async fn connect_client(
        mut stream: TcpStream,
        my_index: usize,
        expected_peer_index: usize,
        my_bonsai_kp: &BonsaiKeyPair,
        peer_bonsai_pks: &[[u8; BONSAI_PK_BYTES]],
    ) -> Result<Self, String> {
        let _ = stream.set_nodelay(true);
        if expected_peer_index >= peer_bonsai_pks.len() {
            return Err(format!("peer_index {expected_peer_index} out of range"));
        }

        // 1. Read ServerHello (`PQ3S || server_index || ml_kem_768_ek || x25519_pk`)
        let mut hello = vec![0u8; AUTH_SERVER_HELLO_LEN];
        stream
            .read_exact(&mut hello)
            .await
            .map_err(|e| format!("read PQ3 ServerHello: {e}"))?;
        if hello[..4] != MAGIC_AUTH_SERVER_HELLO {
            return Err("invalid PQ3 ServerHello magic".to_string());
        }
        let server_index = u32::from_le_bytes([hello[4], hello[5], hello[6], hello[7]]) as usize;
        if server_index != expected_peer_index {
            return Err(format!(
                "PQ3 peer index mismatch: expected {expected_peer_index}, got {server_index}"
            ));
        }
        let server_ek = &hello[8..8 + ML_KEM_768_EK_LEN];
        let server_x25519 = &hello[8 + ML_KEM_768_EK_LEN..];

        // 2. ML-KEM-768 encapsulate + ephemeral X25519
        let ek = EncapsulationKey::new(&ML_KEM_768, server_ek)
            .map_err(|_| "invalid peer ML-KEM-768 ek".to_string())?;
        let (ct, ss_pq) = ek
            .encapsulate()
            .map_err(|_| "ML-KEM-768 encapsulate failed".to_string())?;
        let ct_bytes = ct.as_ref();
        if ct_bytes.len() != ML_KEM_768_CT_LEN {
            return Err("unexpected ML-KEM-768 ct len".to_string());
        }
        let rng = SystemRandom::new();
        let client_x_priv = EphemeralPrivateKey::generate(&X25519, &rng)
            .map_err(|_| "X25519 keygen failed".to_string())?;
        let client_x_pub = client_x_priv
            .compute_public_key()
            .map_err(|_| "X25519 pubkey failed".to_string())?;
        let client_x_bytes = client_x_pub.as_ref().to_vec();
        let ss_x25519: Vec<u8> = agree_ephemeral(
            client_x_priv,
            &UnparsedPublicKey::new(&X25519, server_x25519),
            "X25519 agreement failed".to_string(),
            |km| Ok(km.to_vec()),
        )?;

        let (transcript, key_c2s, key_s2c) = derive_auth_session_keys(
            server_index as u32,
            my_index as u32,
            ss_pq.as_ref(),
            &ss_x25519,
            server_ek,
            server_x25519,
            ct_bytes,
            &client_x_bytes,
        );

        // 3. Sign transcript with our 160-bit Bonsai key (on blocking threadpool) and send encrypted ClientFinish
        let client_auth_msg = blake3_hash(b"penumbra2-pq-p2p-v3-client-auth", &transcript);
        let kp_clone = my_bonsai_kp.clone();
        let client_sig_bytes = tokio::task::spawn_blocking(move || {
            kp_clone.sign_deterministic(&client_auth_msg).to_bytes()
        })
        .await
        .map_err(|_| "client Bonsai sign task panicked".to_string())?;
        let c2s_cipher = ChaCha20Poly1305::new(Key::from_slice(&key_c2s));
        let enc_sig = c2s_cipher
            .encrypt(
                Nonce::from_slice(&seq_nonce(0)),
                Payload {
                    msg: &client_sig_bytes,
                    aad: &transcript,
                },
            )
            .map_err(|_| "encrypt client Bonsai auth failed".to_string())?;

        let enc_len = u32::try_from(enc_sig.len())
            .map_err(|_| "client auth len overflow".to_string())?;
        let mut out = Vec::with_capacity(AUTH_CLIENT_FINISH_HDR_LEN + 4 + enc_sig.len());
        out.extend_from_slice(&MAGIC_AUTH_CLIENT_FINISH);
        out.extend_from_slice(&(my_index as u32).to_le_bytes());
        out.extend_from_slice(ct_bytes);
        out.extend_from_slice(&client_x_bytes);
        out.extend_from_slice(&enc_len.to_le_bytes());
        out.extend_from_slice(&enc_sig);
        stream
            .write_all(&out)
            .await
            .map_err(|e| format!("write PQ3 ClientFinish: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("flush PQ3 ClientFinish: {e}"))?;

        // 4. Read & verify ServerAuth encrypted 160-bit Bonsai signature
        let mut slen_buf = [0u8; 4];
        stream
            .read_exact(&mut slen_buf)
            .await
            .map_err(|e| format!("read PQ3 ServerAuth len: {e}"))?;
        let slen = u32::from_le_bytes(slen_buf) as usize;
        if slen != BONSAI_SIG_BYTES + 16 {
            return Err(format!("unexpected PQ3 ServerAuth len: {slen}"));
        }
        let mut s_enc = vec![0u8; slen];
        stream
            .read_exact(&mut s_enc)
            .await
            .map_err(|e| format!("read PQ3 ServerAuth body: {e}"))?;

        let s2c_cipher = ChaCha20Poly1305::new(Key::from_slice(&key_s2c));
        let server_sig_bytes = s2c_cipher
            .decrypt(
                Nonce::from_slice(&seq_nonce(0)),
                Payload {
                    msg: &s_enc,
                    aad: &transcript,
                },
            )
            .map_err(|_| "decrypt PQ3 ServerAuth failed".to_string())?;
        let server_sig = BonsaiSignature::from_bytes(&server_sig_bytes)
            .ok_or_else(|| "decode server Bonsai sig failed".to_string())?;
        let server_auth_msg = blake3_hash(b"penumbra2-pq-p2p-v3-server-auth", &transcript);
        let server_pk = BonsaiPublicKey::from_bytes(&peer_bonsai_pks[server_index]);
        if !verify_bonsai(&server_pk, &server_auth_msg, &server_sig) {
            return Err(format!(
                "PQ3 server {server_index} failed 160-bit Bonsai identity verification"
            ));
        }

        let (r_half, w_half) = stream.into_split();
        Ok(Self {
            peer_index: server_index,
            writer: PqAuthWriter {
                peer_index: server_index,
                writer: w_half,
                transcript,
                cipher: c2s_cipher,
                seq: 1,
            },
            reader: PqAuthReader {
                peer_index: server_index,
                reader: r_half,
                transcript,
                cipher: s2c_cipher,
                seq: 1,
            },
        })
    }

    /// Server-side handshake: authenticates connecting peer against `peer_bonsai_pks[client_index]`
    /// and proves our own identity with `my_bonsai_kp`.
    pub async fn accept_server(
        mut stream: TcpStream,
        my_index: usize,
        my_bonsai_kp: &BonsaiKeyPair,
        peer_bonsai_pks: &[[u8; BONSAI_PK_BYTES]],
    ) -> Result<Self, String> {
        let _ = stream.set_nodelay(true);
        // 1. Ephemeral ML-KEM-768 + X25519 ServerHello
        let dk = DecapsulationKey::generate(&ML_KEM_768)
            .map_err(|_| "ML-KEM-768 keygen failed".to_string())?;
        let ek = dk
            .encapsulation_key()
            .map_err(|_| "ML-KEM-768 ek failed".to_string())?;
        let ek_bytes = ek
            .key_bytes()
            .map_err(|_| "ML-KEM-768 ek_bytes failed".to_string())?;
        let rng = SystemRandom::new();
        let server_x_priv = EphemeralPrivateKey::generate(&X25519, &rng)
            .map_err(|_| "X25519 keygen failed".to_string())?;
        let server_x_pub = server_x_priv
            .compute_public_key()
            .map_err(|_| "X25519 pubkey failed".to_string())?;
        let server_x_bytes = server_x_pub.as_ref().to_vec();

        let mut hello = Vec::with_capacity(AUTH_SERVER_HELLO_LEN);
        hello.extend_from_slice(&MAGIC_AUTH_SERVER_HELLO);
        hello.extend_from_slice(&(my_index as u32).to_le_bytes());
        hello.extend_from_slice(ek_bytes.as_ref());
        hello.extend_from_slice(&server_x_bytes);
        stream
            .write_all(&hello)
            .await
            .map_err(|e| format!("write PQ3 ServerHello: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("flush PQ3 ServerHello: {e}"))?;

        // 2. Read ClientFinish header + encrypted client Bonsai signature
        let mut hdr = vec![0u8; AUTH_CLIENT_FINISH_HDR_LEN];
        stream
            .read_exact(&mut hdr)
            .await
            .map_err(|e| format!("read PQ3 ClientFinish: {e}"))?;
        if hdr[..4] != MAGIC_AUTH_CLIENT_FINISH {
            return Err("invalid PQ3 ClientFinish magic".to_string());
        }
        let client_index = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if client_index >= peer_bonsai_pks.len() || client_index == my_index {
            return Err(format!("invalid PQ3 client_index {client_index}"));
        }
        let client_ct = &hdr[8..8 + ML_KEM_768_CT_LEN];
        let client_x25519 = &hdr[8 + ML_KEM_768_CT_LEN..];

        let mut clen_buf = [0u8; 4];
        stream
            .read_exact(&mut clen_buf)
            .await
            .map_err(|e| format!("read PQ3 ClientAuth len: {e}"))?;
        let clen = u32::from_le_bytes(clen_buf) as usize;
        if clen != BONSAI_SIG_BYTES + 16 {
            return Err(format!("unexpected PQ3 ClientAuth len: {clen}"));
        }
        let mut c_enc = vec![0u8; clen];
        stream
            .read_exact(&mut c_enc)
            .await
            .map_err(|e| format!("read PQ3 ClientAuth body: {e}"))?;

        let ss_pq = dk
            .decapsulate(Ciphertext::from(client_ct))
            .map_err(|_| "ML-KEM-768 decapsulate failed".to_string())?;
        let ss_x25519: Vec<u8> = agree_ephemeral(
            server_x_priv,
            &UnparsedPublicKey::new(&X25519, client_x25519),
            "X25519 server agreement failed".to_string(),
            |km| Ok(km.to_vec()),
        )?;

        let (transcript, key_c2s, key_s2c) = derive_auth_session_keys(
            my_index as u32,
            client_index as u32,
            ss_pq.as_ref(),
            &ss_x25519,
            ek_bytes.as_ref(),
            &server_x_bytes,
            client_ct,
            client_x25519,
        );

        let c2s_cipher = ChaCha20Poly1305::new(Key::from_slice(&key_c2s));
        let client_sig_bytes = c2s_cipher
            .decrypt(
                Nonce::from_slice(&seq_nonce(0)),
                Payload {
                    msg: &c_enc,
                    aad: &transcript,
                },
            )
            .map_err(|_| "decrypt PQ3 ClientAuth failed".to_string())?;
        let client_sig = BonsaiSignature::from_bytes(&client_sig_bytes)
            .ok_or_else(|| "decode client Bonsai sig failed".to_string())?;
        let client_auth_msg = blake3_hash(b"penumbra2-pq-p2p-v3-client-auth", &transcript);
        let client_pk = BonsaiPublicKey::from_bytes(&peer_bonsai_pks[client_index]);
        if !verify_bonsai(&client_pk, &client_auth_msg, &client_sig) {
            return Err(format!(
                "PQ3 client {client_index} failed 160-bit Bonsai identity verification"
            ));
        }

        // 3. Sign transcript with our own 160-bit Bonsai key (on blocking threadpool) and send encrypted ServerAuth
        let server_auth_msg = blake3_hash(b"penumbra2-pq-p2p-v3-server-auth", &transcript);
        let kp_clone = my_bonsai_kp.clone();
        let server_sig_bytes = tokio::task::spawn_blocking(move || {
            kp_clone.sign_deterministic(&server_auth_msg).to_bytes()
        })
        .await
        .map_err(|_| "server Bonsai sign task panicked".to_string())?;
        let s2c_cipher = ChaCha20Poly1305::new(Key::from_slice(&key_s2c));
        let enc_srv = s2c_cipher
            .encrypt(
                Nonce::from_slice(&seq_nonce(0)),
                Payload {
                    msg: &server_sig_bytes,
                    aad: &transcript,
                },
            )
            .map_err(|_| "encrypt server Bonsai auth failed".to_string())?;
        let slen = u32::try_from(enc_srv.len())
            .map_err(|_| "server auth len overflow".to_string())?;
        stream
            .write_all(&slen.to_le_bytes())
            .await
            .map_err(|e| format!("write PQ3 ServerAuth len: {e}"))?;
        stream
            .write_all(&enc_srv)
            .await
            .map_err(|e| format!("write PQ3 ServerAuth body: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("flush PQ3 ServerAuth: {e}"))?;

        let (r_half, w_half) = stream.into_split();
        Ok(Self {
            peer_index: client_index,
            writer: PqAuthWriter {
                peer_index: client_index,
                writer: w_half,
                transcript,
                cipher: s2c_cipher,
                seq: 1,
            },
            reader: PqAuthReader {
                peer_index: client_index,
                reader: r_half,
                transcript,
                cipher: c2s_cipher,
                seq: 1,
            },
        })
    }
}

/// Simple per-peer 1-second window frame & byte rate limiter (DoS guard on persistent streams).
pub struct PeerRateLimiter {
    window_start: Instant,
    frames: u32,
    bytes: usize,
    max_frames_per_sec: u32,
    max_bytes_per_sec: usize,
}

impl PeerRateLimiter {
    pub fn new(max_frames_per_sec: u32, max_bytes_per_sec: usize) -> Self {
        Self {
            window_start: Instant::now(),
            frames: 0,
            bytes: 0,
            max_frames_per_sec,
            max_bytes_per_sec,
        }
    }

    pub fn allow(&mut self, frame_bytes: usize) -> bool {
        if self.window_start.elapsed().as_secs() >= 1 {
            self.window_start = Instant::now();
            self.frames = 0;
            self.bytes = 0;
        }
        if self.frames >= self.max_frames_per_sec
            || self.bytes.saturating_add(frame_bytes) > self.max_bytes_per_sec
        {
            return false;
        }
        self.frames += 1;
        self.bytes = self.bytes.saturating_add(frame_bytes);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_x25519_ml_kem_768_p2p_roundtrip_and_tamper_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let secret_msg = b"validator-frost-share-and-zoda-shard-secret-payload".to_vec();

        // 1. Valid PQ encrypted roundtrip
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.expect("accept");
            accept_pq_encrypted_frame(&mut s, 1024 * 1024).await
        });
        let mut client = TcpStream::connect(addr).await.expect("connect");
        send_pq_encrypted_frame(&mut client, &secret_msg)
            .await
            .expect("send pq");
        let decrypted = srv.await.expect("join").expect("accept pq");
        assert_eq!(decrypted, secret_msg);

        // 2. Verify 1-bit ciphertext tamper is rejected by AEAD!
        let listener2 = TcpListener::bind("127.0.0.1:0").await.expect("bind2");
        let addr2 = listener2.local_addr().expect("addr2");
        let srv2 = tokio::spawn(async move {
            let (mut s, _) = listener2.accept().await.expect("accept2");
            accept_pq_encrypted_frame(&mut s, 1024 * 1024).await
        });
        let mut c2 = TcpStream::connect(addr2).await.expect("connect2");
        let mut hello = vec![0u8; SERVER_HELLO_LEN];
        c2.read_exact(&mut hello).await.expect("read hello");
        let ek = EncapsulationKey::new(&ML_KEM_768, &hello[4..4 + ML_KEM_768_EK_LEN]).expect("ek");
        let (ct, _) = ek.encapsulate().expect("encap");
        let mut bad = Vec::new();
        bad.extend_from_slice(&MAGIC_CLIENT_FINISH);
        bad.extend_from_slice(ct.as_ref());
        bad.extend_from_slice(&[7u8; X25519_PK_LEN]);
        bad.extend_from_slice(&32u32.to_le_bytes());
        bad.extend_from_slice(&[0xAAu8; 32]); // forged ciphertext
        c2.write_all(&bad).await.expect("write bad");
        let res = srv2.await.expect("join2");
        assert!(res.is_err(), "forged PQ frame MUST be rejected");
    }

    #[tokio::test]
    async fn test_persistent_bonsai_authenticated_stream_and_imposter_rejection() {
        let kp0 = BonsaiKeyPair::from_seed(&[0x11u8; 32]);
        let kp1 = BonsaiKeyPair::from_seed(&[0x22u8; 32]);
        let imposter = BonsaiKeyPair::from_seed(&[0x99u8; 32]);
        let pks = vec![kp0.pk.to_bytes(), kp1.pk.to_bytes()];

        // 1. Valid mutually Bonsai-authenticated persistent stream carrying 20 multiplexed frames.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv_kp = kp0.clone();
        let srv_pks = pks.clone();
        let srv_task = tokio::spawn(async move {
            let (s, _) = listener.accept().await.expect("accept");
            let mut sess = PqAuthSession::accept_server(s, 0, &srv_kp, &srv_pks)
                .await
                .expect("accept authenticated peer");
            assert_eq!(sess.peer_index, 1);
            for i in 0..20u32 {
                let msg = sess.reader.recv_frame(1024 * 1024).await.expect("recv");
                assert_eq!(msg, format!("frame-{i}").as_bytes());
            }
            sess.writer
                .send_frame(b"server-ack-all-20")
                .await
                .expect("send ack");
        });

        let c_stream = TcpStream::connect(addr).await.expect("connect");
        let mut c_sess = PqAuthSession::connect_client(c_stream, 1, 0, &kp1, &pks)
            .await
            .expect("connect authenticated peer");
        assert_eq!(c_sess.peer_index, 0);
        for i in 0..20u32 {
            c_sess
                .writer
                .send_frame(format!("frame-{i}").as_bytes())
                .await
                .expect("send frame");
        }
        let ack = c_sess
            .reader
            .recv_frame(1024 * 1024)
            .await
            .expect("recv ack");
        assert_eq!(ack, b"server-ack-all-20");
        srv_task.await.expect("join");

        // 2. Imposter claiming validator index 1 with wrong Bonsai key MUST be rejected!
        let listener2 = TcpListener::bind("127.0.0.1:0").await.expect("bind2");
        let addr2 = listener2.local_addr().expect("addr2");
        let srv_kp2 = kp0.clone();
        let srv_pks2 = pks.clone();
        let srv_task2 = tokio::spawn(async move {
            let (s, _) = listener2.accept().await.expect("accept2");
            PqAuthSession::accept_server(s, 0, &srv_kp2, &srv_pks2).await
        });
        let imp_stream = TcpStream::connect(addr2).await.expect("connect2");
        let imp_res = PqAuthSession::connect_client(imp_stream, 1, 0, &imposter, &pks).await;
        assert!(imp_res.is_err(), "imposter must fail Bonsai client auth");
        assert!(
            srv_task2.await.expect("join2").is_err(),
            "server must reject imposter Bonsai signature"
        );
    }
}
