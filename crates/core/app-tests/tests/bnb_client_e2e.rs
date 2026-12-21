//! brinance: end-to-end `xx-bnbchain` client on Penumbra's in-process test node.
//!
//! Real Penumbra transactions (mock consensus, `MockClient::witness_auth_build`) carrying
//! `IbcRelay` actions, applied through the full app (`Consensus` -> `App::deliver_tx`):
//! create a BNB client from the recorded Chapel trust root, catch up in two partial steps
//! across both recorded epoch boundaries, update to the getproof block and verify the
//! recorded WBNB storage proof against the state root read back from Penumbra storage.
//! Then measure real transaction sizes for 1 and 7 epoch segments (both executed).
//!
//! Test-only client state: `ibc_handler_address` = WBNB (`0xae13…a7cd`), because no yui IBC
//! handler exists on Chapel yet; the storage proof is WBNB's `balanceOf` mapping slot, not an
//! I4 commitment slot.

#[path = "../../component/ibc/tests/bnb_support/mod.rs"]
mod bnb_support;
mod common;

use {
    bnb_support::*,
    cnidarium::TempStorage,
    common::{BuilderExt as _, TempStorageExt as _},
    ibc_types::core::client::{
        msgs::{MsgCreateClient, MsgUpdateClient},
        ClientId,
    },
    penumbra_sdk_app::{
        genesis::{self, AppState},
        server::consensus::Consensus,
    },
    penumbra_sdk_ibc::{
        component::bnb::{self, BnbStateReadExt as _},
        component::ClientStateReadExt as _,
        IbcRelay,
    },
    penumbra_sdk_keys::test_keys,
    penumbra_sdk_mock_client::MockClient,
    penumbra_sdk_mock_consensus::TestNode,
    penumbra_sdk_proto::DomainType as _,
    penumbra_sdk_test_subscriber::set_tracing_subscriber,
    penumbra_sdk_transaction::{TransactionParameters, TransactionPlan},
    tap::{Tap as _, TapFallible as _},
};

/// Consensus-enforced per-transaction cap (`crates/core/app/src/app/mod.rs:59`).
const MAX_TRANSACTION_SIZE_BYTES: usize = penumbra_sdk_app::app::MAX_TRANSACTION_SIZE_BYTES;

fn tm_time(ms: u64) -> tendermint::Time {
    tendermint::Time::from_unix_timestamp((ms / 1000) as i64, ((ms % 1000) * 1_000_000) as u32)
        .unwrap()
}

async fn build_tx(client: &MockClient, relay: IbcRelay) -> anyhow::Result<Vec<u8>> {
    let plan = TransactionPlan {
        actions: vec![relay.into()],
        memo: None,
        detection_data: None,
        transaction_parameters: TransactionParameters {
            chain_id: TestNode::<()>::CHAIN_ID.to_string(),
            ..Default::default()
        },
    };
    Ok(client.witness_auth_build(&plan).await?.encode_to_vec())
}

fn update(id: &ClientId, h: &bnb::BnbHeader) -> IbcRelay {
    IbcRelay::UpdateClient(MsgUpdateClient {
        client_id: id.clone(),
        client_message: bnb::to_any(bnb::BNB_HEADER_TYPE_URL, h),
        signer: "relayer".to_string(),
    })
}

