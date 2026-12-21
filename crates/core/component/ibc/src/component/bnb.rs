//! brinance: the BNB Chain (Parlia + fast finality) IBC client type `xx-bnbchain`.
//!
//! All verification lives in the in-repo `penumbra-ibc-client-bnb` crate
//! (`crates/util/ibc-client-bnb`);
//! this module only stores states, dispatches and adapts messages. Design and seams:
//! `docs/brinance-bnb-client.md`.
//!
//! - Client and consensus states are stored as protobuf `Any` at the standard ICS-24 paths,
//!   exactly as Tendermint states are, so the kind of a client is the type URL of its stored
//!   client state ([`ClientKindRead::client_kind`]).
//! - Heights are BSC block numbers, IBC revision number 0. The consensus state at `h` holds
//!   `stateRoot` of block `h`; proofs at `proof_height = h` are `eth_getProof` at block `h`.
//! - Host time: the Penumbra block timestamp, truncated to milliseconds.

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
use ibc_types::lightclients::tendermint::{
    client_state::{ClientState as TendermintClientState, TENDERMINT_CLIENT_STATE_TYPE_URL},
    TENDERMINT_CLIENT_TYPE,
};
use ibc_types::path::{ClientStatePath, ClientTypePath};
use penumbra_sdk_proto::{StateReadProto as _, StateWriteProto as _};
use prost::Message;

pub use penumbra_ibc_client_bnb::types::{
    ClientState as BnbClientState, ConsensusState as BnbConsensusState, Header as BnbHeader,
    MembershipProof as BnbMembershipProof, Misbehaviour as BnbMisbehaviour,
    CLIENT_STATE_TYPE_URL as BNB_CLIENT_STATE_TYPE_URL, CLIENT_TYPE as BNB_CLIENT_TYPE,
    CONSENSUS_STATE_TYPE_URL as BNB_CONSENSUS_STATE_TYPE_URL,
    HEADER_TYPE_URL as BNB_HEADER_TYPE_URL,
    MEMBERSHIP_PROOF_TYPE_URL as BNB_MEMBERSHIP_PROOF_TYPE_URL,
    MISBEHAVIOUR_TYPE_URL as BNB_MISBEHAVIOUR_TYPE_URL,
};

use crate::component::client::StateWriteExt as _;
use crate::component::client::{ClientStatus, ConsensusStateWriteExt as _, StateReadExt as _};
use crate::component::client_counter::ClientCounter;
use crate::component::proof_verification::calculate_block_delay;
use crate::component::HostInterface;
use crate::prefix::MerklePrefixExt as _;
use crate::IBC_COMMITMENT_PREFIX;

/// Commitment prefix the counterparty (yui-ibc-solidity) reports for its store. It is not part
/// of the I4 slot; a connection whose counterparty prefix differs is rejected (fail closed).
/// UNVERIFIED: yui v0.3.40 `getCommitmentPrefix()` returns `"ibc"` (Agent 3 to confirm).
pub const BNB_COUNTERPARTY_COMMITMENT_PREFIX: &[u8] = b"ibc";

/// Light client implementations compiled into `pd` (ported from the ibcv2 spike's
/// `LightClientKind`, `component/light_client.rs` at `6afcc4183`, plus the BNB variant).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightClientKind {
    Tendermint,
    Bnb,
}

impl LightClientKind {
    pub fn from_client_state_type_url(type_url: &str) -> Result<Self> {
        match type_url {
            TENDERMINT_CLIENT_STATE_TYPE_URL => Ok(Self::Tendermint),
            BNB_CLIENT_STATE_TYPE_URL => Ok(Self::Bnb),
            _ => anyhow::bail!("unsupported light client type {type_url:?}"),
        }
    }

    pub fn client_type(self) -> ClientType {
        match self {
            Self::Tendermint => ClientType::new(TENDERMINT_CLIENT_TYPE.to_string()),
            Self::Bnb => ClientType::new(BNB_CLIENT_TYPE.to_string()),
        }
    }
}

/// Read the kind of a stored client from the type URL of its stored client state.
#[async_trait]
pub trait ClientKindRead: StateRead {
    async fn client_kind(&self, client_id: &ClientId) -> Result<LightClientKind> {
        let any = self.get_client_state_any(client_id).await?;
        LightClientKind::from_client_state_type_url(&any.type_url)
    }

