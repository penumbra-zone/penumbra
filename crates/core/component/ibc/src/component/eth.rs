//! Ethereum Beacon (Deneb/Electra) + Arbitrum One L1-settled IBC light client type `xx-ethereum`.
//!
//! All cryptographic verification lives in `penumbra-ibc-client-eth`
//! (`crates/util/ibc-client-eth`). This module stores states, dispatches ICS-02/ICS-04 handlers,
//! and adapts proof envelopes.
//!
//! - Heights are Ethereum Beacon finalized slots (IBC revision number 0).
//! - Client, consensus, header, and misbehaviour payloads are JSON-encoded inside protobuf `Any`.
//! - Host time: Penumbra block timestamp truncated to Unix seconds.

use anyhow::{Context, Result};
use async_trait::async_trait;
use cnidarium::{StateRead, StateWrite};
use ibc_proto::google::protobuf::Any;
use ibc_types::core::client::{
    events::{ClientMisbehaviour, CreateClient, UpdateClient},
    msgs::{MsgCreateClient, MsgSubmitMisbehaviour, MsgUpdateClient},
    ClientId, ClientType, Height,
};
use ibc_types::core::commitment::MerkleProof;
use ibc_types::core::connection::ConnectionEnd;
use ibc_types::lightclients::tendermint::client_state::ClientState as TendermintClientState;
use ibc_types::path::{ClientStatePath, ClientTypePath};
use penumbra_sdk_proto::StateWriteProto as _;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub use penumbra_ibc_client_eth::arbitrum::{ArbitrumBridgeConfig, ArbitrumStateProof};
pub use penumbra_ibc_client_eth::ssz::SYNC_COMMITTEE_SIZE;
pub use penumbra_ibc_client_eth::types::{
    EthClientState, EthConsensusState, LightClientUpdate as EthHeader,
    MembershipProof as EthMembershipProof,
};

use crate::component::client::{
    ClientStatus, ConsensusStateWriteExt as _, StateReadExt as _, StateWriteExt as _,
};
use crate::component::client_counter::ClientCounter;
use crate::component::light_client::{ClientKindRead as _, LightClientKind};
use crate::component::proof_verification::calculate_block_delay;
use crate::component::v2::V2StateWriteExt as _;
use crate::component::HostInterface;
use crate::prefix::MerklePrefixExt as _;
use crate::IBC_COMMITMENT_PREFIX;

pub const ETH_CLIENT_TYPE: &str = "xx-ethereum";
pub const ETH_CLIENT_STATE_TYPE_URL: &str = "/penumbra.ibc.lightclients.ethereum.v1.ClientState";
pub const ETH_CONSENSUS_STATE_TYPE_URL: &str =
    "/penumbra.ibc.lightclients.ethereum.v1.ConsensusState";
pub const ETH_HEADER_TYPE_URL: &str = "/penumbra.ibc.lightclients.ethereum.v1.Header";
pub const ETH_MISBEHAVIOUR_TYPE_URL: &str = "/penumbra.ibc.lightclients.ethereum.v1.Misbehaviour";

/// Commitment prefix reported by the counterparty EVM IBC store.
pub const ETH_COUNTERPARTY_COMMITMENT_PREFIX: &[u8] = b"ibc";

/// ICS-23 envelope key tagging JSON-encoded [`EthProofEnvelope`] proofs.
pub const ETH_PROOF_ENVELOPE_KEY: &[u8] = b"eth-mpt-v1";

/// Equivocation evidence: two valid finality updates at the same finalized slot committing to
/// conflicting `beacon_header_root` or execution `state_root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EthMisbehaviour {
    pub update_1: EthHeader,
    pub update_2: EthHeader,
}

/// Counterparty state proof carried inside an ICS-23 `ExistenceProof` envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EthProofEnvelope {
    Ethereum(EthMembershipProof),
    Arbitrum {
        config: ArbitrumBridgeConfig,
        proof: ArbitrumStateProof,
    },
}

