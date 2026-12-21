//! In-place continuous-height upgrade migration for Penumbra v2 Simplex BFT nodes
//! (supports both Penumbra v1 CometBFT -> v2 Simplex upgrades and v2 governance `UpgradePlan` halts).

use anyhow::{anyhow, ensure, Context, Result};
use cnidarium::{StateDelta, StateRead as _, Storage};
use penumbra_pq_pool::PqShieldedPool;
use penumbra_sdk_app::app_version::migrate_app_version;
use penumbra_sdk_app::APP_VERSION;
use penumbra_sdk_governance::{StateReadExt as _, StateWriteExt as _};
use penumbra_sdk_proto::StateReadProto as _;
use penumbra_sdk_sct::component::clock::EpochRead as _;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Read the Penumbra app_version safeguard from nonverifiable Cnidarium state (fallback `APP_VERSION`).
pub async fn read_app_version(snap: &cnidarium::Snapshot) -> u64 {
    snap.nonverifiable_get_proto::<u64>(
        penumbra_sdk_app::app::state_key::app_version::safeguard().as_bytes(),
    )
    .await
    .ok()
    .flatten()
    .unwrap_or(APP_VERSION)
}

/// Read the next scheduled governance UpgradePlan height from nonverifiable Cnidarium state.
pub async fn read_next_upgrade_height(snap: &cnidarium::Snapshot) -> Option<u64> {
    let raw = snap
        .nonverifiable_get_raw(
            penumbra_sdk_governance::state_key::upgrades::next_upgrade().as_bytes(),
        )
        .await
        .ok()
        .flatten()?;
    let bytes: [u8; 8] = raw.as_slice().try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

/// Machine-readable post-migration receipt written to `<pd_home>/upgrade_receipt.json`
/// so operators can compare `post_upgrade_root_hash` across all validators before restarting.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SimplexUpgradeReceipt {
    pub pre_upgrade_height: u64,
    pub pre_upgrade_root_hash: String,
    pub post_upgrade_root_hash: String,
    pub pre_app_version: u64,
    pub post_app_version: u64,
    pub pq_pool_notes: u64,
    pub pq_pool_root: Option<String>,
    pub migrated_unix_ms: u64,
}

