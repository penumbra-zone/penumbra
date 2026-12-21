//! Header update verification (I3).
//!
//! Trust chain: the trusted consensus state names the validator set in force at the trusted
//! height h (and the latest announced one). Every epoch block E in (h, target] must be supplied
//! as the head of a `FinalizedSegment` and proven final by BLS attestations of the set in force
//! at E-1 / E (always the *old* set: the switch happens at E + check_len, check_len >= 1).
//! Only then is E's validator list trusted. The target is proven final the same way with the
//! set in force at target-1 / target.
//!
//! Finality of block F (BEP-126; snapshot.go:199-236 + getFinalizedNumber, snapshot.go:278-283):
//! - F justified: an attestation with Target = (F, hash F), checked against snapshot(F-1);
//! - F finalized: an attestation with Source = (F, hash F), Target = (F+1, hash F+1), checked
//!   against snapshot(F).
//!
//! Both are required (BSC nodes only accept source = highest justified block, parlia.go:500-512).
//! Every ancestor of a finalized block inside the segment (parent-hash linked) is final too.
//!
//! Validator set in force for snapshot(x) (snapshot.go:243-245, :374): with E = x - x % L and
//! old = set in force before the switch (announced at E - L),
//!   in_force(x) = announced(E) if x >= E + old.check_len() else old,
//! where check_len = (n_old/2 + 1) * turnLength_old - 1. Attestations targeting T use
//! snapshot(T-1) (parlia.go:539-545); the seal of block N uses snapshot(N-1) (parlia.go:700-726).

use crate::bls::verify_attestation;
use crate::error::Error;
use crate::fork::{self, rules_at};
use crate::header::{BscHeader, VoteAttestation};
use crate::types::{ClientState, ConsensusState, Header};
use crate::validator_set::ValidatorSet;
use crate::Hash;
use std::sync::Arc;

/// Max headers in one segment (head + descendants). Normal direct finality needs 3-5 after Fermi.
pub const MAX_SEGMENT_HEADERS: usize = 16;

/// Proposed trusting period (N1): 2/3 of StakeHub.unbondPeriod read live on 2026-11-18/19
/// (mainnet 604800 s, Chapel 259201 s). See README "N1". Needs human sign-off.
pub fn proposed_trusting_period_secs(chain_id: u64) -> u64 {
    match chain_id {
        56 => 403_200,
        97 => 172_800,
        _ => 0,
    }
}

#[derive(Clone, Debug)]
struct EpochEntry {
    epoch: u64,
    announced: Arc<ValidatorSet>,
    /// set in force from `epoch` until `switch_at - 1`; `None` = unknown (switch already at or before trusted h)
    before: Option<Arc<ValidatorSet>>,
    /// first x whose snapshot(x) holds `announced`
    switch_at: u64,
}

/// The sequence of validator sets known from trusted data, answering "which set is in force
/// in snapshot(x)".
#[derive(Clone, Debug)]
pub struct Ladder {
    pub epoch_length: u64,
    entries: Vec<EpochEntry>,
}

fn check_len_ok(s: &ValidatorSet, epoch_length: u64) -> Result<u64, Error> {
    let c = s.check_len();
    // c == 0 would make an epoch block's own finality link (snapshot(E)) be checked against the
    // set it announces; c >= L would never switch. Neither occurs on either chain; fail closed.
    if c == 0 || c >= epoch_length {
        return Err(Error::ValidatorSet("switch offset out of range"));
    }
    Ok(c)
}

impl Ladder {
    /// From a trusted consensus state at height `h`: `announced` by the latest epoch
    /// block <= h, `active` = in force at h (see `types::ConsensusState`).
    pub fn from_trusted(epoch_length: u64, h: u64, announced: ValidatorSet, active: ValidatorSet) -> Result<Self, Error> {
        let epoch = h - h % epoch_length;
        let entry = if announced == active {
            check_len_ok(&announced, epoch_length)?;
            EpochEntry { epoch, announced: Arc::new(announced), before: None, switch_at: h }
        } else {
            let c = check_len_ok(&active, epoch_length)?;
            let switch_at = epoch + c;
            if h >= switch_at {
                return Err(Error::ValidatorSet("trusted sets inconsistent with height (switch already passed)"));
            }
            EpochEntry { epoch, announced: Arc::new(announced), before: Some(Arc::new(active)), switch_at }
        };
        Ok(Self { epoch_length, entries: vec![entry] })
    }

