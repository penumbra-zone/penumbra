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
    ivk: [u8; 32],
    nk: [u8; 32],
    spend_tag: [u8; 16],
}

/// Full viewing key for `penumbra-2`: can detect incoming notes to ANY diversified address
/// of this wallet and compute their nullifiers, WITHOUT being able to spend!
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqFullViewingKey {
    pub ivk: [u8; 32],
    pub nk: [u8; 32],
}

/// Derive an unlinkable diversified 16-byte transmission key `pk_d = BLAKE3("penumbra2-pkd-v1", ivk || diversifier)[..16]`.
pub fn derive_diversified_pk_d(ivk: &[u8; 32], diversifier: &[u8; 16]) -> [u8; 32] {
    // v2: pk_d = Vision(ivk ‖ d), full 256-bit output, recomputed in-circuit by
    // `tx_circuit::owned_note`
    let ivk = crate::vision::digest_from_bytes(ivk);
    let d = crate::vision::from_bytes(diversifier);
    crate::vision::digest_to_bytes(crate::vision::hash_elems(crate::tx_circuit::D_PKD, &[ivk[0], ivk[1], d]))
}

impl PqFullViewingKey {
    /// Returns `true` iff `addr` was derived from this viewing key's `ivk`.
    pub fn owns_address(&self, addr: &PqAddress) -> bool {
        addr.spend_tag != [0u8; 32] && derive_diversified_pk_d(&self.ivk, &addr.diversifier) == addr.spend_tag
    }

    pub fn derive_nullifier(&self, note_cm: &NoteCommitment) -> Nullifier {
        derive_canonical_nullifier(&self.nk, note_cm)
    }
}

impl Drop for PqSpendKey {
    fn drop(&mut self) {
        fn scrub(buf: &mut [u8]) {
            for b in buf.iter_mut() {
                // SAFETY: `b` is a valid, aligned mutable reference into `buf`.
                unsafe { core::ptr::write_volatile(b, 0) };
            }
        }
        scrub(&mut self.seed);
        scrub(&mut self.spend_auth_seed);
        scrub(&mut self.ivk);
        scrub(&mut self.nk);
        scrub(&mut self.spend_tag);
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }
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
    /// Diversified transmission key `pk_d = Vision(ivk ‖ d)`, 256 bits.
    pub spend_tag: [u8; 32],
}

/// Raw address length: 16-byte diversifier + 32-byte `pk_d`.
pub const ADDRESS_BYTES: usize = 48;

impl PqAddress {
    pub fn to_bytes(&self) -> [u8; ADDRESS_BYTES] {
        let mut raw = [0u8; ADDRESS_BYTES];
        raw[..16].copy_from_slice(&self.diversifier);
        raw[16..].copy_from_slice(&self.spend_tag);
        raw
    }

    /// Parse raw bytes; rejects wrong lengths and the all-zero `pk_d` burn address.
    pub fn from_bytes(raw: &[u8]) -> Option<Self> {
        if raw.len() != ADDRESS_BYTES {
            return None;
        }
        let mut diversifier = [0u8; 16];
        let mut spend_tag = [0u8; 32];
        diversifier.copy_from_slice(&raw[..16]);
        spend_tag.copy_from_slice(&raw[16..]);
        if spend_tag == [0u8; 32] {
            return None;
        }
        Some(Self { diversifier, spend_tag })
    }

    /// Canonical BIP-350 Bech32m wire representation (`penumbra21...`, checksum-protected).
    pub fn to_bech32m_string(&self) -> String {
        bech32m_encode("penumbra2", &self.to_bytes())
    }

    /// `penumbra2_<96-hex>` wire representation.
    pub fn to_penumbra2_string(&self) -> String {
        let mut out = String::with_capacity(10 + 2 * ADDRESS_BYTES);
        out.push_str("penumbra2_");
        for b in self.to_bytes() {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    /// Parse either a checksummed Bech32m `penumbra21...` address or `penumbra2_<96-hex>`.
    pub fn from_penumbra2_string(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if let Some(raw) = bech32m_decode("penumbra2", trimmed) {
            return Self::from_bytes(&raw);
        }
        let hex_part = trimmed.strip_prefix("penumbra2_")?;
        if hex_part.len() != 2 * ADDRESS_BYTES {
            return None;
        }
        let mut raw = [0u8; ADDRESS_BYTES];
        for i in 0..ADDRESS_BYTES {
            raw[i] = u8::from_str_radix(hex_part.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        Self::from_bytes(&raw)
    }
}

// ── Minimal, zero-dependency BIP-350 Bech32m encoder/decoder for `penumbra21...` addresses ──

const BECH32_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const BECH32M_CONST: u32 = 0x2bc830a3;

fn bech32_polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    let mut chk: u32 = 1;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x1ffffff) << 5) ^ (v as u32);
        for (i, &g) in GEN.iter().enumerate() {
            if (top >> i) & 1 != 0 {
                chk ^= g;
            }
        }
    }
    chk
}

