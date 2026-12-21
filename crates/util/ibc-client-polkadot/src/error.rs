use core::fmt;

/// Verification errors returned by `penumbra-ibc-client-polkadot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    ClientFrozen,
    BlockNotAdvancing,
    InvalidAuthoritySet,
    DuplicateAuthority,
    AuthorityOutOfBounds,
    QuorumNotMet { votes: usize, required: usize },
    InvalidSignature,
    InvalidAuthorityMerkleProof,
    MissingMmrRootPayload,
    InvalidMmrProof,
    InvalidParachainProof,
    InvalidScale(&'static str),
    InvalidTrieProof(&'static str),
    ProofValueMismatch,
    ConflictingCommitment,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientFrozen => f.write_str("polkadot light client is frozen"),
            Self::BlockNotAdvancing => f.write_str("relay block number does not advance"),
            Self::InvalidAuthoritySet => f.write_str("invalid BEEFY authority set"),
            Self::DuplicateAuthority => f.write_str("duplicate BEEFY authority index"),
            Self::AuthorityOutOfBounds => f.write_str("BEEFY authority index out of bounds"),
            Self::QuorumNotMet { votes, required } => {
                write!(f, "BEEFY quorum not met ({votes} < {required})")
            }
            Self::InvalidSignature => f.write_str("invalid or malleable BEEFY secp256k1 signature"),
            Self::InvalidAuthorityMerkleProof => {
                f.write_str("invalid BEEFY authority Merkle proof")
            }
            Self::MissingMmrRootPayload => f.write_str("BEEFY commitment missing MMR root payload"),
            Self::InvalidMmrProof => f.write_str("invalid Polkadot MMR inclusion proof"),
            Self::InvalidParachainProof => f.write_str("invalid parachain head proof"),
            Self::InvalidScale(what) => write!(f, "invalid SCALE encoding: {what}"),
            Self::InvalidTrieProof(what) => write!(f, "invalid Substrate trie proof: {what}"),
            Self::ProofValueMismatch => f.write_str("Substrate trie proof value mismatch"),
            Self::ConflictingCommitment => f.write_str("conflicting BEEFY commitment at same block"),
        }
    }
}

impl std::error::Error for Error {}