/// What an Ethereum/Arbitrum proof must show at `path`.
pub enum Expected {
    Member(Vec<u8>),
    Absent,
}

// ------------------------------------------------------------------------------------------
// Any encoding

pub fn to_any<M: Serialize>(type_url: &str, m: &M) -> Any {
    Any {
        type_url: type_url.to_string(),
        value: serde_json::to_vec(m).expect("Ethereum client payload serialization cannot fail"),
    }
}

pub fn decode_any<M: DeserializeOwned>(any: &Any, type_url: &str) -> Result<M> {
    anyhow::ensure!(
        any.type_url == type_url,
        "expected {type_url}, got {}",
        any.type_url
    );
    serde_json::from_slice(&any.value).with_context(|| format!("failed to decode {type_url}"))
}

pub fn is_eth_client_state(any: &Any) -> bool {
    any.type_url == ETH_CLIENT_STATE_TYPE_URL
}
pub fn is_eth_header(any: &Any) -> bool {
    any.type_url == ETH_HEADER_TYPE_URL
}
pub fn is_eth_misbehaviour(any: &Any) -> bool {
    any.type_url == ETH_MISBEHAVIOUR_TYPE_URL
}

/// IBC height of an Ethereum Beacon finalized slot (revision 0).
pub fn eth_height(slot: u64) -> Result<Height> {
    Height::new(0, slot).context("invalid Ethereum slot height")
}

fn slot_from_height(h: &Height) -> Result<u64> {
    anyhow::ensure!(
        h.revision_number == 0,
        "Ethereum heights have revision number 0, got {}",
        h.revision_number
    );
    Ok(h.revision_height)
}

/// Penumbra block time in whole seconds since the Unix epoch.
pub fn time_secs(t: tendermint::Time) -> Result<u64> {
    let ns = t.unix_timestamp_nanos();
    anyhow::ensure!(ns >= 0, "block time before the Unix epoch");
    u64::try_from(ns / 1_000_000_000).context("block time out of range")
}

fn eth_err(e: penumbra_ibc_client_eth::Error) -> anyhow::Error {
    anyhow::anyhow!("Ethereum client: {e}")
}

/// Status of an Ethereum client at host time `now_secs`.
pub fn status_at(cs: &EthClientState, latest: &EthConsensusState, now_secs: u64) -> ClientStatus {
    if cs.frozen {
        return ClientStatus::Frozen;
    }
    let expiry = latest.timestamp.saturating_add(cs.trusting_period_secs);
    if now_secs > expiry {
        return ClientStatus::Expired;
    }
    ClientStatus::Active
}

// ------------------------------------------------------------------------------------------
// Storage

#[async_trait]
pub trait EthStateReadExt: StateRead {
    async fn get_eth_client_state(&self, client_id: &ClientId) -> Result<EthClientState> {
        let any = self.get_client_state_any(client_id).await?;
        decode_any(&any, ETH_CLIENT_STATE_TYPE_URL)
    }

    async fn get_eth_consensus_state(
        &self,
        client_id: &ClientId,
        height: &Height,
    ) -> Result<EthConsensusState> {
        slot_from_height(height)?;
        let any = self
            .get_verified_consensus_state_any(height, client_id)
            .await?;
        decode_any(&any, ETH_CONSENSUS_STATE_TYPE_URL)
    }

    async fn get_eth_consensus_state_opt(
        &self,
        client_id: &ClientId,
        height: &Height,
    ) -> Result<Option<EthConsensusState>> {
        match self
            .get_verified_consensus_state_any_opt(height, client_id)
            .await?
        {
            None => Ok(None),
            Some(any) => Ok(Some(decode_any(&any, ETH_CONSENSUS_STATE_TYPE_URL)?)),
        }
    }