    /// The stored client state as `Any`, whatever its type.
    async fn get_client_state_any(&self, client_id: &ClientId) -> Result<Any> {
        self.get_proto::<Any>(
            &IBC_COMMITMENT_PREFIX.apply_string(ClientStatePath(client_id.clone()).to_string()),
        )
        .await?
        .with_context(|| format!("could not find client state for {client_id}"))
    }
}

impl<T: StateRead + ?Sized> ClientKindRead for T {}

/// The client id with counter `index`: the client counter is shared by all client types, so
/// look for a stored client type under each known prefix (Tendermint first). Falls back to the
/// Tendermint id when none exists (the old behaviour of the callers).
pub async fn client_id_at_index<S: StateRead + ?Sized>(state: &S, index: u64) -> Result<ClientId> {
    for kind in [LightClientKind::Tendermint, LightClientKind::Bnb] {
        let id = ClientId::new(kind.client_type(), index)?;
        if state.get_client_type(&id).await.is_ok() {
            return Ok(id);
        }
    }
    Ok(ClientId::new(
        LightClientKind::Tendermint.client_type(),
        index,
    )?)
}

// ------------------------------------------------------------------------------------------
// Any encoding

pub fn to_any<M: Message>(type_url: &str, m: &M) -> Any {
    Any {
        type_url: type_url.to_string(),
        value: m.encode_to_vec(),
    }
}

pub fn decode_any<M: Message + Default>(any: &Any, type_url: &str) -> Result<M> {
    anyhow::ensure!(
        any.type_url == type_url,
        "expected {type_url}, got {}",
        any.type_url
    );
    M::decode(any.value.as_slice()).with_context(|| format!("failed to decode {type_url}"))
}

pub fn is_bnb_client_state(any: &Any) -> bool {
    any.type_url == BNB_CLIENT_STATE_TYPE_URL
}
pub fn is_bnb_consensus_state(any: &Any) -> bool {
    any.type_url == BNB_CONSENSUS_STATE_TYPE_URL
}
pub fn is_bnb_header(any: &Any) -> bool {
    any.type_url == BNB_HEADER_TYPE_URL
}
pub fn is_bnb_misbehaviour(any: &Any) -> bool {
    any.type_url == BNB_MISBEHAVIOUR_TYPE_URL
}

/// IBC height of a BSC block number (revision 0).
pub fn bnb_height(h: u64) -> Result<Height> {
    Height::new(0, h).context("invalid BNB height")
}

fn bsc_number(h: &Height) -> Result<u64> {
    anyhow::ensure!(
        h.revision_number == 0,
        "BNB heights have revision number 0, got {}",
        h.revision_number
    );
    Ok(h.revision_height)
}

/// Penumbra block time in milliseconds since the Unix epoch.
pub fn time_ms(t: tendermint::Time) -> Result<u64> {
    let ns = t.unix_timestamp_nanos();
    anyhow::ensure!(ns >= 0, "block time before the Unix epoch");
    u64::try_from(ns / 1_000_000).context("block time out of range")
}

fn bnb_err(e: penumbra_ibc_client_bnb::Error) -> anyhow::Error {
    anyhow::anyhow!("BNB client: {e}")
}

/// Status of a BNB client at host time `now_ms` (strict expiry bound, the same one
/// `penumbra_ibc_client_bnb::verify::verify_header` applies to the trusted state).
pub fn status_at(cs: &BnbClientState, latest: &BnbConsensusState, now_ms: u64) -> ClientStatus {
    if cs.frozen {
        return ClientStatus::Frozen;
    }
    let expiry = latest
        .timestamp_ms
        .saturating_add(cs.trusting_period_secs.saturating_mul(1000));
    if now_ms >= expiry {
        return ClientStatus::Expired;
    }
    ClientStatus::Active
}

// ------------------------------------------------------------------------------------------
// Storage

#[async_trait]
pub trait BnbStateReadExt: StateRead {
    async fn get_bnb_client_state(&self, client_id: &ClientId) -> Result<BnbClientState> {
        let any = self.get_client_state_any(client_id).await?;
        decode_any(&any, BNB_CLIENT_STATE_TYPE_URL)
    }

