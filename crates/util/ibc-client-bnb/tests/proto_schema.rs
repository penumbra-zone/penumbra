//! The .proto schema matches the prost structs (field numbers, types, names): every message is
//! encoded by protoc from text format and compared with the prost encoding of the same values.
//! Skipped (with a message) when `protoc` is not installed.

use penumbra_ibc_client_bnb::types::*;
use prost::Message;
use std::io::Write;
use std::process::{Command, Stdio};

fn protoc_encode(msg: &str, text: &str) -> Option<Vec<u8>> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/proto");
    let mut child = match Command::new("protoc")
        .args(["-I", dir, &format!("--encode=brinance.lightclients.bnb.v1.{msg}"), "brinance/lightclients/bnb/v1/bnb.proto"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            eprintln!("protoc not found: schema check skipped");
            return None;
        }
    };
    child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "protoc failed for {msg}");
    Some(out.stdout)
}

#[test]
fn proto_file_matches_prost_structs() {
    let cs = ClientState {
        chain_id: 97,
        ibc_handler_address: vec![0xab; 20],
        latest_height: 143481200,
        trusting_period_secs: 172800,
        max_clock_drift_secs: 15,
        frozen: true,
        fork_rules_version: 3,
    };
    let Some(b) = protoc_encode(
        "ClientState",
        r#"chain_id: 97 ibc_handler_address: "\253\253\253\253\253\253\253\253\253\253\253\253\253\253\253\253\253\253\253\253" latest_height: 143481200 trusting_period_secs: 172800 max_clock_drift_secs: 15 frozen: true fork_rules_version: 3"#,
    ) else { return };
    assert_eq!(b, cs.encode_to_vec());

    let cons = ConsensusState {
        state_root: vec![1; 32],
        timestamp_ms: 1_763_000_000_123,
        active_validator_set_hash: vec![2],
        announced_validator_set_hash: vec![3],
    };
    let b = protoc_encode(
        "ConsensusState",
        r#"state_root: "\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001\001" timestamp_ms: 1763000000123 active_validator_set_hash: "\002" announced_validator_set_hash: "\003""#,
    )
    .unwrap();
    assert_eq!(b, cons.encode_to_vec());

    let h = Header {
        trusted_height: 7,
        trusted_announced_validators: vec![4],
        trusted_active_validators: vec![5],
        segments: vec![FinalizedSegment { headers: vec![vec![6], vec![7]] }],
    };
    let ht = r#"trusted_height: 7 trusted_announced_validators: "\004" trusted_active_validators: "\005" segments { headers: "\006" headers: "\007" }"#;
    assert_eq!(protoc_encode("Header", ht).unwrap(), h.encode_to_vec());

    let m = Misbehaviour { header_1: Some(h.clone()), header_2: Some(h) };
    let mt = format!("header_1 {{ {ht} }} header_2 {{ {ht} }}");
    assert_eq!(protoc_encode("Misbehaviour", &mt).unwrap(), m.encode_to_vec());

    let p = MembershipProof { account_proof: vec![vec![8], vec![9]], storage_proof: vec![vec![10]] };
    let b = protoc_encode("MembershipProof", r#"account_proof: "\010" account_proof: "\011" storage_proof: "\012""#).unwrap();
    assert_eq!(b, p.encode_to_vec());
}

#[test]
fn envelope_roundtrip_and_strictness() {
    use penumbra_ibc_client_bnb::envelope::{decode_ibc_proof, encode_ibc_proof};
    let p = MembershipProof { account_proof: vec![vec![0xf8, 1, 2]], storage_proof: vec![vec![0xe2, 3]] };
    let b = encode_ibc_proof(&p);
    assert_eq!(decode_ibc_proof(&b).unwrap(), p);
    // wrong key
    let mut bad = b.clone();
    let i = bad.windows(9).position(|w| w == b"/brinance").unwrap();
    bad[i + 1] = b'X';
    assert!(decode_ibc_proof(&bad).is_err());
    // two proofs
    let mut two = b.clone();
    two.extend_from_slice(&b);
    assert!(decode_ibc_proof(&two).is_err());
    // trailing unknown field
    let mut extra = b.clone();
    extra.extend_from_slice(&[0x10, 0x01]);
    assert!(decode_ibc_proof(&extra).is_err());
    assert!(decode_ibc_proof(&[]).is_err());
}