    /// Set in force in snapshot(x).
    pub fn in_force(&self, x: u64) -> Result<&ValidatorSet, Error> {
        let l = self.epoch_length;
        let e = self.entries.iter().rev().find(|e| e.epoch <= x).ok_or(Error::UnknownValidatorSet(x))?;
        if x < e.epoch + l {
            if x >= e.switch_at {
                return Ok(&e.announced);
            }
            return e.before.as_deref().ok_or(Error::UnknownValidatorSet(x));
        }
        // x is in the following epoch, whose header is not trusted (yet): only the part before
        // its switch is known, and it is `e.announced` (its own switch is < e.epoch + L).
        let next = e.epoch + l;
        if x < next + l && x < next + check_len_ok(&e.announced, l)? {
            return Ok(&e.announced);
        }
        Err(Error::UnknownValidatorSet(x))
    }

    /// The set announced by the latest trusted epoch block <= x.
    pub fn announced(&self, x: u64) -> Result<&ValidatorSet, Error> {
        let e = self.entries.iter().rev().find(|e| e.epoch <= x).ok_or(Error::UnknownValidatorSet(x))?;
        if x >= e.epoch + self.epoch_length {
            return Err(Error::UnknownValidatorSet(x));
        }
        Ok(&e.announced)
    }

    /// Add the (now trusted) validator set announced by epoch block `epoch`.
    pub fn push_epoch(&mut self, epoch: u64, announced: ValidatorSet) -> Result<(), Error> {
        let last = self.entries.last().expect("ladder never empty");
        if epoch != last.epoch + self.epoch_length {
            return Err(Error::MissingEpochBoundary(last.epoch + self.epoch_length));
        }
        let before = Arc::new(self.in_force(epoch - 1)?.clone());
        check_len_ok(&announced, self.epoch_length)?;
        let switch_at = epoch + check_len_ok(&before, self.epoch_length)?;
        self.entries.push(EpochEntry { epoch, announced: Arc::new(announced), before: Some(before), switch_at });
        Ok(())
    }
}

/// Seal: signer == coinbase, coinbase in snapshot(N-1)'s set, difficulty 2 iff in turn
/// (parlia.go:205-227, :700-726, :996-1000; snapshot.go:462-471).
pub fn verify_seal(h: &BscHeader, set: &ValidatorSet, chain_id: u64) -> Result<(), Error> {
    let signer = h.recover_signer(chain_id)?;
    if signer != h.coinbase {
        return Err(Error::Seal("signer is not coinbase"));
    }
    if !set.contains(&signer) {
        return Err(Error::UnauthorizedSigner(h.number));
    }
    let want = if set.inturn(h.number) == &signer { 2 } else { 1 };
    if h.difficulty != want {
        return Err(Error::WrongDifficulty(h.number));
    }
    Ok(())
}

