//! Error type. Every rejection path has its own variant so negative tests can assert
//! *why* something was rejected, not just that it was.

use core::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Rlp(&'static str),
    Header(&'static str),
    /// Header RLP item count is not what the fork rules in force at its time require.
    HeaderFormat { number: u64, items: usize, expected: usize },
    ExtraData(&'static str),
    Attestation(&'static str),
    ValidatorSet(&'static str),
    /// Fork rules: unknown chain id, time before the first supported era, or beyond the
    /// table horizon (fail closed).
    ForkRules(&'static str),
    UnsupportedChainId(u64),
    ForkRulesVersion { client: u32, compiled: u32 },
    ClientFrozen,
    TrustedHeightMismatch,
    TrustedValidatorSetHash,
    TrustingPeriodExpired,
    HeaderFromFuture,
    NonMonotonicTime,
    NonIncreasingHeight,
    EmptyUpdate,
    SegmentTooLong(usize),
    /// An epoch boundary block in (trusted, target] was not supplied as a segment head.
    MissingEpochBoundary(u64),
    /// A segment head that is not an epoch block may only be the final target.
    NonEpochIntermediate(u64),
    ParentLink(u64),
    /// No header in the segment is justified + directly finalized by the attestations supplied.
    NotFinalized(u64),
    /// The validator set in force at a height is not derivable from trusted data.
    UnknownValidatorSet(u64),
    QuorumNotMet { votes: usize, required: usize },
    VoteBitOutOfRange,
    BlsKey,
    BlsSignature,
    Seal(&'static str),
    UnauthorizedSigner(u64),
    WrongDifficulty(u64),
    Proof(&'static str),
    ProofValueMismatch,
    AccountMissing,
    Misbehaviour(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl std::error::Error for Error {}
