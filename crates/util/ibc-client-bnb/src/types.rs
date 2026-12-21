//! I3 messages: plain prost structs, to become Penumbra proto messages at M2.
//!
//! Heights are BSC block numbers (IBC revision number 0). Times: `timestamp_ms` is BEP-520
//! milliseconds; durations are seconds.

/// Client state. `chain_id` is 56 (mainnet) or 97 (Chapel); the fork rules table and the
/// seal hash are keyed by it.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ClientState {
    #[prost(uint64, tag = "1")]
    pub chain_id: u64,
    /// 20-byte address of the IBC handler (yui IBCHandler) whose storage holds commitments (I4).
    #[prost(bytes = "vec", tag = "2")]
    pub ibc_handler_address: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub latest_height: u64,
    #[prost(uint64, tag = "4")]
    pub trusting_period_secs: u64,
    #[prost(uint64, tag = "5")]
    pub max_clock_drift_secs: u64,
    #[prost(bool, tag = "6")]
    pub frozen: bool,
    /// Must equal `fork::FORK_RULES_VERSION` of the running code.
    #[prost(uint32, tag = "7")]
    pub fork_rules_version: u32,
}

/// Consensus state at height h.
///
/// Field names and order are frozen I3 v1 (spec/interfaces.md):
/// - `active_validator_set_hash`: hash of the set **in force** at h, i.e. in BSC's
///   snapshot(h): signs attestations targeting h+1 and seals block h+1. It equals the set
///   announced at E-epochLength while h < E + check_len(that set), and equals `announced` after
///   the switch (snapshot.go:374).
/// - `announced_validator_set_hash`: hash of the set announced by the latest epoch block E <= h.
///
/// Hash definition: `validator_set::ValidatorSet` (keccak256 of the epoch extraData section).
#[derive(Clone, PartialEq, Eq, ::prost::Message)]
pub struct ConsensusState {
    /// header.stateRoot (32 bytes): root for eth_getProof account proofs.
    #[prost(bytes = "vec", tag = "1")]
    pub state_root: Vec<u8>,
    /// BEP-520 milliseconds: Time*1000 + MixDigest.
    #[prost(uint64, tag = "2")]
    pub timestamp_ms: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub active_validator_set_hash: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    pub announced_validator_set_hash: Vec<u8>,
}

/// A header whose finality is proven inside the segment: `headers[0]` is the head; the rest
/// are its consecutive descendants (parent-hash linked) up to and including a header carrying
/// an attestation `Source = (F, hash F), Target = (F+1, hash F+1)` for some F in the segment,
/// plus a header carrying an attestation with `Target = (F, hash F)` (F justified). F is
/// normally the head (2-4 headers after Fermi). Each header is the raw RLP block header.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct FinalizedSegment {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub headers: Vec<Vec<u8>>,
}

/// Update message.
///
/// `segments` are in ascending head order: one per epoch block in (trusted_height, target],
/// each headed by that epoch block, then (if the target is not an epoch block) a final segment
/// headed by the target. The last segment's head is the new consensus height. A relayer
/// catching up a long gap may stop after any epoch segment (partial catch-up).
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Header {
    #[prost(uint64, tag = "1")]
    pub trusted_height: u64,
    /// Encoded validator set whose hash is the trusted consensus state's `announced_validator_set_hash`.
    #[prost(bytes = "vec", tag = "2")]
    pub trusted_announced_validators: Vec<u8>,
    /// Encoded set for `active_validator_set_hash`; empty when it equals the announced set.
    #[prost(bytes = "vec", tag = "3")]
    pub trusted_active_validators: Vec<u8>,
    #[prost(message, repeated, tag = "4")]
    pub segments: Vec<FinalizedSegment>,
}

/// Storage proof for one IBC commitment slot of `ibc_handler_address` (I3/I4):
/// eth_getProof `accountProof` and `storageProof[0].proof`, each a list of RLP trie nodes.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct MembershipProof {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub account_proof: Vec<Vec<u8>>,
    #[prost(bytes = "vec", repeated, tag = "2")]
    pub storage_proof: Vec<Vec<u8>>,
}

/// Two updates that each verify and finalize different blocks at the same height.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Misbehaviour {
    #[prost(message, optional, tag = "1")]
    pub header_1: Option<Header>,
    #[prost(message, optional, tag = "2")]
    pub header_2: Option<Header>,
}

// ---------------------------------------------------------------------------------------------
// I3 identifiers (proposed at M2 by Agent 2; part of I3/I6 once agreed). The protobuf schema is
// `proto/brinance/lightclients/bnb/v1/bnb.proto`; the prost structs above are the source of truth
// and `tests/proto_schema.rs` checks the .proto against them byte for byte (via protoc).

/// ICS-02 client type string. Client ids are `xx-bnbchain-{n}` (n = Penumbra's shared client
/// counter). Not `08-…` (ibc-go's wasm number) and not `xx-parlia` (datachainlab parlia-elc,
/// whose messages differ). At least 7 characters so that `{type}-0` meets ibc-types' 9-char
/// minimum for client identifiers.
pub const CLIENT_TYPE: &str = "xx-bnbchain";

/// Protobuf package of the messages.
pub const PROTO_PACKAGE: &str = "brinance.lightclients.bnb.v1";
pub const CLIENT_STATE_TYPE_URL: &str = "/brinance.lightclients.bnb.v1.ClientState";
pub const CONSENSUS_STATE_TYPE_URL: &str = "/brinance.lightclients.bnb.v1.ConsensusState";
pub const HEADER_TYPE_URL: &str = "/brinance.lightclients.bnb.v1.Header";
pub const MISBEHAVIOUR_TYPE_URL: &str = "/brinance.lightclients.bnb.v1.Misbehaviour";
pub const MEMBERSHIP_PROOF_TYPE_URL: &str = "/brinance.lightclients.bnb.v1.MembershipProof";
