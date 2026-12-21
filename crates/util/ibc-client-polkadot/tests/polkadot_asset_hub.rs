//! Real-crypto integration tests for `penumbra-ibc-client-polkadot`:
//! - Real k256 secp256k1 7-validator BEEFY authority set (5/7 pass, 4/7 fail, dup fail, high-S fail, bad proof fail)
//! - Keccak256 MMR leaf inclusion + authority set rotation (`set_id 1 -> set_id 2`) + misbehaviour freeze
//! - Asset Hub (`para_id = 1000`) parachain header inclusion + Substrate Blake2-256 Radix-16 trie
//!   V0 inline AND V1 hashed-value membership & non-membership proofs

use k256::ecdsa::SigningKey;
use penumbra_ibc_client_polkadot::beefy::{
    eth_address_from_vk, BeefyAuthoritySet, BeefyCommitment, SignedBeefyCommitment,
    ValidatorSignatureProof, MMR_ROOT_ID,
};
use penumbra_ibc_client_polkadot::mmr::{
    bag_mmr_peaks, parachain_head_leaf, MmrInclusionProof, MmrLeaf, ParachainHeadProof,
};
use penumbra_ibc_client_polkadot::scale::{encode_bytes, SubstrateHeader};
use penumbra_ibc_client_polkadot::verify::{
    apply_update, verify_beefy_update, verify_misbehaviour, verify_parachain_membership,
    verify_parachain_non_membership, BeefyUpdate, PolkadotClientState,
};
use penumbra_ibc_client_polkadot::{blake2_256, keccak256, keccak256_concat, Error, Hash};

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

struct BeefySetKeys {
    sks: Vec<SigningKey>,
    set: BeefyAuthoritySet,
    proofs: Vec<Vec<Hash>>,
}

fn make_beefy_set(id: u64, n: usize, seed_tag: u8) -> BeefySetKeys {
    let mut sks = Vec::with_capacity(n);
    let mut leaves = Vec::with_capacity(n);
    for i in 0..n {
        let mut raw = [0u8; 32];
        raw[0] = seed_tag;
        raw[1] = i as u8 + 1;
        raw[31] = 0x77;
        let sk = SigningKey::from_bytes((&raw).into()).expect("sk");
        let addr = eth_address_from_vk(sk.verifying_key());
        leaves.push(keccak256(&addr));
        sks.push(sk);
    }
    let (root, proofs) = build_binary_tree(&leaves);
    BeefySetKeys {
        sks,
        set: BeefyAuthoritySet {
            id,
            len: n as u32,
            root,
        },
        proofs,
    }
}

fn sign_beefy(keys: &BeefySetKeys, indices: &[usize], commitment: &BeefyCommitment) -> Vec<ValidatorSignatureProof> {
    let msg_hash = commitment.hash();
    indices
        .iter()
        .map(|&idx| {
            let (sig, rid) = keys.sks[idx]
                .sign_prehash_recoverable(&msg_hash)
                .expect("sign");
            let mut raw = [0u8; 65];
            raw[..64].copy_from_slice(&sig.to_bytes());
            raw[64] = rid.to_byte();
            ValidatorSignatureProof {
                authority_index: idx as u32,
                signature: raw,
                merkle_proof: keys.proofs[idx].clone(),
            }
        })
        .collect()
}

/// Build a 2-leaf Keccak256 MMR (height 1) containing `leaf0` and `leaf1`.
fn build_mmr_2(leaf0: &MmrLeaf, leaf1: &MmrLeaf) -> (Hash, MmrInclusionProof) {
    let h0 = leaf0.leaf_hash();
    let h1 = leaf1.leaf_hash();
    let peak = keccak256_concat(&[&h0, &h1]);
    let peaks_asc = vec![(1u8, peak)];
    let root = bag_mmr_peaks(&peaks_asc).expect("bag");
    let proof = MmrInclusionProof {
        leaf_index: 0,
        leaf_count: 2,
        peak_height: 1,
        siblings: vec![h1],
        peaks_asc,
    };
    (root, proof)
}

/// Build a Substrate V0 inline leaf node (`0x40 + partial_len`, even byte key).
fn encode_v0_leaf(partial_key: &[u8], value: &[u8]) -> Vec<u8> {
    let nibbles = partial_key.len() * 2;
    assert!(nibbles < 63);
    let mut node = vec![0x40 | (nibbles as u8)];
    node.extend_from_slice(partial_key);
    encode_bytes(value, &mut node);
    node
}

/// Build a Substrate V1 hashed-value leaf node (`0x20 + partial_len`, even byte key).
fn encode_v1_leaf(partial_key: &[u8], value: &[u8]) -> Vec<u8> {
    let nibbles = partial_key.len() * 2;
    assert!(nibbles < 31);
    let mut node = vec![0x20 | (nibbles as u8)];
    node.extend_from_slice(partial_key);
    node.extend_from_slice(&blake2_256(value));
    node
}