fn bech32_hrp_expand(hrp: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(hrp.len() * 2 + 1);
    for b in hrp.bytes() {
        out.push(b >> 5);
    }
    out.push(0);
    for b in hrp.bytes() {
        out.push(b & 31);
    }
    out
}

fn convert_bits(data: &[u8], from: u32, to: u32, pad: bool) -> Option<Vec<u8>> {
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let maxv: u32 = (1 << to) - 1;
    let mut out = Vec::with_capacity((data.len() * from as usize).div_ceil(to as usize));
    for &v in data {
        if (v as u32) >> from != 0 {
            return None;
        }
        acc = (acc << from) | (v as u32);
        bits += from;
        while bits >= to {
            bits -= to;
            out.push(((acc >> bits) & maxv) as u8);
        }
    }
    if pad {
        if bits > 0 {
            out.push(((acc << (to - bits)) & maxv) as u8);
        }
    } else if bits >= from || ((acc << (to - bits)) & maxv) != 0 {
        return None;
    }
    Some(out)
}

fn bech32m_encode(hrp: &str, payload: &[u8]) -> String {
    let data5 = convert_bits(payload, 8, 5, true).unwrap_or_default();
    let mut chk_in = bech32_hrp_expand(hrp);
    chk_in.extend_from_slice(&data5);
    chk_in.extend_from_slice(&[0u8; 6]);
    let polymod = bech32_polymod(&chk_in) ^ BECH32M_CONST;
    let mut out = String::with_capacity(hrp.len() + 1 + data5.len() + 6);
    out.push_str(hrp);
    out.push('1');
    for d in data5 {
        out.push(BECH32_CHARSET[d as usize] as char);
    }
    for i in 0..6 {
        let c = ((polymod >> (5 * (5 - i))) & 31) as usize;
        out.push(BECH32_CHARSET[c] as char);
    }
    out
}

fn bech32m_decode(expected_hrp: &str, s: &str) -> Option<Vec<u8>> {
    let lower = s.to_ascii_lowercase();
    let pos = lower.rfind('1')?;
    let hrp = &lower[..pos];
    if hrp != expected_hrp || lower.len() < pos + 7 {
        return None;
    }
    let data_part = &lower[pos + 1..];
    let mut vals = Vec::with_capacity(data_part.len());
    for b in data_part.bytes() {
        let idx = BECH32_CHARSET.iter().position(|&c| c == b)?;
        vals.push(idx as u8);
    }
    let mut chk_in = bech32_hrp_expand(hrp);
    chk_in.extend_from_slice(&vals);
    if bech32_polymod(&chk_in) != BECH32M_CONST {
        return None;
    }
    convert_bits(&vals[..vals.len() - 6], 5, 8, false)
}

