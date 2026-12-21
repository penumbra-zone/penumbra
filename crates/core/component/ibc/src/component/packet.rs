use anyhow::Result;
use async_trait::async_trait;
use cnidarium::{StateRead, StateWrite};
use ibc_types::core::{
    channel::{channel::State as ChannelState, events, ChannelId, Packet, PortId},
    client::Height,
};
use tendermint::Time;

use crate::component::bnb::{self, BnbStateReadExt as _};
use crate::component::eth::{self, EthStateReadExt as _};
use crate::component::light_client::{ClientKindRead as _, LightClientKind};
use crate::component::polkadot::{self, PolkadotStateReadExt as _};
use crate::component::ClientStatus;
use crate::component::{
    channel::{StateReadExt as _, StateWriteExt as _},
    client::StateReadExt as _,
    connection::StateReadExt as _,
};

pub trait CheckStatus: private::Sealed {}

#[derive(Debug, Clone)]
pub enum Checked {}
impl CheckStatus for Checked {}

#[derive(Debug, Clone)]
pub enum Unchecked {}
impl CheckStatus for Unchecked {}

mod private {
    use super::*;

    pub trait Sealed {}
    impl Sealed for Checked {}
    impl Sealed for Unchecked {}
}

pub struct IBCPacket<S: CheckStatus> {
    pub(crate) source_port: PortId,
    pub(crate) source_channel: ChannelId,
    pub(crate) timeout_height: Height,
    pub(crate) timeout_timestamp: u64,
    pub(crate) data: Vec<u8>,

    m: std::marker::PhantomData<S>,
}

impl IBCPacket<Unchecked> {
    pub fn new(
        source_port: PortId,
        source_channel: ChannelId,
        timeout_height: Height,
        timeout_timestamp: u64,
        data: Vec<u8>,
    ) -> Self {
        Self {
            source_port,
            source_channel,
            timeout_height,
            timeout_timestamp,
            data,
            m: std::marker::PhantomData,
        }
    }

    pub fn assume_checked(self) -> IBCPacket<Checked> {
        IBCPacket {
            source_port: self.source_port,
            source_channel: self.source_channel,
            timeout_height: self.timeout_height,
            timeout_timestamp: self.timeout_timestamp,
            data: self.data,
            m: std::marker::PhantomData,
        }
    }
}

impl<S: CheckStatus> IBCPacket<S> {
    pub fn source_port(&self) -> &PortId {
        &self.source_port
    }

    pub fn source_channel(&self) -> &ChannelId {
        &self.source_channel
    }

    pub fn timeout_height(&self) -> &Height {
        &self.timeout_height
    }

    pub fn timeout_timestamp(&self) -> u64 {
        self.timeout_timestamp
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

#[async_trait]
pub trait SendPacketRead: StateRead {
    /// send_packet_check verifies that a packet can be sent using the provided parameters.
    async fn send_packet_check(
        &self,
        packet: IBCPacket<Unchecked>,
        current_block_time: Time,
    ) -> Result<IBCPacket<Checked>> {
        let channel = self
            .get_channel(&packet.source_channel, &packet.source_port)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "channel {} on port {} does not exist",
                    packet.source_channel,
                    packet.source_port
                )
            })?;

        if !channel.state_matches(&ChannelState::Open) {
            anyhow::bail!(
                "channel {} on port {} is not open (state: {:?})",
                packet.source_channel,
                packet.source_port,
                channel.state,
            );
        }

