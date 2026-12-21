//! Real-crypto integration tests for `penumbra-ibc-client-eth`:
//! - 512-key BLS12-381 Sync Committee fast-aggregate verification (342 pass, 341 fail)
//! - Exact SSZ Merkle branches for BOTH `ForkSpec::Electra` and `ForkSpec::Deneb`
//! - Sync committee rotation across periods and period-skip rejection
//! - Misbehaviour detection & freeze-on-equivocation
//! - Ethereum L1 account/storage MPT membership & non-membership
//! - Full 2-hop Arbitrum One L1-settled rollup verification (L1 -> RollupCore -> L2 RLP header -> Vault MPT)

use blst::min_pk::{AggregateSignature, PublicKey, SecretKey};
use penumbra_ibc_client_eth::arbitrum::{
    verify_arbitrum_membership, verify_arbitrum_non_membership, ArbitrumBridgeConfig,
    ArbitrumStateProof,
};
use penumbra_ibc_client_eth::bls::DST;
use penumbra_ibc_client_eth::membership::{
    commitment_slot, mapping_slot, verify_membership, verify_non_membership, COMMITMENTS_SLOT,
};
use penumbra_ibc_client_eth::rlp;
use penumbra_ibc_client_eth::ssz::{
    compute_domain, compute_signing_root, hash_sync_committee, sha256_pair, zero_hashes,
    BeaconBlockHeader, ExecutionPayloadHeader, ForkSpec, DOMAIN_SYNC_COMMITTEE,
    SLOTS_PER_SYNC_COMMITTEE_PERIOD, SYNC_COMMITTEE_SIZE,
};
use penumbra_ibc_client_eth::types::{
    EthClientState, EthConsensusState, LightClientUpdate, MembershipProof, SyncCommittee,
};
use penumbra_ibc_client_eth::verify::{
    apply_update, verify_light_client_update, verify_misbehaviour,
};
use penumbra_ibc_client_eth::{keccak256, Address, Error, Hash};

struct TestCommittee {
    sks: Vec<SecretKey>,
    sc: SyncCommittee,
}

fn make_committee(tag: u8) -> TestCommittee {
    let mut sks = Vec::with_capacity(SYNC_COMMITTEE_SIZE);
    let mut pubkeys = Vec::with_capacity(SYNC_COMMITTEE_SIZE);
    for i in 0..SYNC_COMMITTEE_SIZE {
        let mut ikm = [0u8; 32];
        ikm[0] = tag;
        ikm[1..3].copy_from_slice(&(i as u16).to_le_bytes());
        ikm[31] = 0x5A;
        let sk = SecretKey::key_gen(&ikm, &[]).expect("keygen");
        let pk: PublicKey = sk.sk_to_pk();
        pubkeys.push(pk.to_bytes());
        sks.push(sk);
    }
    let agg_pk = pubkeys[0];
    TestCommittee {
        sks,
        sc: SyncCommittee {
            pubkeys,
            aggregate_pubkey: agg_pk,
        },
    }
}

fn sign_votes(committee: &TestCommittee, count: usize, msg: &[u8]) -> ([u8; 64], [u8; 96]) {
    let mut bits = [0u8; 64];
    let mut sigs = Vec::with_capacity(count);
    for i in 0..count {
        bits[i / 8] |= 1 << (i % 8);
        sigs.push(committee.sks[i].sign(msg, DST, &[]));
    }
    let sig_refs: Vec<_> = sigs.iter().collect();
    let agg = AggregateSignature::aggregate(&sig_refs, true).expect("aggregate");
    (bits, agg.to_signature().to_bytes())
}

