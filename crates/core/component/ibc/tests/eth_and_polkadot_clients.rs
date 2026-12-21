//! End-to-end IBC handler integration tests for `xx-ethereum` (Beacon + Arbitrum One 2-hop)
//! and `xx-polkadot` (BEEFY + Asset Hub Blake2-256 Radix-16 trie) inside `penumbra-sdk-ibc`.

use anyhow::Result;
use async_trait::async_trait;
use blst::min_pk::{AggregateSignature, PublicKey, SecretKey};
use cnidarium::{ArcStateDeltaExt, StateDelta, StateRead, StateWrite};
use ibc_types::core::channel::msgs::{
    MsgAcknowledgement, MsgChannelCloseConfirm, MsgChannelCloseInit, MsgChannelOpenAck,
    MsgChannelOpenConfirm, MsgChannelOpenInit, MsgChannelOpenTry, MsgRecvPacket, MsgTimeout,
};
use ibc_types::core::client::msgs::{MsgCreateClient, MsgSubmitMisbehaviour, MsgUpdateClient};
use ibc_types::core::client::{ClientId, Height};
use ibc_types::core::commitment::MerklePrefix;
use ibc_types::core::connection::{
    ConnectionEnd, Counterparty as ConnCounterparty, State as ConnectionState,
};
use k256::ecdsa::SigningKey;
use penumbra_ibc_client_eth::arbitrum::{ArbitrumBridgeConfig, ArbitrumStateProof};
use penumbra_ibc_client_eth::bls::DST;
use penumbra_ibc_client_eth::membership::{commitment_slot, mapping_slot, COMMITMENTS_SLOT};
use penumbra_ibc_client_eth::rlp;
use penumbra_ibc_client_eth::ssz::{
    compute_domain, compute_signing_root, hash_sync_committee, sha256_pair, zero_hashes,
    BeaconBlockHeader, ExecutionPayloadHeader, ForkSpec, DOMAIN_SYNC_COMMITTEE,
    SYNC_COMMITTEE_SIZE,
};
use penumbra_ibc_client_eth::types::{
    EthClientState, EthConsensusState, LightClientUpdate, MembershipProof, SyncCommittee,
};
use penumbra_ibc_client_polkadot::beefy::{
    eth_address_from_vk, BeefyAuthoritySet, BeefyCommitment, SignedBeefyCommitment,
    ValidatorSignatureProof, MMR_ROOT_ID,
};
use penumbra_ibc_client_polkadot::mmr::{
    bag_mmr_peaks, parachain_head_leaf, MmrInclusionProof, MmrLeaf, ParachainHeadProof,
};
use penumbra_ibc_client_polkadot::scale::{encode_bytes, SubstrateHeader};
use penumbra_ibc_client_polkadot::verify::{BeefyUpdate, PolkadotClientState, PolkadotConsensusState};
use penumbra_sdk_ibc::component::app_handler::{AppHandler, AppHandlerCheck, AppHandlerExecute};
use penumbra_sdk_ibc::component::eth::{
    self, EthMisbehaviour, EthProofEnvelope, EthStateReadExt as _,
};
use penumbra_sdk_ibc::component::polkadot::{
    self, PolkadotMembershipProof, PolkadotMisbehaviour, PolkadotStateReadExt as _,
};
use penumbra_sdk_ibc::component::{
    client_id_at_index, ClientStateReadExt as _, ClientStatus, HostInterface,
};
use penumbra_sdk_ibc::{IbcRelay, IbcRelayWithHandlers, StateWriteExt as _};
use penumbra_sdk_sct::component::clock::{EpochManager as _, EpochRead as _};
use penumbra_sdk_sct::epoch::Epoch;
use std::sync::Arc;
use tiny_keccak::{Hasher, Keccak};

struct MockHost;

#[async_trait]
impl HostInterface for MockHost {
    async fn get_chain_id<S: StateRead>(_state: S) -> Result<String> {
        Ok("penumbra-testnet-bridges-1".to_string())
    }
    async fn get_revision_number<S: StateRead>(_state: S) -> Result<u64> {
        Ok(1)
    }
    async fn get_block_height<S: StateRead>(state: S) -> Result<u64> {
        state.get_block_height().await
    }
    async fn get_block_timestamp<S: StateRead>(state: S) -> Result<tendermint::Time> {
        state.get_current_block_timestamp().await
    }
}

