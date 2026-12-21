//! Deliverables 8 and 9: misbehaviour detection and negative tests, on recorded data.
mod common;
use penumbra_ibc_client_bnb::header::{BscHeader, VoteAttestation};
use penumbra_ibc_client_bnb::misbehaviour::{freeze, on_existing_height, verify_misbehaviour, ExistingHeight};
use penumbra_ibc_client_bnb::types::{FinalizedSegment, Header, Misbehaviour};
use penumbra_ibc_client_bnb::verify::verify_header;
use penumbra_ibc_client_bnb::Error;
use common::*;

const CHAINS: [&str; 2] = ["chapel", "mainnet"];

fn seg(c: &Chain, head: u64) -> FinalizedSegment {
    c.segment(head, c.finality_len(head))
}

fn full_msg(c: &Chain) -> Header {
    let s0 = c.set_bytes(c.prev_epoch);
    c.header_msg(c.trusted_height, &s0, &s0, vec![seg(c, c.epochs[0]), seg(c, c.epochs[1]), seg(c, c.target)])
}

fn now(c: &Chain) -> u64 {
    c.now_after(rpc_ms(c.json(c.target)))
}

fn run(c: &Chain, msg: &Header) -> Result<penumbra_ibc_client_bnb::verify::UpdateOutput, Error> {
    verify_header(&c.client_state(), &c.trusted_consensus_state(), msg, now(c))
}

/// Re-encode the attestation inside a header's extraData (changes the header hash; the seal
/// no longer matches, but finality is checked before seals so the specific error surfaces).
fn with_attestation(raw: &[u8], f: impl Fn(&mut VoteAttestation)) -> Vec<u8> {
    let h = BscHeader::decode(raw).unwrap();
    let mut a = h.attestation(1000).unwrap().unwrap();
    let start = 32 + h.validator_section(1000).unwrap().map(|s| s.len()).unwrap_or(0);
    let end = h.extra.len() - 65;
    f(&mut a);
    let mut extra = h.extra[..start].to_vec();
    extra.extend(a.encode());
    extra.extend_from_slice(&h.extra[end..]);
    // rebuild header RLP with the new extra
    let items = penumbra_ibc_client_bnb::rlp::decode_list(raw).unwrap();
    let mut parts: Vec<Vec<u8>> = items.iter().map(|r| r.raw.to_vec()).collect();
    parts[12] = penumbra_ibc_client_bnb::rlp::encode_bytes(&extra);
    penumbra_ibc_client_bnb::rlp::encode_list(&parts)
}

/// Index (in the target segment) of the header carrying Source = T, Target = T+1.
fn finality_carrier(c: &Chain) -> usize {
    (c.finality_len(c.target) - 1) as usize
}

#[test]
fn baseline_full_update_passes() {
    for c in CHAINS.map(chain) {
        run(&c, &full_msg(&c)).unwrap();
    }
}

#[test]
fn attestation_under_quorum() {
    for c in CHAINS.map(chain) {
        let mut msg = full_msg(&c);
        let k = finality_carrier(&c);
        let n = c.set(c.epochs[1]).len();
        let q = c.set(c.epochs[1]).quorum();
        let seg = msg.segments.last_mut().unwrap();
        seg.headers[k] = with_attestation(&seg.headers[k], |a| {
            // keep exactly q-1 of the signers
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
        assert_eq!(run(&c, &msg).unwrap_err(), Error::QuorumNotMet { votes: q - 1, required: q }, "{}", c.name);
    }
}

#[test]
fn dropped_signer_above_quorum_breaks_signature() {
    for c in CHAINS.map(chain) {
        let mut msg = full_msg(&c);
        let k = finality_carrier(&c);
        let seg = msg.segments.last_mut().unwrap();
        let mut dropped = false;
        // drop the lowest signer; only meaningful if still >= quorum afterwards (checked below)
        seg.headers[k] = with_attestation(&seg.headers[k], |a| a.vote_address_set &= a.vote_address_set - 1);
        let a = BscHeader::decode(&seg.headers[k]).unwrap().attestation(1000).unwrap().unwrap();
        if (a.vote_address_set.count_ones() as usize) >= c.set(c.epochs[1]).quorum() {
            dropped = true;
            assert_eq!(run(&c, &msg).unwrap_err(), Error::BlsSignature, "{}", c.name);
        }
        eprintln!("{}: above-quorum drop tested: {dropped}", c.name);
    }
}

#[test]
fn vote_bit_out_of_range() {
    for c in CHAINS.map(chain) {
        let mut msg = full_msg(&c);
        let k = finality_carrier(&c);
        let n = c.set(c.epochs[1]).len();
        let seg = msg.segments.last_mut().unwrap();
        seg.headers[k] = with_attestation(&seg.headers[k], |a| a.vote_address_set |= 1 << n);
        assert_eq!(run(&c, &msg).unwrap_err(), Error::VoteBitOutOfRange);
    }
}

#[test]
fn wrong_validator_set_other_side_of_boundary() {
    for c in CHAINS.map(chain) {
        // claim the E1 set is already in force at E1-5: hashes consistent, but E1's own
        // attestations are signed by the old set -> BLS fails
        let s1 = c.set_bytes(c.epochs[0]);
        let mut tr = c.trusted_consensus_state();
        tr.announced_validator_set_hash = penumbra_ibc_client_bnb::keccak256(&s1).to_vec();
        tr.active_validator_set_hash = penumbra_ibc_client_bnb::keccak256(&s1).to_vec();
        let msg = c.header_msg(c.trusted_height, &s1, &s1, vec![seg(&c, c.epochs[0])]);
        let r = verify_header(&c.client_state(), &tr, &msg, now(&c));
        assert_eq!(r.unwrap_err(), Error::BlsSignature, "{}", c.name);
        // sets in the message not matching the trusted consensus state
        let msg = c.header_msg(c.trusted_height, &s1, &s1, vec![seg(&c, c.epochs[0])]);
        assert_eq!(run(&c, &msg).unwrap_err(), Error::TrustedValidatorSetHash);
    }
}

#[test]
fn skipped_epoch_boundary() {
    for c in CHAINS.map(chain) {
        let s0 = c.set_bytes(c.prev_epoch);
        // E1 omitted
        let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[1]), seg(&c, c.target)]);
        assert_eq!(run(&c, &msg).unwrap_err(), Error::MissingEpochBoundary(c.epochs[0]));
        // E2 omitted
        let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[0]), seg(&c, c.target)]);
        assert_eq!(run(&c, &msg).unwrap_err(), Error::MissingEpochBoundary(c.epochs[1]));
        // non-epoch intermediate
        let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[0]), seg(&c, c.epochs[0] + 20), seg(&c, c.epochs[1])]);
        assert_eq!(run(&c, &msg).unwrap_err(), Error::NonEpochIntermediate(c.epochs[0] + 20));
        // out of order
        let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[0]), seg(&c, c.epochs[0])]);
        assert_eq!(run(&c, &msg).unwrap_err(), Error::NonIncreasingHeight);
    }
}