#[tokio::test]
async fn bnb_client_e2e_chapel() -> anyhow::Result<()> {
    let guard = set_tracing_subscriber();
    let c = Chapel::load();
    let storage = TempStorage::new_with_penumbra_prefixes().await?;

    // Penumbra block time just after the last recorded Chapel header (header-from-the-future
    // bound is 15 s; the trusting period of the trust root is 2 days).
    let start = tm_time(c.now_ms());
    let mut node = {
        let app_state = AppState::Content(
            genesis::Content::default().with_chain_id(TestNode::<()>::CHAIN_ID.to_string()),
        );
        TestNode::builder()
            .single_validator()
            .with_initial_timestamp(start)
            .with_penumbra_auto_app_state(app_state)?
            .init_chain(Consensus::new(storage.clone()))
            .await
            .tap_ok(|e| tracing::info!(hash = %e.last_app_hash_hex(), "finished init chain"))?
    };
    let client = MockClient::new(test_keys::SPEND_KEY.clone())
        .with_sync_to_inner_storage(storage.clone())
        .await?;
    node.block().execute().await?;

    // create
    let create = IbcRelay::CreateClient(MsgCreateClient {
        client_state: bnb::to_any(bnb::BNB_CLIENT_STATE_TYPE_URL, &c.client_state(c.wbnb())),
        consensus_state: bnb::to_any(
            bnb::BNB_CONSENSUS_STATE_TYPE_URL,
            &c.bootstrap_consensus_state(),
        ),
        signer: "relayer".to_string(),
    });
    let tx = build_tx(&client, create).await?;
    node.block().with_data(vec![tx]).execute().await?;
    let id = ClientId::new(bnb::LightClientKind::Bnb.client_type(), 0)?;
    let snap = storage.latest_snapshot();
    assert_eq!(snap.get_client_type(&id).await?.as_str(), "xx-bnbchain");
    assert_eq!(snap.get_bnb_client_state(&id).await?.latest_height, TRUSTED);

    // two-step partial catch-up across E1 and E2, then to the getproof block
    for (msg, want) in [
        (c.step1(), E1),
        (c.step2(), TARGET),
        (c.step3(), PROOF_BLOCK),
    ] {
        let tx = build_tx(&client, update(&id, &msg)).await?;
        node.block().with_data(vec![tx]).execute().await?;
        let snap = storage.latest_snapshot();
        assert_eq!(
            snap.get_bnb_client_state(&id).await?.latest_height,
            want,
            "update to {want} applied"
        );
    }

    // storage proof against the verified state root read back from Penumbra storage
    let snap = storage.latest_snapshot();
    let cons = snap
        .get_bnb_consensus_state(&id, &bnb::bnb_height(PROOF_BLOCK)?)
        .await?;
    assert_eq!(cons.state_root, c.getproof_state_root());
    let root: [u8; 32] = cons.state_root.clone().try_into().unwrap();
    let (slot, value, proof) = c.storage_entry(0);
    let word = penumbra_ibc_client_bnb::membership::verify_slot(&root, &c.wbnb(), &slot, &proof).unwrap();
    assert_eq!(&word[32 - value.len()..], value.as_slice());
    let (slot, _, proof) = c.storage_entry(1);
    assert_eq!(
        penumbra_ibc_client_bnb::membership::verify_slot(&root, &c.wbnb(), &slot, &proof).unwrap(),
        [0u8; 32]
    );

    // transaction sizes (real Chapel headers, real Penumbra transactions), both executed
    let tx1 = build_tx(&client, update(&id, &c.step1_epoch_after_proof_block())).await?;
    let tx7 = build_tx(&client, update(&id, &c.step7())).await?;
    let h1 = c.step1_epoch_after_proof_block();
    let h7 = c.step7();
    println!(
        "BNB MsgUpdateClient Penumbra tx size (Chapel): 1 epoch segment: {} bytes ({} headers, Header {} B); \
         7 epoch segments: {} bytes ({} headers, Header {} B); MAX_TRANSACTION_SIZE_BYTES = {}",
        tx1.len(),
        h1.segments.iter().map(|s| s.headers.len()).sum::<usize>(),
        prost::Message::encoded_len(&h1),
        tx7.len(),
        h7.segments.iter().map(|s| s.headers.len()).sum::<usize>(),
        prost::Message::encoded_len(&h7),
        MAX_TRANSACTION_SIZE_BYTES,
    );
    assert!(tx1.len() < MAX_TRANSACTION_SIZE_BYTES);
    assert!(tx7.len() < MAX_TRANSACTION_SIZE_BYTES);
    node.block().with_data(vec![tx1]).execute().await?;
    assert_eq!(
        storage
            .latest_snapshot()
            .get_bnb_client_state(&id)
            .await?
            .latest_height,
        EPOCHS7[0]
    );
    node.block().with_data(vec![tx7]).execute().await?;
    let snap = storage.latest_snapshot();
    assert_eq!(
        snap.get_bnb_client_state(&id).await?.latest_height,
        EPOCHS7[6]
    );
    let cons7 = snap
        .get_bnb_consensus_state(&id, &bnb::bnb_height(EPOCHS7[6])?)
        .await?;
    assert_eq!(cons7.state_root, hb(&c.by_num[&EPOCHS7[6]]["stateRoot"]));

    Ok(())
        .tap(|_| drop(node))
        .tap(|_| drop(storage))
        .tap(|_| drop(guard))
}
