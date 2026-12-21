//! Deliverables 3, 4, 5: finality, validator-set rotation, partial catch-up, on recorded data.
mod common;
use penumbra_ibc_client_bnb::bls::verify_attestation;
use penumbra_ibc_client_bnb::header::BscHeader;
use penumbra_ibc_client_bnb::verify::{verify_header, Ladder};
use penumbra_ibc_client_bnb::Error;
use common::*;

const CHAINS: [&str; 2] = ["chapel", "mainnet"];

/// Every attestation recorded around both boundaries verifies with the set the rule picks
/// (snapshot(T-1)), and not with the set on the other side of the boundary. The first target
/// signed by the new set is E + (n/2+1)*tl, derived from the old set (never hardcoded).
#[test]
fn switch_rule_matches_real_bls() {
    for c in CHAINS.map(chain) {
        let mut ladder = Ladder::from_trusted(1000, c.trusted_height, c.set(c.prev_epoch), c.set(c.prev_epoch)).unwrap();
        for &e in &c.epochs {
            let old = ladder.in_force(e - 1).unwrap().clone();
            ladder.push_epoch(e, c.set(e)).unwrap();
            let new = c.set(e);
            let first_new_target = e + (old.len() as u64 / 2 + 1) * old.turn_length as u64;
            let expected = if c.chain_id == 97 { e + 40 } else { e + 88 }; // N9 / Q5 observation
            assert_eq!(first_new_target, expected, "{} {e}", c.name);
            assert_ne!(old, new, "{} epoch {e}: set changed (else the test proves nothing)", c.name);
            let (mut n_old, mut n_new) = (0, 0);
            for n in e + 1..=e + 100 {
                let h = BscHeader::decode(&c.rlp(n)).unwrap();
                let Some(a) = h.attestation(1000).unwrap() else { continue };
                let t = a.data.target_number;
                let rule = ladder.in_force(t - 1).unwrap();
                verify_attestation(&a, rule).unwrap_or_else(|err| panic!("{} carrier {n} target {t}: {err}", c.name));
                let other = if rule == &new { &old } else { &new };
                assert!(verify_attestation(&a, other).is_err(), "{} target {t} verifies with both sets", c.name);
                if t >= first_new_target {
                    assert_eq!(rule, &new);
                    n_new += 1;
                } else {
                    assert_eq!(rule, &old);
                    n_old += 1;
                }
            }
            assert!(n_old > 30 && n_new > 10, "{} {e}: {n_old} old / {n_new} new", c.name);
        }
    }
}

/// Seal + in-turn difficulty on every recorded header in [E-5, E+100], using the same ladder.
#[test]
fn seals_and_inturn_follow_switch_rule() {
    for c in CHAINS.map(chain) {
        let mut ladder = Ladder::from_trusted(1000, c.trusted_height, c.set(c.prev_epoch), c.set(c.prev_epoch)).unwrap();
        let mut checked = 0;
        for &e in &c.epochs {
            ladder.push_epoch(e, c.set(e)).unwrap();
            for n in e - 4..=e + 100 {
                let h = BscHeader::decode(&c.rlp(n)).unwrap();
                penumbra_ibc_client_bnb::verify::verify_seal(&h, ladder.in_force(n - 1).unwrap(), c.chain_id)
                    .unwrap_or_else(|err| panic!("{} {n}: {err}", c.name));
                checked += 1;
            }
        }
        for n in c.target - 1..=c.target + 8 {
            let h = BscHeader::decode(&c.rlp(n)).unwrap();
            penumbra_ibc_client_bnb::verify::verify_seal(&h, ladder.in_force(n - 1).unwrap(), c.chain_id).unwrap();
            checked += 1;
        }
        assert!(checked > 200);
    }
}

fn seg(c: &Chain, head: u64) -> penumbra_ibc_client_bnb::types::FinalizedSegment {
    c.segment(head, c.finality_len(head))
}

#[test]
fn one_epoch_update() {
    for c in CHAINS.map(chain) {
        let cs = c.client_state();
        let tr = c.trusted_consensus_state();
        let s0 = c.set_bytes(c.prev_epoch);
        let e1 = c.epochs[0];
        let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, e1)]);
        let out = verify_header(&cs, &tr, &msg, c.now_after(rpc_ms(c.json(e1)))).unwrap();
        assert_eq!(out.height, e1);
        assert_eq!(out.header_hash, h32(&c.json(e1)["hash"]));
        assert_eq!(out.consensus_state.state_root, hb(&c.json(e1)["stateRoot"]));
        assert_eq!(out.consensus_state.timestamp_ms, rpc_ms(c.json(e1)));
        assert_eq!(out.consensus_state.announced_validator_set_hash, c.set(e1).hash().to_vec());
        // at E the old set is still in force
        assert_eq!(out.consensus_state.active_validator_set_hash, c.set(c.prev_epoch).hash().to_vec());
        assert_eq!(out.epochs_crossed, vec![e1]);
    }
}