#[test]
fn tampered_state_root() {
    for c in CHAINS.map(chain) {
        let mut msg = full_msg(&c);
        let mut j = c.json(c.target).clone();
        let mut root = hb(&j["stateRoot"]);
        root[0] ^= 1;
        j["stateRoot"] = serde_json::json!(format!("0x{}", hex::encode(root)));
        msg.segments.last_mut().unwrap().headers[0] = header_rlp(&j);
        // the child's parentHash no longer links
        assert_eq!(run(&c, &msg).unwrap_err(), Error::ParentLink(c.target + 1));
        // single-header segment with the tampered head and the real descendants also fails:
        // the attestations name the real hash, so the head is not finalized
        let mut msg2 = full_msg(&c);
        let real = msg2.segments.last().unwrap().headers.clone();
        msg2.segments.last_mut().unwrap().headers = vec![header_rlp(&j), real[1].clone()];
        assert!(run(&c, &msg2).is_err());
    }
}

#[test]
fn wrong_chain_id() {
    for c in CHAINS.map(chain) {
        let mut cs = c.client_state();
        cs.chain_id = if c.chain_id == 56 { 97 } else { 56 };
        let r = verify_header(&cs, &c.trusted_consensus_state(), &full_msg(&c), now(&c));
        assert!(matches!(r, Err(Error::Seal(_)) | Err(Error::UnauthorizedSigner(_))), "{}: {r:?}", c.name);
        cs.chain_id = 1;
        let r = verify_header(&cs, &c.trusted_consensus_state(), &full_msg(&c), now(&c));
        assert_eq!(r.unwrap_err(), Error::UnsupportedChainId(1));
    }
}

#[test]
fn header_from_future() {
    for c in CHAINS.map(chain) {
        let ts = rpc_ms(c.json(c.target));
        let cs = c.client_state();
        let drift = cs.max_clock_drift_secs * 1000;
        let r = verify_header(&cs, &c.trusted_consensus_state(), &full_msg(&c), ts - drift - 1);
        assert_eq!(r.unwrap_err(), Error::HeaderFromFuture);
        verify_header(&cs, &c.trusted_consensus_state(), &full_msg(&c), ts - drift).unwrap();
    }
}

#[test]
fn expired_trusting_period() {
    for c in CHAINS.map(chain) {
        let cs = c.client_state();
        let tr = c.trusted_consensus_state();
        let exp = tr.timestamp_ms + cs.trusting_period_secs * 1000;
        assert_eq!(verify_header(&cs, &tr, &full_msg(&c), exp).unwrap_err(), Error::TrustingPeriodExpired);
        verify_header(&cs, &tr, &full_msg(&c), exp - 1).unwrap();
    }
}

