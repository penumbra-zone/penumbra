//! End-to-end integration tests for `penumbra-pq-bridge-contract` using real
//! `SimplexValidatorNode`, `QmdbStore`, and `BonsaiKeyPair` cryptography.

use std::collections::BTreeSet;

use ligerito_wots::bonsai::BonsaiKeyPair;
use penumbra_consensus_simplex::{
    run_simplex_block_round, ConsensusApp, QmdbStore, SimplexValidatorNode, ValidatorIdentity,
    ZodaConfig,
};
use penumbra_pq_bridge_contract::{
    call_rotate_epoch_bytes, call_settle_packet_bytes, epoch_rotation_digest, BridgeVaultState,
    ContractError, EpochRotationProof, OperatorKey,
};
use penumbra_pq_bridge_verifier::{
    BridgePacketProof, QmdbInclusionProof, SimplexFinalityProof, SimplexHeader, ValidatorEntry,
};

struct QmdbApp {
    db: QmdbStore,
}

impl ConsensusApp for QmdbApp {
    fn begin_block(&mut self, _height: u64, _view: u64) -> Result<(), String> {
        Ok(())
    }
    fn deliver_tx(&mut self, tx_bytes: &[u8]) -> Result<(), String> {
        let (k, v): (Vec<u8>, Vec<u8>) =
            postcard::from_bytes(tx_bytes).map_err(|e| format!("{e:?}"))?;
        self.db.put(k, v).map_err(|e| e.to_string())
    }
    fn end_block(&mut self, _height: u64) -> Result<(), String> {
        Ok(())
    }
    fn commit(&mut self) -> Result<[u8; 32], String> {
        self.db.commit().map_err(|e| e.to_string())
    }
}

fn build_packet_bytes(
    app: &mut QmdbApp,
    nodes: &mut [SimplexValidatorNode],
    identities: &[ValidatorIdentity],
    height: u64,
    view: u64,
    key: &[u8],
    val: &[u8],
) -> Vec<u8> {
    let tx_blob = postcard::to_allocvec(&(key.to_vec(), val.to_vec())).expect("enc tx");
    let (cert, _) = run_simplex_block_round(
        app,
        nodes,
        identities,
        height,
        view,
        [0u8; 32],
        &[tx_blob],
        ZodaConfig { k: 2, n: 4 },
    )
    .expect("simplex round");
    let qmdb_proof = app.db.prove_inclusion(key).expect("prove inclusion");
    let bridge_qmdb: QmdbInclusionProof =
        postcard::from_bytes(&postcard::to_allocvec(&qmdb_proof).expect("enc")).expect("dec");
    let packet = BridgePacketProof {
        finality: SimplexFinalityProof {
            header: SimplexHeader {
                height: cert.header.height,
                view: cert.header.view,
                parent_hash: cert.header.parent_hash,
                app_state_root: cert.header.app_state_root,
                zoda_root: cert.header.zoda_root,
                da_payload_bytes: cert.header.da_payload_bytes,
                tx_count: cert.header.tx_count,
            },
            notarizations: cert
                .notarizations
                .iter()
                .map(|(i, v)| (*i as u32, v.to_bytes()))
                .collect(),
            finalizations: cert
                .finalizations
                .iter()
                .map(|(i, v)| (*i as u32, v.to_bytes()))
                .collect(),
        },
        qmdb_proof: bridge_qmdb,
        key: key.to_vec(),
        value: val.to_vec(),
    };
    postcard::to_allocvec(&packet).expect("encode packet")
}

fn make_validators(seed_base: u8, base_view: u64) -> (Vec<SimplexValidatorNode>, Vec<ValidatorIdentity>, Vec<ValidatorEntry>) {
    let powers = [40u64, 30, 20, 10];
    let nodes: Vec<SimplexValidatorNode> = (0..4usize)
        .map(|i| SimplexValidatorNode::new(i, [seed_base + i as u8; 32], base_view, 2))
        .collect();
    let identities: Vec<ValidatorIdentity> = nodes
        .iter()
        .zip(powers.iter())
        .map(|(n, &p)| n.public_identity().with_voting_power(p))
        .collect();
    let entries: Vec<ValidatorEntry> = identities
        .iter()
        .map(|id| ValidatorEntry {
            validator_id: id.validator_id,
            base_view: id.registration.base_view,
            upper_depth: id.registration.upper_depth,
            epoch_root: id.epoch_root,
            voting_power: id.voting_power,
        })
        .collect();
    (nodes, identities, entries)
}