fn full_update(c: &Chain) -> penumbra_ibc_client_bnb::verify::UpdateOutput {
    let s0 = c.set_bytes(c.prev_epoch);
    let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(c, c.epochs[0]), seg(c, c.epochs[1]), seg(c, c.target)]);
    verify_header(&c.client_state(), &c.trusted_consensus_state(), &msg, c.now_after(rpc_ms(c.json(c.target)))).unwrap()
}

#[test]
fn two_boundary_update_to_target() {
    for c in CHAINS.map(chain) {
        let out = full_update(&c);
        assert_eq!(out.height, c.target);
        assert_eq!(out.consensus_state.state_root, hb(&c.json(c.target)["stateRoot"]));
        let s2 = c.set(c.epochs[1]).hash().to_vec();
        assert_eq!(out.consensus_state.announced_validator_set_hash, s2);
        assert_eq!(out.consensus_state.active_validator_set_hash, s2, "target E2+200 is past the switch");
        assert_eq!(out.epochs_crossed, c.epochs);
    }
}

/// Partial catch-up: E1-5 -> E1 -> E1+20 (before switch) -> E1+95 (after) -> E2 -> T,
/// each step trusting the previous output; the final state equals the one-shot update.
#[test]
fn multi_step_catch_up_equals_one_shot() {
    for c in CHAINS.map(chain) {
        let cs = c.client_state();
        let (e1, e2) = (c.epochs[0], c.epochs[1]);
        let mut trusted_h = c.trusted_height;
        let mut trusted = c.trusted_consensus_state();
        let mut cur = c.set_bytes(c.prev_epoch);
        let mut prev = cur.clone();
        let steps: Vec<(Vec<u64>, Vec<u8>, Vec<u8>)> = vec![
            (vec![e1], c.set_bytes(e1), c.set_bytes(c.prev_epoch)),
            (vec![e1 + 20], c.set_bytes(e1), c.set_bytes(c.prev_epoch)),
            (vec![e1 + 95], c.set_bytes(e1), c.set_bytes(e1)), // past the switch on both chains (E+39 / E+87)
            (vec![e2], c.set_bytes(e2), c.set_bytes(e1)),
            (vec![c.target], c.set_bytes(e2), c.set_bytes(e2)),
        ];
        for (heads, want_cur, want_prev) in steps {
            let segs = heads.iter().map(|&h| seg(&c, h)).collect();
            let msg = c.header_msg(trusted_h, &cur, &prev, segs);
            let t = *heads.last().unwrap();
            let out = verify_header(&cs, &trusted, &msg, c.now_after(rpc_ms(c.json(t))))
                .unwrap_or_else(|e| panic!("{} step to {t}: {e}", c.name));
            assert_eq!(out.height, t);
            assert_eq!(out.consensus_state.announced_validator_set_hash, penumbra_ibc_client_bnb::keccak256(&want_cur).to_vec(), "{t}");
            assert_eq!(out.consensus_state.active_validator_set_hash, penumbra_ibc_client_bnb::keccak256(&want_prev).to_vec(), "{t}");
            trusted_h = t;
            trusted = out.consensus_state;
            cur = want_cur;
            prev = want_prev;
        }
        assert_eq!(trusted, full_update(&c).consensus_state, "{}", c.name);
    }
}

/// Extra trailing descendants in a segment are accepted (the relayer may over-supply).
#[test]
fn longer_segment_accepted() {
    for c in CHAINS.map(chain) {
        let (e1, s0) = (c.epochs[0], c.set_bytes(c.prev_epoch));
        let len = c.finality_len(e1) + 3;
        let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![c.segment(e1, len)]);
        let out = verify_header(&c.client_state(), &c.trusted_consensus_state(), &msg, c.now_after(rpc_ms(c.json(e1)))).unwrap();
        assert_eq!(out.height, e1);
    }
}

#[test]
fn error_type_is_specific_for_missing_finality() {
    let c = chain("chapel");
    let s0 = c.set_bytes(c.prev_epoch);
    let e1 = c.epochs[0];
    // only head + 1 child: the finalizing attestation is not included
    let msg = c.header_msg(c.trusted_height, &s0, &s0, vec![c.segment(e1, 2)]);
    let r = verify_header(&c.client_state(), &c.trusted_consensus_state(), &msg, c.now_after(rpc_ms(c.json(e1))));
    assert_eq!(r.unwrap_err(), Error::NotFinalized(e1));
}