#[test]
fn beefy_quorum_rotation_misbehaviour_and_high_s_rejection() {
    let set1 = make_beefy_set(1, 7, 0x10);
    let set2 = make_beefy_set(2, 7, 0x20);
    let dummy_leaf = MmrLeaf {
        version: 0,
        parent_number: 99,
        parent_hash: [0x01; 32],
        beefy_next_authority_set: set2.set.clone(),
        parachain_heads_root: [0xAA; 32],
    };
    let leaf1 = MmrLeaf {
        version: 0,
        parent_number: 100,
        parent_hash: [0x02; 32],
        beefy_next_authority_set: set2.set.clone(),
        parachain_heads_root: [0xBB; 32],
    };
    let (mmr_root1, mmr_proof1) = build_mmr_2(&leaf1, &dummy_leaf);

    let commitment1 = BeefyCommitment {
        payload: vec![(MMR_ROOT_ID, mmr_root1.to_vec())],
        block_number: 101,
        validator_set_id: 1,
    };
    let cs = PolkadotClientState {
        chain_id: "polkadot-mainnet".into(),
        para_id: 1000,
        latest_relay_block: 100,
        current_authority_set: set1.set.clone(),
        next_authority_set: None,
        frozen: false,
    };

    // 1. Valid 5/7 update passes.
    let u_ok = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: commitment1.clone(),
            signatures: sign_beefy(&set1, &[0, 1, 2, 3, 4], &commitment1),
        },
        mmr_leaf: leaf1.clone(),
        mmr_proof: mmr_proof1.clone(),
    };
    let v1 = verify_beefy_update(&cs, &u_ok).expect("5/7 BEEFY update must pass");
    assert_eq!(v1.verified_votes, 5);
    assert_eq!(v1.consensus_state.mmr_root, mmr_root1);

    // 2. Under-quorum 4/7 MUST fail.
    let u_under = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: commitment1.clone(),
            signatures: sign_beefy(&set1, &[0, 1, 2, 3], &commitment1),
        },
        mmr_leaf: leaf1.clone(),
        mmr_proof: mmr_proof1.clone(),
    };
    assert_eq!(
        verify_beefy_update(&cs, &u_under),
        Err(Error::QuorumNotMet {
            votes: 4,
            required: 5
        })
    );

    // 3. Duplicate authority index MUST fail.
    let mut dup_sigs = sign_beefy(&set1, &[0, 1, 2, 3], &commitment1);
    dup_sigs.push(dup_sigs[0].clone());
    let u_dup = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: commitment1.clone(),
            signatures: dup_sigs,
        },
        mmr_leaf: leaf1.clone(),
        mmr_proof: mmr_proof1.clone(),
    };
    assert_eq!(verify_beefy_update(&cs, &u_dup), Err(Error::DuplicateAuthority));

    // 4. High-S malleable signature MUST fail!
    let mut high_s_sigs = sign_beefy(&set1, &[0, 1, 2, 3, 4], &commitment1);
    let orig_sig = k256::ecdsa::Signature::from_slice(&high_s_sigs[0].signature[..64]).expect("sig");
    let (r_bytes, s_scalar) = orig_sig.split_scalars();
    let neg_s = -s_scalar;
    let mut raw_malleable = [0u8; 65];
    raw_malleable[..32].copy_from_slice(&r_bytes.to_bytes());
    raw_malleable[32..64].copy_from_slice(&neg_s.to_bytes());
    raw_malleable[64] = high_s_sigs[0].signature[64] ^ 1;
    high_s_sigs[0].signature = raw_malleable;
    let u_high_s = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: commitment1.clone(),
            signatures: high_s_sigs,
        },
        mmr_leaf: leaf1.clone(),
        mmr_proof: mmr_proof1.clone(),
    };
    assert_eq!(verify_beefy_update(&cs, &u_high_s), Err(Error::InvalidSignature));

    // 5. Wrong authority Merkle proof MUST fail.
    let mut bad_mp = sign_beefy(&set1, &[0, 1, 2, 3, 4], &commitment1);
    bad_mp[0].merkle_proof[0][0] ^= 0x01;
    let u_bad_mp = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: commitment1.clone(),
            signatures: bad_mp,
        },
        mmr_leaf: leaf1.clone(),
        mmr_proof: mmr_proof1.clone(),
    };
    assert_eq!(
        verify_beefy_update(&cs, &u_bad_mp),
        Err(Error::InvalidAuthorityMerkleProof)
    );

    // 6. Apply u_ok, then rotate into set_id 2!
    let (cs_rot, _cons1) = apply_update(&cs, &v1);
    assert_eq!(cs_rot.next_authority_set.as_ref().unwrap().id, 2);

    let set3 = make_beefy_set(3, 7, 0x30);
    let leaf2 = MmrLeaf {
        version: 0,
        parent_number: 200,
        parent_hash: [0x03; 32],
        beefy_next_authority_set: set3.set.clone(),
        parachain_heads_root: [0xCC; 32],
    };
    let (mmr_root2, mmr_proof2) = build_mmr_2(&leaf2, &dummy_leaf);
    let commitment2 = BeefyCommitment {
        payload: vec![(MMR_ROOT_ID, mmr_root2.to_vec())],
        block_number: 201,
        validator_set_id: 2,
    };
    let u_set2 = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: commitment2.clone(),
            signatures: sign_beefy(&set2, &[1, 2, 3, 5, 6], &commitment2),
        },
        mmr_leaf: leaf2.clone(),
        mmr_proof: mmr_proof2.clone(),
    };
    let v2 = verify_beefy_update(&cs_rot, &u_set2).expect("rotation to set 2 must pass");
    let (cs_after_rot, _cons2) = apply_update(&cs_rot, &v2);
    assert_eq!(cs_after_rot.current_authority_set.id, 2);

    // 7. Misbehaviour: conflicting MMR roots at same relay block freeze client!
    let alt_leaf = MmrLeaf {
        parachain_heads_root: [0xDD; 32],
        ..leaf2.clone()
    };
    let (alt_root, alt_proof) = build_mmr_2(&alt_leaf, &dummy_leaf);
    let alt_commit = BeefyCommitment {
        payload: vec![(MMR_ROOT_ID, alt_root.to_vec())],
        block_number: 201,
        validator_set_id: 2,
    };
    let u_alt = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: alt_commit.clone(),
            signatures: sign_beefy(&set2, &[0, 1, 2, 3, 4], &alt_commit),
        },
        mmr_leaf: alt_leaf,
        mmr_proof: alt_proof,
    };
    let frozen = verify_misbehaviour(&cs_rot, &u_set2, &u_alt).expect("must freeze");
    assert!(frozen.frozen);
    assert_eq!(verify_beefy_update(&frozen, &u_set2), Err(Error::ClientFrozen));
}