        // TODO: should we check dest port & channel here?
        let connection = self
            .get_connection(&channel.connection_hops[0])
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("connection {} does not exist", channel.connection_hops[0])
            })?;

        // Non-Tendermint clients (BNB, Ethereum, Polkadot) use revision 0 heights and treat a zero
        // timeout height as "no height timeout" (ICS-04).
        let kind = self.client_kind(&connection.client_id).await?;
        if kind != LightClientKind::Tendermint {
            let client_id = &connection.client_id;
            let (status, latest_height, latest_ns) = match kind {
                LightClientKind::Bnb => {
                    let s = self.bnb_client_status(client_id, current_block_time).await;
                    let (_, h, ns) = bnb::latest_height_and_time_ns(self, client_id).await?;
                    (s, h, ns)
                }
                LightClientKind::Eth => {
                    let s = self.eth_client_status(client_id, current_block_time).await;
                    let (_, h, ns) = eth::latest_height_and_time_ns(self, client_id).await?;
                    (s, h, ns)
                }
                LightClientKind::Polkadot => {
                    let s = self.polkadot_client_status(client_id).await;
                    let (_, h, ns) = polkadot::latest_height_and_time_ns(self, client_id).await?;
                    (s, h, ns)
                }
                LightClientKind::Tendermint => unreachable!(),
            };
            match status {
                ClientStatus::Active => {}
                status => anyhow::bail!("client {client_id} is {status}"),
            }
            let no_height_timeout = packet.timeout_height.revision_number == 0
                && packet.timeout_height.revision_height == 0;
            if !no_height_timeout && packet.timeout_height <= latest_height {
                anyhow::bail!(
                    "timeout height {} is less than the latest height on the counterparty {}",
                    packet.timeout_height,
                    latest_height,
                );
            }
            if packet.timeout_timestamp <= latest_ns {
                anyhow::bail!(
                    "timeout timestamp {} is less than the latest timestamp on the counterparty {}",
                    packet.timeout_timestamp,
                    latest_ns,
                );
            }
            return Ok(IBCPacket::<Checked> {
                source_port: packet.source_port.clone(),
                source_channel: packet.source_channel,
                timeout_height: packet.timeout_height,
                timeout_timestamp: packet.timeout_timestamp,
                data: packet.data,
                m: std::marker::PhantomData,
            });
        }

        // check that the client state is active so we don't do accidental sends on frozen clients.
        let client_state = self.get_client_state(&connection.client_id).await?;
        if client_state.is_frozen() {
            anyhow::bail!("client {} is frozen", &connection.client_id);
        }

        let latest_consensus_state = self
            .get_verified_consensus_state(&client_state.latest_height(), &connection.client_id)
            .await?;

        let time_elapsed = current_block_time.duration_since(latest_consensus_state.timestamp)?;

        if client_state.expired(time_elapsed) {
            anyhow::bail!("client {} is expired", &connection.client_id);
        }

        let latest_height = client_state.latest_height();

        // check that time timeout height hasn't already passed in the local client tracking the
        // receiving chain
        if packet.timeout_height <= latest_height {
            anyhow::bail!(
                "timeout height {} is less than the latest height on the counterparty {}",
                packet.timeout_height,
                latest_height,
            );
        }

        // check that the timeout timestamp hasn't already passed in the local client tracking
        // the receiving chain
        let chain_ts = latest_consensus_state.timestamp.unix_timestamp_nanos() as u64;
        if packet.timeout_timestamp <= chain_ts {
            anyhow::bail!(
                "timeout timestamp {} is less than the latest timestamp on the counterparty {}",
                packet.timeout_timestamp,
                chain_ts,
            );
        }

        Ok(IBCPacket::<Checked> {
            source_port: packet.source_port.clone(),
            source_channel: packet.source_channel,
            timeout_height: packet.timeout_height,
            timeout_timestamp: packet.timeout_timestamp,
            data: packet.data,

            m: std::marker::PhantomData,
        })
    }
}

impl<T: StateRead + ?Sized> SendPacketRead for T {}