/// Find the first header F in `hs` that is justified and directly finalized by attestations
/// carried in `hs`; verify both attestations' BLS against the ladder. Returns F's index.
pub fn finalized_index(hs: &[BscHeader], ladder: &Ladder, epoch_length: u64) -> Result<usize, Error> {
    let mut atts: Vec<VoteAttestation> = Vec::new();
    for h in hs {
        if let Some(a) = h.attestation(epoch_length)? {
            atts.push(a);
        }
    }
    for j in 0..hs.len().saturating_sub(1) {
        let (f, c) = (&hs[j], &hs[j + 1]);
        let just = atts.iter().find(|a| a.data.target_number == f.number && a.data.target_hash == f.hash);
        let link = atts.iter().find(|a| {
            a.data.source_number == f.number
                && a.data.source_hash == f.hash
                && a.data.target_number == c.number
                && a.data.target_hash == c.hash
        });
        if let (Some(just), Some(link)) = (just, link) {
            verify_attestation(just, ladder.in_force(f.number - 1)?)?;
            verify_attestation(link, ladder.in_force(f.number)?)?;
            return Ok(j);
        }
    }
    Err(Error::NotFinalized(hs.first().map(|h| h.number).unwrap_or(0)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOutput {
    pub height: u64,
    pub header_hash: Hash,
    pub consensus_state: ConsensusState,
    /// epoch blocks crossed (each verified final), ascending
    pub epochs_crossed: Vec<u64>,
}

fn decode_set(b: &[u8]) -> Result<ValidatorSet, Error> {
    ValidatorSet::decode(b)
}

/// Verify an update message against the trusted consensus state at `msg.trusted_height`.
/// `now_ms` is the host chain's (Penumbra block) time in milliseconds.
pub fn verify_header(cs: &ClientState, trusted: &ConsensusState, msg: &Header, now_ms: u64) -> Result<UpdateOutput, Error> {
    if cs.frozen {
        return Err(Error::ClientFrozen);
    }
    fork::table(cs.chain_id)?;
    if cs.fork_rules_version != fork::FORK_RULES_VERSION {
        return Err(Error::ForkRulesVersion { client: cs.fork_rules_version, compiled: fork::FORK_RULES_VERSION });
    }
    // trusting period (strict): now < trusted.ts + period
    let expiry = trusted.timestamp_ms.saturating_add(cs.trusting_period_secs.saturating_mul(1000));
    if now_ms >= expiry {
        return Err(Error::TrustingPeriodExpired);
    }
    // trusted validator sets
    let cur = decode_set(&msg.trusted_announced_validators)?;
    if cur.hash().as_slice() != trusted.announced_validator_set_hash.as_slice() {
        return Err(Error::TrustedValidatorSetHash);
    }
    let prev = if msg.trusted_active_validators.is_empty() {
        cur.clone()
    } else {
        decode_set(&msg.trusted_active_validators)?
    };
    if prev.hash().as_slice() != trusted.active_validator_set_hash.as_slice() {
        return Err(Error::TrustedValidatorSetHash);
    }
    let l = rules_at(cs.chain_id, trusted.timestamp_ms / 1000)?.epoch_length;
    let h = msg.trusted_height;
    let mut ladder = Ladder::from_trusted(l, h, cur, prev)?;

    if msg.segments.is_empty() {
        return Err(Error::EmptyUpdate);
    }
    let mut prev_head = h;
    let mut prev_ts = trusted.timestamp_ms;
    let mut last: Option<BscHeader> = None;
    let mut epochs_crossed = vec![];
    let nseg = msg.segments.len();
    for (i, seg) in msg.segments.iter().enumerate() {
        if seg.headers.len() < 2 {
            return Err(Error::NotFinalized(0));
        }
        if seg.headers.len() > MAX_SEGMENT_HEADERS {
            return Err(Error::SegmentTooLong(seg.headers.len()));
        }
        let hs = seg.headers.iter().map(|r| BscHeader::decode(r)).collect::<Result<Vec<_>, _>>()?;
        for x in &hs {
            let rules = rules_at(cs.chain_id, x.time)?;
            if rules.epoch_length != l {
                return Err(Error::ForkRules("epoch length changes within update"));
            }
            x.check_format(&rules)?;
        }
        for w in hs.windows(2) {
            if w[1].number != w[0].number + 1 || w[1].parent_hash != w[0].hash {
                return Err(Error::ParentLink(w[1].number));
            }
        }
        let head = &hs[0];
        if head.number <= prev_head {
            return Err(Error::NonIncreasingHeight);
        }
        let next_epoch = (prev_head / l + 1) * l;
        if head.number > next_epoch {
            return Err(Error::MissingEpochBoundary(next_epoch));
        }
        let is_epoch = head.number == next_epoch;
        if !is_epoch && i + 1 != nseg {
            return Err(Error::NonEpochIntermediate(head.number));
        }
        let ts = head.timestamp_ms()?;
        if ts <= prev_ts {
            return Err(Error::NonMonotonicTime);
        }
        // finality, against the sets trusted so far (this epoch's list not yet trusted)
        finalized_index(&hs, &ladder, l)?;
        if is_epoch {
            let set = decode_set(head.validator_section(l)?.ok_or(Error::ExtraData("epoch block without validators"))?)?;
            ladder.push_epoch(head.number, set)?;
            epochs_crossed.push(head.number);
        }
        for x in &hs {
            verify_seal(x, ladder.in_force(x.number - 1)?, cs.chain_id)?;
        }
        prev_head = head.number;
        prev_ts = ts;
        last = Some(hs.into_iter().next().unwrap());
    }
    let target = last.expect("segments non-empty");
    if prev_ts > now_ms.saturating_add(cs.max_clock_drift_secs.saturating_mul(1000)) {
        return Err(Error::HeaderFromFuture);
    }
    let consensus_state = ConsensusState {
        state_root: target.state_root.to_vec(),
        timestamp_ms: prev_ts,
        announced_validator_set_hash: ladder.announced(target.number)?.hash().to_vec(),
        active_validator_set_hash: ladder.in_force(target.number)?.hash().to_vec(),
    };
    Ok(UpdateOutput { height: target.number, header_hash: target.hash, consensus_state, epochs_crossed })
}

/// New client state after a successful update.
pub fn apply_update(cs: &ClientState, out: &UpdateOutput) -> ClientState {
    let mut n = cs.clone();
    n.latest_height = n.latest_height.max(out.height);
    n
}