    async fn get_bnb_consensus_state(
        &self,
        client_id: &ClientId,
        height: &Height,
    ) -> Result<BnbConsensusState> {
        bsc_number(height)?;
        let any = self
            .get_verified_consensus_state_any(height, client_id)
            .await?;
        decode_any(&any, BNB_CONSENSUS_STATE_TYPE_URL)
    }

    async fn get_bnb_consensus_state_opt(
        &self,
        client_id: &ClientId,
        height: &Height,
    ) -> Result<Option<BnbConsensusState>> {
        match self
            .get_verified_consensus_state_any_opt(height, client_id)
            .await?
        {
            None => Ok(None),
            Some(any) => Ok(Some(decode_any(&any, BNB_CONSENSUS_STATE_TYPE_URL)?)),
        }
    }

    /// Stored consensus states immediately below and above `height`.
    async fn bnb_neighbours(
        &self,
        client_id: &ClientId,
        height: &Height,
    ) -> Result<(Option<BnbConsensusState>, Option<BnbConsensusState>)> {
        let mut heights = self
            .get_verified_heights(client_id)
            .await?
            .map(|v| v.heights)
            .unwrap_or_default();
        heights.sort();
        let prev = match heights.iter().rev().find(|h| *h < height) {
            Some(h) => Some(self.get_bnb_consensus_state(client_id, h).await?),
            None => None,
        };
        let next = match heights.iter().find(|h| *h > height) {
            Some(h) => Some(self.get_bnb_consensus_state(client_id, h).await?),
            None => None,
        };
        Ok((prev, next))
    }

    async fn bnb_latest_consensus_state(
        &self,
        client_id: &ClientId,
        cs: &BnbClientState,
    ) -> Result<BnbConsensusState> {
        self.get_bnb_consensus_state(client_id, &bnb_height(cs.latest_height)?)
            .await
    }

    async fn bnb_client_status(&self, client_id: &ClientId, now: tendermint::Time) -> ClientStatus {
        let Ok(cs) = self.get_bnb_client_state(client_id).await else {
            return ClientStatus::Unknown;
        };
        if cs.frozen {
            return ClientStatus::Frozen;
        }
        let Ok(latest) = self.bnb_latest_consensus_state(client_id, &cs).await else {
            return ClientStatus::Expired;
        };
        let Ok(now_ms) = time_ms(now) else {
            return ClientStatus::Unknown;
        };
        status_at(&cs, &latest, now_ms)
    }
}

impl<T: StateRead + ?Sized> BnbStateReadExt for T {}

#[async_trait]
pub trait BnbStateWriteExt: StateWrite + Sized {
    fn put_bnb_client(&mut self, client_id: &ClientId, cs: &BnbClientState) {
        self.put_proto(
            IBC_COMMITMENT_PREFIX.apply_string(ClientTypePath(client_id.clone()).to_string()),
            BNB_CLIENT_TYPE.to_string(),
        );
        self.put_proto(
            IBC_COMMITMENT_PREFIX.apply_string(ClientStatePath(client_id.clone()).to_string()),
            to_any(BNB_CLIENT_STATE_TYPE_URL, cs),
        );
    }

    async fn put_bnb_consensus_state<HI: HostInterface>(
        &mut self,
        client_id: &ClientId,
        height: u64,
        cons: &BnbConsensusState,
    ) -> Result<()> {
        self.put_verified_consensus_state_any::<HI>(
            bnb_height(height)?,
            client_id.clone(),
            to_any(BNB_CONSENSUS_STATE_TYPE_URL, cons),
        )
        .await
    }
}

impl<T: StateWrite + Sized> BnbStateWriteExt for T {}

// ------------------------------------------------------------------------------------------
// ICS-02 handlers

fn bnb_client_type() -> ClientType {
    LightClientKind::Bnb.client_type()
}

/// Stateless checks of a create-client message carrying BNB states.
pub fn check_create_stateless(msg: &MsgCreateClient) -> Result<()> {
    let cs: BnbClientState = decode_any(&msg.client_state, BNB_CLIENT_STATE_TYPE_URL)?;
    let cons: BnbConsensusState = decode_any(&msg.consensus_state, BNB_CONSENSUS_STATE_TYPE_URL)?;
    validate_new_client(&cs, &cons)
}

