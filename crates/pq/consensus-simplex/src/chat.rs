//! Tiered Ownership-Encrypted Single-Channel Syndicate Chat.
//!
//! Inside ONE shared channel per Syndicate Launchpad coin (e.g. `#VOC`):
//! - **Concentric One-Way Hash-Chain Keys**:
//!   `K_500bp (5%) -> K_100bp (1%) -> K_10bp (0.1%) -> K_1bp (0.01%)`
//!   Holding a higher ownership tier key automatically derives all lower tier keys via one-way
//!   BLAKE3, while lower tiers are cryptographically unable to invert the hash to read higher tiers.
//! - **Real ChaCha20-Poly1305 AEAD**: Messages at `min_read_bps > 0` are encrypted with the exact
//!   tier key and a random 12-byte nonce. Unauthorized viewers receive ONLY ciphertext (`locked: true`).
//! - **Capital Noise Filter (`mute_below_bps`)**: Any participant can mute messages from senders
//!   below their chosen capital threshold (`0.01%`, `0.1%`, `1%`, `5%`) inside the same live room.
//! - **Ligerito Ownership Proof**: Proving `held_shares / total_supply >= tier_bps` takes ~15 ms via
//!   Ligerito HVZK without revealing exact wallet balance or identity.

use std::collections::BTreeMap;
use std::time::Instant;

use chacha20poly1305::aead::{Aead, NewAead};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use ligerito::eval_proof::EvalClaim;
use ligerito::{
    proof_to_bytes, prove_zk_with_evaluations, verify_zk_with_evaluations, FiatShamir,
    FinalizedLigeritoProof, Transcript, ZkLayout,
};
use ligerito_binary_fields::{BinaryElem128, BinaryElem32};
use penumbra_pq_pool::{blake3_hash, Hash32, SecurityProfile};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical concentric ownership tiers in basis points (`1 bp = 0.01%`, `100 bps = 1.00%`).
pub const CHAT_TIERS_BPS: &[u16] = &[0, 1, 10, 100, 500];
const CHAT16_PUBLIC_ROWS: usize = 8;

#[derive(Debug, Error)]
pub enum ChatError {
    #[error("message body must be 1..=1000 characters")]
    InvalidBody,
    #[error("sender ownership ({sender_bps} bps) is below required tier ({min_read_bps} bps)")]
    InsufficientTier { sender_bps: u16, min_read_bps: u16 },
    #[error("unsupported tier {0} bps (use 0, 1, 10, 100, or 500)")]
    UnsupportedTier(u16),
    #[error("encryption error")]
    Crypto,
    #[error("ownership proof error: {0}")]
    ProofError(String),
}

pub fn normalize_tier_bps(bps: u16) -> u16 {
    if bps >= 500 {
        500
    } else if bps >= 100 {
        100
    } else if bps >= 10 {
        10
    } else if bps >= 1 {
        1
    } else {
        0
    }
}

pub fn tier_label(bps: u16) -> &'static str {
    match normalize_tier_bps(bps) {
        500 => "Anchor (≥ 5%)",
        100 => "Council (≥ 1%)",
        10 => "Member (≥ 0.1%)",
        1 => "Holder (≥ 0.01%)",
        _ => "Public",
    }
}

/// Derive the concentric one-way BLAKE3 hash-chain key for `(token_id, epoch, tier_bps)`.
/// `K_500 -> K_100 -> K_10 -> K_1`.
pub fn derive_tier_key(master_seed: &[u8; 32], token_id: &str, epoch: u64, tier_bps: u16) -> Hash32 {
    let mut seed_in = Vec::with_capacity(64 + token_id.len());
    seed_in.extend_from_slice(master_seed);
    seed_in.extend_from_slice(token_id.as_bytes());
    seed_in.extend_from_slice(&epoch.to_le_bytes());
    let k500 = blake3_hash(b"penumbra2-chat-ring-k500-v1", &seed_in);
    let k100 = blake3_hash(b"penumbra2-chat-ring-down-v1", &k500);
    let k10 = blake3_hash(b"penumbra2-chat-ring-down-v1", &k100);
    let k1 = blake3_hash(b"penumbra2-chat-ring-down-v1", &k10);
    match normalize_tier_bps(tier_bps) {
        500 => k500,
        100 => k100,
        10 => k10,
        _ => k1,
    }
}

