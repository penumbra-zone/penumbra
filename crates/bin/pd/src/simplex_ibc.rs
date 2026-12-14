//! `07-tendermint` IBC v1 Light-Client & CometBFT JSON-RPC Bridge for 2-second Simplex BFT Consensus.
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
//!
//! This module also implements the exact CometBFT JSON-RPC 2.0 responses (`status`, `abci_info`,
//! `commit`, `validators`, `block_results`, `genesis`, `health`) so `~/rotko/hermes` connects
//! directly to `pd simplex-start` via standard `tendermint-rpc`!

use std::collections::BTreeMap;

use anyhow::{anyhow, Result};
use ed25519_consensus::SigningKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tendermint::{
    abci,
    account,
    block::{
        header::Version, parts::Header as PartsHeader, signed_header::SignedHeader, Commit,
        CommitSig, Header, Height, Id as BlockId, Round,
    },
    chain::Id as ChainId,
    node,
    public_key::PublicKey,
    time::Time,
    validator::{Info as ValidatorInfo, Set as ValidatorSet},
    vote::{CanonicalVote, Power, Type as VoteType},
    AppHash, Hash, Signature,
};
use tendermint_proto::v0_37::types::CanonicalVote as RawCanonicalVote;
use tendermint_rpc::endpoint;

/// A single Simplex validator's Ed25519 consensus key used for `07-tendermint` commit co-signing.
struct SimplexConsensusValidator {
    signing_key: SigningKey,
    info: ValidatorInfo,
}

/// Maximum recent blocks retained in the in-memory CometBFT JSON-RPC ring buffer (~2.3 hours at 2s slots).
const MAX_RETAINED_HEADERS: usize = 4096;

/// Maintains the `07-tendermint` compatible validator set, signed headers, and ABCI block events
/// produced by Simplex BFT finalization at every 2-second block.
pub struct SimplexTendermintBridge {
    chain_id: ChainId,
    genesis_time: Time,
    validators: Vec<SimplexConsensusValidator>,
    validator_set: ValidatorSet,
    validators_hash: Hash,
    proposer_address: account::Id,
    proposer_info: ValidatorInfo,
    last_block_id: Option<BlockId>,
    last_commit_hash: Option<Hash>,
    /// Exact JMT root committed at the latest block `H` (returned in `/abci_info`, embedded in `Header(H + 1).app_hash`).
    last_committed_app_hash: [u8; 32],
    /// Recent signed headers indexed by block height (capped to `MAX_RETAINED_HEADERS`).
    signed_headers: BTreeMap<u64, SignedHeader>,
    /// Recent ABCI tx / end-block events indexed by block height (capped to `MAX_RETAINED_HEADERS`).
    block_events: BTreeMap<u64, Vec<abci::Event>>,
    /// Indexed relayed tx results (`tx_hash_hex -> (height, events)`) for `/tx` and `/tx_search`.
    tx_events: BTreeMap<String, (u64, Vec<abci::Event>)>,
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

/// Persistent checkpoint of `07-tendermint` IBC light-client continuity state across restarts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimplexTendermintCheckpoint {
    pub chain_id: String,
    pub last_block_id: Option<BlockId>,
    pub last_commit_hash: Option<Hash>,
    pub last_committed_app_hash: [u8; 32],
    pub latest_height: u64,
}