#[test]
fn vault_settle_replay_chain_mismatch_pause_and_epoch_rotation() {
    let tmp = std::env::temp_dir().join(format!(
        "penumbra2-bridge-contract-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&tmp);

    let (mut nodes1, ids1, entries1) = make_validators(0x10, 0);
    let (mut nodes2, ids2, entries2) = make_validators(0x50, 128);
    let ops: Vec<BonsaiKeyPair> = (0..4u8)
        .map(|i| BonsaiKeyPair::from_seed(&[0x90 + i; 32]))
        .collect();

    let state = BridgeVaultState {
        chain_id: 42161, // Arbitrum One
        epoch: 1,
        validators: entries1,
        custody_operators: ops
            .iter()
            .map(|kp| OperatorKey {
                bonsai_pk: kp.pk.to_bytes(),
                weight: 1,
            })
            .collect(),
        custody_threshold: 3,
        processed_packets: BTreeSet::new(),
        paused: false,
    };
    let state_bytes = postcard::to_allocvec(&state).expect("encode state");

    let mut app = QmdbApp {
        db: QmdbStore::open(&tmp).expect("open qmdb"),
    };

    // 1. Settle valid Arbitrum outbound packet (ibcv2/packets/42161/0).
    let pkt_ok = build_packet_bytes(
        &mut app,
        &mut nodes1,
        &ids1,
        1,
        5,
        b"ibcv2/packets/42161/0",
        b"USDC:1000000:0xdead",
    );
    let (state_after_1, settled) =
        call_settle_packet_bytes(&state_bytes, &pkt_ok).expect("valid settlement");
    assert_eq!(settled.chain_id, 42161);
    assert_eq!(settled.sequence, 0);
    assert_eq!(settled.height, 1);

    // 2. Replay MUST fail with AlreadyProcessed.
    assert_eq!(
        call_settle_packet_bytes(&state_after_1, &pkt_ok),
        Err(ContractError::AlreadyProcessed)
    );

    // 2b. Different payload reusing the same (chain_id=42161, seq=0) MUST also fail with AlreadyProcessed.
    let pkt_same_seq_diff_val = build_packet_bytes(
        &mut app,
        &mut nodes1,
        &ids1,
        5,
        8,
        b"ibcv2/packets/42161/0",
        b"USDC:999999999:0xevil",
    );
    assert_eq!(
        call_settle_packet_bytes(&state_after_1, &pkt_same_seq_diff_val),
        Err(ContractError::AlreadyProcessed)
    );

    // 3. Cross-chain replay (Polkadot Asset Hub chain_id 1000) MUST fail with ChainIdMismatch.
    let pkt_wrong_chain = build_packet_bytes(
        &mut app,
        &mut nodes1,
        &ids1,
        2,
        6,
        b"ibcv2/packets/1000/0",
        b"DOT:500",
    );
    assert_eq!(
        call_settle_packet_bytes(&state_after_1, &pkt_wrong_chain),
        Err(ContractError::ChainIdMismatch)
    );

    // 4. Paused vault MUST reject settlement.
    let mut paused_state: BridgeVaultState = postcard::from_bytes(&state_after_1).expect("dec");
    paused_state.paused = true;
    let paused_bytes = postcard::to_allocvec(&paused_state).expect("enc");
    assert_eq!(
        call_settle_packet_bytes(&paused_bytes, &pkt_ok),
        Err(ContractError::Paused)
    );

    // 5. Rotate epoch 1 -> 2 with 3-of-4 Bonsai-160 quorum.
    let rot_digest = epoch_rotation_digest(42161, 2, &entries2).expect("digest");
    let rot = EpochRotationProof {
        new_epoch: 2,
        new_validators: entries2,
        sigs: (0..3u32)
            .map(|i| (i, ops[i as usize].sign_deterministic(&rot_digest).to_bytes().to_vec()))
            .collect(),
    };
    let rot_bytes = postcard::to_allocvec(&rot).expect("encode rotation");
    let (state_epoch2, new_ep) =
        call_rotate_epoch_bytes(&state_after_1, &rot_bytes).expect("epoch rotation");
    assert_eq!(new_ep, 2);

    // 6. Settle a new packet signed by epoch 2 validators under view 130!
    let pkt_ep2 = build_packet_bytes(
        &mut app,
        &mut nodes2,
        &ids2,
        3,
        130,
        b"ibcv2/packets/42161/1",
        b"ETH:250000:0xbeef",
    );
    let (_, settled2) =
        call_settle_packet_bytes(&state_epoch2, &pkt_ep2).expect("epoch 2 settlement");
    assert_eq!(settled2.sequence, 1);
    assert_eq!(settled2.height, 3);

    // Old epoch 1 packet proof is rejected against epoch 2 validator set.
    let pkt_old_ep = build_packet_bytes(
        &mut app,
        &mut nodes1,
        &ids1,
        4,
        7,
        b"ibcv2/packets/42161/2",
        b"OLD",
    );
    assert!(call_settle_packet_bytes(&state_epoch2, &pkt_old_ep).is_err());

    let _ = std::fs::remove_dir_all(&tmp);
}
