//! brinance: the `xx-bnbchain` IBC client type, driven through Penumbra's IBC action handlers
//! (`IbcRelayWithHandlers::check_stateless / check_historical / check_and_execute`, the same
//! path `pd` runs) on a cnidarium `StateDelta`.
//!
//! Real data: Chapel headers and the WBNB `eth_getProof` vector (`tests/data/bnb_chapel`).
//! The packet recv/ack/timeout tests use SYNTHETIC single-leaf tries under a consensus state
//! written directly to storage: no yui IBC handler exists on Chapel yet, so no real IBC
//! commitment slot can be proven. The I4 slot derivation and the MPT/RLP code are the real ones.

mod bnb_support;

use anyhow::Result;
use async_trait::async_trait;
use bnb_support::*;
use cnidarium::{ArcStateDeltaExt, StateDelta, StateRead, StateWrite};
use ibc_types::core::channel::{
    channel::{Order, State as ChannelState},
    msgs::{
        MsgAcknowledgement, MsgChannelCloseConfirm, MsgChannelCloseInit, MsgChannelOpenAck,
        MsgChannelOpenConfirm, MsgChannelOpenInit, MsgChannelOpenTry, MsgRecvPacket, MsgTimeout,
    },
    packet::Sequence,
    ChannelEnd, ChannelId, Counterparty as ChanCounterparty, Packet, PortId, TimeoutHeight,
    Version as ChannelVersion,
};
use ibc_types::core::client::{
    msgs::{MsgCreateClient, MsgSubmitMisbehaviour, MsgUpdateClient},
    ClientId, Height,
};
use ibc_types::core::commitment::MerklePrefix;
use ibc_types::core::connection::{
    ConnectionEnd, ConnectionId, Counterparty as ConnCounterparty, State as ConnectionState,
    Version as ConnectionVersion,
};
use ibc_types::timestamp::Timestamp;
use penumbra_sdk_ibc::component::app_handler::{AppHandler, AppHandlerCheck, AppHandlerExecute};
use penumbra_sdk_ibc::component::bnb::{self, BnbStateReadExt as _, BnbStateWriteExt as _};
use penumbra_sdk_ibc::component::{
    ChannelStateReadExt as _, ChannelStateWriteExt as _, ClientStateReadExt as _, ClientStatus,
    ConnectionStateWriteExt as _, HostInterface,
};
use penumbra_sdk_ibc::{IbcRelay, IbcRelayWithHandlers, StateWriteExt as _};
use penumbra_sdk_sct::component::clock::{EpochManager as _, EpochRead as _};
use penumbra_sdk_sct::epoch::Epoch;
use sha2::{Digest, Sha256};
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------
// harness

struct MockHost;

#[async_trait]
impl HostInterface for MockHost {
    async fn get_chain_id<S: StateRead>(_state: S) -> Result<String> {
        Ok("penumbra-testnet-brinance-1".to_string())
    }
    async fn get_revision_number<S: StateRead>(_state: S) -> Result<u64> {
        Ok(1)
    }
    async fn get_block_height<S: StateRead>(state: S) -> Result<u64> {
        state.get_block_height().await
    }
    async fn get_block_timestamp<S: StateRead>(state: S) -> Result<tendermint::Time> {
        state.get_current_block_timestamp().await
    }
}

struct MockApp;

