//! Deliverable 10 (proptest part): mutation properties on real data.
//! - flipping any single byte of any header in a valid update makes the update fail;
//! - flipping any single byte of any node of a valid storage/account proof makes it fail;
//! - decoders never panic on arbitrary input.
mod common;
use penumbra_ibc_client_bnb::header::{BscHeader, VoteAttestation};
use penumbra_ibc_client_bnb::types::{Header, MembershipProof};
use penumbra_ibc_client_bnb::verify::verify_header;
use common::*;
use proptest::prelude::*;
use std::sync::OnceLock;

struct Fixture {
    c: Chain,
    msg: Header,
    now: u64,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let c = chain("chapel");
        let s0 = c.set_bytes(c.prev_epoch);
        let segs = [c.epochs[0], c.epochs[1], c.target].iter().map(|&h| c.segment(h, c.finality_len(h))).collect();
        let msg = c.header_msg(c.trusted_height, &s0, &s0, segs);
        let now = c.now_after(rpc_ms(c.json(c.target)));
        Fixture { c, msg, now }
    })
}

struct ProofFix {
    root: [u8; 32],
    token: [u8; 20],
    slot: [u8; 32],
    proof: MembershipProof,
    value: [u8; 32],
}

fn proof_fixture() -> &'static ProofFix {
    static F: OnceLock<ProofFix> = OnceLock::new();
    F.get_or_init(|| {
        let dir = vec_dir().join("mainnet");
        let f = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.to_str().unwrap().contains("getproof_")).unwrap();
        let v = load(f);
        let root = h32(&v["header"]["stateRoot"]);
        let token: [u8; 20] = hb(&v["token"]).try_into().unwrap();
        let slot = h32(&v["key_present"]);
        let sp = v["eth_getProof"]["storageProof"].as_array().unwrap().iter().find(|s| hb(&s["key"]).len() == 32 && h32(&s["key"]) == slot).unwrap().clone();
        let proof = MembershipProof {
            account_proof: v["eth_getProof"]["accountProof"].as_array().unwrap().iter().map(hb).collect(),
            storage_proof: sp["proof"].as_array().unwrap().iter().map(hb).collect(),
        };
        let value = penumbra_ibc_client_bnb::membership::verify_slot(&root, &token, &slot, &proof).unwrap();
        ProofFix { root, token, slot, proof, value }
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, .. ProptestConfig::default() })]

    #[test]
    fn any_header_byte_flip_rejects_update(seg_i in 0usize..3, hdr_sel in any::<prop::sample::Index>(), byte_sel in any::<prop::sample::Index>(), bit in 0u8..8) {
        let f = fixture();
        let mut m = f.msg.clone();
        let seg = &mut m.segments[seg_i];
        let hi = hdr_sel.index(seg.headers.len());
        let h = &mut seg.headers[hi];
        let bi = byte_sel.index(h.len());
        h[bi] ^= 1 << bit;
        let r = verify_header(&f.c.client_state(), &f.c.trusted_consensus_state(), &m, f.now);
        prop_assert!(r.is_err(), "mutation seg {} hdr {} byte {} bit {} accepted", seg_i, hi, bi, bit);
    }

    #[test]
    fn any_proof_byte_flip_rejects(acct in any::<bool>(), node_sel in any::<prop::sample::Index>(), byte_sel in any::<prop::sample::Index>(), bit in 0u8..8) {
        let f = proof_fixture();
        let mut p = f.proof.clone();
        let nodes = if acct { &mut p.account_proof } else { &mut p.storage_proof };
        let ni = node_sel.index(nodes.len());
        let bi = byte_sel.index(nodes[ni].len());
        nodes[ni][bi] ^= 1 << bit;
        let r = penumbra_ibc_client_bnb::membership::verify_slot(&f.root, &f.token, &f.slot, &p);
        prop_assert!(r.is_err() || r.unwrap() != f.value);
    }

    #[test]
    fn decoders_never_panic(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
        let _ = penumbra_ibc_client_bnb::rlp::decode_exact(&data);
        let _ = VoteAttestation::decode(&data);
        let _ = penumbra_ibc_client_bnb::validator_set::ValidatorSet::decode(&data);
        if let Ok(h) = BscHeader::decode(&data) {
            let _ = h.attestation(1000);
            let _ = h.recover_signer(56);
        }
        let mut root = [0u8; 32];
        root.copy_from_slice(&penumbra_ibc_client_bnb::keccak256(&data));
        let _ = penumbra_ibc_client_bnb::mpt::verify_proof(&root, &root, std::slice::from_ref(&data));
    }
}