/// Build an SSZ binary tree placing specific `(index, leaf)` entries at `depth`
/// and returning `(root, proof_for_target_index)`.
fn build_ssz_tree(depth: usize, entries: &[(u64, Hash)], target_index: u64) -> (Hash, Vec<Hash>) {
    let width = 1usize << depth;
    let z = zero_hashes();
    let mut layer = vec![z[0]; width];
    for &(idx, leaf) in entries {
        layer[idx as usize] = leaf;
    }
    let mut branch = Vec::with_capacity(depth);
    let mut pos = target_index as usize;
    while layer.len() > 1 {
        branch.push(layer[pos ^ 1]);
        let mut next = Vec::with_capacity(layer.len() / 2);
        for pair in layer.chunks_exact(2) {
            next.push(sha256_pair(&pair[0], &pair[1]));
        }
        layer = next;
        pos >>= 1;
    }
    (layer[0], branch)
}

fn sample_exec_payload(block_number: u64, timestamp: u64, state_root: Hash) -> ExecutionPayloadHeader {
    ExecutionPayloadHeader {
        parent_hash: [0x11; 32],
        fee_recipient: [0x22; 20],
        state_root,
        receipts_root: [0x33; 32],
        logs_bloom_root: [0x44; 32],
        prev_randao: [0x55; 32],
        block_number,
        gas_limit: 30_000_000,
        gas_used: 15_000_000,
        timestamp,
        extra_data_root: [0x66; 32],
        base_fee_per_gas: [0x01; 32],
        block_hash: [0x77; 32],
        transactions_root: [0x88; 32],
        withdrawals_root: [0x99; 32],
        blob_gas_used: 0,
        excess_blob_gas: 0,
    }
}

fn build_signed_update(
    fork: ForkSpec,
    fork_version: [u8; 4],
    genesis_validators_root: &Hash,
    signer: &TestCommittee,
    vote_count: usize,
    finalized_slot: u64,
    attested_slot: u64,
    signature_slot: u64,
    exec_payload: ExecutionPayloadHeader,
    next_sc: Option<&SyncCommittee>,
) -> LightClientUpdate {
    let exec_root = exec_payload.hash_tree_root();
    let (exec_depth, exec_index) = fork.execution_payload_gindex();
    let (body_root, execution_branch) = build_ssz_tree(exec_depth, &[(exec_index, exec_root)], exec_index);

    let finalized_header = BeaconBlockHeader {
        slot: finalized_slot,
        proposer_index: 42,
        parent_root: [0xAA; 32],
        state_root: [0xBB; 32],
        body_root,
    };
    let finalized_root = finalized_header.hash_tree_root();

    let (fin_depth, fin_index) = fork.finalized_root_gindex();
    let (sc_depth, sc_index) = fork.next_sync_committee_gindex();

    let (attested_state_root, finality_branch, next_sync_committee_branch) = match next_sc {
        Some(nsc) => {
            let nsc_root = hash_sync_committee(&nsc.pubkeys, &nsc.aggregate_pubkey).expect("nsc root");
            // Combine finalized_checkpoint (depth fin_depth) and next_sync_committee (depth sc_depth = fin_depth - 1)
            // using one shared tree of depth `fin_depth` where next_sc sits at parent node `sc_index`.
            let width = 1usize << fin_depth;
            let z = zero_hashes();
            let mut leaves = vec![z[0]; width];
            leaves[fin_index as usize] = finalized_root;
            // Level 1 node `sc_index` covers leaves `2*sc_index` and `2*sc_index+1`.
            // Wait: choose `sc_left`/`sc_right` such that `H(sc_left, sc_right)` isn't trivial, or build level-by-level directly!
            let mut cur_layer = leaves;
            let mut fin_branch = Vec::with_capacity(fin_depth);
            let mut nsc_branch = Vec::with_capacity(sc_depth);
            let mut fin_pos = fin_index as usize;
            let mut sc_pos = sc_index as usize;
            for lvl in 0..fin_depth {
                if lvl == 1 {
                    // Replace node at `sc_index` with exact `nsc_root`!
                    cur_layer[sc_pos] = nsc_root;
                }
                fin_branch.push(cur_layer[fin_pos ^ 1]);
                if lvl >= 1 {
                    nsc_branch.push(cur_layer[sc_pos ^ 1]);
                    sc_pos >>= 1;
                }
                let mut next = Vec::with_capacity(cur_layer.len() / 2);
                for pair in cur_layer.chunks_exact(2) {
                    next.push(sha256_pair(&pair[0], &pair[1]));
                }
                cur_layer = next;
                fin_pos >>= 1;
            }
            (cur_layer[0], fin_branch, nsc_branch)
        }
        None => {
            let (root, branch) = build_ssz_tree(fin_depth, &[(fin_index, finalized_root)], fin_index);
            (root, branch, Vec::new())
        }
    };

    let attested_header = BeaconBlockHeader {
        slot: attested_slot,
        proposer_index: 7,
        parent_root: [0xCC; 32],
        state_root: attested_state_root,
        body_root: [0xDD; 32],
    };

    let domain = compute_domain(DOMAIN_SYNC_COMMITTEE, fork_version, genesis_validators_root);
    let signing_root = compute_signing_root(&attested_header.hash_tree_root(), &domain);
    let (sync_committee_bits, sync_committee_signature) = sign_votes(signer, vote_count, &signing_root);

    LightClientUpdate {
        attested_header,
        finalized_header,
        finality_branch,
        execution_payload: exec_payload,
        execution_branch,
        next_sync_committee: next_sc.cloned(),
        next_sync_committee_branch,
        sync_committee_bits,
        sync_committee_signature,
        signature_slot,
    }
}