/// This trait, an extension of the Channel, Connection, and Client views, allows a component to
/// send a packet.
#[async_trait]
pub trait SendPacketWrite: StateWrite {
    /// Send a packet on a channel. This assumes that send_packet_check has already been called on
    /// the provided packet.
    async fn send_packet_execute(&mut self, packet: IBCPacket<Checked>) {
        // increment the send sequence counter
        let sequence = self
            .get_send_sequence(&packet.source_channel, &packet.source_port)
            .await
            .expect("able to get send sequence while executing send packet");
        self.put_send_sequence(&packet.source_channel, &packet.source_port, sequence + 1);

        let channel = self
            .get_channel(&packet.source_channel, &packet.source_port)
            .await
            .expect("should be able to get channel")
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "channel {} on port {} does not exist",
                    packet.source_channel,
                    packet.source_port
                )
            })
            .expect("should be able to get channel");

        // store commitment to the packet data & packet timeout
        let packet = Packet {
            chan_on_a: packet.source_channel,
            port_on_a: packet.source_port.clone(),
            sequence: sequence.into(),

            chan_on_b: channel
                .counterparty()
                .channel_id
                .clone()
                .expect("should have counterparty channel"),
            port_on_b: channel.counterparty().port_id.clone(),

            timeout_height_on_b: packet.timeout_height.into(),
            timeout_timestamp_on_b: ibc_types::timestamp::Timestamp::from_nanoseconds(
                packet.timeout_timestamp,
            )
            .expect("able to parse timeout timestamp from nanoseconds"),

            data: packet.data,
        };

        self.put_packet_commitment(&packet);

        self.record(
            events::packet::SendPacket {
                packet_data: packet.data.clone(),
                timeout_height: packet.timeout_height_on_b,
                timeout_timestamp: packet.timeout_timestamp_on_b,
                sequence: packet.sequence,
                src_port_id: packet.port_on_a.clone(),
                src_channel_id: packet.chan_on_a.clone(),
                dst_port_id: packet.port_on_b.clone(),
                dst_channel_id: packet.chan_on_b,
                channel_ordering: channel.ordering,
                src_connection_id: channel.connection_hops[0].clone(),
            }
            .into(),
        );
    }
}

impl<T: StateWrite + ?Sized> SendPacketWrite for T {}

#[async_trait]
pub trait WriteAcknowledgement: StateWrite {
    // see: https://github.com/cosmos/ibc/blob/8326e26e7e1188b95c32481ff00348a705b23700/spec/core/ics-004-channel-and-packet-semantics/README.md?plain=1#L779
    async fn write_acknowledgement(&mut self, packet: &Packet, ack_bytes: &[u8]) -> Result<()> {
        if ack_bytes.is_empty() {
            anyhow::bail!("acknowledgement cannot be empty");
        }

        let exists_prev_ack = self
            .get_packet_acknowledgement(
                &packet.port_on_b,
                &packet.chan_on_b,
                packet.sequence.into(),
            )
            .await?
            .is_some();
        if exists_prev_ack {
            anyhow::bail!("acknowledgement already exists");
        }

        let channel = self
            .get_channel(&packet.chan_on_b, &packet.port_on_b)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "channel {} on port {} does not exist",
                    packet.chan_on_b,
                    packet.port_on_b
                )
            })?;

        self.put_packet_acknowledgement(
            &packet.port_on_b,
            &packet.chan_on_b,
            packet.sequence.into(),
            ack_bytes,
        );

        self.record(
            events::packet::WriteAcknowledgement {
                packet_data: packet.data.clone(),
                timeout_height: packet.timeout_height_on_b,
                timeout_timestamp: packet.timeout_timestamp_on_b,
                sequence: packet.sequence,
                src_port_id: packet.port_on_a.clone(),
                src_channel_id: packet.chan_on_a.clone(),
                dst_port_id: packet.port_on_b.clone(),
                dst_channel_id: packet.chan_on_b.clone(),
                acknowledgement: ack_bytes.to_vec(),
                dst_connection_id: channel.connection_hops[0].clone(),
            }
            .into(),
        );

        Ok(())
    }
}

impl<T: StateWrite + ?Sized> WriteAcknowledgement for T {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::client::{ConsensusStateWriteExt as _, StateWriteExt as _};
    use crate::component::connection::StateWriteExt as _;
    use crate::component::HostInterface;
    use cnidarium::{ArcStateDeltaExt, StateDelta};
    use ibc_types::core::channel::{channel::Order, ChannelEnd, Counterparty, Version};
    use ibc_types::core::client::{ClientId, Height};
    use ibc_types::core::commitment::{MerklePrefix, MerkleRoot};
    use ibc_types::core::connection::{
        ChainId, ConnectionEnd, ConnectionId, Counterparty as ConnCounterparty, State as ConnState,
    };
    use ibc_types::lightclients::tendermint::{
        client_state::{AllowUpdate, ClientState},
        consensus_state::ConsensusState,
        TrustThreshold,
    };
    use penumbra_sdk_sct::component::clock::{EpochManager as _, EpochRead as _};
    use std::{sync::Arc, time::Duration};