#[test]
fn frozen_and_fork_version() {
    let c = chain("chapel");
    let mut cs = c.client_state();
    cs.frozen = true;
    assert_eq!(verify_header(&cs, &c.trusted_consensus_state(), &full_msg(&c), now(&c)).unwrap_err(), Error::ClientFrozen);
    let mut cs = c.client_state();
    cs.fork_rules_version += 1;
    assert!(matches!(verify_header(&cs, &c.trusted_consensus_state(), &full_msg(&c), now(&c)), Err(Error::ForkRulesVersion { .. })));
}

#[test]
fn broken_parent_link_in_segment() {
    let c = chain("mainnet");
    let mut msg = full_msg(&c);
    let seg = msg.segments.last_mut().unwrap();
    seg.headers.remove(1); // gap
    assert!(matches!(run(&c, &msg), Err(Error::ParentLink(_))));
}

#[test]
fn bad_seal_detected() {
    // flip a byte of a seal in a non-carrier descendant that nothing else references: only the
    // seal check can catch it (hash links: it's the last header of the E1 segment)
    for c in CHAINS.map(chain) {
        let s0 = c.set_bytes(c.prev_epoch);
        let e1 = c.epochs[0];
        let mut s = c.segment(e1, c.finality_len(e1) + 1);
        let last = s.headers.len() - 1;
        let mut j = c.json(e1 + last as u64).clone();
        let mut ex = hb(&j["extraData"]);
        let l = ex.len();
        ex[l - 30] ^= 1; // inside s of the seal
        j["extraData"] = serde_json::json!(format!("0x{}", hex::encode(ex)));
        s.headers[last] = header_rlp(&j);
        let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![s]);
        let r = run(&c, &msg);
        assert!(matches!(r, Err(Error::Seal(_)) | Err(Error::UnauthorizedSigner(_))), "{}: {r:?}", c.name);
    }
}

// ------------------------------------------------------------------ misbehaviour

#[test]
fn misbehaviour_same_block_is_not_misbehaviour() {
    for c in CHAINS.map(chain) {
        let tr = c.trusted_consensus_state();
        let m = Misbehaviour { header_1: Some(full_msg(&c)), header_2: Some(full_msg(&c)) };
        assert_eq!(verify_misbehaviour(&c.client_state(), &tr, &tr, &m, now(&c)).unwrap_err(), Error::Misbehaviour("same block"));
        // same target reached from a different trusted state (E1): still the same block
        let s0 = c.set_bytes(c.prev_epoch);
        let one = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[0])]);
        let o1 = verify_header(&c.client_state(), &tr, &one, now(&c)).unwrap();
        let s1 = c.set_bytes(c.epochs[0]);
        let h2 = c.header_msg(c.epochs[0], &s1, &s0, vec![seg(&c, c.epochs[1]), seg(&c, c.target)]);
        let m = Misbehaviour { header_1: Some(full_msg(&c)), header_2: Some(h2) };
        assert_eq!(
            verify_misbehaviour(&c.client_state(), &tr, &o1.consensus_state, &m, now(&c)).unwrap_err(),
            Error::Misbehaviour("same block")
        );
    }
}

#[test]
fn misbehaviour_different_heights_rejected() {
    let c = chain("chapel");
    let tr = c.trusted_consensus_state();
    let s0 = c.set_bytes(c.prev_epoch);
    let one = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[0])]);
    let m = Misbehaviour { header_1: Some(full_msg(&c)), header_2: Some(one) };
    assert_eq!(verify_misbehaviour(&c.client_state(), &tr, &tr, &m, now(&c)).unwrap_err(), Error::Misbehaviour("different heights"));
}

#[test]
fn misbehaviour_with_forged_second_header_does_not_freeze() {
    // A forged conflicting header (tampered state root) fails verification: no freeze.
    let c = chain("mainnet");
    let tr = c.trusted_consensus_state();
    let mut forged = full_msg(&c);
    let mut j = c.json(c.target).clone();
    j["stateRoot"] = serde_json::json!(format!("0x{}", "22".repeat(32)));
    forged.segments.last_mut().unwrap().headers[0] = header_rlp(&j);
    let m = Misbehaviour { header_1: Some(full_msg(&c)), header_2: Some(forged) };
    assert!(verify_misbehaviour(&c.client_state(), &tr, &tr, &m, now(&c)).is_err());
}

#[test]
fn existing_height_conflict_freezes() {
    // Logic only (UNVERIFIED on real conflicting data): a different consensus state for a
    // stored height is a conflict and freezes; an identical one is a no-op.
    let c = chain("chapel");
    let out = run(&c, &full_msg(&c)).unwrap();
    assert_eq!(on_existing_height(&out.consensus_state, &out.consensus_state), ExistingHeight::Duplicate);
    let mut other = out.consensus_state.clone();
    other.state_root[0] ^= 1;
    assert_eq!(on_existing_height(&out.consensus_state, &other), ExistingHeight::Conflict);
    let frozen = freeze(&c.client_state());
    assert!(frozen.frozen);
    assert_eq!(verify_header(&frozen, &c.trusted_consensus_state(), &full_msg(&c), now(&c)).unwrap_err(), Error::ClientFrozen);
}