/// Canonical hex-prefix encoding for a leaf node over an even nibble path (all 32-byte keccak keys have 64 nibbles).
fn hp_leaf_even(key: &Hash) -> Vec<u8> {
    let mut out = Vec::with_capacity(33);
    out.push(0x20);
    out.extend_from_slice(key);
    out
}

/// Build a single-leaf secure MPT `(root, [node_rlp])` for `(raw_key, rlp_value)`.
fn single_leaf_mpt(raw_key: &[u8], value_rlp: &[u8]) -> (Hash, Vec<Vec<u8>>) {
    let path = keccak256(raw_key);
    let leaf = rlp::encode_list(&[
        rlp::encode_bytes(&hp_leaf_even(&path)),
        rlp::encode_bytes(value_rlp),
    ]);
    (keccak256(&leaf), vec![leaf])
}

fn encode_account(nonce: u64, balance_be: &[u8], storage_root: Hash, code_hash: Hash) -> Vec<u8> {
    rlp::encode_list(&[
        rlp::encode_u64(nonce),
        rlp::encode_uint_bytes(balance_be),
        rlp::encode_bytes(&storage_root),
        rlp::encode_bytes(&code_hash),
    ])
}

fn make_l2_header_rlp(state_root: Hash, block_number: u64, timestamp: u64) -> Vec<u8> {
    let mut fields = Vec::with_capacity(15);
    fields.push(rlp::encode_bytes(&[0x01; 32])); // 0: parentHash
    fields.push(rlp::encode_bytes(&[0x02; 32])); // 1: ommersHash
    fields.push(rlp::encode_bytes(&[0x03; 20])); // 2: beneficiary
    fields.push(rlp::encode_bytes(&state_root)); // 3: stateRoot
    fields.push(rlp::encode_bytes(&[0x04; 32])); // 4: transactionsRoot
    fields.push(rlp::encode_bytes(&[0x05; 32])); // 5: receiptsRoot
    fields.push(rlp::encode_bytes(&[0x00; 256])); // 6: logsBloom
    fields.push(rlp::encode_u64(0)); // 7: difficulty
    fields.push(rlp::encode_u64(block_number)); // 8: number
    fields.push(rlp::encode_u64(32_000_000)); // 9: gasLimit
    fields.push(rlp::encode_u64(1_000_000)); // 10: gasUsed
    fields.push(rlp::encode_u64(timestamp)); // 11: timestamp
    fields.push(rlp::encode_bytes(b"arb")); // 12: extraData
    fields.push(rlp::encode_bytes(&[0x06; 32])); // 13: mixHash
    fields.push(rlp::encode_bytes(&[0x00; 8])); // 14: nonce
    rlp::encode_list(&fields)
}