impl SimplexTendermintBridge {
    /// Construct a `07-tendermint` bridge from explicit operator Ed25519 validator keys
    /// `(ed25519_seed_32, voting_power, name)` — used for mainnet / HSM / multi-validator deployments.
    pub fn from_validator_keys(
        chain_id_str: &str,
        key_specs: Vec<([u8; 32], u64, String)>,
    ) -> Result<Self> {
        if key_specs.is_empty() {
            return Err(anyhow!("at least one consensus validator key is required"));
        }
        let chain_id: ChainId = chain_id_str
            .parse()
            .map_err(|e| anyhow!("invalid chain_id for tendermint bridge: {e}"))?;

        let mut validators = Vec::with_capacity(key_specs.len());
        let mut infos = Vec::with_capacity(key_specs.len());
        for (seed, vp, name) in key_specs {
            let signing_key = SigningKey::from(seed);
            let vk_bytes = signing_key.verification_key().to_bytes();
            let pub_key = PublicKey::from_raw_ed25519(&vk_bytes)
                .ok_or_else(|| anyhow!("failed to build tendermint ed25519 public key"))?;
            let address = account::Id::from(pub_key);
            let power = Power::try_from(vp.max(1))
                .map_err(|e| anyhow!("invalid validator voting power: {e}"))?;
            let info = ValidatorInfo {
                address,
                pub_key,
                power,
                name: Some(name),
                proposer_priority: 0.into(),
            };
            infos.push(info.clone());
            validators.push(SimplexConsensusValidator { signing_key, info });
        }
        let proposer_info = infos[0].clone();
        let proposer_address = proposer_info.address;
        let validator_set = ValidatorSet::new(infos, Some(proposer_info.clone()));
        let validators_hash = validator_set.hash();
        let genesis_time = Time::from_unix_timestamp(1_735_689_600, 0)
            .map_err(|e| anyhow!("genesis time: {e}"))?;

        Ok(Self {
            chain_id,
            genesis_time,
            validators,
            validator_set,
            validators_hash,
            proposer_address,
            proposer_info,
            last_block_id: None,
            last_commit_hash: None,
            last_committed_app_hash: [0u8; 32],
            signed_headers: BTreeMap::new(),
            block_events: BTreeMap::new(),
            tx_events: BTreeMap::new(),
        })
    }

    /// Apply on-chain Penumbra staking validator power updates (`app.cometbft_validator_updates()`)
    /// to the `07-tendermint` bridge validator set and recompute `validators_hash`.
    /// Returns `(updated_count, Vec<(validator_index, new_power)>)`.
    pub fn apply_validator_updates(
        &mut self,
        updates: &[tendermint::validator::Update],
    ) -> (usize, Vec<(usize, u64)>) {
        if updates.is_empty() {
            return (0, Vec::new());
        }
        let mut applied = 0usize;
        let mut power_deltas = Vec::new();
        for upd in updates {
            let new_power: u64 = upd.power.value();
            for (idx, v) in self.validators.iter_mut().enumerate() {
                if v.info.pub_key == upd.pub_key {
                    let clamped = new_power.max(1);
                    if v.info.power.value() != clamped {
                        if let Ok(p) = Power::try_from(clamped) {
                            v.info.power = p;
                            applied += 1;
                            power_deltas.push((idx, clamped));
                        }
                    }
                    break;
                }
            }
        }
        if applied > 0 {
            let infos: Vec<ValidatorInfo> = self.validators.iter().map(|v| v.info.clone()).collect();
            self.proposer_info = infos[0].clone();
            self.proposer_address = self.proposer_info.address;
            self.validator_set = ValidatorSet::new(infos, Some(self.proposer_info.clone()));
            self.validators_hash = self.validator_set.hash();
            tracing::info!(
                applied,
                validators_hash = %self.validators_hash,
                "applied Penumbra staking validator updates to 07-tendermint IBC bridge"
            );
        }
        (applied, power_deltas)
    }

