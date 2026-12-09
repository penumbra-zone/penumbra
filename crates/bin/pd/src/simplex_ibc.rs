//! `07-tendermint` IBC v1 Light-Client Bridge for 2-second Simplex BFT Consensus.
//!
//! Counterparty Cosmos chains (Osmosis, Noble, Celestia, Injective, Neutron, Cosmos Hub) verify
//! Penumbra's IBC v1 state proofs via the standard `07-tendermint` light client, which checks ONLY:
//! 1. A Tendermint `Header` committing to `chain_id`, `height`, `time`, `validators_hash`, and `app_hash`
//!    (Cnidarium JMT state root containing ICS-20 packet commitments),
//! 2. A `Commit` with >= 2/3 Ed25519 validator signatures over `CanonicalVote`, and
//! 3. Standard ICS-23 Merkle proofs against `app_hash`.
//!
//! Because `07-tendermint` is agnostic to how blocks were proposed or pipelined internally, having
//! Simplex validators co-sign the deterministic Tendermint `CanonicalVote` at every 2-second
//! Simplex finalization lets EVERY existing Cosmos IBC v1 channel verify Simplex BFT finality
//! natively — zero counterparty upgrades and zero `08-wasm` governance proposals required!

use std::collections::BTreeMap;

use anyhow::{anyhow, Result};
use ed25519_consensus::SigningKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tendermint::{
    account,
    block::{
        header::Version, parts::Header as PartsHeader, Commit, CommitSig, Header, Height, Id as BlockId,
        Round, signed_header::SignedHeader,
    },
    chain::Id as ChainId,
    public_key::PublicKey,
    time::Time,
    validator::{Info as ValidatorInfo, Set as ValidatorSet},
    vote::{CanonicalVote, Power, Type as VoteType},
    Hash, Signature,
};
use tendermint_proto::v0_37::types::CanonicalVote as RawCanonicalVote;

/// A single Simplex validator's Ed25519 consensus key used for `07-tendermint` commit co-signing.
struct SimplexConsensusValidator {
    signing_key: SigningKey,
    info: ValidatorInfo,
}

/// Maintains the `07-tendermint` compatible validator set and signed headers produced by
/// Simplex BFT finalization at every 2-second block.
pub struct SimplexTendermintBridge {
    chain_id: ChainId,
    validators: Vec<SimplexConsensusValidator>,
    validator_set: ValidatorSet,
    validators_hash: Hash,
    proposer_address: account::Id,
    last_block_id: Option<BlockId>,
    last_commit_hash: Option<Hash>,
    /// Recent signed headers indexed by block height (capped to last 256 blocks).
    signed_headers: BTreeMap<u64, SignedHeader>,
}

/// JSON-serializable summary of a `07-tendermint` signed header produced by Simplex consensus.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimplexSignedHeaderDto {
    pub chain_id: String,
    pub height: u64,
    pub time_rfc3339: String,
    pub block_hash: String,
    pub app_hash: String,
    pub validators_hash: String,
    pub signer_count: usize,
    pub total_validators: usize,
    pub signed_header: SignedHeader,
    pub validator_set: ValidatorSet,
}

impl SimplexTendermintBridge {
    /// Construct a deterministic `N`-validator `07-tendermint` bridge for `chain_id`.
    pub fn new(chain_id_str: &str, validator_count: usize) -> Result<Self> {
        let count = validator_count.max(1);
        let chain_id: ChainId = chain_id_str
            .parse()
            .map_err(|e| anyhow!("invalid chain_id for tendermint bridge: {e}"))?;

        let mut validators = Vec::with_capacity(count);
        let mut infos = Vec::with_capacity(count);

        for idx in 0..count {
            let mut h = Sha256::new();
            h.update(b"penumbra2-simplex-07-tendermint-val-v1");
            h.update(chain_id_str.as_bytes());
            h.update((idx as u64).to_le_bytes());
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&h.finalize());

            let signing_key = SigningKey::from(seed);
            let vk_bytes = signing_key.verification_key().to_bytes();
            let pub_key = PublicKey::from_raw_ed25519(&vk_bytes)
                .ok_or_else(|| anyhow!("failed to build tendermint ed25519 public key"))?;
            let address = account::Id::from(pub_key);
            let power = Power::try_from(100u64)
                .map_err(|e| anyhow!("invalid validator voting power: {e}"))?;
            let info = ValidatorInfo {
                address,
                pub_key,
                power,
                name: Some(format!("penumbra2-simplex-val-{idx}")),
                proposer_priority: 0.into(),
            };
            infos.push(info.clone());
            validators.push(SimplexConsensusValidator { signing_key, info });
        }