    async fn eth_latest_consensus_state(
        &self,
        client_id: &ClientId,
        cs: &EthClientState,
    ) -> Result<EthConsensusState> {
        self.get_eth_consensus_state(client_id, &eth_height(cs.finalized_slot)?)
            .await
    }

    async fn eth_client_status(&self, client_id: &ClientId, now: tendermint::Time) -> ClientStatus {
        let Ok(cs) = self.get_eth_client_state(client_id).await else {
            return ClientStatus::Unknown;
        };
        if cs.frozen {
            return ClientStatus::Frozen;
        }
        let Ok(latest) = self.eth_latest_consensus_state(client_id, &cs).await else {
            return ClientStatus::Expired;
        };
        let Ok(now_secs) = time_secs(now) else {
            return ClientStatus::Unknown;
        };
        status_at(&cs, &latest, now_secs)
    }
}

impl<T: StateRead + ?Sized> EthStateReadExt for T {}

#[async_trait]
pub trait EthStateWriteExt: StateWrite + Sized {
    fn put_eth_client(&mut self, client_id: &ClientId, cs: &EthClientState) {
        self.put_proto(
            IBC_COMMITMENT_PREFIX.apply_string(ClientTypePath(client_id.clone()).to_string()),
            ETH_CLIENT_TYPE.to_string(),
        );
        self.put_proto(
            IBC_COMMITMENT_PREFIX.apply_string(ClientStatePath(client_id.clone()).to_string()),
            to_any(ETH_CLIENT_STATE_TYPE_URL, cs),
        );
    }

    async fn put_eth_consensus_state<HI: HostInterface>(
        &mut self,
        client_id: &ClientId,
        slot: u64,
        cons: &EthConsensusState,
    ) -> Result<()> {
        self.put_verified_consensus_state_any::<HI>(
            eth_height(slot)?,
            client_id.clone(),
            to_any(ETH_CONSENSUS_STATE_TYPE_URL, cons),
        )
        .await
    }
}

impl<T: StateWrite + Sized> EthStateWriteExt for T {}

// ------------------------------------------------------------------------------------------
// ICS-02 handlers

fn eth_client_type() -> ClientType {
    LightClientKind::Eth.client_type()
}

pub fn check_create_stateless(msg: &MsgCreateClient) -> Result<()> {
    let cs: EthClientState = decode_any(&msg.client_state, ETH_CLIENT_STATE_TYPE_URL)?;
    let cons: EthConsensusState = decode_any(&msg.consensus_state, ETH_CONSENSUS_STATE_TYPE_URL)?;
    validate_new_client(&cs, &cons)
}

pub fn validate_new_client(cs: &EthClientState, cons: &EthConsensusState) -> Result<()> {
    anyhow::ensure!(!cs.frozen, "new client must not be frozen");
    anyhow::ensure!(
        cs.trusting_period_secs > 0,
        "trusting period must be positive"
    );
    anyhow::ensure!(cs.finalized_slot > 0, "finalized_slot must be positive");
    anyhow::ensure!(
        cs.current_sync_committee.pubkeys.len() == SYNC_COMMITTEE_SIZE,
        "current_sync_committee must have {SYNC_COMMITTEE_SIZE} pubkeys"
    );
    if let Some(ref next) = cs.next_sync_committee {
        anyhow::ensure!(
            next.pubkeys.len() == SYNC_COMMITTEE_SIZE,
            "next_sync_committee must have {SYNC_COMMITTEE_SIZE} pubkeys"
        );
    }
    anyhow::ensure!(
        cons.slot == cs.finalized_slot,
        "consensus state slot {} != client finalized_slot {}",
        cons.slot,
        cs.finalized_slot
    );
    Ok(())
}