    /// Persist IBC light-client continuity checkpoint (`last_block_id`, `last_commit_hash`,
    /// `last_committed_app_hash`) atomically to disk so `07-tendermint` clients survive restarts.
    pub fn save_checkpoint(&self, path: &std::path::Path) -> Result<()> {
        let latest_height = self
            .signed_headers
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0);
        let cp = SimplexTendermintCheckpoint {
            chain_id: self.chain_id.as_str().to_string(),
            last_block_id: self.last_block_id,
            last_commit_hash: self.last_commit_hash,
            last_committed_app_hash: self.last_committed_app_hash,
            latest_height,
        };
        let bytes = serde_json::to_vec(&cp)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Restore IBC light-client continuity checkpoint from disk after a node restart.
    pub fn load_checkpoint(&mut self, path: &std::path::Path) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let bytes = std::fs::read(path)?;
        let cp: SimplexTendermintCheckpoint = serde_json::from_slice(&bytes)?;
        if cp.chain_id != self.chain_id.as_str() {
            return Ok(false);
        }
        self.last_block_id = cp.last_block_id;
        self.last_commit_hash = cp.last_commit_hash;
        self.last_committed_app_hash = cp.last_committed_app_hash;
        Ok(true)
    }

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

        let proposer_info = infos
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("empty validator set"))?;
        let proposer_address = proposer_info.address;
        let validator_set = ValidatorSet::new(infos, None);
        let validators_hash = validator_set.hash();
        let genesis_time = Time::from_unix_timestamp(1_765_000_000, 0)
            .map_err(|e| anyhow!("invalid genesis time: {e}"))?;

        Ok(Self {
            chain_id,
            genesis_time,
            validators,
            validator_set,
            validators_hash,
            proposer_address,
            proposer_info,
            last_block_id: None,
            last_commit_hash: None,
            last_committed_app_hash: [0u8; 32],
            signed_headers: BTreeMap::new(),
            block_events: BTreeMap::new(),
            tx_events: BTreeMap::new(),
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

    /// Record ABCI events emitted at `height` (e.g. IBC `send_packet`, `recv_packet`, `update_client`)
    /// so Hermes's `/block_results` and `/tx_search` queries see them cleanly.
    pub fn record_block_events(&mut self, height: u64, events: Vec<abci::Event>) {
        if events.is_empty() {
            return;
        }
        self.block_events.entry(height).or_default().extend(events);
        while self.block_events.len() > MAX_RETAINED_HEADERS {
            if let Some(oldest) = self.block_events.keys().next().copied() {
                self.block_events.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Record a relayed IBC transaction hash and its emitted ABCI events for `/tx` & `/tx_search`.
    pub fn record_tx_events(&mut self, tx_hash_hex: String, height: u64, events: Vec<abci::Event>) {
        self.tx_events.insert(tx_hash_hex.to_uppercase(), (height, events));
        while self.tx_events.len() > MAX_RETAINED_HEADERS {
            if let Some(oldest) = self.tx_events.keys().next().cloned() {
                self.tx_events.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Produce a `07-tendermint` spec-compliant `SignedHeader` (Header + >=2/3 Ed25519 Commit)
    /// for a finalized Simplex BFT block `(height, timestamp_ms, header_app_hash, committed_app_hash)`.
    ///
    /// Per CometBFT ABCI & ICS-23 semantics:
    /// - `header_app_hash` is `JMT(height - 1)` (so `Header(H + 1).app_hash == JMT(H)`, matching
    ///   Penumbra's IBC gRPC `proof_height = snapshot_height + 1`!).
    /// - `committed_app_hash` is `JMT(height)` (returned in `/abci_info`).
    pub fn sign_finalized_block(
        &mut self,
        height: u64,
        timestamp_ms: u64,
        header_app_hash: [u8; 32],
        committed_app_hash: [u8; 32],
    ) -> Result<SignedHeader> {
        let app_hash = header_app_hash;
        self.last_committed_app_hash = committed_app_hash;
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
        while self.signed_headers.len() > MAX_RETAINED_HEADERS {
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
        let sh = self.signed_header(height)?;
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

    pub fn signed_header(&self, height: Option<u64>) -> Option<&SignedHeader> {
        match height {
            Some(h) => self.signed_headers.get(&h),
            None => self.signed_headers.values().next_back(),
        }
    }

    /// Standard CometBFT `/status` response consumable directly by `tendermint-rpc` & `~/rotko/hermes`.
    pub fn tm_status_response(&self) -> Result<endpoint::status::Response> {
        let latest = self
            .signed_header(None)
            .ok_or_else(|| anyhow!("no finalized simplex blocks yet"))?;
        let earliest = self
            .signed_headers
            .values()
            .next()
            .unwrap_or(latest);

        let node_info = node::Info {
            protocol_version: node::info::ProtocolVersionInfo {
                p2p: 8,
                block: 11,
                app: 0,
            },
            id: node::Id::new([0x22u8; 20]),
            listen_addr: serde_json::from_value(serde_json::json!("tcp://0.0.0.0:26656"))
                .map_err(|e| anyhow!("invalid listen_addr: {e}"))?,
            network: self.chain_id.clone(),
            version: serde_json::from_value(serde_json::json!("0.37.15"))
                .map_err(|e| anyhow!("invalid version: {e}"))?,
            channels: tendermint::channel::Channels::default(),
            moniker: "penumbra2-simplex"
                .parse()
                .map_err(|e| anyhow!("invalid moniker: {e}"))?,
            other: node::info::OtherInfo {
                tx_index: node::info::TxIndexStatus::On,
                rpc_address: "tcp://0.0.0.0:26658".to_string(),
            },
        };

        let sync_info = endpoint::status::SyncInfo {
            latest_block_hash: latest.header.hash(),
            latest_app_hash: latest.header.app_hash.clone(),
            latest_block_height: latest.header.height,
            latest_block_time: latest.header.time,
            earliest_block_hash: earliest.header.hash(),
            earliest_app_hash: earliest.header.app_hash.clone(),
            earliest_block_height: earliest.header.height,
            earliest_block_time: earliest.header.time,
            catching_up: false,
        };

        Ok(endpoint::status::Response {
            node_info,
            sync_info,
            validator_info: self.proposer_info.clone(),
        })
    }

    /// Standard CometBFT `/abci_info` response consumable directly by `tendermint-rpc` & `~/rotko/hermes`.
    pub fn tm_abci_info_response(&self) -> Result<endpoint::abci_info::Response> {
        let last_block_height = self
            .signed_header(None)
            .map(|sh| sh.header.height)
            .unwrap_or_else(|| Height::from(0u32));
        let last_block_app_hash = AppHash::try_from(self.last_committed_app_hash.to_vec())
            .map_err(|e| anyhow!("invalid committed app_hash: {e}"))?;
        Ok(endpoint::abci_info::Response {
            response: abci::response::Info {
                data: "penumbra-2-simplex".to_string(),
                version: "2.1.1".to_string(),
                app_version: 2,
                last_block_height,
                last_block_app_hash,
            },
        })
    }

    /// Standard CometBFT `/commit` response consumable directly by `tendermint-rpc` & `~/rotko/hermes`.
    pub fn tm_commit_response(&self, height: Option<u64>) -> Result<endpoint::commit::Response> {
        let sh = self
            .signed_header(height)
            .ok_or_else(|| anyhow!("signed header not found for requested height"))?;
        Ok(endpoint::commit::Response {
            signed_header: sh.clone(),
            canonical: true,
        })
    }

    /// Standard CometBFT `/validators` response consumable directly by `tendermint-rpc` & `~/rotko/hermes`.
    pub fn tm_validators_response(
        &self,
        height: Option<u64>,
    ) -> Result<endpoint::validators::Response> {
        let block_height = match height {
            Some(h) => Height::try_from(h).map_err(|e| anyhow!("invalid height: {e}"))?,
            None => self
                .signed_header(None)
                .map(|sh| sh.header.height)
                .unwrap_or_else(|| Height::from(1u32)),
        };
        let vals = self.validator_set.validators().clone();
        let total = vals.len() as i32;
        Ok(endpoint::validators::Response::new(block_height, vals, total))
    }

    /// Standard CometBFT `/block_results` response consumable directly by `tendermint-rpc` & `~/rotko/hermes`.
    /// Returns an explicit RPC error if the requested height is pruned or in the future (never silently empty!).
    pub fn tm_block_results_response(
        &self,
        height: Option<u64>,
    ) -> Result<endpoint::block_results::Response> {
        let sh = self
            .signed_header(height)
            .ok_or_else(|| anyhow!("block_results unavailable for requested height (pruned or future)"))?;
        let h_u64 = sh.header.height.value();
        let events = self.block_events.get(&h_u64).cloned().unwrap_or_default();
        Ok(endpoint::block_results::Response {
            height: sh.header.height,
            txs_results: Some(vec![]),
            finalize_block_events: vec![],
            begin_block_events: Some(vec![]),
            end_block_events: Some(events),
            validator_updates: vec![],
            consensus_param_updates: None,
            app_hash: sh.header.app_hash.clone(),
        })
    }

    /// Standard CometBFT `/header` response required by `PenumbraChain::query_application_status` in Hermes.
    pub fn tm_header_response(&self, height: Option<u64>) -> Result<serde_json::Value> {
        let sh = self
            .signed_header(height)
            .ok_or_else(|| anyhow!("header not found for requested height"))?;
        Ok(serde_json::json!({ "header": sh.header }))
    }

    /// Standard CometBFT `/block` response.
    pub fn tm_block_response(&self, height: Option<u64>) -> Result<serde_json::Value> {
        let sh = self
            .signed_header(height)
            .ok_or_else(|| anyhow!("block not found for requested height"))?;
        Ok(serde_json::json!({
            "block_id": sh.commit.block_id,
            "block": {
                "header": sh.header,
                "data": { "txs": [] },
                "evidence": { "evidence": [] },
                "last_commit": sh.commit,
            }
        }))
    }

    /// Standard CometBFT `/tx` response for Hermes transaction confirmation lookups.
    pub fn tm_tx_response(&self, hash_param: Option<&str>) -> Result<serde_json::Value> {
        let raw = hash_param
            .ok_or_else(|| anyhow!("missing tx hash param"))?
            .trim()
            .trim_matches('"')
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        // tendermint-rpc passes base64 or hex depending on GET vs POST; accept both
        let hash_upper = if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
            raw.to_uppercase()
        } else {
            use base64::Engine as _;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(raw)
                .map_err(|e| anyhow!("invalid tx hash encoding: {e}"))?;
            hex::encode(decoded).to_uppercase()
        };
        let (height, events) = self
            .tx_events
            .get(&hash_upper)
            .ok_or_else(|| anyhow!("tx {hash_upper} not found"))?;
        Ok(serde_json::json!({
            "hash": hash_upper,
            "height": height.to_string(),
            "index": 0,
            "tx_result": {
                "code": 0,
                "data": "",
                "log": "",
                "info": "",
                "gas_wanted": "0",
                "gas_used": "0",
                "events": events,
                "codespace": ""
            },
            "tx": ""
        }))
    }

    /// Standard CometBFT `/tx_search` response for Hermes packet-clearing queries.
    pub fn tm_tx_search_response(&self) -> serde_json::Value {
        let txs: Vec<serde_json::Value> = self
            .tx_events
            .iter()
            .map(|(hash, (h, evs))| {
                serde_json::json!({
                    "hash": hash,
                    "height": h.to_string(),
                    "index": 0,
                    "tx_result": {
                        "code": 0,
                        "data": "",
                        "log": "",
                        "info": "",
                        "gas_wanted": "0",
                        "gas_used": "0",
                        "events": evs,
                        "codespace": ""
                    },
                    "tx": ""
                })
            })
            .collect();
        let total = txs.len().to_string();
        serde_json::json!({
            "txs": txs,
            "total_count": total,
        })
    }

    /// Standard CometBFT `/block_search` response for Hermes block event queries.
    pub fn tm_block_search_response(&self) -> serde_json::Value {
        let blocks: Vec<serde_json::Value> = self
            .block_events
            .keys()
            .filter_map(|h| self.tm_block_response(Some(*h)).ok())
            .collect();
        let total = blocks.len().to_string();
        serde_json::json!({
            "blocks": blocks,
            "total_count": total,
        })
    }

    /// Standard CometBFT `/genesis` response consumable directly by `tendermint-rpc` & `~/rotko/hermes`.
    pub fn tm_genesis_response(&self) -> Result<serde_json::Value> {
        Ok(serde_json::json!({
            "genesis": {
                "genesis_time": self.genesis_time.to_rfc3339(),
                "chain_id": self.chain_id.to_string(),
                "initial_height": "1",
                "consensus_params": {
                    "block": { "max_bytes": "22020096", "max_gas": "-1" },
                    "evidence": { "max_age_num_blocks": "100000", "max_age_duration": "172800000000000", "max_bytes": "1048576" },
                    "validator": { "pub_key_types": ["ed25519"] },
                    "version": { "app": "0" }
                },
                "validators": self.validator_set.validators(),
                "app_hash": "",
                "app_state": {}
            }
        }))
    }

    /// Dispatch a CometBFT JSON-RPC 2.0 method (`status`, `abci_info`, `commit`, `validators`,
    /// `block_results`, `genesis`, `health`) and return the JSON `result` object.
    pub fn dispatch_tm_rpc(
        &self,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let parse_height = || -> Option<u64> {
            params.get("height").and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim_matches('"').parse::<u64>().ok()))
            })
        };
        match method {
            "status" => Ok(serde_json::to_value(self.tm_status_response()?)?),
            "abci_info" => Ok(serde_json::to_value(self.tm_abci_info_response()?)?),
            "header" => self.tm_header_response(parse_height()),
            "block" => self.tm_block_response(parse_height()),
            "commit" => Ok(serde_json::to_value(self.tm_commit_response(parse_height())?)?),
            "validators" => Ok(serde_json::to_value(self.tm_validators_response(parse_height())?)?),
            "block_results" => {
                Ok(serde_json::to_value(self.tm_block_results_response(parse_height())?)?)
            }
            "tx" => self.tm_tx_response(params.get("hash").and_then(|v| v.as_str())),
            "tx_search" => Ok(self.tm_tx_search_response()),
            "block_search" => Ok(self.tm_block_search_response()),
            "genesis" => self.tm_genesis_response(),
            "health" => Ok(serde_json::json!({})),
            other => Err(anyhow!("unsupported CometBFT RPC method: {other}")),
        }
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

        let sh1 = bridge.sign_finalized_block(1, base_ms, [0x00u8; 32], [0x11u8; 32])?;
        let sh2 = bridge.sign_finalized_block(2, base_ms + 2_000, [0x11u8; 32], [0x22u8; 32])?;
        let _sh3 = bridge.sign_finalized_block(3, base_ms + 4_000, [0x22u8; 32], [0x33u8; 32])?;
        let _sh4 = bridge.sign_finalized_block(4, base_ms + 6_000, [0x33u8; 32], [0x44u8; 32])?;
        let sh5 = bridge.sign_finalized_block(5, base_ms + 8_000, [0x44u8; 32], [0x55u8; 32])?;

        // Verify ABCI off-by-one contract: Header(H+1).app_hash == JMT(H)!
        assert_eq!(sh2.header.app_hash.as_bytes(), &[0x11u8; 32]);
        assert_eq!(sh5.header.app_hash.as_bytes(), &[0x44u8; 32]);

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

        // 3. CometBFT JSON-RPC 2.0 round-trip verification matching `~/rotko/hermes` (`tendermint-rpc`)
        let status_v = bridge.dispatch_tm_rpc("status", &serde_json::json!({}))?;
        let status: endpoint::status::Response = serde_json::from_value(status_v)?;
        assert_eq!(status.sync_info.latest_block_height.value(), 5);
        assert_eq!(status.node_info.network.as_str(), "penumbra2-testnet");

        let commit_v = bridge.dispatch_tm_rpc("commit", &serde_json::json!({ "height": "5" }))?;
        let commit: endpoint::commit::Response = serde_json::from_value(commit_v)?;
        assert_eq!(commit.signed_header.header.height.value(), 5);

        let vals_v = bridge.dispatch_tm_rpc("validators", &serde_json::json!({ "height": "5" }))?;
        let vals: endpoint::validators::Response = serde_json::from_value(vals_v)?;
        assert_eq!(vals.validators.len(), 7);

        let abci_v = bridge.dispatch_tm_rpc("abci_info", &serde_json::json!({}))?;
        let abci: endpoint::abci_info::Response = serde_json::from_value(abci_v)?;
        assert_eq!(abci.response.last_block_height.value(), 5);

        let br_v = bridge.dispatch_tm_rpc("block_results", &serde_json::json!({ "height": "5" }))?;
        let br: endpoint::block_results::Response = serde_json::from_value(br_v)?;
        assert_eq!(br.height.value(), 5);

        let hdr_v = bridge.dispatch_tm_rpc("header", &serde_json::json!({ "height": "5" }))?;
        assert_eq!(hdr_v["header"]["height"].as_str(), Some("5"));
        // Pruned/future height must error instead of returning silent empty events
        assert!(bridge.dispatch_tm_rpc("block_results", &serde_json::json!({ "height": "999" })).is_err());

        // 4. Gate 3 checkpoint persistence across node restart preserves 07-tendermint continuity!
        let dir = tempfile::tempdir()?;
        let cp_path = dir.path().join("simplex_ibc_checkpoint.json");
        bridge.save_checkpoint(&cp_path)?;
        let mut restarted = SimplexTendermintBridge::new("penumbra2-testnet", 7)?;
        assert!(restarted.load_checkpoint(&cp_path)?);
        let sh6 = restarted.sign_finalized_block(6, base_ms + 10_000, [0x55u8; 32], [0x66u8; 32])?;
        assert_eq!(sh6.header.app_hash.as_bytes(), &[0x55u8; 32]);
        assert_eq!(sh6.header.last_block_id, Some(sh5.commit.block_id));
        let untrusted_6 = UntrustedBlockState {
            signed_header: &sh6,
            validators: restarted.validator_set(),
            next_validators: Some(restarted.validator_set()),
        };
        assert_eq!(
            verifier.verify_update_header(untrusted_6, make_trusted(), &options, now),
            Verdict::Success
        );
        Ok(())
    }
}
