//! Shared `#![no_std]` bridge vault state machine and stateless bytes-in/bytes-out ABI
//! wrapping [`penumbra_pq_bridge_verifier`] for **Arbitrum Stylus (WASM)** and
//! **Polkadot Asset Hub (PolkaVM / `pallet-revive`)**.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use penumbra_pq_bridge_verifier::{
    blake3_hash, verify_bonsai_quorum, verify_bridge_packet_bytes, BonsaiOperator, Hash32,
    ValidatorEntry, VerifyError,
};
use serde::{Deserialize, Serialize};

/// Prefix for canonical Penumbra outbound IBC v2 packet keys.
const IBCV2_PACKET_PREFIX: &str = "ibcv2/packets/";

/// Errors returned by [`BridgeVaultState`] transitions and ABI entrypoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContractError {
    Paused,
    ChainIdMismatch,
    InvalidPacketKey,
    AlreadyProcessed,
    InvalidEpoch,
    EmptyValidatorSet,
    Verifier(VerifyError),
    CodecError,
}

impl From<VerifyError> for ContractError {
    fn from(err: VerifyError) -> Self {
        Self::Verifier(err)
    }
}

impl core::fmt::Display for ContractError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Paused => f.write_str("bridge vault is paused"),
            Self::ChainIdMismatch => f.write_str("packet target chain_id does not match vault"),
            Self::InvalidPacketKey => f.write_str("malformed ibcv2/packets/<chain>/<seq> key"),
            Self::AlreadyProcessed => f.write_str("outbound packet already settled"),
            Self::InvalidEpoch => f.write_str("epoch rotation must advance by exactly 1"),
            Self::EmptyValidatorSet => f.write_str("new validator set is empty or zero-stake"),
            Self::Verifier(e) => core::fmt::Display::fmt(e, f),
            Self::CodecError => f.write_str("postcard encoding/decoding failed"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ContractError {}

/// Serialized operator entry (`40`-byte Bonsai-160 public key + weight).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorKey {
    #[serde(
        serialize_with = "ser_pk40",
        deserialize_with = "de_pk40"
    )]
    pub bonsai_pk: [u8; 40],
    pub weight: u64,
}

fn ser_pk40<S: serde::Serializer>(arr: &[u8; 40], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_bytes(arr)
}

fn de_pk40<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 40], D::Error> {
    let bytes = Vec::<u8>::deserialize(d)?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| serde::de::Error::invalid_length(v.len(), &"40-byte Bonsai pk"))
}

/// Persistent contract state stored in Stylus / PolkaVM contract storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeVaultState {
    pub chain_id: u64,
    pub epoch: u64,
    pub validators: Vec<ValidatorEntry>,
    pub custody_operators: Vec<OperatorKey>,
    pub custody_threshold: u128,
    pub processed_packets: BTreeSet<Hash32>,
    pub paused: bool,
}

/// Verified outbound packet returned upon successful settlement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettledPacket {
    pub chain_id: u64,
    pub sequence: u64,
    pub height: u64,
    pub packet_id: Hash32,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

/// Bonsai-160 quorum-signed epoch validator rotation payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochRotationProof {
    pub new_epoch: u64,
    pub new_validators: Vec<ValidatorEntry>,
    pub sigs: Vec<(u32, Vec<u8>)>,
}

/// Parse `ibcv2/packets/<chain_id>/<seq>` strictly in `#![no_std]`.
pub fn parse_packet_key(key: &[u8]) -> Result<(u64, u64), ContractError> {
    let s = core::str::from_utf8(key).map_err(|_| ContractError::InvalidPacketKey)?;
    let rest = s
        .strip_prefix(IBCV2_PACKET_PREFIX)
        .ok_or(ContractError::InvalidPacketKey)?;
    let (chain_str, seq_str) = rest.split_once('/').ok_or(ContractError::InvalidPacketKey)?;
    if chain_str.is_empty() || seq_str.is_empty() || seq_str.contains('/') {
        return Err(ContractError::InvalidPacketKey);
    }
    let chain_id = chain_str
        .parse::<u64>()
        .map_err(|_| ContractError::InvalidPacketKey)?;
    let sequence = seq_str
        .parse::<u64>()
        .map_err(|_| ContractError::InvalidPacketKey)?;
    Ok((chain_id, sequence))
}

/// Compute the canonical domain-separated digest signed by Bonsai-160 operators to rotate epochs.
pub fn epoch_rotation_digest(
    chain_id: u64,
    new_epoch: u64,
    new_validators: &[ValidatorEntry],
) -> Result<Hash32, ContractError> {
    let encoded_vals =
        postcard::to_allocvec(new_validators).map_err(|_| ContractError::CodecError)?;
    let mut buf = Vec::with_capacity(16 + encoded_vals.len());
    buf.extend_from_slice(&chain_id.to_le_bytes());
    buf.extend_from_slice(&new_epoch.to_le_bytes());
    buf.extend_from_slice(&encoded_vals);
    Ok(blake3_hash(b"penumbra2-bridge-epoch-rotate-v1", &buf))
}

