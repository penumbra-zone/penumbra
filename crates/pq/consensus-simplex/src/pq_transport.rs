//! Hybrid Post-Quantum Validator P2P Transport: **FIPS 203 `ML-KEM-768` + `X25519` + `ChaCha20-Poly1305`**.
//!
//! Replaces plaintext TCP between Simplex validators with a zero-X.509 1-RTT Noise-style PQ
//! handshake powered by `aws-lc-rs` (`ML_KEM_768` + `X25519`) and `chacha20poly1305`:
//! - Server -> Client (`1,220 B`): `magic("PQ2T") || ml_kem_768_ek(1184 B) || x25519_pk(32 B)`
//! - Client -> Server (`1,124 B`): `magic("PQ2C") || ml_kem_768_ct(1088 B) || x25519_pk(32 B)`
//! - Directional 256-bit AEAD keys derived via BLAKE3 from `ss_mlkem768 || ss_x25519 || transcript`
//! - Every `P2pMessage` frame is authenticated & encrypted with `ChaCha20Poly1305` (AAD = transcript)

use aws_lc_rs::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use aws_lc_rs::rand::SystemRandom;
use chacha20poly1305::aead::{Aead, NewAead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use penumbra_pq_pool::{blake3_hash, Hash32};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAGIC_SERVER_HELLO: [u8; 4] = *b"PQ2T";
const MAGIC_CLIENT_FINISH: [u8; 4] = *b"PQ2C";
const ML_KEM_768_EK_LEN: usize = 1184;
const ML_KEM_768_CT_LEN: usize = 1088;
const X25519_PK_LEN: usize = 32;
const SERVER_HELLO_LEN: usize = 4 + ML_KEM_768_EK_LEN + X25519_PK_LEN;
const CLIENT_FINISH_LEN: usize = 4 + ML_KEM_768_CT_LEN + X25519_PK_LEN;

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
}
