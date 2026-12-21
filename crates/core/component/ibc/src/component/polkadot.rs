//! Polkadot Relay Chain (BEEFY + MMR) + Asset Hub parachain IBC light client type `xx-polkadot`.
//!
//! All cryptographic verification lives in `penumbra-ibc-client-polkadot`
//! (`crates/util/ibc-client-polkadot`). This module stores states, dispatches ICS-02/ICS-04
//! handlers, and binds trie proof keys directly to verified ICS-24 paths.
//!
//! - Heights are Polkadot Relay Chain block numbers (`u32`, IBC revision number 0).
//! - Client, consensus, header, and misbehaviour payloads are JSON-encoded inside protobuf `Any`.
//! - Because BEEFY commitments do not carry a wall-clock timestamp, consensus timestamps are
//!   derived from the Penumbra host-recorded update time (`get_client_update_time`).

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

pub use penumbra_ibc_client_polkadot::mmr::ParachainHeadProof;
pub use penumbra_ibc_client_polkadot::verify::{
    BeefyUpdate as PolkadotHeader, PolkadotClientState, PolkadotConsensusState,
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

pub const POLKADOT_CLIENT_TYPE: &str = "xx-polkadot";
pub const POLKADOT_CLIENT_STATE_TYPE_URL: &str =
    "/penumbra.ibc.lightclients.polkadot.v1.ClientState";
pub const POLKADOT_CONSENSUS_STATE_TYPE_URL: &str =
    "/penumbra.ibc.lightclients.polkadot.v1.ConsensusState";
pub const POLKADOT_HEADER_TYPE_URL: &str = "/penumbra.ibc.lightclients.polkadot.v1.Header";
pub const POLKADOT_MISBEHAVIOUR_TYPE_URL: &str =
    "/penumbra.ibc.lightclients.polkadot.v1.Misbehaviour";

/// Commitment prefix reported by the counterparty Asset Hub IBC store.
pub const POLKADOT_COUNTERPARTY_COMMITMENT_PREFIX: &[u8] = b"ibc";

/// ICS-23 envelope key tagging JSON-encoded [`PolkadotMembershipProof`] proofs.
pub const POLKADOT_PROOF_ENVELOPE_KEY: &[u8] = b"polkadot-trie-v1";

/// Equivocation evidence: two valid BEEFY updates at the same relay block committing to
/// conflicting MMR roots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolkadotMisbehaviour {
    pub update_1: PolkadotHeader,
    pub update_2: PolkadotHeader,
}

/// 2-hop Asset Hub proof carried inside an ICS-23 `ExistenceProof` envelope.
///
/// The trie key is intentionally NOT included here — verification always binds `trie_key`
/// directly to the ICS-24 path bytes being verified.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolkadotMembershipProof {
    pub para_proof: ParachainHeadProof,
    pub trie_proof: Vec<Vec<u8>>,
}

/// What a Polkadot/Asset Hub proof must show at `path`.
pub enum Expected {
    Member(Vec<u8>),
    Absent,
}

// ------------------------------------------------------------------------------------------
// Any encoding