#[async_trait]
impl AppHandlerCheck for MockApp {
    async fn chan_open_init_check<S: StateRead>(_: S, _: &MsgChannelOpenInit) -> Result<()> {
        Ok(())
    }
    async fn chan_open_try_check<S: StateRead>(_: S, _: &MsgChannelOpenTry) -> Result<()> {
        Ok(())
    }
    async fn chan_open_ack_check<S: StateRead>(_: S, _: &MsgChannelOpenAck) -> Result<()> {
        Ok(())
    }
    async fn chan_open_confirm_check<S: StateRead>(_: S, _: &MsgChannelOpenConfirm) -> Result<()> {
        Ok(())
    }
    async fn chan_close_confirm_check<S: StateRead>(
        _: S,
        _: &MsgChannelCloseConfirm,
    ) -> Result<()> {
        Ok(())
    }
    async fn chan_close_init_check<S: StateRead>(_: S, _: &MsgChannelCloseInit) -> Result<()> {
        Ok(())
    }
    async fn recv_packet_check<S: StateRead>(_: S, _: &MsgRecvPacket) -> Result<()> {
        Ok(())
    }
    async fn timeout_packet_check<S: StateRead>(_: S, _: &MsgTimeout) -> Result<()> {
        Ok(())
    }
    async fn acknowledge_packet_check<S: StateRead>(_: S, _: &MsgAcknowledgement) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl AppHandlerExecute for MockApp {
    async fn chan_open_init_execute<S: StateWrite>(_: S, _: &MsgChannelOpenInit) {}
    async fn chan_open_try_execute<S: StateWrite>(_: S, _: &MsgChannelOpenTry) {}
    async fn chan_open_ack_execute<S: StateWrite>(_: S, _: &MsgChannelOpenAck) {}
    async fn chan_open_confirm_execute<S: StateWrite>(_: S, _: &MsgChannelOpenConfirm) {}
    async fn chan_close_confirm_execute<S: StateWrite>(_: S, _: &MsgChannelCloseConfirm) {}
    async fn chan_close_init_execute<S: StateWrite>(_: S, _: &MsgChannelCloseInit) {}
    async fn recv_packet_execute<S: StateWrite>(_: S, _: &MsgRecvPacket) -> Result<()> {
        Ok(())
    }
    async fn timeout_packet_execute<S: StateWrite>(_: S, _: &MsgTimeout) -> Result<()> {
        Ok(())
    }
    async fn acknowledge_packet_execute<S: StateWrite>(_: S, _: &MsgAcknowledgement) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl penumbra_sdk_ibc::component::v2::AppHandlerV2 for MockApp {
    fn handles_port_v2(_port: &str) -> bool {
        false
    }
    async fn recv_payload_v2<S: StateWrite>(
        _: S,
        _: &penumbra_sdk_ibc::v2::Packet,
        _: &penumbra_sdk_ibc::v2::Payload,
    ) -> Result<Vec<u8>> {
        anyhow::bail!("unused in v1 bnb_client test")
    }
    async fn acknowledge_payload_v2<S: StateWrite>(
        _: S,
        _: &penumbra_sdk_ibc::v2::Packet,
        _: &penumbra_sdk_ibc::v2::Payload,
        _: &[u8],
    ) -> Result<()> {
        Ok(())
    }
    async fn timeout_payload_v2<S: StateWrite>(
        _: S,
        _: &penumbra_sdk_ibc::v2::Packet,
        _: &penumbra_sdk_ibc::v2::Payload,
    ) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl AppHandler for MockApp {}

type State = Arc<StateDelta<()>>;

fn tm_time(ms: u64) -> tendermint::Time {
    tendermint::Time::from_unix_timestamp((ms / 1000) as i64, ((ms % 1000) * 1_000_000) as u32)
        .unwrap()
}

/// Penumbra state at block `height` with block time `now_ms`, IBC enabled.
fn new_state(now_ms: u64) -> State {
    let mut state = Arc::new(StateDelta::new(()));
    set_block(&mut state, 10, now_ms);
    let mut tx = state.try_begin_transaction().unwrap();
    tx.put_ibc_params(penumbra_sdk_ibc::params::IBCParameters {
        ibc_enabled: true,
        inbound_ics20_transfers_enabled: true,
        outbound_ics20_transfers_enabled: true,
    });
    tx.apply();
    state
}

fn set_block(state: &mut State, height: u64, now_ms: u64) {
    let mut tx = state.try_begin_transaction().unwrap();
    tx.put_block_height(height);
    tx.put_block_timestamp(height, tm_time(now_ms));
    tx.put_epoch_by_height(
        height,
        Epoch {
            index: 0,
            start_height: 0,
        },
    );
    tx.apply();
}

async fn exec(state: &mut State, relay: IbcRelay) -> Result<()> {
    let a = IbcRelayWithHandlers::<MockApp, MockHost>::new(relay);
    a.check_stateless(()).await?;
    a.check_historical(state.clone()).await?;
    let mut tx = state.try_begin_transaction().unwrap();
    a.check_and_execute(&mut tx).await?;
    tx.apply();
    Ok(())
}

fn create_msg(cs: &bnb::BnbClientState, cons: &bnb::BnbConsensusState) -> IbcRelay {
    IbcRelay::CreateClient(MsgCreateClient {
        client_state: bnb::to_any(bnb::BNB_CLIENT_STATE_TYPE_URL, cs),
        consensus_state: bnb::to_any(bnb::BNB_CONSENSUS_STATE_TYPE_URL, cons),
        signer: "relayer".to_string(),
    })
}

fn update_msg(client_id: &ClientId, h: &bnb::BnbHeader) -> IbcRelay {
    IbcRelay::UpdateClient(MsgUpdateClient {
        client_id: client_id.clone(),
        client_message: bnb::to_any(bnb::BNB_HEADER_TYPE_URL, h),
        signer: "relayer".to_string(),
    })
}

fn client0() -> ClientId {
    ClientId::new(bnb::LightClientKind::Bnb.client_type(), 0).unwrap()
}

fn h(n: u64) -> Height {
    bnb::bnb_height(n).unwrap()
}

async fn create(state: &mut State, c: &Chapel, handler: [u8; 20]) -> Result<ClientId> {
    exec(
        state,
        create_msg(&c.client_state(handler), &c.bootstrap_consensus_state()),
    )
    .await?;
    Ok(client0())
}

async fn status(state: &State, id: &ClientId) -> ClientStatus {
    let now = state.get_current_block_timestamp().await.unwrap();
    state.get_client_status(id, now).await
}

// ---------------------------------------------------------------------------------------------
// real-data tests

/// Create from the recorded Chapel trust root; update in two partial catch-up steps across the
/// two recorded epoch boundaries (E1, then E2 -> T); then to the getproof block, and verify the
/// recorded WBNB storage proof against the consensus state read back from Penumbra storage.
#[tokio::test]
async fn bnb_create_update_two_steps_and_storage_proof() -> Result<()> {
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    // test-only client state: ibc_handler_address = WBNB, since no yui handler exists on Chapel
    let id = create(&mut state, &c, c.wbnb()).await?;
    assert_eq!(id.as_str(), "xx-bnbchain-0");
    assert_eq!(
        state.get_client_type(&id).await?.as_str(),
        bnb::BNB_CLIENT_TYPE
    );
    assert_eq!(state.client_counter().await?.0, 1);
    assert_eq!(status(&state, &id).await, ClientStatus::Active);

    // step 1: TRUSTED -> E1 (stops at an epoch block)
    exec(&mut state, update_msg(&id, &c.step1())).await?;
    assert_eq!(state.get_bnb_client_state(&id).await?.latest_height, E1);
    let at_e1 = state.get_bnb_consensus_state(&id, &h(E1)).await?;
    assert_eq!(at_e1.state_root, hb(&c.by_num[&E1]["stateRoot"]));
    assert_eq!(at_e1.announced_validator_set_hash, c.set_hash(E1));
    assert_eq!(
        at_e1.active_validator_set_hash,
        c.set_hash(PREV_EPOCH),
        "switch is at E1+40"
    );

    // step 2: E1 -> E2 -> T
    exec(&mut state, update_msg(&id, &c.step2())).await?;
    assert_eq!(state.get_bnb_client_state(&id).await?.latest_height, TARGET);
    let at_t = state.get_bnb_consensus_state(&id, &h(TARGET)).await?;
    assert_eq!(at_t.state_root, hb(&c.by_num[&TARGET]["stateRoot"]));
    assert_eq!(at_t.active_validator_set_hash, c.set_hash(E2));
    assert_eq!(at_t.announced_validator_set_hash, c.set_hash(E2));

    // a duplicate update is a no-op, not a freeze
    exec(&mut state, update_msg(&id, &c.step2())).await?;
    assert_eq!(status(&state, &id).await, ClientStatus::Active);

    // step 3: T -> PROOF_BLOCK
    exec(&mut state, update_msg(&id, &c.step3())).await?;
    let at_p = state.get_bnb_consensus_state(&id, &h(PROOF_BLOCK)).await?;
    assert_eq!(c.header(PROOF_BLOCK).hash.to_vec(), c.getproof_hash());
    assert_eq!(
        at_p.state_root,
        c.getproof_state_root(),
        "verified state root = getproof header's"
    );

    // the recorded storage proof under the verified, stored state root
    let root: [u8; 32] = at_p.state_root.clone().try_into().unwrap();
    let (slot, value, proof) = c.storage_entry(0);
    let word = penumbra_ibc_client_bnb::membership::verify_slot(&root, &c.wbnb(), &slot, &proof).unwrap();
    let mut want = [0u8; 32];
    want[32 - value.len()..].copy_from_slice(&value);
    assert_eq!(word, want);
    assert_ne!(word, [0u8; 32]);
    let (slot_absent, value_absent, proof_absent) = c.storage_entry(1);
    assert!(value_absent.iter().all(|b| *b == 0));
    let word =
        penumbra_ibc_client_bnb::membership::verify_slot(&root, &c.wbnb(), &slot_absent, &proof_absent).unwrap();
    assert_eq!(word, [0u8; 32]);

    // the same proof bytes survive the classic-IBC MerkleProof envelope
    let merkle = bnb::merkle_from_membership_proof(&proof)?;
    let raw = ibc_proto::ibc::core::channel::v1::MsgRecvPacket {
        packet: None,
        proof_commitment:
            <ibc_types::core::commitment::MerkleProof as ibc_types::DomainType>::encode_to_vec(
                &merkle,
            ),
        proof_height: None,
        signer: String::new(),
    };
    let decoded = <ibc_types::core::commitment::MerkleProof as ibc_types::DomainType>::decode(
        raw.proof_commitment.as_slice(),
    )?;
    assert_eq!(bnb::membership_proof_from_merkle(&decoded)?, proof);

    // pd-level verify through the BNB client: the WBNB proof is for slot 3's mapping, not for
    // any I4 commitment slot, so an IBC path must fail inside the trie/value check (not decode).
    let conn = connection(&id);
    let err = bnb::verify_proof_without_delay(
        &state,
        &conn,
        &h(PROOF_BLOCK),
        &merkle,
        "commitments/ports/transfer/channels/channel-0/sequences/1".to_string(),
        bnb::Expected::Member(vec![1]),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("BNB client: Proof"), "{err:#}");

    assert_eq!(status(&state, &id).await, ClientStatus::Active);
    Ok(())
}

#[tokio::test]
async fn bnb_create_rejects_unknown_chain_id() -> Result<()> {
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    let mut cs = c.client_state([0x11; 20]);
    cs.chain_id = 98;
    let err = exec(&mut state, create_msg(&cs, &c.bootstrap_consensus_state()))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("UnsupportedChainId"), "{err:#}");
    assert_eq!(state.client_counter().await?.0, 0);
    Ok(())
}

/// A client created with mainnet's chain id cannot be updated with Chapel headers: the seal
/// hash commits to the chain id, so the recovered signer is not the coinbase.
#[tokio::test]
async fn bnb_update_rejects_wrong_chain_id() -> Result<()> {
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    let mut cs = c.client_state([0x11; 20]);
    cs.chain_id = 56;
    exec(&mut state, create_msg(&cs, &c.bootstrap_consensus_state())).await?;
    let err = exec(&mut state, update_msg(&client0(), &c.step1()))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("Seal"), "{err:#}");
    assert_eq!(
        state.get_bnb_client_state(&client0()).await?.latest_height,
        TRUSTED
    );
    Ok(())
}

/// Re-encode the attestation in a header's extraData.
fn with_attestation(raw: &[u8], f: impl Fn(&mut penumbra_ibc_client_bnb::header::VoteAttestation)) -> Vec<u8> {
    let hd = penumbra_ibc_client_bnb::header::BscHeader::decode(raw).unwrap();
    let mut a = hd.attestation(EPOCH).unwrap().unwrap();
    let start = 32
        + hd.validator_section(EPOCH)
            .unwrap()
            .map(|s| s.len())
            .unwrap_or(0);
    let end = hd.extra.len() - 65;
    f(&mut a);
    let mut extra = hd.extra[..start].to_vec();
    extra.extend(a.encode());
    extra.extend_from_slice(&hd.extra[end..]);
    let items = penumbra_ibc_client_bnb::rlp::decode_list(raw).unwrap();
    let mut parts: Vec<Vec<u8>> = items.iter().map(|r| r.raw.to_vec()).collect();
    parts[12] = penumbra_ibc_client_bnb::rlp::encode_bytes(&extra);
    penumbra_ibc_client_bnb::rlp::encode_list(&parts)
}

#[tokio::test]
async fn bnb_update_rejects_under_quorum_attestation() -> Result<()> {
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    let id = create(&mut state, &c, [0x11; 20]).await?;
    let mut msg = c.step1();
    let set = penumbra_ibc_client_bnb::validator_set::ValidatorSet::decode(&c.set_bytes(PREV_EPOCH)).unwrap();
    let (n, q) = (set.len(), set.quorum());
    let seg = msg.segments.last_mut().unwrap();
    let k = seg.headers.len() - 1; // the carrier of Source = E1, Target = E1+1
    seg.headers[k] = with_attestation(&seg.headers[k], |a| {
        let mut kept = 0;
        let mut bits = 0u64;
        for i in 0..n {
            if a.vote_address_set >> i & 1 == 1 && kept < q - 1 {
                bits |= 1 << i;
                kept += 1;
            }
        }
        a.vote_address_set = bits;
    });
    let err = exec(&mut state, update_msg(&id, &msg)).await.unwrap_err();
    assert!(format!("{err:#}").contains("QuorumNotMet"), "{err:#}");
    assert_eq!(
        state.get_bnb_client_state(&id).await?.latest_height,
        TRUSTED
    );
    Ok(())
}

#[tokio::test]
async fn bnb_expired_client_rejects_updates() -> Result<()> {
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    let id = create(&mut state, &c, [0x11; 20]).await?;
    assert_eq!(status(&state, &id).await, ClientStatus::Active);
    // exactly at expiry (strict bound): trusted.ts + trusting period
    let expiry = c.ts_ms(TRUSTED) + 172_800 * 1000;
    set_block(&mut state, 11, expiry - 1);
    assert_eq!(status(&state, &id).await, ClientStatus::Active);
    set_block(&mut state, 12, expiry);
    assert_eq!(status(&state, &id).await, ClientStatus::Expired);
    let err = exec(&mut state, update_msg(&id, &c.step1()))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("Expired"), "{err:#}");
    // a client cannot be created already expired either
    let err = exec(
        &mut state,
        create_msg(&c.client_state([0x11; 20]), &c.bootstrap_consensus_state()),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("trusting period"), "{err:#}");
    Ok(())
}