#[test]
fn asset_hub_parachain_head_and_substrate_blake2_v0_v1_trie_proofs() {
    let key = b"ibc-pkt-01";
    let val = b"assethub-usdc-withdrawal-999";

    // Test both V0 inline leaf AND V1 hashed-value leaf!
    for (label, node) in [
        ("V0 inline", encode_v0_leaf(key, val)),
        ("V1 hashed", encode_v1_leaf(key, val)),
    ] {
        let state_root = blake2_256(&node);
        let para_header = SubstrateHeader {
            parent_hash: [0x11; 32],
            number: 7_500_000,
            state_root,
            extrinsics_root: [0x22; 32],
        };
        let head_data = para_header.scale_encode_empty_digest();
        let leaf_hub = parachain_head_leaf(1000, &head_data);
        let leaf_other = parachain_head_leaf(2000, b"other");
        let (heads_root, proofs) = build_binary_tree(&[leaf_hub, leaf_other]);

        let cs = PolkadotClientState {
            chain_id: "asset-hub-polkadot".into(),
            para_id: 1000,
            latest_relay_block: 100,
            current_authority_set: BeefyAuthoritySet {
                id: 1,
                len: 7,
                root: [0u8; 32],
            },
            next_authority_set: None,
            frozen: false,
        };
        let cons = penumbra_ibc_client_polkadot::verify::PolkadotConsensusState {
            relay_block: 101,
            mmr_root: [0u8; 32],
            parachain_heads_root: heads_root,
        };
        let para_proof = ParachainHeadProof {
            para_id: 1000,
            head_data,
            leaf_index: 0,
            leaf_count: 2,
            merkle_proof: proofs[0].clone(),
        };
        let trie_proof = vec![node];

        verify_parachain_membership(&cs, &cons, &para_proof, key, val, &trie_proof)
            .unwrap_or_else(|e| panic!("{label} membership failed: {e}"));
        assert_eq!(
            verify_parachain_membership(&cs, &cons, &para_proof, key, b"tampered", &trie_proof),
            Err(Error::ProofValueMismatch)
        );
        verify_parachain_non_membership(&cs, &cons, &para_proof, b"ibc-pkt-99", &trie_proof)
            .unwrap_or_else(|e| panic!("{label} non-membership failed: {e}"));

        // Tampered parachain head MUST fail!
        let mut bad_para = para_proof.clone();
        bad_para.para_id = 1001;
        assert_eq!(
            verify_parachain_membership(&cs, &cons, &bad_para, key, val, &trie_proof),
            Err(Error::InvalidParachainProof)
        );
    }
}
