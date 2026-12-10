//! Post-quantum keys, notes, per-note WOTS+C spend authorization, and Tachyon epoch nullifiers.

use ligerito::{FiatShamir, Transcript};
use ligerito_binary_fields::{BinaryElem128, BinaryFieldElement};
use ligerito_wots::{Domain, WotsKeyPair, WotsPublicKey};
use serde::{Deserialize, Serialize};

pub type Hash32 = [u8; 32];
pub type AssetId = [u8; 32];
pub type NoteCommitment = [u8; 32];
pub type Nullifier = [u8; 32];

/// Domain-separated 32-byte BLAKE3 digest (using ligerito's bare-metal BLAKE3 sponge).
#[inline]
pub fn blake3_hash(domain: &[u8], data: &[u8]) -> Hash32 {
    let mut fs = FiatShamir::new_blake3();
    fs.absorb_bytes(domain, data);
    let c0 = fs.get_challenge::<BinaryElem128>().poly().value();
    let c1 = fs.get_challenge::<BinaryElem128>().poly().value();
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&c0.to_le_bytes());
    out[16..].copy_from_slice(&c1.to_le_bytes());
    out
}

/// Well-known asset ID helper (deterministic BLAKE3 tag for unit tests / denom strings).
pub fn asset_id_from_denom(denom: &str) -> AssetId {
    blake3_hash(b"penumbra2-asset-id", denom.as_bytes())
}

/// Master spend key for a `penumbra-2` wallet (32-byte post-quantum seed).
#[derive(Clone)]
pub struct PqSpendKey {
    seed: [u8; 32],
    spend_auth_seed: [u8; 32],
    nk: [u8; 32],
    spend_tag: [u8; 16],
}

impl std::fmt::Debug for PqSpendKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqSpendKey")
            .field("spend_tag", &self.spend_tag)
            .field("seed", &"[REDACTED]")
            .finish()
    }
}

/// Public shielded address in `penumbra-2` (diversified + spend-key tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqAddress {
    pub diversifier: [u8; 16],
    pub spend_tag: [u8; 16],
}