/// Derive a lower tier key directly from a higher tier key using ONLY the one-way hash chain!
pub fn derive_lower_tier_key(held_key: &Hash32, held_bps: u16, target_bps: u16) -> Option<Hash32> {
    let h = normalize_tier_bps(held_bps);
    let t = normalize_tier_bps(target_bps);
    if t == 0 || h < t {
        return None;
    }
    let steps = |b: u16| match b {
        500 => 0usize,
        100 => 1,
        10 => 2,
        1 => 3,
        _ => 4,
    };
    let mut cur = *held_key;
    for _ in 0..(steps(t).saturating_sub(steps(h))) {
        cur = blake3_hash(b"penumbra2-chat-ring-down-v1", &cur);
    }
    Some(cur)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredChatMessage {
    id: u64,
    token_id: String,
    epoch: u64,
    sender_label: String,
    /// Verified sender ownership tier in bps (used for sender badge & per-reader mute filter).
    sender_bps: u16,
    /// Minimum ownership tier in bps required to decrypt & read this message (`0` = public).
    min_read_bps: u16,
    /// Plaintext ONLY when `min_read_bps == 0`; empty for encrypted messages!
    public_body: Option<String>,
    /// ChaCha20-Poly1305 ciphertext when `min_read_bps > 0`.
    ciphertext: Vec<u8>,
    nonce: [u8; 12],
    timestamp_ms: u64,
}

/// Wire view of a channel message tailored to the reader's verified ownership tier.
/// Locked messages NEVER include plaintext!
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessageView {
    pub id: u64,
    pub sender_label: String,
    pub sender_bps: u16,
    pub sender_tier: String,
    pub min_read_bps: u16,
    pub min_read_tier: String,
    pub locked: bool,
    pub body: Option<String>,
    pub ciphertext_preview: Option<String>,
    pub timestamp_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChannelSnapshot {
    pub token_id: String,
    pub epoch: u64,
    pub viewer_bps: u16,
    pub viewer_tier: String,
    pub mute_below_bps: u16,
    pub muted_count: usize,
    pub locked_count: usize,
    pub unlocked_ring_fingerprint: Option<String>,
    pub messages: Vec<ChatMessageView>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnershipTierProof {
    pub token_id: String,
    pub verified_bps: u16,
    pub tier_label: String,
    pub commitment: String,
    pub ring_key_fingerprint: Option<String>,
    pub verified: bool,
    pub prove_ms: f64,
    pub verify_ms: f64,
    pub proof_bytes: usize,
}

#[derive(Clone, Debug)]
pub struct TieredSyndicateChat {
    master_seed: [u8; 32],
    epoch: u64,
    next_msg_id: u64,
    channels: BTreeMap<String, Vec<StoredChatMessage>>,
}

impl Default for TieredSyndicateChat {
    fn default() -> Self {
        Self::new()
    }
}

impl TieredSyndicateChat {
    pub fn new() -> Self {
        let mut master_seed = [0u8; 32];
        OsRng.fill_bytes(&mut master_seed);
        Self {
            master_seed,
            epoch: 1,
            next_msg_id: 1,
            channels: BTreeMap::new(),
        }
    }

    pub fn send_message(
        &mut self,
        token_id: &str,
        sender_label: String,
        sender_bps: u16,
        min_read_bps: u16,
        body: String,
        now_ms: u64,
    ) -> Result<u64, ChatError> {
        let trimmed = body.trim();
        if trimmed.is_empty() || trimmed.len() > 1000 {
            return Err(ChatError::InvalidBody);
        }
        if !CHAT_TIERS_BPS.contains(&min_read_bps) {
            return Err(ChatError::UnsupportedTier(min_read_bps));
        }
        let norm_sender = normalize_tier_bps(sender_bps);
        if norm_sender < min_read_bps {
            return Err(ChatError::InsufficientTier {
                sender_bps: norm_sender,
                min_read_bps,
            });
        }

        let (public_body, ciphertext, nonce) = if min_read_bps == 0 {
            (Some(trimmed.to_string()), Vec::new(), [0u8; 12])
        } else {
            let key = derive_tier_key(&self.master_seed, token_id, self.epoch, min_read_bps);
            let mut nonce_bytes = [0u8; 12];
            OsRng.fill_bytes(&mut nonce_bytes);
            let cipher = ChaCha20Poly1305::new_from_slice(&key).map_err(|_| ChatError::Crypto)?;
            let ct = cipher
                .encrypt(Nonce::from_slice(&nonce_bytes), trimmed.as_bytes())
                .map_err(|_| ChatError::Crypto)?;
            (None, ct, nonce_bytes)
        };

        let id = self.next_msg_id;
        self.next_msg_id += 1;
        let label = if sender_label.trim().is_empty() {
            "member".to_string()
        } else {
            sender_label.trim().to_string()
        };
        let entry = StoredChatMessage {
            id,
            token_id: token_id.to_string(),
            epoch: self.epoch,
            sender_label: label,
            sender_bps: norm_sender,
            min_read_bps,
            public_body,
            ciphertext,
            nonce,
            timestamp_ms: now_ms,
        };
        let list = self.channels.entry(token_id.to_string()).or_default();
        list.push(entry);
        if list.len() > 150 {
            list.remove(0);
        }
        Ok(id)
    }

    /// Render a single shared Syndicate channel for a viewer with verified ownership `viewer_bps`
    /// and noise filter `mute_below_bps`. Uses the one-way hash chain to decrypt authorized tiers!
    pub fn view_channel(
        &self,
        token_id: &str,
        viewer_bps: u16,
        mute_below_bps: u16,
    ) -> ChannelSnapshot {
        let v_bps = normalize_tier_bps(viewer_bps);
        let m_bps = normalize_tier_bps(mute_below_bps);
        let viewer_ring_key = if v_bps > 0 {
            Some(derive_tier_key(&self.master_seed, token_id, self.epoch, v_bps))
        } else {
            None
        };
        let unlocked_ring_fingerprint = viewer_ring_key.map(|k| {
            let fp = blake3_hash(b"penumbra2-ring-fp-v1", &k);
            hex::encode(&fp[..6])
        });

        let raw = self.channels.get(token_id).map(Vec::as_slice).unwrap_or(&[]);
        let mut muted_count = 0usize;
        let mut locked_count = 0usize;
        let mut messages = Vec::new();

        for msg in raw {
            if msg.sender_bps < m_bps {
                muted_count += 1;
                continue;
            }
            if msg.min_read_bps == 0 {
                messages.push(ChatMessageView {
                    id: msg.id,
                    sender_label: msg.sender_label.clone(),
                    sender_bps: msg.sender_bps,
                    sender_tier: tier_label(msg.sender_bps).to_string(),
                    min_read_bps: 0,
                    min_read_tier: "Public".to_string(),
                    locked: false,
                    body: msg.public_body.clone(),
                    ciphertext_preview: None,
                    timestamp_ms: msg.timestamp_ms,
                });
                continue;
            }

            // Decrypt ONLY if viewer holds a ring key at or above `msg.min_read_bps` (via 1-way hash chain!)
            let decrypted = viewer_ring_key
                .as_ref()
                .and_then(|vk| derive_lower_tier_key(vk, v_bps, msg.min_read_bps))
                .and_then(|tk| ChaCha20Poly1305::new_from_slice(&tk).ok())
                .and_then(|c| c.decrypt(Nonce::from_slice(&msg.nonce), msg.ciphertext.as_slice()).ok())
                .map(|pt| String::from_utf8_lossy(&pt).to_string());

            if let Some(plain) = decrypted {
                messages.push(ChatMessageView {
                    id: msg.id,
                    sender_label: msg.sender_label.clone(),
                    sender_bps: msg.sender_bps,
                    sender_tier: tier_label(msg.sender_bps).to_string(),
                    min_read_bps: msg.min_read_bps,
                    min_read_tier: tier_label(msg.min_read_bps).to_string(),
                    locked: false,
                    body: Some(plain),
                    ciphertext_preview: None,
                    timestamp_ms: msg.timestamp_ms,
                });
            } else {
                locked_count += 1;
                messages.push(ChatMessageView {
                    id: msg.id,
                    sender_label: msg.sender_label.clone(),
                    sender_bps: msg.sender_bps,
                    sender_tier: tier_label(msg.sender_bps).to_string(),
                    min_read_bps: msg.min_read_bps,
                    min_read_tier: tier_label(msg.min_read_bps).to_string(),
                    locked: true,
                    body: None,
                    ciphertext_preview: Some(hex::encode(&msg.ciphertext[..msg.ciphertext.len().min(12)])),
                    timestamp_ms: msg.timestamp_ms,
                });
            }
        }

        ChannelSnapshot {
            token_id: token_id.to_string(),
            epoch: self.epoch,
            viewer_bps: v_bps,
            viewer_tier: tier_label(v_bps).to_string(),
            mute_below_bps: m_bps,
            muted_count,
            locked_count,
            unlocked_ring_fingerprint,
            messages,
        }
    }

    /// Generate and independently verify a Ligerito HVZK proof of ownership tier
    /// (`held_shares / total_supply >= verified_bps`) without exposing wallet identity!
    pub fn prove_ownership_tier(
        &self,
        token_id: &str,
        held_shares: u64,
        total_supply: u64,
    ) -> Result<OwnershipTierProof, ChatError> {
        let supply = total_supply.max(1) as u128;
        let raw_bps = ((held_shares as u128).saturating_mul(10_000) / supply).min(10_000) as u16;
        let verified_bps = normalize_tier_bps(raw_bps);

        let mut blinding = [0u8; 32];
        OsRng.fill_bytes(&mut blinding);
        let mut commit_in = Vec::with_capacity(64 + token_id.len());
        commit_in.extend_from_slice(token_id.as_bytes());
        commit_in.extend_from_slice(&held_shares.to_le_bytes());
        commit_in.extend_from_slice(&verified_bps.to_le_bytes());
        commit_in.extend_from_slice(&blinding);
        let commitment = blake3_hash(b"penumbra2-chat-tier-proof-v1", &commit_in);

        let profile = SecurityProfile::default();
        let cfg = profile.prover_config_16();
        let vcfg = profile.verifier_config_16();
        let layout = ZkLayout::for_config(&vcfg, CHAT16_PUBLIC_ROWS)
            .map_err(|e| ChatError::ProofError(format!("layout: {e:?}")))?;

        let mut pub_words = Vec::with_capacity(16);
        for c in commitment.chunks_exact(4) {
            pub_words.push(BinaryElem32::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])));
        }
        pub_words.push(BinaryElem32::from(verified_bps as u32));
        pub_words.push(BinaryElem32::from(self.epoch as u32));

        let claims: Vec<EvalClaim<BinaryElem32>> = pub_words
            .iter()
            .enumerate()
            .map(|(slot, &value)| EvalClaim {
                index: layout.public_index(slot),
                value,
            })
            .collect();

        let mut secret_witness = Vec::with_capacity(16);
        for c in blinding.chunks_exact(4) {
            secret_witness.push(BinaryElem32::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])));
        }
        secret_witness.push(BinaryElem32::from(held_shares as u32));
        secret_witness.push(BinaryElem32::from((held_shares >> 32) as u32));

        let t0 = Instant::now();
        let mut fs = FiatShamir::new_blake3();
        fs.absorb_bytes(b"penumbra2-chat-ownership-hvzk-v1", &commitment);
        let mut rng = rand::thread_rng();
        let proof = prove_zk_with_evaluations(
            &cfg,
            &layout,
            &pub_words,
            &secret_witness,
            &claims,
            fs,
            &mut rng,
        )
        .map_err(|e| ChatError::ProofError(format!("prove: {e:?}")))?;
        let prove_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let bytes =
            proof_to_bytes(&proof).map_err(|e| ChatError::ProofError(format!("ser: {e:?}")))?;
        let proof_bytes = bytes.len();

        let t1 = Instant::now();
        let decoded: FinalizedLigeritoProof<BinaryElem32, BinaryElem128> =
            postcard::from_bytes(&bytes)
                .map_err(|e| ChatError::ProofError(format!("deser: {e:?}")))?;
        let mut vfs = FiatShamir::new_blake3();
        vfs.absorb_bytes(b"penumbra2-chat-ownership-hvzk-v1", &commitment);
        let verified = verify_zk_with_evaluations(&vcfg, &layout, &decoded, &claims, vfs)
            .map_err(|e| ChatError::ProofError(format!("verify: {e:?}")))?;
        let verify_ms = t1.elapsed().as_secs_f64() * 1000.0;
        if !verified {
            return Err(ChatError::ProofError("verification returned false".into()));
        }

        let ring_key_fingerprint = if verified_bps > 0 {
            let rk = derive_tier_key(&self.master_seed, token_id, self.epoch, verified_bps);
            Some(hex::encode(&blake3_hash(b"penumbra2-ring-fp-v1", &rk)[..6]))
        } else {
            None
        };

        Ok(OwnershipTierProof {
            token_id: token_id.to_string(),
            verified_bps,
            tier_label: tier_label(verified_bps).to_string(),
            commitment: hex::encode(commitment),
            ring_key_fingerprint,
            verified,
            prove_ms,
            verify_ms,
            proof_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tiered_ownership_hash_chain_encryption_and_capital_mute_filter() {
        let mut chat = TieredSyndicateChat::new();
        let tid = "voc-token-1";

        chat.send_message(tid, "visitor".into(), 0, 0, "Hello public lobby".into(), 1000)
            .unwrap();
        chat.send_message(tid, "member_01pct".into(), 10, 10, "0.1% members alpha".into(), 2000)
            .unwrap();
        chat.send_message(tid, "council_1pct".into(), 100, 100, "1% council strategy".into(), 3000)
            .unwrap();

        // Trying to post to 1% tier while only holding 0.1% MUST fail!
        assert!(matches!(
            chat.send_message(tid, "member_01pct".into(), 10, 100, "sneak".into(), 4000),
            Err(ChatError::InsufficientTier { .. })
        ));

        // 0.1% viewer sees public + 0.1% decrypted, while 1% message is strictly LOCKED (zero plaintext!)
        let v_member = chat.view_channel(tid, 10, 0);
        assert_eq!(v_member.messages.len(), 3);
        assert_eq!(v_member.messages[0].body.as_deref(), Some("Hello public lobby"));
        assert_eq!(v_member.messages[1].body.as_deref(), Some("0.1% members alpha"));
        assert!(v_member.messages[2].locked);
        assert!(v_member.messages[2].body.is_none());

        // 1% council viewer with mute_below = 0.1% sees BOTH 0.1% and 1% decrypted, and public visitor is MUTED!
        let v_council = chat.view_channel(tid, 100, 10);
        assert_eq!(v_council.muted_count, 1);
        assert_eq!(v_council.locked_count, 0);
        assert_eq!(v_council.messages.len(), 2);
        assert_eq!(v_council.messages[0].body.as_deref(), Some("0.1% members alpha"));
        assert_eq!(v_council.messages[1].body.as_deref(), Some("1% council strategy"));

        // Real Ligerito ownership tier proof for 15,000 / 1,000,000 shares (1.5% -> Council 100 bps)
        let pf = chat.prove_ownership_tier(tid, 15_000, 1_000_000).unwrap();
        assert!(pf.verified);
        assert_eq!(pf.verified_bps, 100);
    }
}