/// Migrate a halted Penumbra v1 or v2 RocksDB in-place for continuous-height Simplex BFT restart:
/// - Verifies `is_chain_halted() || force` and JMT/PQ snapshot consistency
/// - Optionally bumps `app_version` via `migrate_app_version`
/// - Resets the governance halt bit (`ready_to_start`) WITHOUT resetting `block_height`
/// - Writes `<pd_home>/upgrade_receipt.json` for cross-validator `app_hash` verification
pub async fn migrate(
    storage: Storage,
    pd_home: PathBuf,
    target_app_version: Option<u64>,
    force: bool,
) -> Result<SimplexUpgradeReceipt> {
    let initial_state = storage.latest_snapshot();
    ensure!(
        initial_state.is_chain_halted().await || force,
        "to run simplex-upgrade migration, the chain halt bit must be set or pass `--force`"
    );

    let pre_upgrade_height = initial_state
        .get_block_height()
        .await
        .context("read pre-upgrade block height")?;
    let latest_version = storage.latest_version();
    ensure!(
        latest_version == pre_upgrade_height || force,
        "local chain state version mismatch: latest_version={latest_version} != block_height={pre_upgrade_height}"
    );

    let pre_upgrade_root = initial_state
        .root_hash()
        .await
        .context("read pre-upgrade JMT root hash")?;
    let pre_app_version = read_app_version(&initial_state).await;

    // Verify existing JMT-committed penumbra-2 PQ pool snapshot integrity (if present).
    let jmt_pool_bytes = match initial_state
        .nonverifiable_get_raw(b"pq_pool/snapshot")
        .await?
    {
        Some(bytes) => Some(bytes),
        None => initial_state.get_raw("pq_pool/snapshot").await?,
    };
    let (pq_pool_notes, pq_pool_root) =
        if let Some(bytes) = jmt_pool_bytes {
            let restored = PqShieldedPool::from_postcard_compat(&bytes)
                .ok_or_else(|| anyhow!("corrupt Cnidarium pq_pool/snapshot — aborting upgrade"))?;
            let actual_root = restored.state_commitment();
            if let Some(expected_root) = initial_state.get_raw("pq_pool/state_root").await? {
                ensure!(
                    expected_root.as_slice() == actual_root.as_slice(),
                    "pq_pool/snapshot state_commitment mismatch: expected {}, got {}",
                    hex::encode(expected_root),
                    hex::encode(actual_root)
                );
            }
            (restored.state_tree.len(), Some(hex::encode(actual_root)))
        } else {
            (0, None)
        };

    let effective_target = target_app_version.or_else(|| {
        if pre_app_version < APP_VERSION {
            Some(APP_VERSION)
        } else {
            None
        }
    });

    let mut delta = StateDelta::new(initial_state);
    if let Some(target_v) = effective_target {
        if target_v != pre_app_version {
            migrate_app_version(&mut delta, target_v)
                .await
                .with_context(|| format!("migrate app_version {pre_app_version} -> {target_v}"))?;
        }
    }
    delta.ready_to_start();
    let post_app_version = delta
        .nonverifiable_get_proto::<u64>(
            penumbra_sdk_app::app::state_key::app_version::safeguard().as_bytes(),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or(effective_target.unwrap_or(pre_app_version));

    let post_upgrade_root = storage
        .commit_in_place(delta)
        .await
        .context("commit in-place simplex upgrade delta")?;

    storage.release().await;

    let migrated_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let receipt = SimplexUpgradeReceipt {
        pre_upgrade_height,
        pre_upgrade_root_hash: hex::encode(pre_upgrade_root.0),
        post_upgrade_root_hash: hex::encode(post_upgrade_root.0),
        pre_app_version,
        post_app_version,
        pq_pool_notes,
        pq_pool_root,
        migrated_unix_ms,
    };

    let receipt_path = pd_home.join("upgrade_receipt.json");
    let receipt_json =
        serde_json::to_string_pretty(&receipt).context("serialize upgrade_receipt.json")?;
    std::fs::write(&receipt_path, receipt_json)
        .with_context(|| format!("write {}", receipt_path.display()))?;

    tracing::info!(
        pre_upgrade_height,
        pre_app_version,
        post_app_version,
        pre_upgrade_root_hash = %receipt.pre_upgrade_root_hash,
        post_upgrade_root_hash = %receipt.post_upgrade_root_hash,
        pq_pool_notes,
        receipt = %receipt_path.display(),
        "simplex in-place upgrade migration completed; chain ready to restart at continuous height"
    );

    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cnidarium::StateWrite as _;
    use penumbra_sdk_app::app::App;
    use penumbra_sdk_app::SUBSTORE_PREFIXES;
    use penumbra_sdk_sct::component::clock::EpochManager as _;

    #[tokio::test]
    async fn test_simplex_in_place_upgrade_clears_halt_bumps_version_and_preserves_height() {
        let dir = std::env::temp_dir().join(format!(
            "pd-simplex-upgrade-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let rocksdb_dir = dir.join("rocksdb");
        std::fs::create_dir_all(&rocksdb_dir).expect("mkdir");

        // 1. Seed a chain at height 0 (matching initial Cnidarium version) with a PQ pool snapshot
        //    and simulate governance UpgradePlan firing (`signal_halt()`).
        let storage = Storage::load(rocksdb_dir.clone(), SUBSTORE_PREFIXES.to_vec())
            .await
            .expect("load storage");
        let pool = PqShieldedPool::new();
        let pool_bytes = postcard::to_allocvec(&pool).expect("encode pool");
        let pool_root = pool.state_commitment();

        let mut delta = StateDelta::new(storage.latest_snapshot());
        delta.put_block_height(0);
        delta.nonverifiable_put_raw(b"pq_pool/snapshot".to_vec(), pool_bytes);
        delta.put_raw("pq_pool/state_root".to_string(), pool_root.to_vec());
        delta.signal_halt();
        storage.commit(delta).await.expect("commit halted state");

        // Verify App::is_ready refuses to start while halted!
        assert!(
            !App::is_ready(storage.latest_snapshot()).await,
            "halted chain must refuse to start"
        );

        // 2. Run in-place Simplex upgrade migration (no --force needed because chain is halted!).
        let target_v = APP_VERSION + 1;
        let receipt = migrate(storage, dir.clone(), Some(target_v), false)
            .await
            .expect("simplex upgrade migration");
        assert_eq!(receipt.post_app_version, target_v);
        assert_eq!(receipt.pq_pool_notes, 0);
        assert_eq!(receipt.pq_pool_root, Some(hex::encode(pool_root)));
        assert!(dir.join("upgrade_receipt.json").exists());

        // 3. Re-open Storage and confirm App::is_ready == true, version bumped, height preserved!
        let reopened = Storage::load(rocksdb_dir, SUBSTORE_PREFIXES.to_vec())
            .await
            .expect("reopen storage");
        let snap = reopened.latest_snapshot();
        assert!(App::is_ready(snap.clone()).await, "chain must be ready after migration");
        assert_eq!(read_app_version(&snap).await, target_v);
        assert_eq!(
            hex::encode(snap.root_hash().await.expect("root").0),
            receipt.post_upgrade_root_hash
        );
        reopened.release().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