impl PqAddress {
    /// Canonical `penumbra2_<64-hex>` wire representation (used in ICS-20 IBC v1/v2 receivers, Zafu, & CLI).
    pub fn to_penumbra2_string(&self) -> String {
        let mut raw = [0u8; 32];
        raw[..16].copy_from_slice(&self.diversifier);
        raw[16..].copy_from_slice(&self.spend_tag);
        let mut out = String::with_capacity(10 + 64);
        out.push_str("penumbra2_");
        for b in raw {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    /// Parse a `penumbra2_<64-hex>` string into a `PqAddress`.
    pub fn from_penumbra2_string(s: &str) -> Option<Self> {
        let hex_part = s.trim().strip_prefix("penumbra2_")?;
        if hex_part.len() != 64 {
            return None;
        }
        let mut raw = [0u8; 32];
        for i in 0..32 {
            raw[i] = u8::from_str_radix(&hex_part[2 * i..2 * i + 2], 16).ok()?;
        }
        let mut diversifier = [0u8; 16];
        let mut spend_tag = [0u8; 16];
        diversifier.copy_from_slice(&raw[..16]);
        spend_tag.copy_from_slice(&raw[16..]);
        if spend_tag == [0u8; 16] {
            return None;
        }
        Some(Self {
            diversifier,
            spend_tag,
        })
    }
}

impl PqSpendKey {
    /// Derive `spend_auth_seed`, nullifier key `nk`, and `spend_tag` from a 32-byte seed.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let spend_auth_seed = blake3_hash(b"penumbra2-wots-spend-seed", &seed);
        let nk = blake3_hash(b"penumbra2-nullifier-key", &seed);
        let tag_full = blake3_hash(b"penumbra2-spend-tag", &spend_auth_seed);
        let mut spend_tag = [0u8; 16];
        spend_tag.copy_from_slice(&tag_full[..16]);
        Self {
            seed,
            spend_auth_seed,
            nk,
            spend_tag,
        }
    }

    pub fn address(&self, index: u32) -> PqAddress {
        let mut buf = [0u8; 36];
        buf[..32].copy_from_slice(&self.seed);
        buf[32..36].copy_from_slice(&index.to_le_bytes());
        let d = blake3_hash(b"penumbra2-diversifier", &buf);
        let mut diversifier = [0u8; 16];
        diversifier.copy_from_slice(&d[..16]);
        PqAddress {
            diversifier,
            spend_tag: self.spend_tag,
        }
    }

    pub fn nk(&self) -> &[u8; 32] {
        &self.nk
    }

    pub fn spend_tag(&self) -> [u8; 16] {
        self.spend_tag
    }

    /// Derive the unique single-use WOTS+C keypair strictly bound to `(note_cm, epoch)`.
    ///
    /// Because `entity_id = note_cm[0..16]`, two different notes NEVER share a one-time keypair,
    /// eliminating the cross-note stateful reuse hazard of account-level XMSS/WOTS.
    pub fn derive_note_wots(&self, note_cm: &NoteCommitment, epoch: u64) -> WotsKeyPair {
        let mut entity_id = [0u8; 16];
        entity_id.copy_from_slice(&note_cm[..16]);
        WotsKeyPair::derive(&self.spend_auth_seed, Domain::new(entity_id, epoch))
    }

    /// Canonical epoch-independent spend nullifier: `BLAKE3("penumbra2-canonical-nf", nk || note_cm)`.
    /// Guarantees that spending a note in epoch `E` permanently prevents double-spending in any future epoch `E' > E`.
    pub fn derive_nullifier(&self, _epoch: u64, note_cm: &NoteCommitment) -> Nullifier {
        derive_canonical_nullifier(&self.nk, note_cm)
    }

    /// Proposal-scoped zero-knowledge governance vote nullifier:
    /// `BLAKE3("penumbra2-gov-vote-nf", nk || proposal_id || delegation_note_cm)`.
    /// Prevents double-voting on `proposal_id` WITHOUT spending the underlying staked note!
    pub fn derive_gov_vote_nullifier(
        &self,
        proposal_id: u64,
        delegation_note_cm: &NoteCommitment,
    ) -> Nullifier {
        derive_gov_vote_nullifier(&self.nk, proposal_id, delegation_note_cm)
    }
}

/// Deterministic proposal-scoped governance vote nullifier.
pub fn derive_gov_vote_nullifier(
    nk: &[u8; 32],
    proposal_id: u64,
    delegation_note_cm: &NoteCommitment,
) -> Nullifier {
    let mut buf = [0u8; 72];
    buf[..32].copy_from_slice(nk);
    buf[32..40].copy_from_slice(&proposal_id.to_le_bytes());
    buf[40..72].copy_from_slice(delegation_note_cm);
    blake3_hash(b"penumbra2-gov-vote-nf", &buf)
}

/// Deterministic asset IDs for Penumbra classical stateful NFTs & staking tokens in `penumbra-2`.
pub fn position_id_from_nonce(nonce: &[u8; 32]) -> Hash32 {
    blake3_hash(b"penumbra2-dex-pos-id", nonce)
}

pub fn lpnft_opened_asset_id(position_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-lpnft-opened", position_id)
}

pub fn lpnft_closed_asset_id(position_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-lpnft-closed", position_id)
}

pub fn lpnft_withdrawn_asset_id(position_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-lpnft-withdrawn", position_id)
}

pub fn delegation_asset_id(validator_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-delegation", validator_id)
}

pub fn unbonding_asset_id(validator_id: &Hash32, start_epoch: u64) -> AssetId {
    let mut buf = [0u8; 40];
    buf[..32].copy_from_slice(validator_id);
    buf[32..40].copy_from_slice(&start_epoch.to_le_bytes());
    blake3_hash(b"penumbra2-unbonding", &buf)
}

pub fn auction_nft_asset_id(auction_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-auction-nft", auction_id)
}

/// Deterministic `AssetId` for a shielded `EscrowNFT` backing a real PQ escrow.
pub fn escrow_nft_asset_id(escrow_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-escrow-nft-v1", escrow_id)
}

/// Deterministic `AssetId` for a shielded `LoanOfferNFT` backing a real P2P lending offer.
pub fn loan_offer_nft_asset_id(offer_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-loan-offer-nft-v1", offer_id)
}

/// Deterministic `AssetId` for a shielded `MarginPosNFT` backing an isolated spot margin position.
pub fn margin_position_nft_asset_id(position_id: &Hash32) -> AssetId {
    blake3_hash(b"penumbra2-margin-pos-nft-v1", position_id)
}

/// Deterministic 32-byte hash identifying a Syndicate treasury by its token ID string.
pub fn syndicate_token_hash(token_id: &str) -> Hash32 {
    blake3_hash(b"penumbra2-syndicate-id-v1", token_id.trim().as_bytes())
}

/// Deterministic Tachyon-style epoch-scoped nullifier `BLAKE3("penumbra2-nf", nk || epoch || note_cm)`.
pub fn derive_epoch_nullifier(nk: &[u8; 32], epoch: u64, note_cm: &NoteCommitment) -> Nullifier {
    let mut buf = [0u8; 72];
    buf[..32].copy_from_slice(nk);
    buf[32..40].copy_from_slice(&epoch.to_le_bytes());
    buf[40..72].copy_from_slice(note_cm);
    blake3_hash(b"penumbra2-epoch-nf", &buf)
}

/// Canonical epoch-independent nullifier `BLAKE3("penumbra2-canonical-nf", nk || note_cm)` used
/// with `SortedEpochNonMembershipProof` to prevent cross-epoch double spends after pruning.
pub fn derive_canonical_nullifier(nk: &[u8; 32], note_cm: &NoteCommitment) -> Nullifier {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(nk);
    buf[32..64].copy_from_slice(note_cm);
    blake3_hash(b"penumbra2-canonical-nf", &buf)
}

/// A `penumbra-2` shielded note (committed in `PqStateTree`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqNote {
    pub asset_id: AssetId,
    pub amount: u64,
    pub address: PqAddress,
    pub rseed: [u8; 32],
}

