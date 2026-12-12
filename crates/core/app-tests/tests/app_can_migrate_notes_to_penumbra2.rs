//! End to end on penumbra-1: a real transaction spends a note (Groth16 spend proof, binding
//! signature) into an `Ics20Withdrawal` on the penumbra-2 migration channel, and the app queues
//! the penumbra-2 mint. Unbalanced and replayed migrations are rejected.

use {
    self::common::BuilderExt,
    anyhow::anyhow,
    cnidarium::{StateRead as _, TempStorage},
    common::TempStorageExt as _,
    ibc_types::core::{channel::ChannelId, client::Height as IbcHeight},
    penumbra_sdk_app::{
        genesis::{self, AppState},
        server::consensus::Consensus,
    },
    penumbra_sdk_keys::test_keys,
    penumbra_sdk_mock_client::MockClient,
    penumbra_sdk_mock_consensus::TestNode,
    penumbra_sdk_proto::DomainType,
    penumbra_sdk_sct::component::tree::SctRead as _,
    penumbra_sdk_shielded_pool::{
        component::PQ_MIGRATION_CHANNEL, Ics20Withdrawal, Ics20WithdrawalSource, SpendPlan,
    },
    penumbra_sdk_transaction::{TransactionParameters, TransactionPlan},
    rand_core::OsRng,
    std::ops::Deref,
    tap::Tap,
};

mod common;

fn pq_addr() -> String {
    format!("penumbra2_{}{}", "11".repeat(16), "22".repeat(32))
}

fn migration_plan(
    note: &penumbra_sdk_shielded_pool::Note,
    position: penumbra_sdk_tct::Position,
    amount: u128,
) -> TransactionPlan {
    let withdrawal = Ics20Withdrawal {
        amount: amount.into(),
        denom: "upenumbra".try_into().unwrap(),
        destination_chain_address: pq_addr(),
        return_address: test_keys::ADDRESS_0.deref().clone(),
        timeout_height: IbcHeight::new(0, 1).unwrap(),
        timeout_time: 60_000_000_000 * 1_000_000,
        source: Ics20WithdrawalSource::Channel(ChannelId(PQ_MIGRATION_CHANNEL.to_string())),
        use_compat_address: false,
        ics20_memo: String::new(),
        use_transparent_address: false,
    };
    TransactionPlan {
        actions: vec![
            SpendPlan::new(&mut OsRng, note.clone(), position).into(),
            withdrawal.into(),
        ],
        // a migration has no v1 outputs, and v1 forbids a memo without outputs
        memo: None,
        detection_data: None,
        transaction_parameters: TransactionParameters {
            chain_id: TestNode::<()>::CHAIN_ID.to_string(),
            ..Default::default()
        },
    }
    .with_populated_detection_data(OsRng, Default::default())
}

#[tokio::test]
async fn app_can_migrate_notes_to_penumbra2() -> anyhow::Result<()> {
    let guard = common::set_tracing_subscriber();
    let storage = TempStorage::new_with_penumbra_prefixes().await?;
    let mut test_node = {
        let app_state = AppState::Content(
            genesis::Content::default().with_chain_id(TestNode::<()>::CHAIN_ID.to_string()),
        );
        let consensus = Consensus::new(storage.as_ref().clone());
        TestNode::builder()
            .single_validator()
            .with_penumbra_auto_app_state(app_state)?
            .init_chain(consensus)
            .await?
    };
    let mut client = MockClient::new(test_keys::SPEND_KEY.clone())
        .with_sync_to_storage(&storage)
        .await?
        .tap(|c| tracing::info!(notes = %c.notes.len(), "synced"));

    // a upenumbra note of the test wallet
    let um = penumbra_sdk_asset::asset::Cache::with_known_assets()
        .get_unit("upenumbra")
        .unwrap()
        .id();
    let note = client
        .notes
        .values()
        .find(|n| n.asset_id() == um)
        .cloned()
        .ok_or_else(|| anyhow!("test wallet has no upenumbra note"))?;
    let position = client.position(note.commit()).ok_or_else(|| anyhow!("unknown position"))?;
    let amount = note.amount().value();
    let queue_key = |seq: u64| format!("pq_pool/ibc_v1_mints/recv/{PQ_MIGRATION_CHANNEL}/{seq}");

    // 1. unbalanced: withdraw one more than the note holds. The binding signature cannot be made
    //    valid, so either building or executing the transaction fails and nothing is queued.
    let bad = migration_plan(&note, position, amount + 1);
    if let Ok(tx) = client.witness_auth_build(&bad).await {
        test_node.block().with_data(vec![tx.encode_to_vec()]).execute().await?;
    }
    assert!(storage.latest_snapshot().get_raw(&queue_key(0)).await?.is_none(), "unbalanced migration queued a mint");

    // 2. honest, as zafu sends it: ONE transaction with two migration withdrawals that
    //    together burn the whole note
    let first = amount / 3;
    let mut plan = migration_plan(&note, position, first);
    let second = match &plan.actions[1] {
        penumbra_sdk_transaction::ActionPlan::Ics20Withdrawal(w) => {
            let mut w = w.clone();
            w.amount = (amount - first).into();
            w
        }
        _ => unreachable!(),
    };
    plan.actions.push(second.into());
    let tx = client.witness_auth_build(&plan).await?;
    let pre = storage.latest_snapshot();
    test_node.block().with_data(vec![tx.encode_to_vec()]).execute().await?;
    let post = storage.latest_snapshot();
    for nf in tx.spent_nullifiers() {
        assert!(pre.spend_info(nf).await?.is_none());
        assert!(post.spend_info(nf).await?.is_some(), "v1 note was not spent");
    }
    let a: serde_json::Value = serde_json::from_slice(&post.get_raw(&queue_key(0)).await?.expect("first mint queued"))?;
    let b: serde_json::Value = serde_json::from_slice(&post.get_raw(&queue_key(1)).await?.expect("second mint queued"))?;
    for v in [&a, &b] {
        assert_eq!(v["denom"], "upenumbra");
        assert_eq!(v["receiver"], pq_addr());
    }
    assert_eq!(
        a["amount"].as_str().unwrap().parse::<u128>()? + b["amount"].as_str().unwrap().parse::<u128>()?,
        amount
    );

    // 3. replay: the same note cannot be migrated again (its nullifier is spent)
    let tx2 = client.witness_auth_build(&migration_plan(&note, position, amount)).await?;
    test_node.block().with_data(vec![tx2.encode_to_vec()]).execute().await?;
    assert!(storage.latest_snapshot().get_raw(&queue_key(2)).await?.is_none(), "double migration queued");

    drop(storage);
    drop(guard);
    Ok(())
}
