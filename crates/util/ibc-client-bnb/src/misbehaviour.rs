//! Misbehaviour: two conflicting finalized blocks at one height freeze the client.
//!
//! Two forms:
//! 1. `Misbehaviour { header_1, header_2 }`: both updates verify (each against its own trusted
//!    consensus state, possibly at different trusted heights) and finalize *different* block
//!    hashes at the *same* height.
//! 2. An update for a height that already has a stored consensus state, yielding a different
//!    consensus state (`on_existing_height`).
//!
//! UNVERIFIED on real data: no two conflicting BLS-finalized BSC blocks exist to record, and
//! they cannot be manufactured without validator keys. The detection logic is tested with
//! real (non-conflicting) data and with synthetic consensus states only.

use crate::error::Error;
use crate::types::{ClientState, ConsensusState, Misbehaviour};
use crate::verify::verify_header;

/// Verify a misbehaviour submission. `trusted_1/2` are the stored consensus states at
/// `header_1/2.trusted_height`. Returns the conflicting height; the caller freezes the client.
pub fn verify_misbehaviour(
    cs: &ClientState,
    trusted_1: &ConsensusState,
    trusted_2: &ConsensusState,
    m: &Misbehaviour,
    now_ms: u64,
) -> Result<u64, Error> {
    let h1 = m.header_1.as_ref().ok_or(Error::Misbehaviour("header_1 missing"))?;
    let h2 = m.header_2.as_ref().ok_or(Error::Misbehaviour("header_2 missing"))?;
    let o1 = verify_header(cs, trusted_1, h1, now_ms)?;
    let o2 = verify_header(cs, trusted_2, h2, now_ms)?;
    if o1.height != o2.height {
        return Err(Error::Misbehaviour("different heights"));
    }
    if o1.header_hash == o2.header_hash {
        return Err(Error::Misbehaviour("same block"));
    }
    Ok(o1.height)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExistingHeight {
    /// identical consensus state already stored: no-op
    Duplicate,
    /// different consensus state for a height already stored: freeze
    Conflict,
}

pub fn on_existing_height(stored: &ConsensusState, new: &ConsensusState) -> ExistingHeight {
    if stored == new {
        ExistingHeight::Duplicate
    } else {
        ExistingHeight::Conflict
    }
}

pub fn freeze(cs: &ClientState) -> ClientState {
    let mut n = cs.clone();
    n.frozen = true;
    n
}
