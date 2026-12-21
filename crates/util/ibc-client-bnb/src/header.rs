//! BSC header decoding, hashing, extraData parsing, vote attestation, seal.
//!
//! Field order: bsc core/types/block.go:98-138 (15 base fields, then rlp:"optional"
//! baseFee, withdrawalsRoot, blobGasUsed, excessBlobGas, parentBeaconRoot, requestsHash,
//! balHash, slotNumber). Hash = keccak256(RLP) (block.go:157-159).
//!
//! extraData (parlia.go:380-385):
//!   epoch block (number % epochLength == 0), Bohr+:
//!     vanity[32] | n[1] | n x (address[20] | BLS pubkey[48]) | turnLength[1] | RLP(VoteAttestation)? | seal[65]
//!   other blocks:
//!     vanity[32] | RLP(VoteAttestation)? | seal[65]
//! VoteAttestation (core/types/vote.go:13-52): [VoteAddressSet u64, AggSignature [96],
//!   Data [SourceNumber u64, SourceHash [32], TargetNumber u64, TargetHash [32]], Extra bytes <= 256].

use crate::error::Error;
use crate::fork::Rules;
use crate::rlp::{self, encode_bytes, encode_list, encode_u64, Raw};
use crate::{keccak256, Address, Hash};

pub const EXTRA_VANITY: usize = 32; // parlia.go:66
pub const EXTRA_SEAL: usize = 65; // parlia.go:67
pub const VALIDATOR_BYTES: usize = 20 + 48; // parlia.go:72
pub const MAX_ATTESTATION_EXTRA: usize = 256; // vote.go:17
/// keccak256(rlp([])) — Parlia requires it (parlia.go:648-650).
pub const EMPTY_UNCLE_HASH: Hash = [
    0x1d, 0xcc, 0x4d, 0xe8, 0xde, 0xc7, 0x5d, 0x7a, 0xab, 0x85, 0xb5, 0x67, 0xb6, 0xcc, 0xd4, 0x1a, 0xd3, 0x12, 0x45,
    0x1b, 0x94, 0x8a, 0x74, 0x13, 0xf0, 0xa1, 0x42, 0xfd, 0x40, 0xd4, 0x93, 0x47,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoteData {
    pub source_number: u64,
    pub source_hash: Hash,
    pub target_number: u64,
    pub target_hash: Hash,
}

impl VoteData {
    /// rlpHash(VoteData) (vote.go:33-34) — the BLS message.
    pub fn hash(&self) -> Hash {
        keccak256(&encode_list(&[
            encode_u64(self.source_number),
            encode_bytes(&self.source_hash),
            encode_u64(self.target_number),
            encode_bytes(&self.target_hash),
        ]))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoteAttestation {
    pub vote_address_set: u64,
    pub agg_signature: [u8; 96],
    pub data: VoteData,
    pub extra: Vec<u8>,
}

impl VoteAttestation {
    pub fn decode(b: &[u8]) -> Result<Self, Error> {
        let e = rlp::decode_list(b)?;
        if e.len() != 4 {
            return Err(Error::Attestation("attestation must have 4 fields"));
        }
        let d = e[2].list()?;
        if d.len() != 4 {
            return Err(Error::Attestation("vote data must have 4 fields"));
        }
        let extra = e[3].bytes()?.to_vec();
        if extra.len() > MAX_ATTESTATION_EXTRA {
            return Err(Error::Attestation("attestation extra too long"));
        }
        let data = VoteData {
            source_number: d[0].u64()?,
            source_hash: d[1].fixed()?,
            target_number: d[2].u64()?,
            target_hash: d[3].fixed()?,
        };
        if data.source_number >= data.target_number {
            return Err(Error::Attestation("source not lower than target"));
        }
        Ok(Self { vote_address_set: e[0].u64()?, agg_signature: e[1].fixed()?, data, extra })
    }

    pub fn encode(&self) -> Vec<u8> {
        encode_list(&[
            encode_u64(self.vote_address_set),
            encode_bytes(&self.agg_signature),
            encode_list(&[
                encode_u64(self.data.source_number),
                encode_bytes(&self.data.source_hash),
                encode_u64(self.data.target_number),
                encode_bytes(&self.data.target_hash),
            ]),
            encode_bytes(&self.extra),
        ])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BscHeader {
    pub raw: Vec<u8>,
    pub hash: Hash,
    pub parent_hash: Hash,
    pub uncle_hash: Hash,
    pub coinbase: Address,
    pub state_root: Hash,
    pub difficulty: u64,
    pub number: u64,
    pub time: u64,
    pub extra: Vec<u8>,
    pub mix_digest: Hash,
    pub parent_beacon_root: Option<Hash>,
    pub requests_hash: Option<Hash>,
    /// number of RLP items in the header list
    pub items: usize,
    /// byte ranges (into `raw`) of each item's full encoding, for the seal hash
    ranges: Vec<(usize, usize)>,
}

fn opt_hash(e: &[Raw<'_>], i: usize) -> Result<Option<Hash>, Error> {
    e.get(i).map(|r| r.fixed::<32>()).transpose()
}

impl BscHeader {
    /// Strict decode of a raw RLP header. Checks field sizes and canonical integers; does
    /// *not* apply fork rules (see `check_format`).
    pub fn decode(raw: &[u8]) -> Result<Self, Error> {
        let e = rlp::decode_list(raw)?;
        if e.len() < 15 || e.len() > 23 {
            return Err(Error::Header("header item count out of range"));
        }
        let _: [u8; 32] = e[4].fixed()?; // transactionsRoot
        let _: [u8; 32] = e[5].fixed()?; // receiptsRoot
        let _: [u8; 256] = e[6].fixed()?; // logsBloom
        let _ = e[9].u64()?; // gasLimit
        let _ = e[10].u64()?; // gasUsed
        let _: [u8; 8] = e[14].fixed()?; // nonce
        if let Some(r) = e.get(15) {
            r.uint_bytes(32)?; // baseFee (uint256)
        }
        opt_hash(&e, 16)?; // withdrawalsRoot
        if let Some(r) = e.get(17) {
            r.u64()?; // blobGasUsed
        }
        if let Some(r) = e.get(18) {
            r.u64()?; // excessBlobGas
        }
        opt_hash(&e, 21)?; // balHash
        if let Some(r) = e.get(22) {
            r.u64()?; // slotNumber
        }
        let base = raw.as_ptr() as usize;
        let ranges = e.iter().map(|r| (r.raw.as_ptr() as usize - base, r.raw.len())).collect();
        let difficulty = e[7].u64()?;
        Ok(Self {
            hash: keccak256(raw),
            parent_hash: e[0].fixed()?,
            uncle_hash: e[1].fixed()?,
            coinbase: e[2].fixed()?,
            state_root: e[3].fixed()?,
            difficulty,
            number: e[8].u64()?,
            time: e[11].u64()?,
            extra: e[12].bytes()?.to_vec(),
            mix_digest: e[13].fixed()?,
            parent_beacon_root: opt_hash(&e, 19)?,
            requests_hash: opt_hash(&e, 20)?,
            items: e.len(),
            ranges,
            raw: raw.to_vec(),
        })
    }

    fn item_raw(&self, i: usize) -> &[u8] {
        let (o, l) = self.ranges[i];
        &self.raw[o..o + l]
    }

    /// BEP-520 millisecond time: Time*1000 + uint256(MixDigest) (block.go:167-173). Requires the
    /// Lorentz+ invariant MilliTimestamp()/1000 == Time (parlia.go:635-644), checked strictly on
    /// all 32 bytes.
    pub fn timestamp_ms(&self) -> Result<u64, Error> {
        if self.mix_digest[..24].iter().any(|&b| b != 0) {
            return Err(Error::Header("mixDigest is not a millisecond value"));
        }
        let ms = u64::from_be_bytes(self.mix_digest[24..].try_into().unwrap());
        if ms >= 1000 {
            return Err(Error::Header("mixDigest milliseconds >= 1000"));
        }
        self.time.checked_mul(1000).and_then(|t| t.checked_add(ms)).ok_or(Error::Header("time overflow"))
    }

    /// Structural checks Parlia applies before the seal (parlia.go:600-690), for the era in force.
    pub fn check_format(&self, rules: &Rules) -> Result<(), Error> {
        if self.items != rules.header_items {
            return Err(Error::HeaderFormat { number: self.number, items: self.items, expected: rules.header_items });
        }
        if self.extra.len() < EXTRA_VANITY + EXTRA_SEAL {
            return Err(Error::ExtraData("extraData shorter than vanity + seal"));
        }
        if self.uncle_hash != EMPTY_UNCLE_HASH {
            return Err(Error::Header("uncle hash not empty"));
        }
        if self.difficulty != 1 && self.difficulty != 2 {
            return Err(Error::Header("difficulty not 1 or 2"));
        }
        // Bohr+: parentBeaconRoot must be the zero hash (parlia.go:658-666)
        if self.parent_beacon_root != Some([0u8; 32]) {
            return Err(Error::Header("parentBeaconRoot must be zero"));
        }
        if self.requests_hash.is_none() {
            return Err(Error::Header("requestsHash missing after Prague"));
        }
        self.timestamp_ms()?;
        // the extraData must parse for this header's epoch-ness
        self.validator_section(rules.epoch_length)?;
        self.attestation(rules.epoch_length)?;
        Ok(())
    }

    pub fn is_epoch(&self, epoch_length: u64) -> bool {
        // same as u64::is_multiple_of (Rust 1.87), spelled out for pd's toolchain (1.83)
        if epoch_length == 0 { self.number == 0 } else { self.number % epoch_length == 0 }
    }

    /// For an epoch block: the validator section `n | n x (addr|bls) | turnLength`
    /// (the preimage of the validator set hash, see `validator_set`). `None` otherwise.
    pub fn validator_section(&self, epoch_length: u64) -> Result<Option<&[u8]>, Error> {
        if !self.is_epoch(epoch_length) {
            return Ok(None);
        }
        let x = &self.extra;
        let n = *x.get(EXTRA_VANITY).ok_or(Error::ExtraData("epoch extraData too short"))? as usize;
        if n == 0 {
            return Err(Error::ExtraData("epoch block with zero validators"));
        }
        let end = EXTRA_VANITY + 1 + n * VALIDATOR_BYTES + 1; // incl. turnLength (Bohr+)
        if x.len() < end + EXTRA_SEAL {
            return Err(Error::ExtraData("epoch extraData too short for validator list"));
        }
        Ok(Some(&x[EXTRA_VANITY..end]))
    }

    /// The vote attestation, if present (parlia.go:415-445). Stricter than Go: trailing bytes
    /// after the attestation RLP are rejected (Go's rlp.Decode on a reader ignores them; honest
    /// producers never emit any).
    pub fn attestation(&self, epoch_length: u64) -> Result<Option<VoteAttestation>, Error> {
        if self.extra.len() < EXTRA_VANITY + EXTRA_SEAL {
            return Err(Error::ExtraData("extraData shorter than vanity + seal"));
        }
        let start = match self.validator_section(epoch_length)? {
            Some(s) => EXTRA_VANITY + s.len(),
            None => EXTRA_VANITY,
        };
        let end = self.extra.len() - EXTRA_SEAL;
        if end <= start {
            return Ok(None);
        }
        VoteAttestation::decode(&self.extra[start..end]).map(Some)
    }

    /// SealHash (core/types/block.go:682-718): keccak(rlp([chainId, parentHash .. time,
    /// extra[:len-65], mixDigest, nonce, (if parentBeaconRoot) baseFee, withdrawalsHash,
    /// blobGasUsed, excessBlobGas, parentBeaconRoot, (if requestsHash) requestsHash])).
    /// balHash/slotNumber are NOT included (hence `check_format` rejects them pre-Amsterdam).
    pub fn seal_hash(&self, chain_id: u64) -> Result<Hash, Error> {
        if self.extra.len() < EXTRA_SEAL {
            return Err(Error::Seal("extraData shorter than seal"));
        }
        let cid = encode_u64(chain_id);
        let ext = encode_bytes(&self.extra[..self.extra.len() - EXTRA_SEAL]);
        let mut parts: Vec<&[u8]> = vec![&cid];
        for i in 0..12 {
            parts.push(self.item_raw(i));
        }
        parts.push(&ext);
        parts.push(self.item_raw(13));
        parts.push(self.item_raw(14));
        if self.parent_beacon_root.is_some() {
            for i in 15..20 {
                parts.push(self.item_raw(i));
            }
            if self.requests_hash.is_some() {
                parts.push(self.item_raw(20));
            }
        }
        Ok(keccak256(&rlp::encode_list_raw(&parts)))
    }

    /// ecrecover of the 65-byte seal (parlia.go:205-227); returns the signer address.
    pub fn recover_signer(&self, chain_id: u64) -> Result<Address, Error> {
        use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
        let h = self.seal_hash(chain_id)?;
        let seal = &self.extra[self.extra.len() - EXTRA_SEAL..];
        let sig = Signature::from_slice(&seal[..64]).map_err(|_| Error::Seal("bad signature encoding"))?;
        if seal[64] > 1 {
            return Err(Error::Seal("bad recovery id"));
        }
        let rid = RecoveryId::from_byte(seal[64]).ok_or(Error::Seal("bad recovery id"))?;
        let vk = VerifyingKey::recover_from_prehash(&h, &sig, rid).map_err(|_| Error::Seal("recovery failed"))?;
        let pt = vk.to_encoded_point(false);
        let k = keccak256(&pt.as_bytes()[1..]);
        Ok(k[12..].try_into().unwrap())
    }
}