pub async fn execute_create_client<S: StateWrite, HI: HostInterface>(
    mut state: S,
    msg: &MsgCreateClient,
) -> Result<()> {
    let cs: EthClientState = decode_any(&msg.client_state, ETH_CLIENT_STATE_TYPE_URL)?;
    let cons: EthConsensusState = decode_any(&msg.consensus_state, ETH_CONSENSUS_STATE_TYPE_URL)?;
    validate_new_client(&cs, &cons)?;

    let now_secs = time_secs(HI::get_block_timestamp(&state).await?)?;
    anyhow::ensure!(
        status_at(&cs, &cons, now_secs) == ClientStatus::Active,
        "consensus state is already outside the trusting period"
    );

    let counter = state.client_counter().await?;
    let client_id = ClientId::new(eth_client_type(), counter.0)?;
    tracing::info!(
        %client_id,
        chain_id = cs.chain_id,
        slot = cs.finalized_slot,
        "creating Ethereum client"
    );

    state.put_eth_client(&client_id, &cs);
    state
        .put_eth_consensus_state::<HI>(&client_id, cs.finalized_slot, &cons)
        .await
        .context("unable to put verified Ethereum consensus state")?;
    state.put_client_counter(ClientCounter(counter.0 + 1));
    state.mark_client_created_in_tx(client_id.clone());

    state.record(
        CreateClient {
            client_id,
            client_type: eth_client_type(),
            consensus_height: eth_height(cs.finalized_slot)?,
        }
        .into(),
    );
    Ok(())
}

fn record_freeze<S: StateWrite>(state: &mut S, client_id: &ClientId, cs: &EthClientState) {
    let mut frozen = cs.clone();
    frozen.frozen = true;
    state.put_eth_client(client_id, &frozen);
    state.record(
        ClientMisbehaviour {
            client_id: client_id.clone(),
            client_type: eth_client_type(),
        }
        .into(),
    );
}

pub async fn execute_update_client<S: StateWrite, HI: HostInterface>(
    mut state: S,
    msg: &MsgUpdateClient,
) -> Result<()> {
    let client_id = &msg.client_id;
    anyhow::ensure!(
        state.client_kind(client_id).await? == LightClientKind::Eth,
        "client {client_id} is not an Ethereum client"
    );
    let header: EthHeader = decode_any(&msg.client_message, ETH_HEADER_TYPE_URL)?;
    let cs = state.get_eth_client_state(client_id).await?;
    let now_secs = time_secs(HI::get_block_timestamp(&state).await?)?;

    let latest = state.eth_latest_consensus_state(client_id, &cs).await?;
    match status_at(&cs, &latest, now_secs) {
        ClientStatus::Active => {}
        s => anyhow::bail!("client {client_id} is {s}"),
    }

    let verified = penumbra_ibc_client_eth::verify::verify_light_client_update(
        &cs, &latest, &header, now_secs,
    )
    .map_err(eth_err)?;
    let height = eth_height(verified.consensus_state.slot)?;

    if let Some(stored) = state
        .get_eth_consensus_state_opt(client_id, &height)
        .await?
    {
        if stored == verified.consensus_state {
            tracing::debug!(%client_id, %height, "duplicate Ethereum update");
            return Ok(());
        }
        tracing::warn!(%client_id, %height, "conflicting Ethereum consensus state: freezing client");
        record_freeze(&mut state, client_id, &cs);
        return Ok(());
    }

    let (new_cs, new_cons) = penumbra_ibc_client_eth::verify::apply_update(&cs, &verified);
    state.put_eth_client(client_id, &new_cs);
    state
        .put_eth_consensus_state::<HI>(client_id, new_cons.slot, &new_cons)
        .await?;
    state.record(
        UpdateClient {
            client_id: client_id.clone(),
            client_type: eth_client_type(),
            consensus_height: height,
            header: msg.client_message.value.clone(),
        }
        .into(),
    );
    Ok(())
}