#[tokio::test]
async fn bnb_misbehaviour_same_block_is_rejected() -> Result<()> {
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    let id = create(&mut state, &c, [0x11; 20]).await?;
    let m = bnb::BnbMisbehaviour {
        header_1: Some(c.step1()),
        header_2: Some(c.step1()),
    };
    let err = exec(
        &mut state,
        IbcRelay::SubmitMisbehavior(MsgSubmitMisbehaviour {
            client_id: id.clone(),
            misbehaviour: bnb::to_any(bnb::BNB_MISBEHAVIOUR_TYPE_URL, &m),
            signer: "relayer".to_string(),
        }),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("same block"), "{err:#}");
    assert_eq!(status(&state, &id).await, ClientStatus::Active);
    Ok(())
}

/// A BNB header cannot update a Tendermint client and vice versa (kind check).
#[tokio::test]
async fn bnb_header_for_unknown_client_is_rejected() -> Result<()> {
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    let err = exec(&mut state, update_msg(&client0(), &c.step1()))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("could not find client state"),
        "{err:#}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// packet paths (SYNTHETIC tries, see module docs)

const HANDLER: [u8; 20] = [0x42; 20];
/// Height of the synthetic consensus state (below the client's latest height).
const SYN_HEIGHT: u64 = TRUSTED - 1;

fn connection(client_id: &ClientId) -> ConnectionEnd {
    ConnectionEnd {
        state: ConnectionState::Open,
        client_id: client_id.clone(),
        counterparty: ConnCounterparty {
            // Penumbra's client on BNB (Agent 1); any id, it is not checked here
            client_id: "xx-penumbra-0".parse().unwrap(),
            connection_id: Some(ConnectionId::new(0)),
            prefix: MerklePrefix {
                key_prefix: b"ibc".to_vec(),
            },
        },
        versions: vec![ConnectionVersion::default()],
        delay_period: std::time::Duration::from_secs(0),
    }
}

/// Client (real bootstrap), connection-0 and channel-0 (unordered, transfer) on Penumbra.
async fn packet_setup(state: &mut State, c: &Chapel) -> Result<ClientId> {
    let id = create(state, c, HANDLER).await?;
    let mut tx = state.try_begin_transaction().unwrap();
    tx.put_new_connection(&ConnectionId::new(0), connection(&id))
        .await?;
    tx.put_channel(
        &ChannelId::new(0),
        &PortId::transfer(),
        ChannelEnd {
            state: ChannelState::Open,
            ordering: Order::Unordered,
            remote: ChanCounterparty::new(PortId::transfer(), Some(ChannelId::new(0))),
            connection_hops: vec![ConnectionId::new(0)],
            version: ChannelVersion::new("ics20-1".to_string()),
            upgrade_sequence: 0,
        },
    );
    tx.apply();
    Ok(id)
}

/// SYNTHETIC: write a consensus state with `root` at SYN_HEIGHT, bypassing verification.
async fn put_synthetic_root(state: &mut State, id: &ClientId, root: [u8; 32], ts_ms: u64) {
    let mut tx = state.try_begin_transaction().unwrap();
    tx.put_bnb_consensus_state::<MockHost>(
        id,
        SYN_HEIGHT,
        &bnb::BnbConsensusState {
            state_root: root.to_vec(),
            timestamp_ms: ts_ms,
            active_validator_set_hash: vec![0; 32],
            announced_validator_set_hash: vec![0; 32],
        },
    )
    .await
    .unwrap();
    tx.apply();
}

/// I4 packet commitment value, computed independently of pd's `commit_packet`:
/// sha256(timeoutTimestamp ‖ revNumber ‖ revHeight ‖ sha256(data)), big-endian u64s.
fn i4_packet_commitment(p: &Packet) -> Vec<u8> {
    let (rn, rh) = match p.timeout_height_on_b {
        TimeoutHeight::Never => (0, 0),
        TimeoutHeight::At(h) => (h.revision_number, h.revision_height),
    };
    let mut b = vec![];
    b.extend_from_slice(&p.timeout_timestamp_on_b.nanoseconds().to_be_bytes());
    b.extend_from_slice(&rn.to_be_bytes());
    b.extend_from_slice(&rh.to_be_bytes());
    b.extend_from_slice(&Sha256::digest(&p.data));
    Sha256::digest(&b).to_vec()
}

fn word_of(value: &[u8]) -> [u8; 32] {
    penumbra_ibc_client_bnb::keccak256(value)
}

/// BNB -> Penumbra packet on channel-0.
fn inbound_packet(seq: u64, timeout_ns: u64) -> Packet {
    Packet {
        sequence: Sequence(seq),
        port_on_a: PortId::transfer(),
        chan_on_a: ChannelId::new(0),
        port_on_b: PortId::transfer(),
        chan_on_b: ChannelId::new(0),
        data: br#"{"denom":"0xae13d989dac2f0debff460ac112a837c89baa7cd","amount":"1","sender":"0x0000000000000000000000000000000000000001","receiver":"penumbra1test"}"#.to_vec(),
        timeout_height_on_b: TimeoutHeight::Never,
        timeout_timestamp_on_b: Timestamp::from_nanoseconds(timeout_ns).unwrap(),
    }
}

fn recv_msg(p: Packet, proof: &bnb::BnbMembershipProof) -> IbcRelay {
    IbcRelay::RecvPacket(MsgRecvPacket {
        packet: p,
        proof_commitment_on_a: bnb::merkle_from_membership_proof(proof).unwrap(),
        proof_height_on_a: h(SYN_HEIGHT),
        signer: "relayer".to_string(),
    })
}

#[tokio::test]
async fn bnb_recv_packet_with_storage_proof() -> Result<()> {
    let c = Chapel::load();
    let now = c.now_ms();
    let mut state = new_state(now);
    let id = packet_setup(&mut state, &c).await?;

    let p = inbound_packet(1, (now + 3_600_000) * 1_000_000);
    let path = "commitments/ports/transfer/channels/channel-0/sequences/1";
    let slot = penumbra_ibc_client_bnb::membership::commitment_slot(path.as_bytes());
    let (root, proof) = synthetic_state(&HANDLER, &slot, &word_of(&i4_packet_commitment(&p)));
    put_synthetic_root(&mut state, &id, root, c.ts_ms(TRUSTED) - 450).await;

    // tampered packet data: commitment mismatch
    let mut bad = p.clone();
    bad.data.push(b' ');
    let err = exec(&mut state, recv_msg(bad, &proof)).await.unwrap_err();
    assert!(format!("{err:#}").contains("ProofValueMismatch"), "{err:#}");

    // wrong counterparty sequence: different slot, the proof does not cover it
    let mut other = p.clone();
    other.sequence = Sequence(2);
    assert!(exec(&mut state, recv_msg(other, &proof)).await.is_err());

    exec(&mut state, recv_msg(p.clone(), &proof)).await?;
    assert!(state.seen_packet(&p).await?, "receipt written");
    // replay rejected
    assert!(exec(&mut state, recv_msg(p, &proof)).await.is_err());
    Ok(())
}

/// Penumbra -> BNB packet already committed on Penumbra.
async fn outbound_committed(state: &mut State, timeout_ns: u64) -> Packet {
    let p = Packet {
        sequence: Sequence(1),
        port_on_a: PortId::transfer(),
        chan_on_a: ChannelId::new(0),
        port_on_b: PortId::transfer(),
        chan_on_b: ChannelId::new(0),
        data: br#"{"denom":"upenumbra","amount":"1","sender":"penumbra1test","receiver":"0x0000000000000000000000000000000000000001"}"#.to_vec(),
        timeout_height_on_b: TimeoutHeight::Never,
        timeout_timestamp_on_b: Timestamp::from_nanoseconds(timeout_ns).unwrap(),
    };
    let mut tx = state.try_begin_transaction().unwrap();
    tx.put_packet_commitment(&p);
    tx.apply();
    p
}

#[tokio::test]
async fn bnb_acknowledge_packet_with_storage_proof() -> Result<()> {
    let c = Chapel::load();
    let now = c.now_ms();
    let mut state = new_state(now);
    let id = packet_setup(&mut state, &c).await?;
    let p = outbound_committed(&mut state, (now + 3_600_000) * 1_000_000).await;

    let ack = br#"{"result":"AQ=="}"#.to_vec();
    let path = "acks/ports/transfer/channels/channel-0/sequences/1";
    let slot = penumbra_ibc_client_bnb::membership::commitment_slot(path.as_bytes());
    let (root, proof) = synthetic_state(&HANDLER, &slot, &word_of(&Sha256::digest(&ack)));
    put_synthetic_root(&mut state, &id, root, c.ts_ms(TRUSTED) - 450).await;

    let msg = |ack: Vec<u8>| {
        IbcRelay::Acknowledgement(MsgAcknowledgement {
            packet: p.clone(),
            acknowledgement: ack,
            proof_acked_on_b: bnb::merkle_from_membership_proof(&proof).unwrap(),
            proof_height_on_b: h(SYN_HEIGHT),
            signer: "relayer".to_string(),
        })
    };
    let err = exec(&mut state, msg(br#"{"error":"x"}"#.to_vec()))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("ProofValueMismatch"), "{err:#}");
    exec(&mut state, msg(ack)).await?;
    assert!(
        state.get_packet_commitment(&p).await?.is_none(),
        "commitment cleared"
    );
    Ok(())
}

#[tokio::test]
async fn bnb_timeout_packet_with_receipt_absence_proof() -> Result<()> {
    let c = Chapel::load();
    let now = c.now_ms();
    let mut state = new_state(now);
    let id = packet_setup(&mut state, &c).await?;
    // timed out on BNB: timeout before the client's latest BNB time (TRUSTED)
    let p = outbound_committed(&mut state, (c.ts_ms(TRUSTED) - 60_000) * 1_000_000).await;

    let path = "receipts/ports/transfer/channels/channel-0/sequences/1";
    let receipt_slot = penumbra_ibc_client_bnb::membership::commitment_slot(path.as_bytes());
    let other_slot = penumbra_ibc_client_bnb::membership::commitment_slot(
        b"receipts/ports/transfer/channels/channel-0/sequences/2",
    );
    let msg = |proof: &bnb::BnbMembershipProof| {
        IbcRelay::Timeout(MsgTimeout {
            packet: p.clone(),
            next_seq_recv_on_b: Sequence(1),
            proof_unreceived_on_b: bnb::merkle_from_membership_proof(proof).unwrap(),
            proof_height_on_b: h(SYN_HEIGHT),
            signer: "relayer".to_string(),
        })
    };

    // receipt present (yui stores keccak256(0x01)): absence proof must fail
    let (root_present, proof_present) = synthetic_state(&HANDLER, &receipt_slot, &word_of(&[1]));
    put_synthetic_root(&mut state, &id, root_present, c.ts_ms(TRUSTED) - 450).await;
    let err = exec(&mut state, msg(&proof_present)).await.unwrap_err();
    assert!(format!("{err:#}").contains("ProofValueMismatch"), "{err:#}");

    // receipt absent (the trie holds only another slot): exclusion proof
    let mut state = new_state(now);
    let id = packet_setup(&mut state, &c).await?;
    let p2 = outbound_committed(&mut state, (c.ts_ms(TRUSTED) - 60_000) * 1_000_000).await;
    assert_eq!(p2, p);
    let (root_absent, proof_absent) = synthetic_state(&HANDLER, &other_slot, &word_of(&[1]));
    put_synthetic_root(&mut state, &id, root_absent, c.ts_ms(TRUSTED) - 450).await;
    exec(&mut state, msg(&proof_absent)).await?;
    assert!(
        state.get_packet_commitment(&p).await?.is_none(),
        "commitment cleared"
    );
    Ok(())
}

#[tokio::test]
async fn bnb_timeout_rejected_before_counterparty_time() -> Result<()> {
    let c = Chapel::load();
    let now = c.now_ms();
    let mut state = new_state(now);
    let id = packet_setup(&mut state, &c).await?;
    // timeout after the client's latest BNB time: not timed out yet
    let p = outbound_committed(&mut state, (c.ts_ms(TRUSTED) + 60_000) * 1_000_000).await;
    let other_slot = penumbra_ibc_client_bnb::membership::commitment_slot(b"unrelated");
    let (root, proof) = synthetic_state(&HANDLER, &other_slot, &word_of(&[1]));
    put_synthetic_root(&mut state, &id, root, c.ts_ms(TRUSTED) - 450).await;
    let err = exec(
        &mut state,
        IbcRelay::Timeout(MsgTimeout {
            packet: p,
            next_seq_recv_on_b: Sequence(1),
            proof_unreceived_on_b: bnb::merkle_from_membership_proof(&proof)?,
            proof_height_on_b: h(SYN_HEIGHT),
            signer: "relayer".to_string(),
        }),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("has not timed out"), "{err:#}");
    Ok(())
}

/// A conflicting consensus state at a height freezes the client (through the real update
/// handler); a frozen client rejects updates and proofs.
#[tokio::test]
async fn bnb_frozen_client_rejects_updates_and_proofs() -> Result<()> {
    let c = Chapel::load();
    let now = c.now_ms();
    let mut state = new_state(now);
    let id = packet_setup(&mut state, &c).await?;

    // packet + proof that would verify (as in bnb_recv_packet_with_storage_proof)
    let p = inbound_packet(1, (now + 3_600_000) * 1_000_000);
    let slot = penumbra_ibc_client_bnb::membership::commitment_slot(
        b"commitments/ports/transfer/channels/channel-0/sequences/1",
    );
    let (root, proof) = synthetic_state(&HANDLER, &slot, &word_of(&i4_packet_commitment(&p)));
    put_synthetic_root(&mut state, &id, root, c.ts_ms(TRUSTED) - 450).await;

    // SYNTHETIC conflicting state at E1, then the real update to E1 finds the conflict
    let mut fake = c.bootstrap_consensus_state();
    fake.state_root = vec![0xee; 32];
    let mut tx = state.try_begin_transaction().unwrap();
    tx.put_bnb_consensus_state::<MockHost>(&id, E1, &fake)
        .await?;
    tx.apply();
    exec(&mut state, update_msg(&id, &c.step1())).await?;
    assert!(state.get_bnb_client_state(&id).await?.frozen);
    assert_eq!(status(&state, &id).await, ClientStatus::Frozen);

    let err = exec(&mut state, update_msg(&id, &c.step1()))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("Frozen"), "{err:#}");
    let err = exec(&mut state, recv_msg(p, &proof)).await.unwrap_err();
    assert!(format!("{err:#}").contains("frozen"), "{err:#}");
    Ok(())
}

/// Penumbra -> BNB send checks use the BNB client's latest height and time.
#[tokio::test]
async fn bnb_send_packet_checks() -> Result<()> {
    use penumbra_sdk_ibc::component::packet::{IBCPacket, SendPacketRead as _, Unchecked};
    let c = Chapel::load();
    let now = c.now_ms();
    let mut state = new_state(now);
    let _id = packet_setup(&mut state, &c).await?;
    let now_t = tm_time(now);
    let pk = |th: Height, ts_ns: u64| {
        IBCPacket::<Unchecked>::new(
            PortId::transfer(),
            ChannelId::new(0),
            th,
            ts_ns,
            b"x".to_vec(),
        )
    };
    let zero = Height {
        revision_number: 0,
        revision_height: 0,
    };
    let bnb_ns = c.ts_ms(TRUSTED) * 1_000_000;
    // timeout height 0 = no height timeout (I5); timestamp after BNB's latest time
    state
        .send_packet_check(pk(zero, bnb_ns + 60_000_000_000), now_t)
        .await?;
    // timestamp already passed on BNB
    assert!(state
        .send_packet_check(pk(zero, bnb_ns), now_t)
        .await
        .is_err());
    // height already passed on BNB
    assert!(state
        .send_packet_check(pk(h(TRUSTED), bnb_ns + 60_000_000_000), now_t)
        .await
        .is_err());
    state
        .send_packet_check(pk(h(TRUSTED + 1), bnb_ns + 60_000_000_000), now_t)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// connection handshake (SYNTHETIC trie)

#[allow(deprecated)] // previous_connection_id is a required field in ibc-types 0.15.1
fn conn_try_msg(
    client_id: &ClientId,
    proof: &bnb::BnbMembershipProof,
    prefix: &[u8],
) -> ibc_types::core::connection::msgs::MsgConnectionOpenTry {
    let merkle = bnb::merkle_from_membership_proof(proof).unwrap();
    ibc_types::core::connection::msgs::MsgConnectionOpenTry {
        client_id_on_b: client_id.clone(),
        // Agent 1's client of Penumbra on BNB: not validated for BNB connections
        client_state_of_b_on_a: ibc_proto::google::protobuf::Any {
            type_url: "/brinance.placeholder.PenumbraClientState".to_string(),
            value: vec![],
        },
        counterparty: ConnCounterparty {
            client_id: "xx-penumbra-0".parse().unwrap(),
            connection_id: Some(ConnectionId::new(7)),
            prefix: MerklePrefix {
                key_prefix: prefix.to_vec(),
            },
        },
        versions_on_a: vec![ConnectionVersion::default()],
        proof_conn_end_on_a: merkle.clone(),
        proof_client_state_of_b_on_a: merkle.clone(),
        proof_consensus_state_of_b_on_a: merkle,
        proofs_height_on_a: h(SYN_HEIGHT),
        consensus_height_of_b_on_a: Height::new(1, 5).unwrap(),
        delay_period: std::time::Duration::from_secs(0),
        signer: "relayer".to_string(),
        proof_consensus_state_of_b: None,
        previous_connection_id: String::new(),
    }
}

/// ConnOpenTry on Penumbra for a BNB-initiated connection: the INIT connection end stored by
/// the BNB handler at `connections/connection-7` is proven with the BNB client.
#[tokio::test]
async fn bnb_connection_open_try_proves_connection_end() -> Result<()> {
    use ibc_proto::Protobuf as _;
    use penumbra_sdk_ibc::component::ConnectionStateReadExt as _;
    let c = Chapel::load();
    let mut state = new_state(c.now_ms());
    let id = create(&mut state, &c, HANDLER).await?;

    // what the counterparty must have stored (computed here, independently of the handler)
    let expected = ConnectionEnd {
        state: ConnectionState::Init,
        client_id: "xx-penumbra-0".parse().unwrap(),
        counterparty: ConnCounterparty {
            client_id: id.clone(),
            connection_id: None,
            prefix: penumbra_sdk_ibc::IBC_COMMITMENT_PREFIX.clone(),
        },
        versions: vec![ConnectionVersion::default()],
        delay_period: std::time::Duration::from_secs(0),
    };
    let slot = penumbra_ibc_client_bnb::membership::commitment_slot(b"connections/connection-7");
    let (root, proof) = synthetic_state(&HANDLER, &slot, &word_of(&expected.clone().encode_vec()));
    put_synthetic_root(&mut state, &id, root, c.ts_ms(TRUSTED) - 450).await;

    // counterparty prefix other than yui's "ibc" is rejected
    let err = exec(
        &mut state,
        IbcRelay::ConnectionOpenTry(conn_try_msg(&id, &proof, b"ibc-data")),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("prefix"), "{err:#}");

    exec(
        &mut state,
        IbcRelay::ConnectionOpenTry(conn_try_msg(&id, &proof, b"ibc")),
    )
    .await?;
    let conn = state
        .get_connection(&ConnectionId::new(0))
        .await?
        .expect("connection stored");
    assert_eq!(conn.state, ConnectionState::TryOpen);
    assert_eq!(conn.client_id, id);
    Ok(())
}

/// ICS-04: "timed out" is judged at the proof height, not at the latest height. A receipt
/// absence proven at a height whose BNB time is before the packet's timeout must not refund,
/// even if the client's latest BNB time is past it (the packet may have been received later).
#[tokio::test]
async fn bnb_timeout_judged_at_proof_height() -> Result<()> {
    let c = Chapel::load();
    let now = c.now_ms();
    let mut state = new_state(now);
    let id = packet_setup(&mut state, &c).await?;
    let proof_ts = c.ts_ms(TRUSTED) - 450; // time of the (synthetic) proof-height state
    let latest_ts = c.ts_ms(TRUSTED); // client's latest consensus state
    let timeout_ms = proof_ts + 200;
    assert!(proof_ts < timeout_ms && timeout_ms < latest_ts);
    let p = outbound_committed(&mut state, timeout_ms * 1_000_000).await;
    let other_slot = penumbra_ibc_client_bnb::membership::commitment_slot(b"unrelated");
    let (root, proof) = synthetic_state(&HANDLER, &other_slot, &word_of(&[1]));
    put_synthetic_root(&mut state, &id, root, proof_ts).await;
    let err = exec(
        &mut state,
        IbcRelay::Timeout(MsgTimeout {
            packet: p.clone(),
            next_seq_recv_on_b: Sequence(1),
            proof_unreceived_on_b: bnb::merkle_from_membership_proof(&proof)?,
            proof_height_on_b: h(SYN_HEIGHT),
            signer: "relayer".to_string(),
        }),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("has not timed out"), "{err:#}");
    assert!(
        state.get_packet_commitment(&p).await?.is_some(),
        "commitment kept"
    );
    Ok(())
}