    struct MockHost {}
    #[async_trait]
    impl HostInterface for MockHost {
        async fn get_chain_id<S: StateRead>(_state: S) -> Result<String> {
            Ok("penumbra-1".into())
        }
        async fn get_revision_number<S: StateRead>(_state: S) -> Result<u64> {
            Ok(1)
        }
        async fn get_block_height<S: StateRead>(state: S) -> Result<u64> {
            Ok(state.get_block_height().await?)
        }
        async fn get_block_timestamp<S: StateRead>(state: S) -> Result<tendermint::Time> {
            state.get_current_block_timestamp().await
        }
    }

    #[tokio::test]
    async fn send_packet_check_rejects_non_open_channel() {
        let mut state = Arc::new(StateDelta::new(()));
        let now = Time::parse_from_rfc3339("2026-09-25T00:00:00Z").unwrap();
        let mut tx = state.try_begin_transaction().unwrap();
        tx.put_block_height(10);
        tx.put_block_timestamp(10u64, now);
        tx.put_epoch_by_height(
            10,
            penumbra_sdk_sct::epoch::Epoch {
                index: 0,
                start_height: 0,
            },
        );

        let client: ClientId = "07-tendermint-0".parse().unwrap();
        let cs = ClientState {
            chain_id: ChainId::from_string("cosmoshub-4"),
            trust_level: TrustThreshold::ONE_THIRD,
            trusting_period: Duration::from_secs(14 * 86400),
            unbonding_period: Duration::from_secs(21 * 86400),
            max_clock_drift: Duration::from_secs(25),
            latest_height: Height::new(4, 1000).unwrap(),
            proof_specs: vec![ics23::iavl_spec(), ics23::tendermint_spec()],
            upgrade_path: vec![],
            allow_update: AllowUpdate {
                after_expiry: true,
                after_misbehaviour: true,
            },
            frozen_height: None,
        };
        tx.put_verified_consensus_state::<MockHost>(
            cs.latest_height,
            client.clone(),
            ConsensusState::new(
                MerkleRoot { hash: vec![7; 32] },
                (now - Duration::from_secs(60)).unwrap(),
                tendermint::Hash::Sha256([1; 32]),
            ),
        )
        .await
        .unwrap();
        tx.put_client(&client, cs);

        let conn = ConnectionEnd {
            state: ConnState::Open,
            client_id: client.clone(),
            counterparty: ConnCounterparty {
                client_id: "07-tendermint-1".parse().unwrap(),
                connection_id: Some(ConnectionId::new(0)),
                prefix: MerklePrefix::try_from(b"ibc".to_vec()).unwrap(),
            },
            versions: vec![Default::default()],
            delay_period: Duration::ZERO,
        };
        tx.put_new_connection(&ConnectionId::new(0), conn)
            .await
            .unwrap();

        // An Init channel: no counterparty channel id yet.
        let chan = ChannelId::new(0);
        let channel = ChannelEnd::new(
            ChannelState::Init,
            Order::Unordered,
            Counterparty::new(PortId::transfer(), None),
            vec![ConnectionId::new(0)],
            Version::new("ics20-1".into()),
            0,
        );
        tx.put_channel(&chan, &PortId::transfer(), channel);
        tx.apply();

        let pkt = IBCPacket::new(
            PortId::transfer(),
            chan,
            Height::new(4, 5000).unwrap(),
            (now.unix_timestamp_nanos() as u64) + 3_600_000_000_000,
            b"{}".to_vec(),
        );
        let err = state
            .send_packet_check(pkt, now)
            .await
            .err()
            .expect("expected non-Open channel to be rejected");
        assert!(
            err.to_string().contains("is not open"),
            "expected an 'is not open' rejection, got: {err}"
        );
    }
}