pub async fn execute_misbehaviour<S: StateWrite, HI: HostInterface>(
    mut state: S,
    msg: &MsgSubmitMisbehaviour,
) -> Result<()> {
    let client_id = &msg.client_id;
    anyhow::ensure!(
        state.client_kind(client_id).await? == LightClientKind::Eth,
        "client {client_id} is not an Ethereum client"
    );
    let m: EthMisbehaviour = decode_any(&msg.misbehaviour, ETH_MISBEHAVIOUR_TYPE_URL)?;
    let cs = state.get_eth_client_state(client_id).await?;
    anyhow::ensure!(!cs.frozen, "client {client_id} is frozen");

    let latest = state.eth_latest_consensus_state(client_id, &cs).await?;
    let now_secs = time_secs(HI::get_block_timestamp(&state).await?)?;
    let frozen_cs = penumbra_ibc_client_eth::verify::verify_misbehaviour(
        &cs,
        &latest,
        &m.update_1,
        &m.update_2,
        now_secs,
    )
    .map_err(eth_err)?;
    tracing::warn!(%client_id, "valid Ethereum misbehaviour: freezing client");
    state.put_eth_client(client_id, &frozen_cs);
    state.record(
        ClientMisbehaviour {
            client_id: client_id.clone(),
            client_type: eth_client_type(),
        }
        .into(),
    );
    Ok(())
}

// ------------------------------------------------------------------------------------------
// Proofs

pub fn eth_proof_from_merkle(proof: &MerkleProof) -> Result<EthProofEnvelope> {
    use ics23::commitment_proof::Proof;
    anyhow::ensure!(
        proof.proofs.len() == 1,
        "Ethereum proof envelope must hold exactly one proof"
    );
    match &proof.proofs[0].proof {
        Some(Proof::Exist(e))
            if e.leaf.is_none() && e.path.is_empty() && e.key == ETH_PROOF_ENVELOPE_KEY =>
        {
            serde_json::from_slice(&e.value).context("failed to decode Ethereum proof envelope")
        }
        _ => anyhow::bail!("Ethereum proof envelope must be a bare `exist` proof tagged with eth-mpt-v1"),
    }
}

pub fn merkle_from_eth_proof(p: &EthProofEnvelope) -> Result<MerkleProof> {
    let value = serde_json::to_vec(p).context("failed to encode Ethereum proof envelope")?;
    Ok(MerkleProof {
        proofs: vec![ics23::CommitmentProof {
            proof: Some(ics23::commitment_proof::Proof::Exist(
                ics23::ExistenceProof {
                    key: ETH_PROOF_ENVELOPE_KEY.to_vec(),
                    value,
                    leaf: None,
                    path: vec![],
                },
            )),
        }],
    })
}

/// Verify an Ethereum L1 or Arbitrum 2-hop proof against raw path bytes without connection delay.
pub async fn verify_raw_proof<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
    proof_height: &Height,
    proof: &MerkleProof,
    path_bytes: &[u8],
    expected: Expected,
) -> Result<()> {
    let cs = state.get_eth_client_state(client_id).await?;
    anyhow::ensure!(!cs.frozen, "client is frozen");
    let slot = slot_from_height(proof_height)?;
    anyhow::ensure!(
        slot <= cs.finalized_slot,
        "proof slot {slot} is above the client's finalized slot {}",
        cs.finalized_slot
    );
    let cons = state
        .get_eth_consensus_state(client_id, proof_height)
        .await?;
    let env = eth_proof_from_merkle(proof)?;
    match (env, expected) {
        (EthProofEnvelope::Ethereum(mp), Expected::Member(value)) => {
            penumbra_ibc_client_eth::membership::verify_membership(&cs, &cons, &mp, path_bytes, &value)
                .map_err(eth_err)
        }
        (EthProofEnvelope::Ethereum(mp), Expected::Absent) => {
            penumbra_ibc_client_eth::membership::verify_non_membership(&cs, &cons, &mp, path_bytes)
                .map_err(eth_err)
        }
        (EthProofEnvelope::Arbitrum { config, proof }, Expected::Member(value)) => {
            penumbra_ibc_client_eth::arbitrum::verify_arbitrum_membership(
                &cs, &cons, &config, &proof, path_bytes, &value,
            )
            .map(|_| ())
            .map_err(eth_err)
        }
        (EthProofEnvelope::Arbitrum { config, proof }, Expected::Absent) => {
            penumbra_ibc_client_eth::arbitrum::verify_arbitrum_non_membership(
                &cs, &cons, &config, &proof, path_bytes,
            )
            .map(|_| ())
            .map_err(eth_err)
        }
    }
    .with_context(|| {
        format!(
            "Ethereum proof failed at slot {slot} for path {}",
            String::from_utf8_lossy(path_bytes)
        )
    })
}