#[test]
fn eth_electra_and_deneb_light_client_quorum_rotation_and_misbehaviour() {
    let gen_root: Hash = [0x99; 32];
    let fork_ver: [u8; 4] = [0x05, 0x00, 0x00, 0x00];
    let sc0 = make_committee(1);
    let sc1 = make_committee(2);

    // 1. Electra: valid 342/512 update with next_sync_committee proof.
    let mut cs = EthClientState {
        chain_id: 1,
        genesis_validators_root: gen_root,
        fork_spec: ForkSpec::Electra,
        fork_version: fork_ver,
        ibc_handler_address: [0xAB; 20],
        trusting_period_secs: 14 * 24 * 3600,
        finalized_slot: 100,
        current_sync_committee: sc0.sc.clone(),
        next_sync_committee: None,
        frozen: false,
    };
    let mut trusted = EthConsensusState {
        slot: 100,
        block_number: 21_000_000,
        timestamp: 1_750_000_000,
        beacon_header_root: [0x10; 32],
        state_root: [0x20; 32],
    };

    let exec1 = sample_exec_payload(21_000_064, 1_750_000_800, [0x33; 32]);
    let u1 = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc0,
        342,
        164,
        196,
        197,
        exec1.clone(),
        Some(&sc1.sc),
    );
    let v1 = verify_light_client_update(&cs, &trusted, &u1, 1_750_000_900)
        .expect("342/512 Electra update must pass");
    assert_eq!(v1.verified_votes, 342);
    assert_eq!(v1.consensus_state.state_root, [0x33; 32]);

    // 2. Under-quorum 341/512 MUST fail with QuorumNotMet.
    let u_under = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc0,
        341,
        164,
        196,
        197,
        exec1.clone(),
        None,
    );
    assert_eq!(
        verify_light_client_update(&cs, &trusted, &u_under, 1_750_000_900),
        Err(Error::QuorumNotMet {
            votes: 341,
            required: 342
        })
    );

    // 3. Tampered BLS aggregate signature MUST fail.
    let mut u_badsig = u1.clone();
    u_badsig.sync_committee_signature[0] ^= 0x01;
    assert_eq!(
        verify_light_client_update(&cs, &trusted, &u_badsig, 1_750_000_900),
        Err(Error::BlsSignature)
    );

    // 4. Wrong fork_version MUST fail signature verification.
    let mut cs_badfork = cs.clone();
    cs_badfork.fork_version = [0x04, 0x00, 0x00, 0x00];
    assert_eq!(
        verify_light_client_update(&cs_badfork, &trusted, &u1, 1_750_000_900),
        Err(Error::BlsSignature)
    );

    // 5. Tampered finality & execution SSZ branches MUST fail.
    let mut u_badfin = u1.clone();
    u_badfin.finality_branch[0][0] ^= 0xFF;
    assert_eq!(
        verify_light_client_update(&cs, &trusted, &u_badfin, 1_750_000_900),
        Err(Error::InvalidSszBranch("finalized_checkpoint.root"))
    );
    let mut u_badexec = u1.clone();
    u_badexec.execution_branch[0][0] ^= 0xFF;
    assert_eq!(
        verify_light_client_update(&cs, &trusted, &u_badexec, 1_750_000_900),
        Err(Error::InvalidSszBranch("body.execution_payload"))
    );

    // 6. Apply u1, then rotate into period 1 using verified `next_sync_committee` (`sc1`).
    let (cs_p0, cons_p0) = apply_update(&cs, &v1);
    cs = cs_p0;
    trusted = cons_p0;
    assert!(cs.next_sync_committee.is_some());

    let p1_fin = SLOTS_PER_SYNC_COMMITTEE_PERIOD + 10;
    let exec_p1 = sample_exec_payload(21_008_000, 1_750_100_000, [0x44; 32]);
    let u_p1 = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc1,
        342,
        p1_fin,
        p1_fin + 32,
        p1_fin + 33,
        exec_p1.clone(),
        None,
    );
    let v_p1 = verify_light_client_update(&cs, &trusted, &u_p1, 1_750_100_100)
        .expect("period 1 update signed by next_sync_committee must pass");
    let (cs_p1, trusted_p1) = apply_update(&cs, &v_p1);
    assert_eq!(cs_p1.current_sync_committee, sc1.sc);
    assert!(cs_p1.next_sync_committee.is_none());

    // 7. Skipping straight to period 3 MUST fail with InvalidPeriod.
    let p3_fin = SLOTS_PER_SYNC_COMMITTEE_PERIOD * 3 + 10;
    let u_p3 = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc1,
        342,
        p3_fin,
        p3_fin + 32,
        p3_fin + 33,
        exec_p1,
        None,
    );
    assert_eq!(
        verify_light_client_update(&cs_p1, &trusted_p1, &u_p3, 1_750_100_100),
        Err(Error::InvalidPeriod)
    );

    // 8. Deneb fork generalized indices also verify cleanly.
    let deneb_cs = EthClientState {
        fork_spec: ForkSpec::Deneb,
        finalized_slot: 50,
        ..cs.clone()
    };
    let u_deneb = build_signed_update(
        ForkSpec::Deneb,
        fork_ver,
        &gen_root,
        &sc0,
        342,
        120,
        152,
        153,
        sample_exec_payload(20_000_000, 1_750_000_100, [0x55; 32]),
        Some(&sc1.sc),
    );
    assert!(verify_light_client_update(&deneb_cs, &trusted, &u_deneb, 1_750_000_200).is_ok());

    // 9. Period-boundary regression: finalized_slot = 8191 (period 0), attested_slot = 8192 (period 1),
    //    signature_slot = 8193 (period 1) carrying next_sync_committee = sc2.
    //    Must NOT prematurely rotate current_sync_committee away from sc0 or overwrite next (sc1) with sc2!
    let sc2 = make_committee(3);
    let boundary_cs = EthClientState {
        chain_id: 1,
        genesis_validators_root: gen_root,
        fork_spec: ForkSpec::Electra,
        fork_version: fork_ver,
        ibc_handler_address: [0xAB; 20],
        trusting_period_secs: 14 * 24 * 3600,
        finalized_slot: 8100,
        current_sync_committee: sc0.sc.clone(),
        next_sync_committee: Some(sc1.sc.clone()),
        frozen: false,
    };
    let boundary_trusted = EthConsensusState {
        slot: 8100,
        block_number: 21_000_000,
        timestamp: 1_750_000_000,
        beacon_header_root: [0x10; 32],
        state_root: [0x20; 32],
    };
    let u_boundary = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc1,
        342,
        8191,
        8192,
        8193,
        sample_exec_payload(21_000_100, 1_750_001_000, [0x71; 32]),
        Some(&sc2.sc),
    );
    let v_boundary = verify_light_client_update(&boundary_cs, &boundary_trusted, &u_boundary, 1_750_001_100)
        .expect("boundary update must verify with next committee");
    let (after_boundary_cs, after_boundary_cons) = apply_update(&boundary_cs, &v_boundary);
    assert_eq!(after_boundary_cs.current_sync_committee, sc0.sc, "must stay on period-0 committee");
    assert_eq!(
        after_boundary_cs.next_sync_committee.as_ref(),
        Some(&sc1.sc),
        "must preserve period-1 next committee"
    );
    // Subsequent update finalizing slot 8200 (period 1) rotates cleanly to sc1!
    let u_cross = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc1,
        342,
        8200,
        8210,
        8211,
        sample_exec_payload(21_000_110, 1_750_001_200, [0x72; 32]),
        Some(&sc2.sc),
    );
    let v_cross = verify_light_client_update(&after_boundary_cs, &after_boundary_cons, &u_cross, 1_750_001_300)
        .expect("period-1 finalized update must verify");
    let (after_cross_cs, _) = apply_update(&after_boundary_cs, &v_cross);
    assert_eq!(after_cross_cs.current_sync_committee, sc1.sc);
    assert_eq!(after_cross_cs.next_sync_committee.as_ref(), Some(&sc2.sc));

    // 10. Misbehaviour: two valid updates at same finalized slot with conflicting state_root freeze client.
    let conflict_slot = p1_fin + 64;
    let u_a = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc1,
        342,
        conflict_slot,
        conflict_slot + 10,
        conflict_slot + 11,
        sample_exec_payload(21_008_050, 1_750_100_500, [0x61; 32]),
        None,
    );
    let u_b = build_signed_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc1,
        342,
        conflict_slot,
        conflict_slot + 10,
        conflict_slot + 11,
        sample_exec_payload(21_008_050, 1_750_100_500, [0x62; 32]),
        None,
    );
    let frozen_cs = verify_misbehaviour(&cs_p1, &trusted_p1, &u_a, &u_b, 1_750_100_600)
        .expect("conflicting finalized roots must freeze client");
    assert!(frozen_cs.frozen);
    assert_eq!(
        verify_light_client_update(&frozen_cs, &trusted_p1, &u_a, 1_750_100_600),
        Err(Error::ClientFrozen)
    );
}

