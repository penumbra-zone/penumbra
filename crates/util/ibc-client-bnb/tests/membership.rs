//! Deliverable 7: eth_getProof account + storage proofs (WBNB balanceOf, slot 3) on both chains.
mod common;
use penumbra_ibc_client_bnb::header::BscHeader;
use penumbra_ibc_client_bnb::membership::{mapping_slot, verify_account, verify_slot, verify_storage};
use penumbra_ibc_client_bnb::{keccak256, Error};
use common::*;
use serde_json::Value;

struct P {
    root: [u8; 32],
    token: [u8; 20],
    holder: Vec<u8>,
    absent: Vec<u8>,
    v: Value,
}

fn load_proof(name: &str) -> P {
    let dir = vec_dir().join(name);
    let f = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_str().unwrap().starts_with("getproof_"))
        .unwrap();
    let v = load(f);
    let h = BscHeader::decode(&header_rlp(&v["header"])).unwrap();
    assert_eq!(h.hash, h32(&v["header"]["hash"]), "proof header hash");
    P { root: h.state_root, token: hb(&v["token"]).try_into().unwrap(), holder: hb(&v["holder"]), absent: hb(&v["absent_holder"]), v }
}

fn nodes(v: &Value) -> Vec<Vec<u8>> {
    v.as_array().unwrap().iter().map(hb).collect()
}

fn pad32(b: &[u8]) -> [u8; 32] {
    let mut o = [0u8; 32];
    o[32 - b.len()..].copy_from_slice(b);
    o
}

fn storage_proof_for(p: &P, slot: &[u8; 32]) -> Vec<Vec<u8>> {
    let sp = p.v["eth_getProof"]["storageProof"].as_array().unwrap();
    let e = sp.iter().find(|s| pad32(&hb(&s["key"])) == *slot).expect("slot in storageProof");
    nodes(&e["proof"])
}

fn slot3(holder: &[u8]) -> [u8; 32] {
    mapping_slot(&pad32(holder), &pad32(&[p_slot()]))
}
fn p_slot() -> u8 {
    3 // WBNB balanceOf slot (vectors: balance_slot_index, Sourcify layout)
}

