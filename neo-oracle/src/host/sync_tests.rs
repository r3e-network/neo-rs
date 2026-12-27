//! Host callbacks with an in-memory N3 ledger and an ephemeral wallet.
use super::*;
use neo_execution::{NativeContract, Role, RoleManagement};
use neo_protocol::{ProtocolSettings, payloads::Header};
use neo_storage::{StorageItem, StorageKey};
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use neo_vm::{BinarySerializer, ExecutionEngineLimits, StackValue};
use neo_wallets::{KeyPair, Nep6Wallet};
use std::time::Duration;

fn fixture() -> (Arc<NeoSystem>, Arc<OracleService>, Arc<Nep6Wallet>, ECPoint) {
    let settings = ProtocolSettings {
        seed_list: vec![],
        ..ProtocolSettings::default()
    };
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let service = Arc::new(
        OracleService::new(
            OracleServiceSettings {
                network: settings.network,
                auto_start: true,
                ..Default::default()
            },
            system.clone(),
        )
        .unwrap(),
    );
    service.set_self_ref();
    let key = KeyPair::generate().unwrap();
    let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings)));
    wallet.create_account(key.private_key()).unwrap();
    (system, service, wallet, key.get_public_key_point().unwrap())
}

fn designate(system: &NeoSystem, key: &ECPoint) {
    let mut store = system.context().store_snapshot_cache();
    let row = StorageKey::create_with_bytes(
        RoleManagement::new().id(),
        Role::Oracle as u8,
        &1u32.to_be_bytes(),
    );
    let nodes = StackValue::Array(vec![StackValue::ByteString(key.as_bytes().to_vec())]);
    let bytes =
        BinarySerializer::serialize_stack_value(&nodes, &ExecutionEngineLimits::default()).unwrap();
    store.add(row, StorageItem::from_bytes(bytes));
    store.commit();
}

#[tokio::test(start_paused = true)]
async fn oracle_tip_waits_on_wallet_or_commit_and_recovers_without_another_block() {
    let (system, service, wallet, key) = fixture();
    designate(&system, &key);
    let mut future = Header::new();
    future.set_index(1);
    system.context().header_cache().reset_to_tip(Some(future));
    assert_eq!(system.current_block_index(), 0);
    assert_eq!(system.context().observed_header_height(), 1);
    service.on_wallet_changed(Some(wallet));
    assert!(
        !service.is_running(),
        "wallet replay cannot bypass the header gate"
    );
    service.blockchain_committed_handler(Some(&system), &system.genesis_block());
    assert!(
        !service.is_running(),
        "the body of block 1 is still missing"
    );
    system.context().header_cache().reset_to_tip(None);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(service.is_running());
    service.stop();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(service.status(), crate::OracleStatus::Stopped);
    system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn oracle_tip_recovers_after_the_last_fast_sync_commit_but_not_wallet_removal() {
    let (system, service, wallet, key) = fixture();
    service.on_wallet_changed(Some(wallet));
    assert!(!service.is_running());
    system.context().enable_fast_sync_mode();
    designate(&system, &key);
    service.blockchain_committed_handler(Some(&system), &system.genesis_block());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!service.is_running());
    system.context().disable_fast_sync_mode();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        service.is_running(),
        "catch-up ended without another commit"
    );
    service.on_wallet_changed(None);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(service.status(), crate::OracleStatus::Stopped);
    system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn oracle_tip_awaits_a_commit_or_rollback_before_resuming() {
    let (system, service, wallet, key) = fixture();
    designate(&system, &key);
    let block = system.genesis_block();
    let pending = neo_storage::persistence::PersistenceDataCache::new(false);
    // The node wires the committing observer before the post-commit and
    // wallet observers. An early callback has no active worker to suspend.
    service.blockchain_committing_handler(Some(&system), &block, &pending, &[]);
    service.on_wallet_changed(Some(wallet));
    assert!(service.is_running());

    service.blockchain_committing_handler(Some(&system), &block, &pending, &[]);
    assert!(!service.is_running());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !service.is_running(),
        "a pending revocation must stay suspended"
    );

    service
        .blockchain_rollback_handler(Some(&system), &block, &pending)
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        service.is_running(),
        "the previous designation survived rollback"
    );
    service.stop();
    system.shutdown().await.unwrap();
}