/// Parameter checks of a new BNB client (host time checked separately).
pub fn validate_new_client(cs: &BnbClientState, cons: &BnbConsensusState) -> Result<()> {
    penumbra_ibc_client_bnb::fork::table(cs.chain_id).map_err(bnb_err)?;
    anyhow::ensure!(
        cs.fork_rules_version == penumbra_ibc_client_bnb::fork::FORK_RULES_VERSION,
        "fork_rules_version {} != compiled {}",
        cs.fork_rules_version,
        penumbra_ibc_client_bnb::fork::FORK_RULES_VERSION
    );
    anyhow::ensure!(
        cs.ibc_handler_address.len() == 20,
        "ibc_handler_address must be 20 bytes"
    );
    anyhow::ensure!(!cs.frozen, "new client must not be frozen");
    anyhow::ensure!(cs.latest_height > 0, "latest_height must be positive");
    anyhow::ensure!(
        cs.trusting_period_secs > 0,
        "trusting period must be positive"
    );
    anyhow::ensure!(cons.state_root.len() == 32, "state_root must be 32 bytes");
    anyhow::ensure!(
        cons.active_validator_set_hash.len() == 32 && cons.announced_validator_set_hash.len() == 32,
        "validator set hashes must be 32 bytes"
    );
    // the trusted state's era must be one the fork rules support (fails closed)
    penumbra_ibc_client_bnb::fork::rules_at(cs.chain_id, cons.timestamp_ms / 1000).map_err(bnb_err)?;
    Ok(())
}

pub async fn execute_create_client<S: StateWrite, HI: HostInterface>(
    mut state: S,
    msg: &MsgCreateClient,
) -> Result<()> {
    let cs: BnbClientState = decode_any(&msg.client_state, BNB_CLIENT_STATE_TYPE_URL)?;
    let cons: BnbConsensusState = decode_any(&msg.consensus_state, BNB_CONSENSUS_STATE_TYPE_URL)?;
    validate_new_client(&cs, &cons)?;

    let now_ms = time_ms(HI::get_block_timestamp(&state).await?)?;
    anyhow::ensure!(
        status_at(&cs, &cons, now_ms) == ClientStatus::Active,
        "consensus state is already outside the trusting period"
    );
    anyhow::ensure!(
        cons.timestamp_ms <= now_ms.saturating_add(cs.max_clock_drift_secs.saturating_mul(1000)),
        "consensus state is from the future"
    );

    let counter = state.client_counter().await?;
    let client_id = ClientId::new(bnb_client_type(), counter.0)?;
    tracing::info!(%client_id, chain_id = cs.chain_id, height = cs.latest_height, "creating BNB client");

    state.put_bnb_client(&client_id, &cs);
    state
        .put_bnb_consensus_state::<HI>(&client_id, cs.latest_height, &cons)
        .await
        .context("unable to put verified consensus state")?;
    state.put_client_counter(ClientCounter(counter.0 + 1));

    state.record(
        CreateClient {
            client_id,
            client_type: bnb_client_type(),
            consensus_height: bnb_height(cs.latest_height)?,
        }
        .into(),
    );
    Ok(())
}