pub async fn verify_proof<S: StateRead, HI: HostInterface>(
    state: &S,
    connection: &ConnectionEnd,
    proof_height: &Height,
    proof: &MerkleProof,
    path: String,
    expected: Expected,
) -> Result<()> {
    let client_id = &connection.client_id;
    let current_timestamp = HI::get_block_timestamp(state).await?;
    let current_height = HI::get_block_height(state).await?;
    let processed_height = state
        .get_client_update_height(client_id, proof_height)
        .await?;
    let processed_time = state
        .get_client_update_time(client_id, proof_height)
        .await?;
    let max_time_per_block = std::time::Duration::from_secs(20);
    let delay_period_blocks = calculate_block_delay(&connection.delay_period, &max_time_per_block);
    TendermintClientState::verify_delay_passed(
        current_timestamp.into(),
        Height::new(HI::get_revision_number(state).await?, current_height)?,
        processed_time,
        processed_height,
        connection.delay_period,
        delay_period_blocks,
    )?;
    verify_proof_without_delay(state, connection, proof_height, proof, path, expected).await
}

pub async fn verify_proof_without_delay<S: StateRead + ?Sized>(
    state: &S,
    connection: &ConnectionEnd,
    proof_height: &Height,
    proof: &MerkleProof,
    path: String,
    expected: Expected,
) -> Result<()> {
    anyhow::ensure!(
        connection.counterparty.prefix.key_prefix.as_slice() == ETH_COUNTERPARTY_COMMITMENT_PREFIX,
        "counterparty commitment prefix must be {:?}",
        String::from_utf8_lossy(ETH_COUNTERPARTY_COMMITMENT_PREFIX)
    );
    verify_raw_proof(
        state,
        &connection.client_id,
        proof_height,
        proof,
        path.as_bytes(),
        expected,
    )
    .await
}

pub async fn verify_connection_end<S: StateRead + ?Sized>(
    state: &S,
    local: &ConnectionEnd,
    proof_height: &Height,
    proof: &MerkleProof,
    counterparty_connection_id: &ibc_types::core::connection::ConnectionId,
    expected: &ConnectionEnd,
) -> Result<()> {
    use ibc_proto::Protobuf as _;
    verify_proof_without_delay(
        state,
        local,
        proof_height,
        proof,
        ibc_types::path::ConnectionPath::new(counterparty_connection_id).to_string(),
        Expected::Member(expected.clone().encode_vec()),
    )
    .await
}

pub async fn consensus_time_ns<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
    height: &Height,
) -> Result<u64> {
    let cons = state.get_eth_consensus_state(client_id, height).await?;
    cons.timestamp
        .checked_mul(1_000_000_000)
        .context("timestamp overflow")
}

pub async fn latest_height_and_time_ns<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
) -> Result<(EthClientState, Height, u64)> {
    let cs = state.get_eth_client_state(client_id).await?;
    let latest = state.eth_latest_consensus_state(client_id, &cs).await?;
    let ns = latest
        .timestamp
        .checked_mul(1_000_000_000)
        .context("timestamp overflow")?;
    Ok((cs.clone(), eth_height(cs.finalized_slot)?, ns))
}