struct MockApp;

#[async_trait]
impl AppHandlerCheck for MockApp {
    async fn chan_open_init_check<S: StateRead>(_: S, _: &MsgChannelOpenInit) -> Result<()> {
        Ok(())
    }
    async fn chan_open_try_check<S: StateRead>(_: S, _: &MsgChannelOpenTry) -> Result<()> {
        Ok(())
    }
    async fn chan_open_ack_check<S: StateRead>(_: S, _: &MsgChannelOpenAck) -> Result<()> {
        Ok(())
    }
    async fn chan_open_confirm_check<S: StateRead>(_: S, _: &MsgChannelOpenConfirm) -> Result<()> {
        Ok(())
    }
    async fn chan_close_confirm_check<S: StateRead>(_: S, _: &MsgChannelCloseConfirm) -> Result<()> {
        Ok(())
    }
    async fn chan_close_init_check<S: StateRead>(_: S, _: &MsgChannelCloseInit) -> Result<()> {
        Ok(())
    }
    async fn recv_packet_check<S: StateRead>(_: S, _: &MsgRecvPacket) -> Result<()> {
        Ok(())
    }
    async fn timeout_packet_check<S: StateRead>(_: S, _: &MsgTimeout) -> Result<()> {
        Ok(())
    }
    async fn acknowledge_packet_check<S: StateRead>(_: S, _: &MsgAcknowledgement) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl AppHandlerExecute for MockApp {
    async fn chan_open_init_execute<S: StateWrite>(_: S, _: &MsgChannelOpenInit) {}
    async fn chan_open_try_execute<S: StateWrite>(_: S, _: &MsgChannelOpenTry) {}
    async fn chan_open_ack_execute<S: StateWrite>(_: S, _: &MsgChannelOpenAck) {}
    async fn chan_open_confirm_execute<S: StateWrite>(_: S, _: &MsgChannelOpenConfirm) {}
    async fn chan_close_confirm_execute<S: StateWrite>(_: S, _: &MsgChannelCloseConfirm) {}
    async fn chan_close_init_execute<S: StateWrite>(_: S, _: &MsgChannelCloseInit) {}
    async fn recv_packet_execute<S: StateWrite>(_: S, _: &MsgRecvPacket) -> Result<()> {
        Ok(())
    }
    async fn timeout_packet_execute<S: StateWrite>(_: S, _: &MsgTimeout) -> Result<()> {
        Ok(())
    }
    async fn acknowledge_packet_execute<S: StateWrite>(_: S, _: &MsgAcknowledgement) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl penumbra_sdk_ibc::component::v2::AppHandlerV2 for MockApp {
    fn handles_port_v2(_port: &str) -> bool {
        false
    }
    async fn recv_payload_v2<S: StateWrite>(
        _: S,
        _: &penumbra_sdk_ibc::v2::Packet,
        _: &penumbra_sdk_ibc::v2::Payload,
    ) -> Result<Vec<u8>> {
        anyhow::bail!("unused")
    }
    async fn acknowledge_payload_v2<S: StateWrite>(
        _: S,
        _: &penumbra_sdk_ibc::v2::Packet,
        _: &penumbra_sdk_ibc::v2::Payload,
        _: &[u8],
    ) -> Result<()> {
        Ok(())
    }
    async fn timeout_payload_v2<S: StateWrite>(
        _: S,
        _: &penumbra_sdk_ibc::v2::Packet,
        _: &penumbra_sdk_ibc::v2::Payload,
    ) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl AppHandler for MockApp {}

fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut k = Keccak::v256();
    k.update(data);
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

fn keccak256_concat(parts: &[&[u8]]) -> [u8; 32] {
    let mut k = Keccak::v256();
    for p in parts {
        k.update(p);
    }
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

fn new_state(unix_secs: i64) -> Arc<StateDelta<()>> {
    let mut state = Arc::new(StateDelta::new(()));
    let mut tx = state.try_begin_transaction().unwrap();
    tx.put_block_height(10);
    tx.put_block_timestamp(10, tendermint::Time::from_unix_timestamp(unix_secs, 0).unwrap());
    tx.put_epoch_by_height(
        10,
        Epoch {
            index: 0,
            start_height: 0,
        },
    );
    tx.put_ibc_params(penumbra_sdk_ibc::params::IBCParameters {
        ibc_enabled: true,
        inbound_ics20_transfers_enabled: true,
        outbound_ics20_transfers_enabled: true,
    });
    tx.apply();
    state
}

async fn run_msg(state: &mut Arc<StateDelta<()>>, msg: IbcRelay) -> Result<()> {
    let action = IbcRelayWithHandlers::<MockApp, MockHost>::new(msg);
    action.check_stateless(()).await?;
    action.check_historical(state.clone()).await?;
    let mut tx = state.try_begin_transaction().unwrap();
    action.check_and_execute(&mut tx).await?;
    tx.apply();
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Ethereum & Arbitrum helpers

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

fn build_ssz_tree(depth: usize, entries: &[(u64, [u8; 32])], target_index: u64) -> ([u8; 32], Vec<[u8; 32]>) {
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

fn sample_exec_payload(block_number: u64, timestamp: u64, state_root: [u8; 32]) -> ExecutionPayloadHeader {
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

fn build_eth_update(
    fork: ForkSpec,
    fork_version: [u8; 4],
    genesis_validators_root: &[u8; 32],
    signer: &TestCommittee,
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
            let mut cur_layer = vec![zero_hashes()[0]; 1usize << fin_depth];
            cur_layer[fin_index as usize] = finalized_root;
            let mut fin_branch = Vec::with_capacity(fin_depth);
            let mut nsc_branch = Vec::with_capacity(sc_depth);
            let mut fin_pos = fin_index as usize;
            let mut sc_pos = sc_index as usize;
            for lvl in 0..fin_depth {
                if lvl == 1 {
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
    let (sync_committee_bits, sync_committee_signature) = sign_votes(signer, 342, &signing_root);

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

fn single_leaf_mpt(raw_key: &[u8], value_rlp: &[u8]) -> ([u8; 32], Vec<Vec<u8>>) {
    let path = keccak256(raw_key);
    let mut hp = Vec::with_capacity(33);
    hp.push(0x20);
    hp.extend_from_slice(&path);
    let leaf = rlp::encode_list(&[rlp::encode_bytes(&hp), rlp::encode_bytes(value_rlp)]);
    (keccak256(&leaf), vec![leaf])
}

fn encode_account(nonce: u64, balance_be: &[u8], storage_root: [u8; 32], code_hash: [u8; 32]) -> Vec<u8> {
    rlp::encode_list(&[
        rlp::encode_u64(nonce),
        rlp::encode_uint_bytes(balance_be),
        rlp::encode_bytes(&storage_root),
        rlp::encode_bytes(&code_hash),
    ])
}

fn make_l2_header_rlp(state_root: [u8; 32], block_number: u64, timestamp: u64) -> Vec<u8> {
    rlp::encode_list(&[
        rlp::encode_bytes(&[0x01; 32]),
        rlp::encode_bytes(&[0x02; 32]),
        rlp::encode_bytes(&[0x03; 20]),
        rlp::encode_bytes(&state_root),
        rlp::encode_bytes(&[0x04; 32]),
        rlp::encode_bytes(&[0x05; 32]),
        rlp::encode_bytes(&[0x00; 256]),
        rlp::encode_u64(0),
        rlp::encode_u64(block_number),
        rlp::encode_u64(32_000_000),
        rlp::encode_u64(1_000_000),
        rlp::encode_u64(timestamp),
        rlp::encode_bytes(b"arb"),
        rlp::encode_bytes(&[0x06; 32]),
        rlp::encode_bytes(&[0x00; 8]),
    ])
}

// ---------------------------------------------------------------------------------------------
// Polkadot / Asset Hub helpers

fn build_binary_tree(leaves: &[[u8; 32]]) -> ([u8; 32], Vec<Vec<[u8; 32]>>) {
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
    proofs: Vec<Vec<[u8; 32]>>,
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

fn sign_beefy(
    keys: &BeefySetKeys,
    indices: &[usize],
    commitment: &BeefyCommitment,
) -> Vec<ValidatorSignatureProof> {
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

fn build_mmr_2(leaf0: &MmrLeaf, leaf1: &MmrLeaf) -> ([u8; 32], MmrInclusionProof) {
    let h0 = leaf0.leaf_hash();
    let h1 = leaf1.leaf_hash();
    let peak = keccak256_concat(&[&h0, &h1]);
    let peaks_asc = vec![(1u8, peak)];
    let root = bag_mmr_peaks(&peaks_asc).expect("bag");
    (
        root,
        MmrInclusionProof {
            leaf_index: 0,
            leaf_count: 2,
            peak_height: 1,
            siblings: vec![h1],
            peaks_asc,
        },
    )
}

fn encode_v0_leaf(partial_key: &[u8], value: &[u8]) -> Vec<u8> {
    let nibbles = partial_key.len() * 2;
    assert!(nibbles < 63);
    let mut node = vec![0x40 | (nibbles as u8)];
    node.extend_from_slice(partial_key);
    encode_bytes(value, &mut node);
    node
}

fn mock_connection(client_id: ClientId, prefix: &[u8]) -> ConnectionEnd {
    ConnectionEnd {
        state: ConnectionState::Open,
        client_id,
        counterparty: ConnCounterparty {
            client_id: "07-tendermint-0".parse().unwrap(),
            connection_id: Some("connection-0".parse().unwrap()),
            prefix: MerklePrefix {
                key_prefix: prefix.to_vec(),
            },
        },
        versions: vec![],
        delay_period: std::time::Duration::ZERO,
    }
}

#[tokio::test]
async fn eth_and_polkadot_clients_lifecycle_proofs_and_freeze() -> Result<()> {
    let now_secs = 1_750_000_500i64;
    let mut state = new_state(now_secs);

    // -------------------------------------------------------------------------
    // 1. Ethereum (`xx-ethereum-0`) + Arbitrum One 2-hop proofs
    let gen_root = [0x99; 32];
    let fork_ver = [0x05, 0x00, 0x00, 0x00];
    let ibc_handler = [0x11; 20];
    let sc0 = make_committee(1);
    let sc1 = make_committee(2);

    let eth_cs = EthClientState {
        chain_id: 1,
        genesis_validators_root: gen_root,
        fork_spec: ForkSpec::Electra,
        fork_version: fork_ver,
        ibc_handler_address: ibc_handler,
        trusting_period_secs: 14 * 24 * 3600,
        finalized_slot: 100,
        current_sync_committee: sc0.sc.clone(),
        next_sync_committee: None,
        frozen: false,
    };
    let eth_cons0 = EthConsensusState {
        slot: 100,
        block_number: 21_000_000,
        timestamp: 1_750_000_000,
        beacon_header_root: [0x10; 32],
        state_root: [0x20; 32],
    };

    run_msg(
        &mut state,
        IbcRelay::CreateClient(MsgCreateClient {
            client_state: eth::to_any(eth::ETH_CLIENT_STATE_TYPE_URL, &eth_cs),
            consensus_state: eth::to_any(eth::ETH_CONSENSUS_STATE_TYPE_URL, &eth_cons0),
            signer: "relayer".into(),
        }),
    )
    .await?;

    let eth_id = client_id_at_index(&state, 0).await?;
    assert_eq!(eth_id.as_str(), "xx-ethereum-0");
    assert_eq!(
        state
            .get_client_status(&eth_id, tendermint::Time::from_unix_timestamp(now_secs, 0)?)
            .await,
        ClientStatus::Active
    );

    // Build L1 MPT proof for `eth_path` at slot 164.
    let eth_path = "commitments/ports/transfer/channels/channel-0/sequences/7";
    let eth_val = b"eth-l1-packet-7".to_vec();
    let l1_slot = commitment_slot(eth_path.as_bytes());
    let (l1_storage_root, l1_storage_proof) =
        single_leaf_mpt(&l1_slot, &rlp::encode_uint_bytes(&keccak256(&eth_val)));
    let l1_acct_rlp = encode_account(3, &[0x01], l1_storage_root, [0xCC; 32]);
    let (l1_state_root, l1_account_proof) = single_leaf_mpt(&ibc_handler, &l1_acct_rlp);

    let u1 = build_eth_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc0,
        164,
        196,
        197,
        sample_exec_payload(21_000_064, 1_750_000_400, l1_state_root),
        Some(&sc1.sc),
    );
    run_msg(
        &mut state,
        IbcRelay::UpdateClient(MsgUpdateClient {
            client_id: eth_id.clone(),
            client_message: eth::to_any(eth::ETH_HEADER_TYPE_URL, &u1),
            signer: "relayer".into(),
        }),
    )
    .await?;
    assert_eq!(state.get_eth_client_state(&eth_id).await?.finalized_slot, 164);
    assert!(state.get_eth_client_state(&eth_id).await?.next_sync_committee.is_some());

    let eth_conn = mock_connection(eth_id.clone(), eth::ETH_COUNTERPARTY_COMMITMENT_PREFIX);
    let eth_mp = eth::merkle_from_eth_proof(&EthProofEnvelope::Ethereum(MembershipProof {
        account_proof: l1_account_proof,
        storage_proof: l1_storage_proof,
    }))?;
    eth::verify_proof_without_delay(
        &state,
        &eth_conn,
        &eth::eth_height(164)?,
        &eth_mp,
        eth_path.to_string(),
        eth::Expected::Member(eth_val.clone()),
    )
    .await?;
    eth::verify_proof_without_delay(
        &state,
        &eth_conn,
        &eth::eth_height(164)?,
        &eth_mp,
        "commitments/ports/transfer/channels/channel-0/sequences/99".to_string(),
        eth::Expected::Absent,
    )
    .await?;

    // Build 2-hop Arbitrum One proof at slot 196.
    let arb_cfg = ArbitrumBridgeConfig {
        l1_rollup_contract: [0x42; 20],
        l1_confirmed_l2_hash_slot: [0x07; 32],
        l2_vault_contract: [0x99; 20],
        l2_commitments_slot: COMMITMENTS_SLOT,
    };
    let arb_path = "commitments/ports/transfer/channels/channel-1/sequences/3";
    let arb_val = b"arb-l2-usdc-3".to_vec();
    let arb_slot = mapping_slot(&keccak256(arb_path.as_bytes()), &arb_cfg.l2_commitments_slot);
    let (l2_storage_root, l2_storage_proof) =
        single_leaf_mpt(&arb_slot, &rlp::encode_uint_bytes(&keccak256(&arb_val)));
    let l2_acct_rlp = encode_account(1, &[0x02], l2_storage_root, [0xDD; 32]);
    let (l2_state_root, l2_account_proof) =
        single_leaf_mpt(&arb_cfg.l2_vault_contract, &l2_acct_rlp);
    let l2_header_rlp = make_l2_header_rlp(l2_state_root, 290_000_000, 1_750_000_450);
    let l2_block_hash = keccak256(&l2_header_rlp);
    let assertion_key = [0x09; 32];
    let l1_rollup_slot = mapping_slot(&assertion_key, &arb_cfg.l1_confirmed_l2_hash_slot);
    let (rollup_storage_root, rollup_storage_proof) =
        single_leaf_mpt(&l1_rollup_slot, &rlp::encode_uint_bytes(&l2_block_hash));
    let rollup_acct_rlp = encode_account(10, &[], rollup_storage_root, [0xEE; 32]);
    let (arb_l1_state_root, rollup_account_proof) =
        single_leaf_mpt(&arb_cfg.l1_rollup_contract, &rollup_acct_rlp);

    let u2_arb = build_eth_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc0,
        196,
        228,
        229,
        sample_exec_payload(21_000_096, 1_750_000_480, arb_l1_state_root),
        None,
    );
    run_msg(
        &mut state,
        IbcRelay::UpdateClient(MsgUpdateClient {
            client_id: eth_id.clone(),
            client_message: eth::to_any(eth::ETH_HEADER_TYPE_URL, &u2_arb),
            signer: "relayer".into(),
        }),
    )
    .await?;
    let arb_mp = eth::merkle_from_eth_proof(&EthProofEnvelope::Arbitrum {
        config: arb_cfg,
        proof: ArbitrumStateProof {
            l1_assertion_key: assertion_key,
            l1_rollup_proof: MembershipProof {
                account_proof: rollup_account_proof,
                storage_proof: rollup_storage_proof,
            },
            l2_header_rlp,
            l2_vault_proof: MembershipProof {
                account_proof: l2_account_proof,
                storage_proof: l2_storage_proof,
            },
        },
    })?;
    eth::verify_proof_without_delay(
        &state,
        &eth_conn,
        &eth::eth_height(196)?,
        &arb_mp,
        arb_path.to_string(),
        eth::Expected::Member(arb_val),
    )
    .await?;
    eth::verify_proof_without_delay(
        &state,
        &eth_conn,
        &eth::eth_height(196)?,
        &arb_mp,
        "commitments/ports/transfer/channels/channel-1/sequences/88".to_string(),
        eth::Expected::Absent,
    )
    .await?;

    // Conflicting finalized updates freeze `xx-ethereum-0`.
    let eq_a = build_eth_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc0,
        260,
        292,
        293,
        sample_exec_payload(21_000_160, 1_750_000_490, [0x61; 32]),
        None,
    );
    let eq_b = build_eth_update(
        ForkSpec::Electra,
        fork_ver,
        &gen_root,
        &sc0,
        260,
        292,
        293,
        sample_exec_payload(21_000_160, 1_750_000_490, [0x62; 32]),
        None,
    );
    run_msg(
        &mut state,
        IbcRelay::SubmitMisbehavior(MsgSubmitMisbehaviour {
            client_id: eth_id.clone(),
            misbehaviour: eth::to_any(
                eth::ETH_MISBEHAVIOUR_TYPE_URL,
                &EthMisbehaviour {
                    update_1: eq_a,
                    update_2: eq_b,
                },
            ),
            signer: "relayer".into(),
        }),
    )
    .await?;
    assert_eq!(
        state
            .get_client_status(&eth_id, tendermint::Time::from_unix_timestamp(now_secs, 0)?)
            .await,
        ClientStatus::Frozen
    );
    assert!(
        eth::verify_proof_without_delay(
            &state,
            &eth_conn,
            &eth::eth_height(164)?,
            &eth_mp,
            eth_path.to_string(),
            eth::Expected::Member(eth_val),
        )
        .await
        .is_err(),
        "frozen Ethereum client must reject proofs"
    );

    // -------------------------------------------------------------------------
    // 2. Polkadot (`xx-polkadot-1`) + Asset Hub Blake2-256 Radix-16 trie proofs
    let set1 = make_beefy_set(1, 7, 0x10);
    let set2 = make_beefy_set(2, 7, 0x20);
    let set3 = make_beefy_set(3, 7, 0x30);

    let dot_cs = PolkadotClientState {
        chain_id: "polkadot-mainnet".into(),
        para_id: 1000,
        latest_relay_block: 100,
        current_authority_set: set1.set.clone(),
        next_authority_set: None,
        frozen: false,
    };
    let dot_cons0 = PolkadotConsensusState {
        relay_block: 100,
        mmr_root: [0xAA; 32],
        parachain_heads_root: [0xBB; 32],
    };

    run_msg(
        &mut state,
        IbcRelay::CreateClient(MsgCreateClient {
            client_state: polkadot::to_any(polkadot::POLKADOT_CLIENT_STATE_TYPE_URL, &dot_cs),
            consensus_state: polkadot::to_any(
                polkadot::POLKADOT_CONSENSUS_STATE_TYPE_URL,
                &dot_cons0,
            ),
            signer: "relayer".into(),
        }),
    )
    .await?;

    let dot_id = client_id_at_index(&state, 1).await?;
    assert_eq!(dot_id.as_str(), "xx-polkadot-1");
    assert_eq!(
        state
            .get_client_status(&dot_id, tendermint::Time::from_unix_timestamp(now_secs, 0)?)
            .await,
        ClientStatus::Active
    );

    // Short partial key (< 31 bytes) for V0 inline leaf matching the bound ICS-24 path.
    let dot_path = "ibc/pkt/1";
    let dot_val = b"assethub-usdc-1".to_vec();
    let trie_node = encode_v0_leaf(dot_path.as_bytes(), &dot_val);
    let para_state_root = penumbra_ibc_client_polkadot::blake2_256(&trie_node);
    let para_header = SubstrateHeader {
        parent_hash: [0x11; 32],
        number: 7_500_000,
        state_root: para_state_root,
        extrinsics_root: [0x22; 32],
    };
    let head_data = para_header.scale_encode_empty_digest();
    let leaf_hub = parachain_head_leaf(1000, &head_data);
    let leaf_other = parachain_head_leaf(2000, b"other");
    let (heads_root, head_proofs) = build_binary_tree(&[leaf_hub, leaf_other]);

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
        parachain_heads_root: heads_root,
    };
    let (mmr_root1, mmr_proof1) = build_mmr_2(&leaf1, &dummy_leaf);
    let commit1 = BeefyCommitment {
        payload: vec![(MMR_ROOT_ID, mmr_root1.to_vec())],
        block_number: 101,
        validator_set_id: 1,
    };
    let beefy_u1 = BeefyUpdate {
        signed_commitment: SignedBeefyCommitment {
            commitment: commit1.clone(),
            signatures: sign_beefy(&set1, &[0, 1, 2, 3, 4], &commit1),
        },
        mmr_leaf: leaf1,
        mmr_proof: mmr_proof1,
    };
    run_msg(
        &mut state,
        IbcRelay::UpdateClient(MsgUpdateClient {
            client_id: dot_id.clone(),
            client_message: polkadot::to_any(polkadot::POLKADOT_HEADER_TYPE_URL, &beefy_u1),
            signer: "relayer".into(),
        }),
    )
    .await?;
    assert_eq!(
        state.get_polkadot_client_state(&dot_id).await?.latest_relay_block,
        101
    );

    let dot_conn = mock_connection(dot_id.clone(), polkadot::POLKADOT_COUNTERPARTY_COMMITMENT_PREFIX);
    let dot_mp = polkadot::merkle_from_polkadot_proof(&PolkadotMembershipProof {
        para_proof: ParachainHeadProof {
            para_id: 1000,
            head_data,
            leaf_index: 0,
            leaf_count: 2,
            merkle_proof: head_proofs[0].clone(),
        },
        trie_proof: vec![trie_node],
    })?;
    polkadot::verify_proof_without_delay(
        &state,
        &dot_conn,
        &Height::new(0, 101)?,
        &dot_mp,
        dot_path.to_string(),
        polkadot::Expected::Member(dot_val.clone()),
    )
    .await?;
    polkadot::verify_proof_without_delay(
        &state,
        &dot_conn,
        &Height::new(0, 101)?,
        &dot_mp,
        "ibc/pkt/9".to_string(),
        polkadot::Expected::Absent,
    )
    .await?;

    // Conflicting BEEFY updates using rotated `set2` at block 201 freeze `xx-polkadot-1`.
    let alt_leaf_a = MmrLeaf {
        version: 0,
        parent_number: 200,
        parent_hash: [0x03; 32],
        beefy_next_authority_set: set3.set.clone(),
        parachain_heads_root: [0xCC; 32],
    };
    let alt_leaf_b = MmrLeaf {
        parachain_heads_root: [0xDD; 32],
        ..alt_leaf_a.clone()
    };
    let (root_a, proof_a) = build_mmr_2(&alt_leaf_a, &dummy_leaf);
    let (root_b, proof_b) = build_mmr_2(&alt_leaf_b, &dummy_leaf);
    let commit_a = BeefyCommitment {
        payload: vec![(MMR_ROOT_ID, root_a.to_vec())],
        block_number: 201,
        validator_set_id: 2,
    };
    let commit_b = BeefyCommitment {
        payload: vec![(MMR_ROOT_ID, root_b.to_vec())],
        block_number: 201,
        validator_set_id: 2,
    };
    run_msg(
        &mut state,
        IbcRelay::SubmitMisbehavior(MsgSubmitMisbehaviour {
            client_id: dot_id.clone(),
            misbehaviour: polkadot::to_any(
                polkadot::POLKADOT_MISBEHAVIOUR_TYPE_URL,
                &PolkadotMisbehaviour {
                    update_1: BeefyUpdate {
                        signed_commitment: SignedBeefyCommitment {
                            commitment: commit_a.clone(),
                            signatures: sign_beefy(&set2, &[0, 1, 2, 3, 4], &commit_a),
                        },
                        mmr_leaf: alt_leaf_a,
                        mmr_proof: proof_a,
                    },
                    update_2: BeefyUpdate {
                        signed_commitment: SignedBeefyCommitment {
                            commitment: commit_b.clone(),
                            signatures: sign_beefy(&set2, &[1, 2, 3, 4, 5], &commit_b),
                        },
                        mmr_leaf: alt_leaf_b,
                        mmr_proof: proof_b,
                    },
                },
            ),
            signer: "relayer".into(),
        }),
    )
    .await?;
    assert_eq!(
        state
            .get_client_status(&dot_id, tendermint::Time::from_unix_timestamp(now_secs, 0)?)
            .await,
        ClientStatus::Frozen
    );
    assert!(
        polkadot::verify_proof_without_delay(
            &state,
            &dot_conn,
            &Height::new(0, 101)?,
            &dot_mp,
            dot_path.to_string(),
            polkadot::Expected::Member(dot_val),
        )
        .await
        .is_err(),
        "frozen Polkadot client must reject proofs"
    );

    Ok(())
}