impl PqSpendKey {
    /// Derive `spend_auth_seed`, incoming viewing key `ivk`, nullifier key `nk`, and `spend_tag`.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let spend_auth_seed = blake3_hash(b"penumbra2-wots-spend-seed", &seed);
        // v2 keys (Vision-4): ask, nk from the seed; ivk = H(H(ask) ‖ nk), as proven in-circuit
        let secrets = crate::tx_circuit::SpendSecrets::from_seed(&seed);
        let ivk = crate::vision::digest_to_bytes(secrets.ivk());
        let nk = crate::vision::digest_to_bytes(secrets.nk);
        let tag_full = blake3_hash(b"penumbra2-spend-tag", &spend_auth_seed);
        let mut spend_tag = [0u8; 16];
        spend_tag.copy_from_slice(&tag_full[..16]);
        Self {
            seed,
            spend_auth_seed,
            ivk,
            nk,
            spend_tag,
        }
    }

    /// Derive the unlinkable diversified `PqAddress` at `index`:
    /// `pk_d = BLAKE3("penumbra2-pkd-v1", ivk || diversifier)[0..16]`.
    pub fn address(&self, index: u32) -> PqAddress {
        let mut buf = [0u8; 36];
        buf[..32].copy_from_slice(&self.seed);
        buf[32..36].copy_from_slice(&index.to_le_bytes());
        let d = blake3_hash(b"penumbra2-diversifier", &buf);
        let mut diversifier = [0u8; 16];
        diversifier.copy_from_slice(&d[..16]);
        let pk_d = derive_diversified_pk_d(&self.ivk, &diversifier);
        PqAddress {
            diversifier,
            spend_tag: pk_d,
        }
    }

    /// Export read-only `PqFullViewingKey` (for background note scanning without spend authority).
    pub fn full_viewing_key(&self) -> PqFullViewingKey {
        PqFullViewingKey {
            ivk: self.ivk,
            nk: self.nk,
        }
    }

    pub fn ivk(&self) -> &[u8; 32] {
        &self.ivk
    }

    /// The v2 circuit secrets (`ask`, `nk`).
    pub fn v2_secrets(&self) -> crate::tx_circuit::SpendSecrets {
        crate::tx_circuit::SpendSecrets::from_seed(&self.seed)
    }

    pub fn nk(&self) -> &[u8; 32] {
        &self.nk
    }

    pub fn spend_tag(&self) -> [u8; 16] {
        self.spend_tag
    }

    /// Returns `true` iff `addr` belongs to this spend key (diversified `pk_d` OR legacy static tag).
    pub fn owns_address(&self, addr: &PqAddress) -> bool {
        if addr.spend_tag == [0u8; 32] {
            return false;
        }
        derive_diversified_pk_d(&self.ivk, &addr.diversifier) == addr.spend_tag
    }

    /// Expected `spend_tag` (`pk_d`) for a given `diversifier` under this spend key.
    pub fn expected_address_tag(&self, addr: &PqAddress) -> [u8; 32] {
        derive_diversified_pk_d(&self.ivk, &addr.diversifier)
    }

    /// Derive a strictly single-use WOTS+C keypair bound to `(note_cm, auth_nonce, epoch)`.
    ///
    /// Mixing a fresh CSPRNG `auth_nonce` per signing attempt eliminates same-epoch WOTS+C
    /// key reuse even if a user retries a rejected transaction with a different `effect_hash`!
    pub fn derive_note_wots_with_nonce(
        &self,
        note_cm: &NoteCommitment,
        epoch: u64,
        auth_nonce: &[u8; 16],
    ) -> WotsKeyPair {
        let mut buf = [0u8; 48];
        buf[..32].copy_from_slice(note_cm);
        buf[32..48].copy_from_slice(auth_nonce);
        let h = blake3_hash(b"penumbra2-wots-entity-v2", &buf);
        let mut entity_id = [0u8; 16];
        entity_id.copy_from_slice(&h[..16]);
        WotsKeyPair::derive(&self.spend_auth_seed, Domain::new(entity_id, epoch))
    }

    /// Legacy deterministic per-note WOTS+C helper (delegates with zero nonce).
    pub fn derive_note_wots(&self, note_cm: &NoteCommitment, epoch: u64) -> WotsKeyPair {
        self.derive_note_wots_with_nonce(note_cm, epoch, &[0u8; 16])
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
    crate::vision::digest_to_bytes(crate::tx_circuit::vote_nullifier(
        &crate::vision::digest_from_bytes(nk),
        proposal_id,
        &crate::vision::digest_from_bytes(delegation_note_cm),
    ))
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

/// Deterministic `AssetId` for a shielded `PinReceipt` NFT backing a refundable ZODA DA pin.
/// Binds both `blob_hash` and `bucket_tag` so a `Small4Kb` receipt can never claim a `Large1Mb` refund.
pub fn da_pin_receipt_asset_id(blob_hash: &Hash32, bucket_tag: u8) -> AssetId {
    let mut buf = [0u8; 33];
    buf[..32].copy_from_slice(blob_hash);
    buf[32] = bucket_tag;
    blake3_hash(b"penumbra2-da-pin-receipt-v1", &buf)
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
    crate::vision::digest_to_bytes(crate::tx_circuit::nullifier(
        &crate::vision::digest_from_bytes(nk),
        &crate::vision::digest_from_bytes(note_cm),
    ))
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

    /// The note as the circuit sees it.
    pub fn to_v2(&self) -> crate::tx_circuit::NoteV2 {
        crate::tx_circuit::NoteV2 {
            asset: crate::vision::digest_from_bytes(&self.asset_id),
            amount: self.amount,
            d: crate::vision::from_bytes(&self.address.diversifier),
            pk_d: crate::vision::digest_from_bytes(&self.address.spend_tag),
            rseed: crate::vision::digest_from_bytes(&self.rseed),
        }
    }

    /// 32-byte Vision-4 note commitment (v2), recomputed in-circuit.
    pub fn commitment(&self) -> NoteCommitment {
        crate::vision::digest_to_bytes(self.to_v2().commitment())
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

#[cfg(test)]
mod address_v2_tests {
    use super::*;

    #[test]
    fn address_is_48_bytes_and_roundtrips() {
        let sk = PqSpendKey::from_seed([3u8; 32]);
        let a = sk.address(7);
        assert_ne!(a.spend_tag[16..], [0u8; 16], "pk_d must use the full 256-bit hash output");
        assert_eq!(a.to_bytes().len(), ADDRESS_BYTES);
        let hex = a.to_penumbra2_string();
        assert_eq!(hex.len(), "penumbra2_".len() + 96);
        assert_eq!(PqAddress::from_penumbra2_string(&hex), Some(a));
        assert_eq!(PqAddress::from_penumbra2_string(&a.to_bech32m_string()), Some(a));
        assert!(sk.owns_address(&a));
        // old 32-byte addresses and the all-zero burn key are refused
        assert_eq!(PqAddress::from_penumbra2_string(&format!("penumbra2_{}", "ab".repeat(32))), None);
        assert_eq!(PqAddress::from_bytes(&[[1u8; 16].as_slice(), &[0u8; 32]].concat()), None);
    }
}
