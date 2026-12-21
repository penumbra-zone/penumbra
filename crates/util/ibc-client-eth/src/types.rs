//! Core state & proof types for the Ethereum Beacon + Arbitrum One IBC light client.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ssz::{BeaconBlockHeader, ExecutionPayloadHeader, ForkSpec};
use crate::{Address, Hash};

mod serde_fixed {
    use super::*;

    pub fn ser_arr<const N: usize, S: Serializer>(arr: &[u8; N], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(arr)
    }

    pub fn de_arr<'de, const N: usize, D: Deserializer<'de>>(d: D) -> Result<[u8; N], D::Error> {
        let bytes = Vec::<u8>::deserialize(d)?;
        bytes
            .try_into()
            .map_err(|v: Vec<u8>| serde::de::Error::invalid_length(v.len(), &"fixed byte array"))
    }

    pub fn ser_vec_arr<const N: usize, S: Serializer>(
        v: &[[u8; N]],
        s: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(v.len()))?;
        for item in v {
            seq.serialize_element(&item.as_slice())?;
        }
        seq.end()
    }

    pub fn de_vec_arr<'de, const N: usize, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<[u8; N]>, D::Error> {
        let raw = Vec::<Vec<u8>>::deserialize(d)?;
        raw.into_iter()
            .map(|b| {
                b.try_into().map_err(|v: Vec<u8>| {
                    serde::de::Error::invalid_length(v.len(), &"fixed byte array")
                })
            })
            .collect()
    }
}

/// Ethereum Beacon Chain 512-member BLS12-381 Sync Committee.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncCommittee {
    #[serde(
        serialize_with = "serde_fixed::ser_vec_arr",
        deserialize_with = "serde_fixed::de_vec_arr"
    )]
    pub pubkeys: Vec<[u8; 48]>,
    #[serde(
        serialize_with = "serde_fixed::ser_arr",
        deserialize_with = "serde_fixed::de_arr"
    )]
    pub aggregate_pubkey: [u8; 48],
}

/// Trusted Ethereum Beacon light client state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EthClientState {
    pub chain_id: u64,
    pub genesis_validators_root: Hash,
    pub fork_spec: ForkSpec,
    pub fork_version: [u8; 4],
    pub ibc_handler_address: Address,
    pub trusting_period_secs: u64,
    pub finalized_slot: u64,
    pub current_sync_committee: SyncCommittee,
    pub next_sync_committee: Option<SyncCommittee>,
    pub frozen: bool,
}

/// Trusted Ethereum finalized execution consensus state anchored at `slot`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EthConsensusState {
    pub slot: u64,
    pub block_number: u64,
    pub timestamp: u64,
    pub beacon_header_root: Hash,
    pub state_root: Hash,
}

/// Ethereum Beacon Light Client finality update (Deneb / Electra).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightClientUpdate {
    pub attested_header: BeaconBlockHeader,
    pub finalized_header: BeaconBlockHeader,
    pub finality_branch: Vec<Hash>,
    pub execution_payload: ExecutionPayloadHeader,
    pub execution_branch: Vec<Hash>,
    pub next_sync_committee: Option<SyncCommittee>,
    pub next_sync_committee_branch: Vec<Hash>,
    #[serde(
        serialize_with = "serde_fixed::ser_arr",
        deserialize_with = "serde_fixed::de_arr"
    )]
    pub sync_committee_bits: [u8; 64],
    #[serde(
        serialize_with = "serde_fixed::ser_arr",
        deserialize_with = "serde_fixed::de_arr"
    )]
    pub sync_committee_signature: [u8; 96],
    pub signature_slot: u64,
}

/// Account + storage MPT proof pair (`eth_getProof` format).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipProof {
    pub account_proof: Vec<Vec<u8>>,
    pub storage_proof: Vec<Vec<u8>>,
}