impl PqNote {
    pub fn new(asset_id: AssetId, amount: u64, address: PqAddress, rseed: [u8; 32]) -> Self {
        Self {
            asset_id,
            amount,
            address,
            rseed,
        }
    }

    /// Compute the 32-byte BLAKE3 note commitment.
    pub fn commitment(&self) -> NoteCommitment {
        let mut buf = Vec::with_capacity(104);
        buf.extend_from_slice(&self.asset_id);
        buf.extend_from_slice(&self.amount.to_le_bytes());
        buf.extend_from_slice(&self.address.diversifier);
        buf.extend_from_slice(&self.address.spend_tag);
        buf.extend_from_slice(&self.rseed);
        blake3_hash(b"penumbra2-note-cm", &buf)
    }

    /// Encode this note as little-endian u32 words for the Ligerito HVZK private witness.
    pub fn to_witness_words(&self) -> Vec<u32> {
        let mut bytes = Vec::with_capacity(104);
        bytes.extend_from_slice(&self.asset_id);
        bytes.extend_from_slice(&self.amount.to_le_bytes());
        bytes.extend_from_slice(&self.address.diversifier);
        bytes.extend_from_slice(&self.address.spend_tag);
        bytes.extend_from_slice(&self.rseed);
        bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }
}

/// Public per-note WOTS+C spend authorization envelope (`16 B pk + 24 B domain + 272 B sig`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteWotsAuth {
    pub pk: [u8; 16],
    pub entity_id: [u8; 16],
    pub slot: u64,
    pub sig_bytes: Vec<u8>, // 272 B
}

impl NoteWotsAuth {
    pub fn sign(kp: &WotsKeyPair, sighash: &Hash32) -> Self {
        let sig = kp.sign(sighash);
        Self {
            pk: kp.pk.0,
            entity_id: kp.domain.entity_id,
            slot: kp.domain.slot,
            sig_bytes: sig.to_bytes().to_vec(),
        }
    }

    pub fn verify(&self, sighash: &Hash32) -> bool {
        let Ok(sig_arr): Result<[u8; ligerito_wots::SIGNATURE_BYTES], _> =
            self.sig_bytes.as_slice().try_into()
        else {
            return false;
        };
        let sig = ligerito_wots::WotsSignature::from_bytes(&sig_arr);
        ligerito_wots::verify_one(
            &WotsPublicKey(self.pk),
            &Domain::new(self.entity_id, self.slot),
            sighash,
            &sig,
        )
    }
}