/// Compute the canonical replay-protection ID for a settled packet.
pub fn packet_replay_id(chain_id: u64, sequence: u64, key: &[u8], value: &[u8]) -> Hash32 {
    let mut buf = Vec::with_capacity(24 + key.len() + value.len());
    buf.extend_from_slice(&chain_id.to_le_bytes());
    buf.extend_from_slice(&sequence.to_le_bytes());
    buf.extend_from_slice(&(key.len() as u64).to_le_bytes());
    buf.extend_from_slice(key);
    buf.extend_from_slice(value);
    blake3_hash(b"penumbra2-bridge-packet-id-v1", &buf)
}

impl BridgeVaultState {
    /// Verify a `BridgePacketProof`, check chain ID and replay protection, and record settlement.
    pub fn settle_outbound_packet(&mut self, payload: &[u8]) -> Result<SettledPacket, ContractError> {
        if self.paused {
            return Err(ContractError::Paused);
        }
        let (header, key, value) = verify_bridge_packet_bytes(payload, &self.validators)?;
        let (chain_id, sequence) = parse_packet_key(&key)?;
        if chain_id != self.chain_id {
            return Err(ContractError::ChainIdMismatch);
        }
        let packet_id = packet_replay_id(chain_id, sequence, &key, &value);
        if !self.processed_packets.insert(packet_id) {
            return Err(ContractError::AlreadyProcessed);
        }
        Ok(SettledPacket {
            chain_id,
            sequence,
            height: header.height,
            packet_id,
            key,
            value,
        })
    }

    /// Rotate the validator set to `epoch + 1` once authenticated by a pinned Bonsai-160 quorum.
    pub fn rotate_validator_set(
        &mut self,
        update: &EpochRotationProof,
    ) -> Result<u64, ContractError> {
        if self.paused {
            return Err(ContractError::Paused);
        }
        let expected_epoch = self
            .epoch
            .checked_add(1)
            .ok_or(ContractError::InvalidEpoch)?;
        if update.new_epoch != expected_epoch {
            return Err(ContractError::InvalidEpoch);
        }
        if update.new_validators.is_empty() {
            return Err(ContractError::EmptyValidatorSet);
        }
        let mut total_stake: u128 = 0;
        for v in &update.new_validators {
            total_stake = total_stake
                .checked_add(v.voting_power as u128)
                .ok_or(ContractError::EmptyValidatorSet)?;
        }
        if total_stake == 0 {
            return Err(ContractError::EmptyValidatorSet);
        }

        let digest = epoch_rotation_digest(self.chain_id, update.new_epoch, &update.new_validators)?;
        let ops: Vec<BonsaiOperator> = self
            .custody_operators
            .iter()
            .map(|o| BonsaiOperator {
                bonsai_pk: o.bonsai_pk,
                weight: o.weight,
            })
            .collect();
        let sig_refs: Vec<(u32, &[u8])> = update
            .sigs
            .iter()
            .map(|(idx, bytes)| (*idx, bytes.as_slice()))
            .collect();
        verify_bonsai_quorum(&digest, &ops, self.custody_threshold, &sig_refs)?;

        self.epoch = update.new_epoch;
        self.validators = update.new_validators.clone();
        Ok(self.epoch)
    }
}

/// Stateless bytes-in / bytes-out ABI entrypoint for settling an outbound packet
/// (Arbitrum Stylus WASM / Polkadot Asset Hub PolkaVM).
pub fn call_settle_packet_bytes(
    state_bytes: &[u8],
    payload: &[u8],
) -> Result<(Vec<u8>, SettledPacket), ContractError> {
    let mut state: BridgeVaultState =
        postcard::from_bytes(state_bytes).map_err(|_| ContractError::CodecError)?;
    let settled = state.settle_outbound_packet(payload)?;
    let next_state = postcard::to_allocvec(&state).map_err(|_| ContractError::CodecError)?;
    Ok((next_state, settled))
}

/// Stateless bytes-in / bytes-out ABI entrypoint for rotating the epoch validator set
/// (Arbitrum Stylus WASM / Polkadot Asset Hub PolkaVM).
pub fn call_rotate_epoch_bytes(
    state_bytes: &[u8],
    rotation_bytes: &[u8],
) -> Result<(Vec<u8>, u64), ContractError> {
    let mut state: BridgeVaultState =
        postcard::from_bytes(state_bytes).map_err(|_| ContractError::CodecError)?;
    let update: EpochRotationProof =
        postcard::from_bytes(rotation_bytes).map_err(|_| ContractError::CodecError)?;
    let new_epoch = state.rotate_validator_set(&update)?;
    let next_state = postcard::to_allocvec(&state).map_err(|_| ContractError::CodecError)?;
    Ok((next_state, new_epoch))
}