pub fn to_any<M: Serialize>(type_url: &str, m: &M) -> Any {
    Any {
        type_url: type_url.to_string(),
        value: serde_json::to_vec(m).expect("Polkadot client payload serialization cannot fail"),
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

pub fn is_polkadot_client_state(any: &Any) -> bool {
    any.type_url == POLKADOT_CLIENT_STATE_TYPE_URL
}
pub fn is_polkadot_header(any: &Any) -> bool {
    any.type_url == POLKADOT_HEADER_TYPE_URL
}
pub fn is_polkadot_misbehaviour(any: &Any) -> bool {
    any.type_url == POLKADOT_MISBEHAVIOUR_TYPE_URL
}

/// IBC height of a Polkadot Relay Chain block number (revision 0).
pub fn polkadot_height(relay_block: u32) -> Result<Height> {
    Height::new(0, u64::from(relay_block)).context("invalid Polkadot relay height")
}

fn relay_block_from_height(h: &Height) -> Result<u32> {
    anyhow::ensure!(
        h.revision_number == 0,
        "Polkadot heights have revision number 0, got {}",
        h.revision_number
    );
    u32::try_from(h.revision_height).context("Polkadot relay block height exceeds u32::MAX")
}

fn polkadot_err(e: penumbra_ibc_client_polkadot::Error) -> anyhow::Error {
    anyhow::anyhow!("Polkadot client: {e}")
}

// ------------------------------------------------------------------------------------------
// Storage

#[async_trait]
pub trait PolkadotStateReadExt: StateRead {
    async fn get_polkadot_client_state(&self, client_id: &ClientId) -> Result<PolkadotClientState> {
        let any = self.get_client_state_any(client_id).await?;
        decode_any(&any, POLKADOT_CLIENT_STATE_TYPE_URL)
    }

    async fn get_polkadot_consensus_state(
        &self,
        client_id: &ClientId,
        height: &Height,
    ) -> Result<PolkadotConsensusState> {
        relay_block_from_height(height)?;
        let any = self
            .get_verified_consensus_state_any(height, client_id)
            .await?;
        decode_any(&any, POLKADOT_CONSENSUS_STATE_TYPE_URL)
    }

    async fn get_polkadot_consensus_state_opt(
        &self,
        client_id: &ClientId,
        height: &Height,
    ) -> Result<Option<PolkadotConsensusState>> {
        match self
            .get_verified_consensus_state_any_opt(height, client_id)
            .await?
        {
            None => Ok(None),
            Some(any) => Ok(Some(decode_any(&any, POLKADOT_CONSENSUS_STATE_TYPE_URL)?)),
        }
    }

    async fn polkadot_client_status(&self, client_id: &ClientId) -> ClientStatus {
        let Ok(cs) = self.get_polkadot_client_state(client_id).await else {
            return ClientStatus::Unknown;
        };
        if cs.frozen {
            return ClientStatus::Frozen;
        }
        ClientStatus::Active
    }
}

impl<T: StateRead + ?Sized> PolkadotStateReadExt for T {}

#[async_trait]
pub trait PolkadotStateWriteExt: StateWrite + Sized {
    fn put_polkadot_client(&mut self, client_id: &ClientId, cs: &PolkadotClientState) {
        self.put_proto(
            IBC_COMMITMENT_PREFIX.apply_string(ClientTypePath(client_id.clone()).to_string()),
            POLKADOT_CLIENT_TYPE.to_string(),
        );
        self.put_proto(
            IBC_COMMITMENT_PREFIX.apply_string(ClientStatePath(client_id.clone()).to_string()),
            to_any(POLKADOT_CLIENT_STATE_TYPE_URL, cs),
        );
    }

    async fn put_polkadot_consensus_state<HI: HostInterface>(
        &mut self,
        client_id: &ClientId,
        relay_block: u32,
        cons: &PolkadotConsensusState,
    ) -> Result<()> {
        self.put_verified_consensus_state_any::<HI>(
            polkadot_height(relay_block)?,
            client_id.clone(),
            to_any(POLKADOT_CONSENSUS_STATE_TYPE_URL, cons),
        )
        .await
    }
}

impl<T: StateWrite + Sized> PolkadotStateWriteExt for T {}

// ------------------------------------------------------------------------------------------
// ICS-02 handlers

fn polkadot_client_type() -> ClientType {
    LightClientKind::Polkadot.client_type()
}

pub fn check_create_stateless(msg: &MsgCreateClient) -> Result<()> {
    let cs: PolkadotClientState = decode_any(&msg.client_state, POLKADOT_CLIENT_STATE_TYPE_URL)?;
    let cons: PolkadotConsensusState =
        decode_any(&msg.consensus_state, POLKADOT_CONSENSUS_STATE_TYPE_URL)?;
    validate_new_client(&cs, &cons)
}

pub fn validate_new_client(cs: &PolkadotClientState, cons: &PolkadotConsensusState) -> Result<()> {
    anyhow::ensure!(!cs.frozen, "new client must not be frozen");
    anyhow::ensure!(!cs.chain_id.is_empty(), "chain_id must be non-empty");
    anyhow::ensure!(cs.para_id > 0, "para_id must be positive");
    anyhow::ensure!(
        cs.latest_relay_block > 0,
        "latest_relay_block must be positive"
    );
    anyhow::ensure!(
        cs.current_authority_set.len > 0,
        "current_authority_set must be non-empty"
    );
    anyhow::ensure!(
        cons.relay_block == cs.latest_relay_block,
        "consensus state relay_block {} != client latest_relay_block {}",
        cons.relay_block,
        cs.latest_relay_block
    );
    Ok(())
}

pub async fn execute_create_client<S: StateWrite, HI: HostInterface>(
    mut state: S,
    msg: &MsgCreateClient,
) -> Result<()> {
    let cs: PolkadotClientState = decode_any(&msg.client_state, POLKADOT_CLIENT_STATE_TYPE_URL)?;
    let cons: PolkadotConsensusState =
        decode_any(&msg.consensus_state, POLKADOT_CONSENSUS_STATE_TYPE_URL)?;
    validate_new_client(&cs, &cons)?;

    let counter = state.client_counter().await?;
    let client_id = ClientId::new(polkadot_client_type(), counter.0)?;
    tracing::info!(
        %client_id,
        chain_id = %cs.chain_id,
        para_id = cs.para_id,
        relay_block = cs.latest_relay_block,
        "creating Polkadot BEEFY client"
    );

    state.put_polkadot_client(&client_id, &cs);
    state
        .put_polkadot_consensus_state::<HI>(&client_id, cs.latest_relay_block, &cons)
        .await
        .context("unable to put verified Polkadot consensus state")?;
    state.put_client_counter(ClientCounter(counter.0 + 1));
    state.mark_client_created_in_tx(client_id.clone());

    state.record(
        CreateClient {
            client_id,
            client_type: polkadot_client_type(),
            consensus_height: polkadot_height(cs.latest_relay_block)?,
        }
        .into(),
    );
    Ok(())
}

fn record_freeze<S: StateWrite>(state: &mut S, client_id: &ClientId, cs: &PolkadotClientState) {
    let mut frozen = cs.clone();
    frozen.frozen = true;
    state.put_polkadot_client(client_id, &frozen);
    state.record(
        ClientMisbehaviour {
            client_id: client_id.clone(),
            client_type: polkadot_client_type(),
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
        state.client_kind(client_id).await? == LightClientKind::Polkadot,
        "client {client_id} is not a Polkadot client"
    );
    let header: PolkadotHeader = decode_any(&msg.client_message, POLKADOT_HEADER_TYPE_URL)?;
    let cs = state.get_polkadot_client_state(client_id).await?;
    anyhow::ensure!(!cs.frozen, "client {client_id} is frozen");

    let verified = penumbra_ibc_client_polkadot::verify::verify_beefy_update(&cs, &header)
        .map_err(polkadot_err)?;
    let height = polkadot_height(verified.consensus_state.relay_block)?;

    if let Some(stored) = state
        .get_polkadot_consensus_state_opt(client_id, &height)
        .await?
    {
        if stored == verified.consensus_state {
            tracing::debug!(%client_id, %height, "duplicate Polkadot BEEFY update");
            return Ok(());
        }
        tracing::warn!(%client_id, %height, "conflicting Polkadot consensus state: freezing client");
        record_freeze(&mut state, client_id, &cs);
        return Ok(());
    }

    let (new_cs, new_cons) = penumbra_ibc_client_polkadot::verify::apply_update(&cs, &verified);
    state.put_polkadot_client(client_id, &new_cs);
    state
        .put_polkadot_consensus_state::<HI>(client_id, new_cons.relay_block, &new_cons)
        .await?;
    state.record(
        UpdateClient {
            client_id: client_id.clone(),
            client_type: polkadot_client_type(),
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
        state.client_kind(client_id).await? == LightClientKind::Polkadot,
        "client {client_id} is not a Polkadot client"
    );
    let m: PolkadotMisbehaviour = decode_any(&msg.misbehaviour, POLKADOT_MISBEHAVIOUR_TYPE_URL)?;
    let cs = state.get_polkadot_client_state(client_id).await?;
    anyhow::ensure!(!cs.frozen, "client {client_id} is frozen");

    let frozen_cs =
        penumbra_ibc_client_polkadot::verify::verify_misbehaviour(&cs, &m.update_1, &m.update_2)
            .map_err(polkadot_err)?;
    tracing::warn!(%client_id, "valid Polkadot BEEFY misbehaviour: freezing client");
    state.put_polkadot_client(client_id, &frozen_cs);
    state.record(
        ClientMisbehaviour {
            client_id: client_id.clone(),
            client_type: polkadot_client_type(),
        }
        .into(),
    );
    Ok(())
}

// ------------------------------------------------------------------------------------------
// Proofs

pub fn polkadot_proof_from_merkle(proof: &MerkleProof) -> Result<PolkadotMembershipProof> {
    use ics23::commitment_proof::Proof;
    anyhow::ensure!(
        proof.proofs.len() == 1,
        "Polkadot proof envelope must hold exactly one proof"
    );
    match &proof.proofs[0].proof {
        Some(Proof::Exist(e))
            if e.leaf.is_none() && e.path.is_empty() && e.key == POLKADOT_PROOF_ENVELOPE_KEY =>
        {
            serde_json::from_slice(&e.value).context("failed to decode Polkadot proof envelope")
        }
        _ => anyhow::bail!(
            "Polkadot proof envelope must be a bare `exist` proof tagged with polkadot-trie-v1"
        ),
    }
}

pub fn merkle_from_polkadot_proof(p: &PolkadotMembershipProof) -> Result<MerkleProof> {
    let value = serde_json::to_vec(p).context("failed to encode Polkadot proof envelope")?;
    Ok(MerkleProof {
        proofs: vec![ics23::CommitmentProof {
            proof: Some(ics23::commitment_proof::Proof::Exist(
                ics23::ExistenceProof {
                    key: POLKADOT_PROOF_ENVELOPE_KEY.to_vec(),
                    value,
                    leaf: None,
                    path: vec![],
                },
            )),
        }],
    })
}

/// Verify a 2-hop Asset Hub Blake2-256 Radix-16 trie proof binding `trie_key` strictly to
/// `path_bytes` (never trusting any key supplied by the proof envelope).
pub async fn verify_raw_proof<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
    proof_height: &Height,
    proof: &MerkleProof,
    path_bytes: &[u8],
    expected: Expected,
) -> Result<()> {
    let cs = state.get_polkadot_client_state(client_id).await?;
    anyhow::ensure!(!cs.frozen, "client is frozen");
    let relay_block = relay_block_from_height(proof_height)?;
    anyhow::ensure!(
        relay_block <= cs.latest_relay_block,
        "proof relay block {relay_block} is above the client's latest relay block {}",
        cs.latest_relay_block
    );
    let cons = state
        .get_polkadot_consensus_state(client_id, proof_height)
        .await?;
    let mp = polkadot_proof_from_merkle(proof)?;
    match expected {
        Expected::Member(value) => {
            penumbra_ibc_client_polkadot::verify::verify_parachain_membership(
                &cs,
                &cons,
                &mp.para_proof,
                path_bytes,
                &value,
                &mp.trie_proof,
            )
            .map_err(polkadot_err)
        }
        Expected::Absent => penumbra_ibc_client_polkadot::verify::verify_parachain_non_membership(
            &cs,
            &cons,
            &mp.para_proof,
            path_bytes,
            &mp.trie_proof,
        )
        .map_err(polkadot_err),
    }
    .with_context(|| {
        format!(
            "Polkadot proof failed at relay block {relay_block} for path {}",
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
        connection.counterparty.prefix.key_prefix.as_slice()
            == POLKADOT_COUNTERPARTY_COMMITMENT_PREFIX,
        "counterparty commitment prefix must be {:?}",
        String::from_utf8_lossy(POLKADOT_COUNTERPARTY_COMMITMENT_PREFIX)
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

/// Host-recorded timestamp (ns) when the consensus state at `height` was verified.
///
/// BEEFY commitments commit to `relay_block` rather than a wall-clock timestamp.
pub async fn consensus_time_ns<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
    height: &Height,
) -> Result<u64> {
    Ok(state
        .get_client_update_time(client_id, height)
        .await?
        .nanoseconds())
}

pub async fn latest_height_and_time_ns<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
) -> Result<(PolkadotClientState, Height, u64)> {
    let cs = state.get_polkadot_client_state(client_id).await?;
    let height = polkadot_height(cs.latest_relay_block)?;
    let ns = consensus_time_ns(state, client_id, &height).await?;
    Ok((cs.clone(), height, ns))
}
