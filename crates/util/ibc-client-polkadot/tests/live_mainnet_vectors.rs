//! Live Polkadot mainnet (`CT 31007`, block `34,400,660`) and Polkadot Asset Hub mainnet
//! (`CT 310102`, `para_id = 1000`, block `24,674,349`) vector verification tests.

use penumbra_ibc_client_polkadot::beefy::{
    decode_beefy_justification_v1, eth_address_from_compressed, verify_beefy_commitment,
    BeefyAuthoritySet, SignedBeefyCommitment, ValidatorSignatureProof,
};
use penumbra_ibc_client_polkadot::scale;
use penumbra_ibc_client_polkadot::trie::{verify_trie_membership, verify_trie_non_membership};
use penumbra_ibc_client_polkadot::{keccak256, keccak256_concat, Error, Hash};
use serde_json::Value;

fn decode_hex(s: &str) -> Vec<u8> {
    let stripped = s.strip_prefix("0x").unwrap_or(s);
    hex::decode(stripped).expect("valid hex")
}

fn build_binary_tree(leaves: &[Hash]) -> (Hash, Vec<Vec<Hash>>) {
    let width = leaves.len().next_power_of_two();
    let mut padded = leaves.to_vec();
    padded.resize(width, [0u8; 32]);
    let mut layers = vec![padded];
    while layers.last().unwrap().len() > 1 {
        let prev = layers.last().unwrap();
        let mut next = Vec::with_capacity(prev.len() / 2);
        for pair in prev.chunks_exact(2) {
            next.push(keccak256_concat(&[&pair[0], &pair[1]]));
        }
        layers.push(next);
    }
    let root = layers.last().unwrap()[0];
    let mut proofs = Vec::with_capacity(leaves.len());
    for i in 0..leaves.len() {
        let mut p = Vec::new();
        let mut idx = i;
        for layer in &layers[..layers.len() - 1] {
            p.push(layer[idx ^ 1]);
            idx >>= 1;
        }
        proofs.push(p);
    }
    (root, proofs)
}

#[test]
fn live_polkadot_mainnet_beefy_justification_verifies() {
    let v: Value = serde_json::from_str(include_str!("vectors/polkadot_mainnet_beefy.json"))
        .expect("parse beefy fixture");
    let block_number = v["block_number"].as_u64().expect("block_number") as u32;
    let expected_mmr_root: Hash = decode_hex(v["mmr_root"].as_str().expect("mmr_root"))
        .try_into()
        .expect("32-byte mmr_root");
    let set_id_bytes = decode_hex(v["validator_set_id_hex"].as_str().expect("set_id"));
    let set_id = u64::from_le_bytes(set_id_bytes.try_into().expect("u64 set_id"));

    let auth_raw = decode_hex(v["authorities_hex"].as_str().expect("authorities"));
    let (auth_count, mut pos) = scale::decode_compact_u32(&auth_raw).expect("auth count");
    let mut leaves = Vec::with_capacity(auth_count as usize);
    for _ in 0..auth_count {
        let pk33: [u8; 33] = auth_raw[pos..pos + 33].try_into().expect("33-byte pk");
        pos += 33;
        let addr = eth_address_from_compressed(&pk33).expect("valid compressed secp256k1 pk");
        leaves.push(keccak256(&addr));
    }
    assert_eq!(pos, auth_raw.len(), "trailing bytes in Beefy::Authorities");

    let (auth_root, auth_proofs) = build_binary_tree(&leaves);
    let authority_set = BeefyAuthoritySet {
        id: set_id,
        len: auth_count,
        root: auth_root,
    };

    let just_raw = decode_hex(v["justification_hex"].as_str().expect("justification"));
    let (commitment, raw_sigs) =
        decode_beefy_justification_v1(&just_raw).expect("decode real mainnet BEEFY V1 justification");
    assert_eq!(commitment.block_number, block_number);
    assert_eq!(commitment.validator_set_id, set_id);

    let sig_proofs: Vec<ValidatorSignatureProof> = raw_sigs
        .into_iter()
        .map(|(idx, sig)| ValidatorSignatureProof {
            authority_index: idx,
            signature: sig,
            merkle_proof: auth_proofs[idx as usize].clone(),
        })
        .collect();
    let total_sigs = sig_proofs.len();
    assert!(
        total_sigs * 3 > auth_count as usize * 2,
        "mainnet justification must meet >2/3 quorum"
    );

    let signed = SignedBeefyCommitment {
        commitment,
        signatures: sig_proofs,
    };
    let (verified_mmr_root, verified_votes) = verify_beefy_commitment(&signed, &authority_set)
        .expect("live Polkadot mainnet BEEFY must verify!");
    assert_eq!(verified_mmr_root, expected_mmr_root);
    assert_eq!(verified_votes, total_sigs);
    eprintln!(
        "LIVE Polkadot mainnet BEEFY block #{block_number} (set_id={set_id}): verified {verified_votes}/{auth_count} real secp256k1 validator signatures!"
    );

    // Tampering 1 byte of the first signature MUST fail!
    let mut bad = signed.clone();
    bad.signatures[0].signature[10] ^= 0xFF;
    assert!(verify_beefy_commitment(&bad, &authority_set).is_err());

    // Dropping below 2/3 quorum MUST fail!
    let required = (2 * auth_count as usize) / 3 + 1;
    let mut under = signed;
    under.signatures.truncate(required - 1);
    assert_eq!(
        verify_beefy_commitment(&under, &authority_set),
        Err(Error::QuorumNotMet {
            votes: required - 1,
            required
        })
    );
}

#[test]
fn live_asset_hub_mainnet_v0_v1_trie_proofs_verify() {
    let v: Value = serde_json::from_str(include_str!("vectors/asset_hub_mainnet_read_proof.json"))
        .expect("parse asset hub fixture");
    let block_number = v["block_number"].as_u64().expect("block_number");
    let state_root: Hash = decode_hex(v["state_root"].as_str().expect("state_root"))
        .try_into()
        .expect("32-byte state_root");
    let proof: Vec<Vec<u8>> = v["proof_hex"]
        .as_array()
        .expect("proof array")
        .iter()
        .map(|s| decode_hex(s.as_str().expect("hex node")))
        .collect();

    let mut verified_present = 0usize;
    let mut verified_absent = 0usize;
    for entry in v["entries"].as_array().expect("entries") {
        let name = entry["name"].as_str().expect("name");
        let key = decode_hex(entry["key_hex"].as_str().expect("key"));
        match entry["value_hex"].as_str() {
            Some(val_hex) => {
                let val = decode_hex(val_hex);
                verify_trie_membership(&state_root, &key, &val, &proof)
                    .unwrap_or_else(|e| panic!("live Asset Hub {name} ({} B) failed: {e}", val.len()));
                let mut tampered = val.clone();
                tampered[0] ^= 0x01;
                assert_eq!(
                    verify_trie_membership(&state_root, &key, &tampered, &proof),
                    Err(Error::ProofValueMismatch)
                );
                verified_present += 1;
            }
            None => {
                verify_trie_non_membership(&state_root, &key, &proof)
                    .unwrap_or_else(|e| panic!("live Asset Hub absent {name} failed: {e}"));
                verified_absent += 1;
            }
        }
    }
    assert!(verified_present >= 4 && verified_absent >= 1);
    eprintln!(
        "LIVE Asset Hub mainnet block #{block_number}: verified {verified_present} present (incl. 76 B V1 hashed System.Digest) + {verified_absent} absent entries across {} trie nodes!",
        proof.len()
    );
}