#[test]
fn account_proof_matches_rpc_fields() {
    for name in ["chapel", "mainnet"] {
        let p = load_proof(name);
        assert_eq!(p.v["balance_slot_index"].as_u64().unwrap(), p_slot() as u64);
        let acct = verify_account(&p.root, &p.token, &nodes(&p.v["eth_getProof"]["accountProof"])).unwrap();
        let g = &p.v["eth_getProof"];
        assert_eq!(acct.storage_root, h32(&g["storageHash"]));
        assert_eq!(acct.code_hash, h32(&g["codeHash"]));
        assert_eq!(acct.code_hash, keccak256(&hb(&p.v["eth_getCode"])));
        assert_eq!(acct.nonce, u64::from_str_radix(g["nonce"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap());
        assert_eq!(pad32(&acct.balance), pad32(&hb(&g["balance"])));
    }
}

#[test]
fn storage_inclusion_and_exclusion() {
    for name in ["chapel", "mainnet"] {
        let p = load_proof(name);
        let acct = verify_account(&p.root, &p.token, &nodes(&p.v["eth_getProof"]["accountProof"])).unwrap();
        let slot = slot3(&p.holder);
        assert_eq!(slot.to_vec(), hb(&p.v["key_present"]), "keccak(abi.encode(key, 3))");
        let val = verify_storage(&acct.storage_root, &slot, &storage_proof_for(&p, &slot)).unwrap();
        assert_eq!(val, h32(&p.v["eth_getStorageAt"]["present"]));
        assert_eq!(val, h32(&p.v["eth_call_balanceOf"]));
        assert_ne!(val, [0u8; 32]);
        // exclusion
        let aslot = slot3(&p.absent);
        assert_eq!(aslot.to_vec(), hb(&p.v["key_absent"]));
        let v0 = verify_storage(&acct.storage_root, &aslot, &storage_proof_for(&p, &aslot)).unwrap();
        assert_eq!(v0, [0u8; 32]);
        // end to end via state root
        let mp = penumbra_ibc_client_bnb::types::MembershipProof {
            account_proof: nodes(&p.v["eth_getProof"]["accountProof"]),
            storage_proof: storage_proof_for(&p, &slot),
        };
        assert_eq!(verify_slot(&p.root, &p.token, &slot, &mp).unwrap(), val);
    }
}

#[test]
fn negatives() {
    for name in ["chapel", "mainnet"] {
        let p = load_proof(name);
        let ap = nodes(&p.v["eth_getProof"]["accountProof"]);
        let slot = slot3(&p.holder);
        let mp = penumbra_ibc_client_bnb::types::MembershipProof { account_proof: ap.clone(), storage_proof: storage_proof_for(&p, &slot) };
        // wrong contract address: same proof, other account path
        let mut other = p.token;
        other[19] ^= 1;
        assert!(verify_slot(&p.root, &other, &slot, &mp).is_err(), "{name}: wrong address");
        // tampered state root
        let mut root = p.root;
        root[0] ^= 1;
        assert!(verify_slot(&root, &p.token, &slot, &mp).is_err());
        // tampered leaf value
        let mut bad = mp.clone();
        let last = bad.storage_proof.last_mut().unwrap();
        *last.last_mut().unwrap() ^= 1;
        assert!(verify_slot(&p.root, &p.token, &slot, &bad).is_err());
        // wrong slot (the absent holder's) with the present holder's proof: must not prove anything
        let aslot = slot3(&p.absent);
        assert!(verify_slot(&p.root, &p.token, &aslot, &mp).is_err());
        // extra trailing node
        let mut extra = mp.clone();
        extra.storage_proof.push(extra.storage_proof[0].clone());
        assert!(verify_slot(&p.root, &p.token, &slot, &extra).is_err());
        // truncated proof
        let mut short = mp.clone();
        short.storage_proof.pop();
        assert!(verify_slot(&p.root, &p.token, &slot, &short).is_err());
        // account absent: proof of a non-existent account (other address) errors with AccountMissing or proof error
        let r = verify_account(&p.root, &[0u8; 20], &ap);
        assert!(r.is_err());
    }
}

#[test]
fn ibc_membership_api_uses_i4_slot() {
    use penumbra_ibc_client_bnb::membership::{commitment_slot, COMMITMENTS_SLOT};
    // I4: slot = keccak256(abi.encode(keccak256(path), COMMITMENTS_SLOT))
    let path = b"commitments/ports/transfer/channels/channel-0/sequences/1";
    let s = commitment_slot(path);
    let mut pre = keccak256(path).to_vec();
    pre.extend_from_slice(&COMMITMENTS_SLOT);
    assert_eq!(s, keccak256(&pre));
    assert_eq!(hex::encode(COMMITMENTS_SLOT), "1ee222554989dda120e26ecacf756fe1235cd8d726706b57517715dde4f0c900");
    // ERC-7201 derivation of the constant: keccak256(abi.encode(uint256(keccak256("ibc.commitment")) - 1)) & ~0xff
    let mut x = keccak256(b"ibc.commitment");
    let mut i = 31;
    loop {
        if x[i] > 0 {
            x[i] -= 1;
            break;
        }
        x[i] = 0xff;
        i -= 1;
    }
    let mut y = keccak256(&x);
    y[31] = 0;
    assert_eq!(y, COMMITMENTS_SLOT);
}

#[test]
fn ibc_membership_against_wbnb_vector_shape() {
    // The IBC API compares the stored word with keccak256(value) (I4). WBNB stores a raw balance,
    // so a membership check with value = balance must fail and the raw-slot check must pass.
    let p = load_proof("chapel");
    let slot = slot3(&p.holder);
    let mp = penumbra_ibc_client_bnb::types::MembershipProof {
        account_proof: nodes(&p.v["eth_getProof"]["accountProof"]),
        storage_proof: storage_proof_for(&p, &slot),
    };
    let word = verify_slot(&p.root, &p.token, &slot, &mp).unwrap();
    assert_eq!(
        penumbra_ibc_client_bnb::membership::check_word(&word, &penumbra_ibc_client_bnb::membership::Expect::KeccakOf(&word)),
        Err(Error::ProofValueMismatch)
    );
    assert!(penumbra_ibc_client_bnb::membership::check_word(&word, &penumbra_ibc_client_bnb::membership::Expect::Raw(word)).is_ok());
}