#[test]
fn eth_l1_and_arbitrum_two_hop_mpt_membership_and_non_membership() {
    let sc = make_committee(7);
    let ibc_handler: Address = [0x11; 20];
    let path = b"commitments/ports/transfer/channels/channel-0/sequences/9";
    let value = b"packet-commitment-bytes-v2";

    // Build real Ethereum L1 MPT for IBC handler commitment.
    let slot = commitment_slot(path);
    let word = keccak256(value);
    let (l1_storage_root, l1_storage_proof) = single_leaf_mpt(&slot, &rlp::encode_uint_bytes(&word));
    let acct_rlp = encode_account(5, &[0x01, 0x00], l1_storage_root, [0xCC; 32]);
    let (l1_state_root, l1_account_proof) = single_leaf_mpt(&ibc_handler, &acct_rlp);

    let l1_cs = EthClientState {
        chain_id: 1,
        genesis_validators_root: [0x01; 32],
        fork_spec: ForkSpec::Electra,
        fork_version: [0x05, 0x00, 0x00, 0x00],
        ibc_handler_address: ibc_handler,
        trusting_period_secs: 86_400,
        finalized_slot: 100,
        current_sync_committee: sc.sc,
        next_sync_committee: None,
        frozen: false,
    };
    let l1_cons = EthConsensusState {
        slot: 100,
        block_number: 21_000_000,
        timestamp: 1_750_000_000,
        beacon_header_root: [0xAA; 32],
        state_root: l1_state_root,
    };
    let proof = MembershipProof {
        account_proof: l1_account_proof,
        storage_proof: l1_storage_proof,
    };
    verify_membership(&l1_cs, &l1_cons, &proof, path, value).expect("L1 membership must verify");
    assert_eq!(
        verify_membership(&l1_cs, &l1_cons, &proof, path, b"wrong"),
        Err(Error::ProofValueMismatch)
    );
    // Absent path (different keccak slot diverges at single leaf) verifies non-membership!
    verify_non_membership(&l1_cs, &l1_cons, &proof, b"other/path")
        .expect("L1 non-membership must verify");

    // 2-hop Arbitrum One: L1 finalized state_root -> RollupCore confirmed L2 block hash -> L2 header -> Vault MPT!
    let arb_cfg = ArbitrumBridgeConfig {
        l1_rollup_contract: [0x42; 20],
        l1_confirmed_l2_hash_slot: [0x07; 32],
        l2_vault_contract: [0x99; 20],
        l2_commitments_slot: COMMITMENTS_SLOT,
    };
    let arb_path = b"arbitrum/packets/42161/3";
    let arb_val = b"arb-usdc-deposit-1000000";
    let arb_slot = mapping_slot(&keccak256(arb_path), &arb_cfg.l2_commitments_slot);
    let arb_word = keccak256(arb_val);
    let (l2_storage_root, l2_storage_proof) =
        single_leaf_mpt(&arb_slot, &rlp::encode_uint_bytes(&arb_word));
    let l2_acct_rlp = encode_account(1, &[0x02], l2_storage_root, [0xDD; 32]);
    let (l2_state_root, l2_account_proof) =
        single_leaf_mpt(&arb_cfg.l2_vault_contract, &l2_acct_rlp);

    let l2_header_rlp = make_l2_header_rlp(l2_state_root, 290_000_000, 1_750_000_000);
    let l2_block_hash = keccak256(&l2_header_rlp);

    let assertion_key: Hash = [0x09; 32];
    let l1_rollup_slot = mapping_slot(&assertion_key, &arb_cfg.l1_confirmed_l2_hash_slot);
    let (rollup_storage_root, rollup_storage_proof) =
        single_leaf_mpt(&l1_rollup_slot, &rlp::encode_uint_bytes(&l2_block_hash));
    let rollup_acct_rlp = encode_account(10, &[], rollup_storage_root, [0xEE; 32]);
    let (anchored_l1_state_root, rollup_account_proof) =
        single_leaf_mpt(&arb_cfg.l1_rollup_contract, &rollup_acct_rlp);

    let anchored_l1_cons = EthConsensusState {
        state_root: anchored_l1_state_root,
        ..l1_cons
    };
    let arb_proof = ArbitrumStateProof {
        l1_assertion_key: assertion_key,
        l1_rollup_proof: MembershipProof {
            account_proof: rollup_account_proof,
            storage_proof: rollup_storage_proof,
        },
        l2_header_rlp: l2_header_rlp.clone(),
        l2_vault_proof: MembershipProof {
            account_proof: l2_account_proof,
            storage_proof: l2_storage_proof,
        },
    };

    let verified_l2 = verify_arbitrum_membership(
        &l1_cs,
        &anchored_l1_cons,
        &arb_cfg,
        &arb_proof,
        arb_path,
        arb_val,
    )
    .expect("2-hop Arbitrum membership must verify");
    assert_eq!(verified_l2.block_number, 290_000_000);
    assert_eq!(verified_l2.block_hash, l2_block_hash);

    verify_arbitrum_non_membership(
        &l1_cs,
        &anchored_l1_cons,
        &arb_cfg,
        &arb_proof,
        b"arbitrum/packets/42161/999",
    )
    .expect("2-hop Arbitrum non-membership must verify");

    // Tampered L2 header MUST fail L1 anchor hash check!
    let mut bad_hdr_proof = arb_proof.clone();
    bad_hdr_proof.l2_header_rlp = make_l2_header_rlp(l2_state_root, 290_000_001, 1_750_000_000);
    assert_eq!(
        verify_arbitrum_membership(
            &l1_cs,
            &anchored_l1_cons,
            &arb_cfg,
            &bad_hdr_proof,
            arb_path,
            arb_val,
        ),
        Err(Error::HeaderHashMismatch)
    );

    // Tampered L2 value MUST fail L2 storage check!
    assert_eq!(
        verify_arbitrum_membership(
            &l1_cs,
            &anchored_l1_cons,
            &arb_cfg,
            &arb_proof,
            arb_path,
            b"tampered",
        ),
        Err(Error::ProofValueMismatch)
    );
}
