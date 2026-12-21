use core::fmt;

/// Verification errors returned by `penumbra-ibc-client-eth`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    ClientFrozen,
    Expired {
        trusted_timestamp: u64,
        now_secs: u64,
        trusting_period_secs: u64,
    },
    InvalidPeriod,
    SlotNotAdvancing,
    InvalidSyncCommitteeSize,
    QuorumNotMet {
        votes: usize,
        required: usize,
    },
    BlsKey,
    BlsSignature,
    InvalidSszBranch(&'static str),
    HeaderHashMismatch,
    ConflictingFinalizedRoot,
    Rlp(&'static str),
    Proof(&'static str),
    AccountMissing,
    ProofValueMismatch,
    InvalidExecutionPayload(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientFrozen => f.write_str("ethereum light client is frozen"),
            Self::Expired {
                trusted_timestamp,
                now_secs,
                trusting_period_secs,
            } => write!(
                f,
                "ethereum light client expired (trusted={trusted_timestamp}, now={now_secs}, trusting_period={trusting_period_secs})"
            ),
            Self::InvalidPeriod => f.write_str("sync committee period out of range or missing next committee"),
            Self::SlotNotAdvancing => f.write_str("finalized slot does not advance"),
            Self::InvalidSyncCommitteeSize => f.write_str("sync committee must contain exactly 512 public keys"),
            Self::QuorumNotMet { votes, required } => {
                write!(f, "sync committee quorum not met ({votes} < {required})")
            }
            Self::BlsKey => f.write_str("invalid BLS12-381 public key"),
            Self::BlsSignature => f.write_str("invalid BLS12-381 aggregate signature"),
            Self::InvalidSszBranch(what) => write!(f, "invalid SSZ Merkle branch: {what}"),
            Self::HeaderHashMismatch => f.write_str("L2 header hash does not match L1 confirmed assertion"),
            Self::ConflictingFinalizedRoot => f.write_str("conflicting finalized root at same slot"),
            Self::Rlp(what) => write!(f, "invalid RLP: {what}"),
            Self::Proof(what) => write!(f, "invalid MPT proof: {what}"),
            Self::AccountMissing => f.write_str("account proven absent in state trie"),
            Self::ProofValueMismatch => f.write_str("storage proof value mismatch"),
            Self::InvalidExecutionPayload(what) => write!(f, "invalid execution payload: {what}"),
        }
    }
}

impl std::error::Error for Error {}
