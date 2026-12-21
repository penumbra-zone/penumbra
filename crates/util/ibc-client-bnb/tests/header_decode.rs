//! Deliverable 2: header decoding against every recorded real header.
mod common;
use penumbra_ibc_client_bnb::fork::rules_at;
use penumbra_ibc_client_bnb::header::BscHeader;
use penumbra_ibc_client_bnb::keccak256;
use penumbra_ibc_client_bnb::Error;
use common::*;

const CHAINS: [&str; 2] = ["chapel", "mainnet"];

#[test]
fn every_recorded_header_decodes_and_hashes() {
    for c in CHAINS.map(chain) {
        let mut count = 0;
        for (n, j) in &c.by_num {
            let raw = c.rlp(*n);
            let h = BscHeader::decode(&raw).unwrap_or_else(|e| panic!("{} {n}: {e}", c.name));
            assert_eq!(h.hash, h32(&j["hash"]), "{} {n} keccak(RLP) != block hash", c.name);
            assert_eq!(keccak256(&raw), h.hash);
            assert_eq!(h.number, *n);
            assert_eq!(h.parent_hash, h32(&j["parentHash"]));
            assert_eq!(h.state_root, h32(&j["stateRoot"]));
            assert_eq!(h.coinbase.to_vec(), hb(&j["miner"]));
            assert_eq!(h.timestamp_ms().unwrap(), rpc_ms(j), "{} {n} BEP-520 ms", c.name);
            let rules = rules_at(c.chain_id, h.time).unwrap();
            h.check_format(&rules).unwrap_or_else(|e| panic!("{} {n}: {e}", c.name));
            count += 1;
        }
        assert!(count > 200, "{}: only {count} headers", c.name);
    }
}

#[test]
fn extra_data_epoch_and_attestation_parse() {
    let expect = [("chapel", 9usize, 8u8), ("mainnet", 21, 8)]; // N9 / Q5, from live epoch headers
    for (name, n_vals, tl) in expect {
        let c = chain(name);
        for e in c.epochs.iter().copied().chain([c.prev_epoch]) {
            let h = BscHeader::decode(&c.rlp(e)).unwrap();
            let s = c.set(e);
            assert_eq!(s.len(), n_vals, "{name} epoch {e}");
            assert_eq!(s.turn_length, tl, "{name} epoch {e}");
            // epoch headers carry an attestation too (after the turnLength byte)
            assert!(h.attestation(1000).unwrap().is_some(), "{name} epoch {e} attestation");
        }
        let mut without = vec![];
        for (n, _) in c.by_num.iter().filter(|(n, _)| *n % 1000 != 0) {
            let h = BscHeader::decode(&c.rlp(*n)).unwrap();
            assert!(h.validator_section(1000).unwrap().is_none());
            // Real blocks may carry no attestation (votes not assembled in time).
            let Some(a) = h.attestation(1000).unwrap() else {
                without.push(*n);
                continue;
            };
            assert!(a.data.source_number < a.data.target_number);
            // Fermi: target is one of the 3 ancestors (parlia.go:89,515-532)
            assert!((1..=3).contains(&(n - a.data.target_number)), "{name} {n} depth");
            if let Some(t) = c.by_num.get(&a.data.target_number) {
                assert_eq!(a.data.target_hash, h32(&t["hash"]));
            }
        }
        eprintln!("{name}: {} non-epoch headers without attestation: {:?}", without.len(), without);
        assert!(without.len() * 10 < c.by_num.len(), "{name}: most headers carry attestations");
    }
}

#[test]
fn seal_recovers_miner_with_chain_id() {
    for c in CHAINS.map(chain) {
        for (n, j) in &c.by_num {
            let h = BscHeader::decode(&c.rlp(*n)).unwrap();
            let signer = h.recover_signer(c.chain_id).unwrap();
            assert_eq!(signer.to_vec(), hb(&j["miner"]), "{} {n}", c.name);
        }
        // wrong chain id: SealHash commits to chain id (core/types/block.go:688-690)
        let h = BscHeader::decode(&c.rlp(c.target)).unwrap();
        let other = if c.chain_id == 56 { 97 } else { 56 };
        assert_ne!(h.recover_signer(other).ok(), Some(h.coinbase));
    }
}

#[test]
fn rejects_amsterdam_fields_before_amsterdam() {
    // block.go:133-137 balHash/slotNumber are not covered by the seal (block.go:688-718);
    // AmsterdamTime is nil on both chains (params/config.go:259,315), so such a header must be rejected.
    let c = chain("chapel");
    let mut j = c.json(c.target).clone();
    j["balHash"] = serde_json::json!(format!("0x{}", "ab".repeat(32)));
    let raw = header_rlp(&j);
    let h = BscHeader::decode(&raw).unwrap();
    assert_eq!(h.items, 22);
    let rules = rules_at(c.chain_id, h.time).unwrap();
    assert!(matches!(h.check_format(&rules), Err(Error::HeaderFormat { items: 22, expected: 21, .. })));
    // and the seal is unchanged, i.e. the seal alone cannot catch it
    assert_eq!(h.recover_signer(c.chain_id).unwrap(), h.coinbase);
}

#[test]
fn rejects_truncated_and_trailing() {
    let c = chain("mainnet");
    let raw = c.rlp(c.target);
    assert!(BscHeader::decode(&raw[..raw.len() - 1]).is_err());
    let mut more = raw.clone();
    more.push(0x80);
    assert!(BscHeader::decode(&more).is_err());
}

#[test]
fn rejects_bad_mix_digest_millis() {
    // Lorentz+: MilliTimestamp()/1000 must equal Time (parlia.go:635-644)
    let c = chain("mainnet");
    let mut j = c.json(c.target).clone();
    j["mixHash"] = serde_json::json!(format!("0x{:064x}", 1000));
    let h = BscHeader::decode(&header_rlp(&j)).unwrap();
    let rules = rules_at(c.chain_id, h.time).unwrap();
    assert!(h.check_format(&rules).is_err());
}