fn record_freeze<S: StateWrite>(state: &mut S, client_id: &ClientId, cs: &BnbClientState) {
    state.put_bnb_client(client_id, &penumbra_ibc_client_bnb::misbehaviour::freeze(cs));
    state.record(
        ClientMisbehaviour {
            client_id: client_id.clone(),
            client_type: bnb_client_type(),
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
        state.client_kind(client_id).await? == LightClientKind::Bnb,
        "client {client_id} is not a BNB client"
    );
    let header: BnbHeader = decode_any(&msg.client_message, BNB_HEADER_TYPE_URL)?;
    let cs = state.get_bnb_client_state(client_id).await?;
    let now_ms = time_ms(HI::get_block_timestamp(&state).await?)?;

    let latest = state.bnb_latest_consensus_state(client_id, &cs).await?;
    match status_at(&cs, &latest, now_ms) {
        ClientStatus::Active => {}
        s => anyhow::bail!("client {client_id} is {s}"),
    }

    let trusted = state
        .get_bnb_consensus_state(client_id, &bnb_height(header.trusted_height)?)
        .await
        .context("no consensus state at the header's trusted height")?;
    let out = penumbra_ibc_client_bnb::verify::verify_header(&cs, &trusted, &header, now_ms).map_err(bnb_err)?;
    let height = bnb_height(out.height)?;

    // A consensus state already stored at this height: same → no-op, different → freeze.
    if let Some(stored) = state
        .get_bnb_consensus_state_opt(client_id, &height)
        .await?
    {
        match penumbra_ibc_client_bnb::misbehaviour::on_existing_height(&stored, &out.consensus_state) {
            penumbra_ibc_client_bnb::misbehaviour::ExistingHeight::Duplicate => {
                tracing::debug!(%client_id, %height, "duplicate BNB update");
                return Ok(());
            }
            penumbra_ibc_client_bnb::misbehaviour::ExistingHeight::Conflict => {
                tracing::warn!(%client_id, %height, "conflicting BNB consensus state: freezing client");
                record_freeze(&mut state, client_id, &cs);
                return Ok(());
            }
        }
    }
    // Out-of-order updates must keep BSC time strictly monotonic against stored neighbours.
    let (prev, next) = state.bnb_neighbours(client_id, &height).await?;
    let ts = out.consensus_state.timestamp_ms;
    if prev.map_or(false, |p| p.timestamp_ms >= ts) || next.map_or(false, |n| n.timestamp_ms <= ts)
    {
        tracing::warn!(%client_id, %height, "non-monotonic BNB timestamps: freezing client");
        record_freeze(&mut state, client_id, &cs);
        return Ok(());
    }

    let new_cs = penumbra_ibc_client_bnb::verify::apply_update(&cs, &out);
    state.put_bnb_client(client_id, &new_cs);
    state
        .put_bnb_consensus_state::<HI>(client_id, out.height, &out.consensus_state)
        .await?;
    state.record(
        UpdateClient {
            client_id: client_id.clone(),
            client_type: bnb_client_type(),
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
        state.client_kind(client_id).await? == LightClientKind::Bnb,
        "client {client_id} is not a BNB client"
    );
    let m: BnbMisbehaviour = decode_any(&msg.misbehaviour, BNB_MISBEHAVIOUR_TYPE_URL)?;
    let cs = state.get_bnb_client_state(client_id).await?;
    // Expired clients may still be frozen (same policy as the Tendermint handler).
    anyhow::ensure!(!cs.frozen, "client {client_id} is frozen");
    let h1 = m.header_1.as_ref().context("header_1 missing")?;
    let h2 = m.header_2.as_ref().context("header_2 missing")?;
    let t1 = state
        .get_bnb_consensus_state(client_id, &bnb_height(h1.trusted_height)?)
        .await?;
    let t2 = state
        .get_bnb_consensus_state(client_id, &bnb_height(h2.trusted_height)?)
        .await?;
    let now_ms = time_ms(HI::get_block_timestamp(&state).await?)?;
    let height = penumbra_ibc_client_bnb::misbehaviour::verify_misbehaviour(&cs, &t1, &t2, &m, now_ms)
        .map_err(bnb_err)?;
    tracing::warn!(%client_id, height, "valid BNB misbehaviour: freezing client");
    record_freeze(&mut state, client_id, &cs);
    Ok(())
}

// ------------------------------------------------------------------------------------------
// Proofs (I3, I4)

/// Unwrap a BNB `MembershipProof` from the ICS-23 envelope classic IBC messages carry
/// (`client-bnb-rs/src/envelope.rs`).
pub fn membership_proof_from_merkle(proof: &MerkleProof) -> Result<BnbMembershipProof> {
    use ics23::commitment_proof::Proof;
    anyhow::ensure!(
        proof.proofs.len() == 1,
        "BNB proof envelope must hold exactly one proof"
    );
    match &proof.proofs[0].proof {
        Some(Proof::Exist(e)) if e.leaf.is_none() && e.path.is_empty() => {
            penumbra_ibc_client_bnb::envelope::decode_exist(&e.key, &e.value).map_err(bnb_err)
        }
        _ => anyhow::bail!("BNB proof envelope must be a bare `exist` proof"),
    }
}

/// The relayer-side encoding, as an ibc-types `MerkleProof`.
pub fn merkle_from_membership_proof(p: &BnbMembershipProof) -> Result<MerkleProof> {
    use ibc_types::DomainType as _;
    MerkleProof::decode(penumbra_ibc_client_bnb::envelope::encode_ibc_proof(p).as_slice())
        .context("envelope does not decode as MerkleProof")
}

/// What a BNB proof must show at `path`.
pub enum Expected {
    /// stored word = keccak256(value) (I4)
    Member(Vec<u8>),
    /// slot empty (storage exclusion)
    Absent,
}

/// Verify a counterparty-state proof against the BNB client of `connection`, including the
/// connection delay (ICS-03; used for packet proofs, as for Tendermint clients).
///
/// `path` is the bare ICS-24 path (no prefix). Checks: client not frozen, proof height
/// revision 0 and <= latest height, a verified consensus state at that height, the
/// counterparty commitment prefix, the connection delay, then the account + storage proof.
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

/// As [`verify_proof`], without the connection delay check (handshake proofs; the Tendermint
/// channel/connection proof checks do not apply the delay either).
pub async fn verify_proof_without_delay<S: StateRead + ?Sized>(
    state: &S,
    connection: &ConnectionEnd,
    proof_height: &Height,
    proof: &MerkleProof,
    path: String,
    expected: Expected,
) -> Result<()> {
    let client_id = &connection.client_id;
    let cs = state.get_bnb_client_state(client_id).await?;
    anyhow::ensure!(!cs.frozen, "client is frozen");
    let h = bsc_number(proof_height)?;
    anyhow::ensure!(
        h <= cs.latest_height,
        "proof height {h} is above the client's latest height {}",
        cs.latest_height
    );
    anyhow::ensure!(
        connection.counterparty.prefix.key_prefix.as_slice() == BNB_COUNTERPARTY_COMMITMENT_PREFIX,
        "counterparty commitment prefix must be {:?}",
        String::from_utf8_lossy(BNB_COUNTERPARTY_COMMITMENT_PREFIX)
    );
    let cons = state
        .get_bnb_consensus_state(client_id, proof_height)
        .await?;
    let mp = membership_proof_from_merkle(proof)?;
    match expected {
        Expected::Member(value) => {
            penumbra_ibc_client_bnb::membership::verify_membership(&cs, &cons, &mp, path.as_bytes(), &value)
        }
        Expected::Absent => {
            penumbra_ibc_client_bnb::membership::verify_non_membership(&cs, &cons, &mp, path.as_bytes())
        }
    }
    .map_err(bnb_err)
    .with_context(|| format!("BNB proof for {path} at height {h}"))
}

/// ConnOpenTry/Ack/Confirm against a BNB client: the counterparty stored `expected` at
/// `connections/{counterparty_connection_id}` (I4; value = the protobuf `ConnectionEnd` bytes
/// Penumbra computes for Tendermint counterparties too). UNVERIFIED: yui stores
/// keccak256 of byte-identical encoding.
pub async fn verify_connection_end<S: StateRead + ?Sized>(
    state: &S,
    local: &ConnectionEnd,
    proof_height: &Height,
    proof: &MerkleProof,
    counterparty_connection_id: &ibc_types::core::connection::ConnectionId,
    expected: &ConnectionEnd,
) -> Result<()> {
    // same encoding as proof_verification::verify_connection_state (Tendermint path)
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

/// BNB time (ns) of the verified consensus state at `height`.
pub async fn consensus_time_ns<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
    height: &Height,
) -> Result<u64> {
    let cons = state.get_bnb_consensus_state(client_id, height).await?;
    cons.timestamp_ms
        .checked_mul(1_000_000)
        .context("timestamp overflow")
}

/// Latest height and latest consensus timestamp (ns) of a BNB client, for packet timeouts.
pub async fn latest_height_and_time_ns<S: StateRead + ?Sized>(
    state: &S,
    client_id: &ClientId,
) -> Result<(BnbClientState, Height, u64)> {
    let cs = state.get_bnb_client_state(client_id).await?;
    let latest = state.bnb_latest_consensus_state(client_id, &cs).await?;
    let ns = latest
        .timestamp_ms
        .checked_mul(1_000_000)
        .context("timestamp overflow")?;
    Ok((cs.clone(), bnb_height(cs.latest_height)?, ns))
}