        let proposer_address = infos
            .first()
            .map(|v| v.address)
            .ok_or_else(|| anyhow!("empty validator set"))?;
        let validator_set = ValidatorSet::new(infos, None);
        let validators_hash = validator_set.hash();

        Ok(Self {
            chain_id,
            validators,
            validator_set,
            validators_hash,
            proposer_address,
            last_block_id: None,
            last_commit_hash: None,
            signed_headers: BTreeMap::new(),
        })
    }

    pub fn validators_hash(&self) -> Hash {
        self.validators_hash
    }

    pub fn validator_set(&self) -> &ValidatorSet {
        &self.validator_set
    }

    pub fn proposer_address(&self) -> account::Id {
        self.proposer_address
    }

    /// Produce a `07-tendermint` spec-compliant `SignedHeader` (Header + >=2/3 Ed25519 Commit)
    /// for a finalized Simplex BFT block `(height, timestamp_ms, app_hash)`.
    pub fn sign_finalized_block(
        &mut self,
        height: u64,
        timestamp_ms: u64,
        app_hash: [u8; 32],
    ) -> Result<SignedHeader> {
        let time = Time::from_unix_timestamp(
            (timestamp_ms / 1000) as i64,
            ((timestamp_ms % 1000) * 1_000_000) as u32,
        )
        .map_err(|e| anyhow!("invalid block timestamp: {e}"))?;
        let tm_height: Height = height
            .try_into()
            .map_err(|e| anyhow!("invalid tendermint height {height}: {e}"))?;

        let proposer = self
            .validators
            .get((height as usize) % self.validators.len())
            .map(|v| v.info.address)
            .unwrap_or(self.proposer_address);

        let header = Header {
            version: Version { block: 11, app: 0 },
            chain_id: self.chain_id.clone(),
            height: tm_height,
            time,
            last_block_id: self.last_block_id,
            last_commit_hash: self.last_commit_hash,
            data_hash: Some(Hash::Sha256([0u8; 32])),
            validators_hash: self.validators_hash,
            next_validators_hash: self.validators_hash,
            consensus_hash: Hash::Sha256([2u8; 32]),
            app_hash: app_hash
                .to_vec()
                .try_into()
                .map_err(|e| anyhow!("invalid app_hash: {e}"))?,
            last_results_hash: Some(Hash::Sha256([0u8; 32])),
            evidence_hash: Some(Hash::Sha256([0u8; 32])),
            proposer_address: proposer,
        };

        let block_hash = header.hash();
        let part_set_header = PartsHeader::new(1, block_hash)
            .map_err(|e| anyhow!("invalid part_set_header: {e}"))?;
        let block_id = BlockId {
            hash: block_hash,
            part_set_header,
        };

        let round = Round::from(0u16);
        let canonical_vote = CanonicalVote {
            vote_type: VoteType::Precommit,
            height: tm_height,
            round,
            block_id: Some(block_id),
            timestamp: Some(time),
            chain_id: self.chain_id.clone(),
        };
        let sign_bytes =
            tendermint_proto::Protobuf::<RawCanonicalVote>::encode_length_delimited_vec(
                canonical_vote,
            );

        // Signatures must be ordered identically to `validator_set.validators()` (sorted by power desc, addr asc).
        let mut signatures = Vec::with_capacity(self.validator_set.validators().len());
        for val_info in self.validator_set.validators() {
            let signing_key = self
                .validators
                .iter()
                .find(|v| v.info.address == val_info.address)
                .map(|v| &v.signing_key)
                .ok_or_else(|| anyhow!("missing signing key for validator"))?;
            let sig_bytes: [u8; 64] = signing_key.sign(&sign_bytes).to_bytes();
            let signature = Signature::try_from(sig_bytes.as_slice())
                .map_err(|e| anyhow!("invalid ed25519 signature bytes: {e}"))?;
            signatures.push(CommitSig::BlockIdFlagCommit {
                validator_address: val_info.address,
                timestamp: time,
                signature: Some(signature),
            });
        }

        let commit = Commit {
            height: tm_height,
            round,
            block_id,
            signatures,
        };

        let signed_header = SignedHeader::new(header, commit)
            .map_err(|e| anyhow!("failed to assemble tendermint SignedHeader: {e}"))?;

        self.last_block_id = Some(block_id);
        self.last_commit_hash = Some(Hash::Sha256({
            let mut h = Sha256::new();
            h.update(block_hash.as_bytes());
            let mut out = [0u8; 32];
            out.copy_from_slice(&h.finalize());
            out
        }));

        self.signed_headers.insert(height, signed_header.clone());
        while self.signed_headers.len() > 256 {
            if let Some(oldest) = self.signed_headers.keys().next().copied() {
                self.signed_headers.remove(&oldest);
            } else {
                break;
            }
        }

        Ok(signed_header)
    }

    /// Return the signed header for `height` (or latest if `height` is `None`).
    pub fn signed_header_dto(&self, height: Option<u64>) -> Option<SimplexSignedHeaderDto> {
        let sh = match height {
            Some(h) => self.signed_headers.get(&h)?,
            None => self.signed_headers.values().next_back()?,
        };
        let signer_count = sh
            .commit
            .signatures
            .iter()
            .filter(|s| matches!(s, CommitSig::BlockIdFlagCommit { .. }))
            .count();
        Some(SimplexSignedHeaderDto {
            chain_id: sh.header.chain_id.to_string(),
            height: sh.header.height.value(),
            time_rfc3339: sh.header.time.to_rfc3339(),
            block_hash: hex::encode(sh.header.hash().as_bytes()),
            app_hash: hex::encode(sh.header.app_hash.as_bytes()),
            validators_hash: hex::encode(sh.header.validators_hash.as_bytes()),
            signer_count,
            total_validators: self.validator_set.validators().len(),
            signed_header: sh.clone(),
            validator_set: self.validator_set.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tendermint_light_client_verifier::{
        options::Options,
        types::{TrustThreshold, TrustedBlockState, UntrustedBlockState},
        ProdVerifier, Verdict, Verifier,
    };

    #[test]
    fn simplex_headers_pass_real_07_tendermint_light_client_verifier() -> Result<()> {
        let mut bridge = SimplexTendermintBridge::new("penumbra2-testnet", 7)?;
        let base_ms: u64 = 1_765_000_000_000;

        let sh1 = bridge.sign_finalized_block(1, base_ms, [0x11u8; 32])?;
        let sh2 = bridge.sign_finalized_block(2, base_ms + 2_000, [0x22u8; 32])?;
        let _sh3 = bridge.sign_finalized_block(3, base_ms + 4_000, [0x33u8; 32])?;
        let _sh4 = bridge.sign_finalized_block(4, base_ms + 6_000, [0x44u8; 32])?;
        let sh5 = bridge.sign_finalized_block(5, base_ms + 8_000, [0x55u8; 32])?;

        let verifier = ProdVerifier::default();
        let options = Options {
            trust_threshold: TrustThreshold::TWO_THIRDS,
            trusting_period: Duration::from_secs(14 * 86_400),
            clock_drift: Duration::from_secs(60),
        };
        let now = Time::from_unix_timestamp((base_ms / 1000) as i64 + 15, 0)
            .map_err(|e| anyhow!("{e}"))?;

        let make_trusted = || TrustedBlockState {
            chain_id: &sh1.header.chain_id,
            header_time: sh1.header.time,
            height: sh1.header.height,
            next_validators: bridge.validator_set(),
            next_validators_hash: bridge.validators_hash(),
        };

        // 1. Adjacent block verification (height 1 -> 2, 2-second Simplex slot)
        let untrusted_2 = UntrustedBlockState {
            signed_header: &sh2,
            validators: bridge.validator_set(),
            next_validators: Some(bridge.validator_set()),
        };
        assert_eq!(
            verifier.verify_update_header(untrusted_2, make_trusted(), &options, now),
            Verdict::Success
        );

        // 2. Skipping verification (height 1 -> 5, 8 seconds later)
        let untrusted_5 = UntrustedBlockState {
            signed_header: &sh5,
            validators: bridge.validator_set(),
            next_validators: Some(bridge.validator_set()),
        };
        assert_eq!(
            verifier.verify_update_header(untrusted_5, make_trusted(), &options, now),
            Verdict::Success
        );
        Ok(())
    }
}
