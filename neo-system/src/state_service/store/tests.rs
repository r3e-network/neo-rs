use super::*;
use crate::state_service::commit_handlers::read_validated_state_root_record;
use crate::state_service::test_support::serialize_role_public_keys;
use neo_execution::Contract;
use neo_execution::{NativeContract, Role, role_management::RoleManagement};
use neo_protocol::witness::Witness;
use neo_storage::error::{StorageError, StorageResult};
use neo_storage::persistence::providers::memory_store::MemoryStore;
use neo_storage::persistence::{ReadOnlyStore, ReadOnlyStoreGeneric, StoreSnapshot, WriteStore};
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use std::any::Any;

const HEIGHT: u32 = 5;

struct Fixture {
    store: Arc<dyn Store>,
    cache: Arc<StoreCache>,
    settings: Arc<ProtocolSettings>,
    validator: KeyPair,
}

fn fixture() -> Fixture {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store.clone()));
    let validator = KeyPair::generate().expect("state validator keypair");
    let public_key = validator
        .get_public_key_point()
        .expect("state validator public key");
    let mut settings = ProtocolSettings::mainnet();
    settings.network = 0x4242_4242;
    settings.standby_committee = vec![public_key.clone()];
    settings.validators_count = 1;

    let mut designation = vec![Role::StateValidator as u8];
    designation.extend_from_slice(&HEIGHT.to_be_bytes());
    let mut current_block_payload = vec![0u8; 36];
    current_block_payload[32..36].copy_from_slice(&(HEIGHT - 1).to_le_bytes());
    let mut writer = StoreCache::new(store.clone());
    writer
        .data_cache()
        .try_add(
            StorageKey::new(
                neo_execution::LedgerContract::new().id(),
                vec![neo_execution::ledger_contract::PREFIX_CURRENT_BLOCK],
            ),
            StorageItem::from_bytes(current_block_payload),
        )
        .expect("stage current block height");
    writer
        .data_cache()
        .try_add(
            StorageKey::new(RoleManagement::new().id(), designation),
            StorageItem::from_bytes(serialize_role_public_keys(&[public_key])),
        )
        .expect("stage state validator designation");
    writer.try_commit().expect("commit state validators");

    Fixture {
        store,
        cache,
        settings: Arc::new(settings),
        validator,
    }
}

fn signed_root(fixture: &Fixture, index: u32, hash: UInt256) -> StateRoot {
    let mut root = StateRoot::new_current(index, hash);
    let root_hash = root.hash();
    let mut sign_data = Vec::with_capacity(36);
    sign_data.extend_from_slice(&fixture.settings.network.to_le_bytes());
    sign_data.extend_from_slice(&root_hash.to_array());
    let signature = fixture.validator.sign(&sign_data).expect("sign root");
    let mut invocation = vec![OpCode::PUSHDATA1.byte(), signature.len() as u8];
    invocation.extend_from_slice(&signature);
    root.witness = Some(Witness::new_with_scripts(
        invocation,
        Contract::create_multi_sig_redeem_script(
            1,
            &[fixture
                .validator
                .get_public_key_point()
                .expect("state validator public key")],
        ),
    ));
    root
}

fn persist_root(store: &Arc<dyn Store>, root: &StateRoot) {
    let mut writer = StoreCache::new(store.clone());
    let key = state_root_record_key(root.index);
    let result = if writer.get(&key).is_some() {
        writer.data_cache().try_update(
            key,
            StorageItem::from_bytes(serialize_state_root_record(root)),
        )
    } else {
        writer.data_cache().try_add(
            key,
            StorageItem::from_bytes(serialize_state_root_record(root)),
        )
    };
    result.expect("stage state root");
    writer.try_commit().expect("commit state root");
}

fn reopen(fixture: &Fixture) -> StateRootStore {
    StateRootStore::new(
        fixture.store.clone(),
        Arc::new(StoreCache::new(fixture.store.clone())),
        fixture.settings.clone(),
    )
    .expect("reopen state root store")
}

#[test]
fn local_root_requires_committed_record_and_recovers_cursor() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let root = StateRoot::new_current(HEIGHT, UInt256::from([1u8; 32]));

    assert!(!state_store.on_new_state_root(root.clone()));
    persist_root(&fixture.store, &root);
    assert!(state_store.on_new_state_root(root));
    assert_eq!(state_store.local_root_index(), u64::from(HEIGHT));
    assert_eq!(state_store.validated_root_index(), 0);

    let recovered = reopen(&fixture);
    assert_eq!(recovered.local_root_index(), u64::from(HEIGHT));
    assert_eq!(recovered.validated_root_index(), 0);
}

#[test]
fn precommitted_local_cursor_is_consumed_without_losing_recovery() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let root = StateRoot::new_current(HEIGHT, UInt256::from([7u8; 32]));
    let mut writer = StoreCache::new(fixture.store.clone());
    writer
        .data_cache()
        .try_add(
            state_root_record_key(HEIGHT),
            StorageItem::from_bytes(serialize_state_root_record(&root)),
        )
        .unwrap();
    assert!(state_store.stage_local_root(&root, writer.data_cache()));
    writer.try_commit().unwrap();

    assert_eq!(state_store.local_root_index(), 0);
    assert!(state_store.on_local_root_committed(&root));
    assert_eq!(state_store.local_root_index(), u64::from(HEIGHT));
    assert_eq!(
        read_progress(&fixture.cache, PREFIX_LOCAL_ROOT_INDEX).unwrap(),
        Some(HEIGHT)
    );
    assert_eq!(reopen(&fixture).local_root_index(), u64::from(HEIGHT));
}

#[test]
fn offline_replacement_refreshes_both_cursors_or_neither_and_drops_old_votes() {
    let fixture = fixture();
    let live = reopen(&fixture);
    let hash = UInt256::from([7; 32]);
    let signed = signed_root(&fixture, HEIGHT, hash);
    let future = signed_root(&fixture, HEIGHT + 1, UInt256::from([8; 32]));
    assert!(live.on_new_state_root(future));
    assert!(!live.write_lock.lock().future_roots.is_empty());
    persist_root(&fixture.store, &StateRoot::new_current(HEIGHT, hash));
    let mut writer = StoreCache::new(fixture.store.clone());
    stage_progress(&writer, PREFIX_LOCAL_ROOT_INDEX, HEIGHT).unwrap();
    crate::state_service::commit_handlers::stage_validated_state_root_record(&writer, &signed)
        .unwrap();
    writer.try_commit().unwrap();
    assert_eq!(live.root_indices(), (None, None));
    live.begin_physical_batch();
    assert!(live.reload_after_import().is_err());
    live.finish_physical_batch(true);
    assert_eq!(live.root_indices(), (None, None));
    live.reload_after_import().unwrap();
    assert_eq!(live.root_indices(), (Some(HEIGHT), Some(HEIGHT)));
    assert!(live.write_lock.lock().future_roots.is_empty());

    // A partial or corrupt replacement must leave the old pair intact.
    persist_root(
        &fixture.store,
        &StateRoot::new_current(0, UInt256::from([2; 32])),
    );
    let mut writer = StoreCache::new(fixture.store.clone());
    stage_progress(&writer, PREFIX_LOCAL_ROOT_INDEX, 0).unwrap();
    stage_progress(&writer, PREFIX_VALIDATED_ROOT_INDEX, HEIGHT + 5).unwrap();
    writer.try_commit().unwrap();
    assert!(live.reload_after_import().is_err());
    assert_eq!(live.root_indices(), (Some(HEIGHT), Some(HEIGHT)));

    // A rejected bootstrap can roll back all the way to unsigned genesis.
    let mut writer = StoreCache::new(fixture.store.clone());
    writer
        .try_delete(progress_key(PREFIX_VALIDATED_ROOT_INDEX))
        .unwrap();
    writer
        .try_delete(validated_state_root_record_key(HEIGHT))
        .unwrap();
    writer.try_commit().unwrap();
    live.reload_after_import().unwrap();
    assert_eq!(live.root_indices(), (Some(0), None));
    assert_eq!(live.root_indices(), reopen(&fixture).root_indices());
}

#[test]
fn rollback_discards_staged_local_root_marker() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let root = StateRoot::new_current(HEIGHT, UInt256::from([8u8; 32]));
    let snapshot = PersistenceDataCache::new(false);
    assert!(state_store.stage_local_root(&root, &snapshot));
    assert!(state_store.write_lock.lock().contains_key(&HEIGHT));

    state_store.discard_staged_local_root(HEIGHT);
    assert!(state_store.write_lock.lock().is_empty());
    assert!(!state_store.on_local_root_committed(&root));
    assert_eq!(state_store.local_root_index(), 0);
}

#[test]
fn validated_root_before_local_is_buffered_until_local_commit_matching_csharp() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let root_hash = UInt256::from([2u8; 32]);
    let signed = signed_root(&fixture, HEIGHT, root_hash);

    // Matching C# `StateStore._cache`: a future signed root is buffered in memory,
    // NEVER written into `PREFIX_STATE_ROOT` or `PREFIX_VALIDATED_STATE_ROOT` before
    // the corresponding local block commits.
    assert!(state_store.on_new_state_root(signed.clone()));
    // Duplicate entry for the same future height is rejected (C# `_cache.TryAdd`).
    assert!(!state_store.on_new_state_root(signed));
    assert_eq!(state_store.local_root_index(), 0);
    assert_eq!(state_store.validated_root_index(), 0);
    assert!(
        read_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_none()
    );
    assert!(
        read_validated_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_none()
    );

    // Once the local block commits, the buffered signed root is automatically verified
    // and promoted without modifying the unsigned local `PREFIX_STATE_ROOT` record.
    let local = StateRoot::new_current(HEIGHT, root_hash);
    persist_root(&fixture.store, &local);
    assert!(state_store.on_new_state_root(local));
    assert_eq!(state_store.local_root_index(), u64::from(HEIGHT));
    assert_eq!(state_store.validated_root_index(), u64::from(HEIGHT));
    let persisted_local = read_state_root_record(&fixture.cache, HEIGHT)
        .unwrap()
        .expect("local record persisted");
    assert!(persisted_local.witness.is_none());
    let validated = read_validated_state_root_record(&fixture.cache, HEIGHT)
        .unwrap()
        .expect("buffered signed root promoted on local commit");
    assert!(validated.witness.is_some());
    assert_eq!(validated.root_hash, root_hash);

    let recovered = reopen(&fixture);
    assert_eq!(recovered.local_root_index(), u64::from(HEIGHT));
    assert_eq!(recovered.validated_root_index(), u64::from(HEIGHT));
}

#[test]
fn mismatched_future_validated_root_does_not_abort_local_block_commit() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let rogue_hash = UInt256::from([0xEE; 32]);
    let genuine_hash = UInt256::from([0x11; 32]);

    // A rogue StateValidator broadcasts a validly signed root with a wrong hash ahead
    // of block persistence. It must be buffered only in memory and never poison DB.
    assert!(state_store.on_new_state_root(signed_root(&fixture, HEIGHT, rogue_hash)));
    assert!(
        read_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_none()
    );

    // Genuine local block commits without any conflict; the mismatched buffered root
    // is silently dropped and `validated_root_index` does not advance.
    let local = StateRoot::new_current(HEIGHT, genuine_hash);
    persist_root(&fixture.store, &local);
    assert!(state_store.on_new_state_root(local));
    assert_eq!(state_store.local_root_index(), u64::from(HEIGHT));
    assert_eq!(state_store.validated_root_index(), 0);
    assert!(
        read_validated_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_none()
    );

    // An honest signed root arriving afterward is accepted cleanly.
    assert!(state_store.on_new_state_root(signed_root(&fixture, HEIGHT, genuine_hash)));
    assert_eq!(state_store.validated_root_index(), u64::from(HEIGHT));
}

#[test]
fn validating_unsigned_local_record_preserves_it_and_recovers_both_cursors() {
    let fixture = fixture();
    let local = StateRoot::new_current(HEIGHT, UInt256::from([3u8; 32]));
    persist_root(&fixture.store, &local);
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    assert!(
        read_validated_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_none(),
        "no signed root was accepted yet"
    );
    assert!(state_store.on_new_state_root(local.clone()));
    let signed = signed_root(&fixture, HEIGHT, local.root_hash);
    assert!(state_store.on_new_state_root(signed));

    let persisted = read_state_root_record(&fixture.cache, HEIGHT)
        .unwrap()
        .unwrap();
    assert!(persisted.witness.is_none());
    assert_eq!(persisted.root_hash, local.root_hash);

    let validated = read_validated_state_root_record(&fixture.cache, HEIGHT)
        .unwrap()
        .expect("the signed root is served beside the local record");
    assert!(validated.witness.is_some());
    assert_eq!(validated.root_hash, local.root_hash);
    assert_eq!(validated.index, HEIGHT);

    let recovered = reopen(&fixture);
    assert_eq!(recovered.local_root_index(), u64::from(HEIGHT));
    assert_eq!(recovered.validated_root_index(), u64::from(HEIGHT));
    assert!(
        read_validated_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_some_and(|root| root.witness.is_some()),
        "the signed root survives a restart"
    );
}

#[test]
fn reference_mismatch_and_invalid_witness_are_fail_closed() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let hash = UInt256::from([4u8; 32]);
    state_store.set_reference_root_fetcher(Arc::new(|_| Some(UInt256::from([9u8; 32]))));
    assert!(!state_store.on_new_state_root(signed_root(&fixture, HEIGHT, hash)));
    assert_eq!(state_store.validated_root_index(), 0);

    state_store.set_reference_root_fetcher(Arc::new(move |_| Some(hash)));
    let mut invalid = signed_root(&fixture, HEIGHT, hash);
    let witness = invalid.witness.as_mut().unwrap();
    let mut invocation_script = witness.invocation_script().to_vec();
    if let Some(byte) = invocation_script.last_mut() {
        *byte ^= 1;
    }
    witness.set_invocation_script(invocation_script);
    assert!(!state_store.on_new_state_root(invalid));
    assert_eq!(state_store.validated_root_index(), 0);
    assert!(
        read_validated_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_none(),
        "a rejected signed root leaves nothing to serve"
    );
    assert!(
        read_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_none()
    );
}

#[test]
fn malformed_or_orphaned_progress_fails_startup_closed() {
    let malformed_fixture = fixture();
    let mut writer = StoreCache::new(malformed_fixture.store.clone());
    writer
        .data_cache()
        .try_add(
            progress_key(PREFIX_VALIDATED_ROOT_INDEX),
            StorageItem::from_bytes(vec![0; 7]),
        )
        .unwrap();
    writer.try_commit().unwrap();
    assert!(
        StateRootStore::new(
            malformed_fixture.store.clone(),
            malformed_fixture.cache.clone(),
            malformed_fixture.settings.clone(),
        )
        .is_err()
    );

    let fixture = fixture();
    persist_root(
        &fixture.store,
        &StateRoot::new_current(HEIGHT, UInt256::from([5u8; 32])),
    );
    let mut writer = StoreCache::new(fixture.store.clone());
    writer
        .data_cache()
        .try_add(
            progress_key(PREFIX_VALIDATED_ROOT_INDEX),
            StorageItem::from_bytes(u64::from(HEIGHT + 1).to_be_bytes().to_vec()),
        )
        .unwrap();
    writer.try_commit().unwrap();
    assert!(
        StateRootStore::new(
            fixture.store.clone(),
            fixture.cache.clone(),
            fixture.settings.clone(),
        )
        .is_err()
    );
}

struct FailingStore {
    inner: MemoryStore,
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for FailingStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.inner.try_get(key)
    }

    fn find(
        &self,
        prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.inner.find(prefix, direction)
    }
}

impl ReadOnlyStore for FailingStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for FailingStore {
    fn delete(&mut self, _key: Vec<u8>) -> StorageResult<()> {
        Err(injected_write_failure())
    }

    fn put(&mut self, _key: Vec<u8>, _value: Vec<u8>) -> StorageResult<()> {
        Err(injected_write_failure())
    }
}

impl Store for FailingStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        Arc::new(FailingSnapshot {
            inner: self.inner.snapshot(),
        })
    }

    fn on_new_snapshot(&self, _handler: neo_storage::persistence::store::OnNewSnapshotDelegate) {}

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct FailingSnapshot {
    inner: Arc<dyn StoreSnapshot>,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for FailingSnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.inner.try_get(key)
    }

    fn find(
        &self,
        prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        self.inner.find(prefix, direction)
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for FailingSnapshot {
    fn delete(&mut self, _key: Vec<u8>) -> StorageResult<()> {
        Err(injected_write_failure())
    }

    fn put(&mut self, _key: Vec<u8>, _value: Vec<u8>) -> StorageResult<()> {
        Err(injected_write_failure())
    }
}

impl StoreSnapshot for FailingSnapshot {
    fn store(&self) -> Arc<dyn Store> {
        self.inner.store()
    }

    fn try_commit(&mut self) -> StorageResult<()> {
        Err(injected_write_failure())
    }
}

fn injected_write_failure() -> StorageError {
    StorageError::InvalidOperation {
        message: "injected state-root write failure".to_string(),
    }
}

#[test]
fn commit_failure_does_not_advance_validated_progress_or_persist_root() {
    let mut fixture = fixture();
    let inner = MemoryStore::new();
    let mut designation = vec![Role::StateValidator as u8];
    designation.extend_from_slice(&HEIGHT.to_be_bytes());
    let public_key = fixture
        .validator
        .get_public_key_point()
        .expect("state validator public key");
    let mut current_block_payload = vec![0u8; 36];
    current_block_payload[32..36].copy_from_slice(&(HEIGHT - 1).to_le_bytes());
    let mut writer = StoreCache::new(Arc::new(inner.clone()));
    writer
        .data_cache()
        .try_add(
            StorageKey::new(
                neo_execution::LedgerContract::new().id(),
                vec![neo_execution::ledger_contract::PREFIX_CURRENT_BLOCK],
            ),
            StorageItem::from_bytes(current_block_payload),
        )
        .unwrap();
    writer
        .data_cache()
        .try_add(
            StorageKey::new(RoleManagement::new().id(), designation),
            StorageItem::from_bytes(serialize_role_public_keys(&[public_key])),
        )
        .unwrap();
    let root_hash = UInt256::from([6u8; 32]);
    let local = StateRoot::new_current(HEIGHT, root_hash);
    writer
        .data_cache()
        .try_add(
            state_root_record_key(HEIGHT),
            StorageItem::from_bytes(serialize_state_root_record(&local)),
        )
        .unwrap();
    writer
        .data_cache()
        .try_add(
            progress_key(PREFIX_LOCAL_ROOT_INDEX),
            StorageItem::from_bytes(u64::from(HEIGHT).to_be_bytes().to_vec()),
        )
        .unwrap();
    writer.try_commit().unwrap();

    fixture.store = Arc::new(FailingStore { inner });
    fixture.cache = Arc::new(StoreCache::new(fixture.store.clone()));
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    assert!(!state_store.on_new_state_root(signed_root(&fixture, HEIGHT, root_hash)));
    assert_eq!(state_store.validated_root_index(), 0);
    assert_eq!(state_store.validated_root_index_opt(), None);
    assert!(
        fixture
            .cache
            .get(&validated_state_root_record_key(HEIGHT))
            .is_none()
    );
    assert!(
        fixture
            .cache
            .get(&progress_key(PREFIX_VALIDATED_ROOT_INDEX))
            .is_none()
    );
}

#[test]
fn root_index_opt_distinguishes_absent_from_block_zero() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    assert_eq!(state_store.local_root_index_opt(), None);
    assert_eq!(state_store.validated_root_index_opt(), None);

    let root0 = StateRoot::new_current(0, UInt256::from([1u8; 32]));
    let mut block_cache = StoreCache::new_from_store(fixture.store.clone(), false);
    assert!(state_store.stage_local_root(&root0, block_cache.data_cache()));
    block_cache
        .data_cache()
        .try_add(
            state_root_record_key(0),
            StorageItem::from_bytes(serialize_state_root_record(&root0)),
        )
        .unwrap();
    assert!(read_progress(&block_cache, PREFIX_LOCAL_ROOT_INDEX).unwrap() == Some(0));
    block_cache.try_commit().unwrap();
    assert!(state_store.on_local_root_committed(&root0));
    assert_eq!(state_store.local_root_index_opt(), Some(0));
    assert_eq!(state_store.validated_root_index_opt(), None);

    let reopened = reopen(&fixture);
    assert_eq!(reopened.local_root_index_opt(), Some(0));
    assert_eq!(reopened.validated_root_index_opt(), None);
}

#[test]
fn physical_batch_defers_local_root_advance_and_promotes_future_roots_with_event() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let promoted = Arc::new(Mutex::new(Vec::<u32>::new()));
    let promoted_sink = Arc::clone(&promoted);
    state_store.set_validated_root_sink(Arc::new(move |event| {
        promoted_sink.lock().push(event.index);
    }));

    let root_hash = UInt256::from([0x5Au8; 32]);
    let signed = signed_root(&fixture, HEIGHT, root_hash);
    // Future root ahead of local height is accepted (buffered) but NOT persisted yet.
    assert_eq!(
        state_store.on_new_state_root_status(signed),
        (true, false),
        "buffered future root must not report persisted=true"
    );
    assert!(promoted.lock().is_empty());

    // Simulate a coalesced physical batch: stage & logically commit BEFORE DB flush.
    state_store.begin_physical_batch();
    let local = StateRoot::new_current(HEIGHT, root_hash);
    let mut batch_cache = StoreCache::new_from_store(fixture.store.clone(), false);
    batch_cache
        .data_cache()
        .try_add(
            state_root_record_key(HEIGHT),
            StorageItem::from_bytes(serialize_state_root_record(&local)),
        )
        .unwrap();
    assert!(state_store.stage_local_root(&local, batch_cache.data_cache()));
    assert!(state_store.on_local_root_committed(&local));

    // Mid-batch (before physical DB commit): local_root_index must NOT advance early
    // and buffered future roots must NOT be drained/dropped.
    assert_eq!(state_store.local_root_index_opt(), None);
    assert_eq!(state_store.validated_root_index_opt(), None);

    // Physical commit completes, then finish_physical_batch(true) advances & promotes.
    batch_cache.try_commit().unwrap();
    state_store.finish_physical_batch(true);

    assert_eq!(state_store.local_root_index_opt(), Some(HEIGHT));
    assert_eq!(state_store.validated_root_index_opt(), Some(HEIGHT));
    assert_eq!(*promoted.lock(), vec![HEIGHT]);
    assert!(
        read_validated_state_root_record(&fixture.cache, HEIGHT)
            .unwrap()
            .is_some()
    );
}

#[test]
fn verified_future_root_replaces_unverified_squatter_in_cache() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let future_height = HEIGHT + 5; // beyond current_ledger_index + 1 -> unverified on initial arrival
    let fake_hash = UInt256::from([0xAA; 32]);
    let mut squatter = signed_root(&fixture, future_height, fake_hash);
    squatter
        .witness
        .as_mut()
        .unwrap()
        .set_invocation_script(vec![0x00, 0x01]);
    assert_eq!(
        state_store.on_new_state_root_status(squatter),
        (true, false)
    );

    // Advance ledger tip to future_height - 1 (without committing local state root yet)
    // so the genuine signed root is now within `current_ledger_index + 1` and verified.
    let mut writer = StoreCache::new(fixture.store.clone());
    writer
        .data_cache()
        .try_update(
            StorageKey::new(
                neo_execution::LedgerContract::new().id(),
                vec![neo_execution::ledger_contract::PREFIX_CURRENT_BLOCK],
            ),
            StorageItem::from_bytes({
                let mut buf = vec![0u8; 36];
                buf[32..36].copy_from_slice(&(future_height - 1).to_le_bytes());
                buf
            }),
        )
        .unwrap();
    writer.try_commit().unwrap();

    let genuine_hash = UInt256::from([0xBB; 32]);
    let genuine = signed_root(&fixture, future_height, genuine_hash);
    assert_eq!(
        state_store.on_new_state_root_status(genuine),
        (true, false),
        "verified root must replace unverified squatter at the same height"
    );

    let local = StateRoot::new_current(future_height, genuine_hash);
    persist_root(&fixture.store, &local);
    assert!(state_store.on_new_state_root(local));
    assert_eq!(state_store.validated_root_index_opt(), Some(future_height));
    let validated = read_validated_state_root_record(&fixture.cache, future_height)
        .unwrap()
        .expect("genuine verified root promoted");
    assert_eq!(validated.root_hash, genuine_hash);
}

#[test]
fn test_future_root_no_squat() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let future_height = HEIGHT + 5;
    let fake_root = signed_root(&fixture, future_height, UInt256::from([0xAA; 32]));
    let real_hash = UInt256::from([0xCC; 32]);
    let real_root = signed_root(&fixture, future_height, real_hash);

    assert_eq!(
        state_store.on_new_state_root_status(fake_root),
        (true, false)
    );
    assert_eq!(
        state_store.on_new_state_root_status(real_root),
        (true, false),
        "second unverified root at same height must not be blocked by first squatter"
    );

    let mut writer = StoreCache::new(fixture.store.clone());
    writer
        .data_cache()
        .try_update(
            StorageKey::new(
                neo_execution::LedgerContract::new().id(),
                vec![neo_execution::ledger_contract::PREFIX_CURRENT_BLOCK],
            ),
            StorageItem::from_bytes({
                let mut buf = vec![0u8; 36];
                buf[32..36].copy_from_slice(&future_height.to_le_bytes());
                buf
            }),
        )
        .unwrap();
    writer.try_commit().unwrap();

    let local = StateRoot::new_current(future_height, real_hash);
    persist_root(&fixture.store, &local);
    assert!(state_store.on_new_state_root(local));
    let validated = read_validated_state_root_record(&fixture.cache, future_height)
        .unwrap()
        .expect("real future root promoted");
    assert_eq!(validated.root_hash, real_hash);
}

#[test]
fn recover_progress_validated_checks_0xf4_and_rejects_unsigned_0xf0() {
    use crate::state_service::commit_handlers::{
        PREFIX_VALIDATED_STATE_ROOT, serialize_state_root_record,
    };

    // Case A: 0xf4 exists without 0xf0 -> succeeds.
    let store_a: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut writer_a = StoreCache::new(store_a.clone());
    let mut signed = StateRoot::new_current(5, UInt256::from([0x11; 32]));
    signed.witness = Some(Witness::new_with_scripts(vec![1], vec![2]));
    let mut vkey = vec![PREFIX_VALIDATED_STATE_ROOT];
    vkey.extend_from_slice(&5u32.to_be_bytes());
    writer_a
        .data_cache()
        .try_add(
            StorageKey::new(STATE_ROOT_STORAGE_ID, vkey),
            StorageItem::from_bytes(serialize_state_root_record(&signed)),
        )
        .unwrap();
    writer_a
        .data_cache()
        .try_add(
            StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_VALIDATED_ROOT_INDEX]),
            StorageItem::from_bytes(5u64.to_be_bytes().to_vec()),
        )
        .unwrap();
    writer_a.try_commit().unwrap();
    let cache_a = StoreCache::new(store_a);
    assert_eq!(
        recover_progress(&cache_a, PREFIX_VALIDATED_ROOT_INDEX, true).unwrap(),
        Some(5)
    );

    // Case B: only unsigned 0xf0 exists with 0xf3 pointing to it -> fails closed.
    let store_b: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut writer_b = StoreCache::new(store_b.clone());
    let unsigned = StateRoot::new_current(5, UInt256::from([0x22; 32]));
    let mut ukey = vec![PREFIX_STATE_ROOT];
    ukey.extend_from_slice(&5u32.to_be_bytes());
    writer_b
        .data_cache()
        .try_add(
            StorageKey::new(STATE_ROOT_STORAGE_ID, ukey),
            StorageItem::from_bytes(serialize_state_root_record(&unsigned)),
        )
        .unwrap();
    writer_b
        .data_cache()
        .try_add(
            StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_VALIDATED_ROOT_INDEX]),
            StorageItem::from_bytes(5u64.to_be_bytes().to_vec()),
        )
        .unwrap();
    writer_b.try_commit().unwrap();
    let cache_b = StoreCache::new(store_b);
    assert!(recover_progress(&cache_b, PREFIX_VALIDATED_ROOT_INDEX, true).is_err());
}

#[test]
fn unstaged_batch_commit_survives_physical_batch_abort() {
    let fixture = fixture();
    let state_store = StateRootStore::new(
        fixture.store.clone(),
        fixture.cache.clone(),
        fixture.settings.clone(),
    )
    .unwrap();
    let root = StateRoot::new_current(3, UInt256::from([0x33; 32]));
    {
        let mut cache = StoreCache::new(fixture.store.clone());
        cache
            .data_cache()
            .try_add(
                state_root_record_key(3),
                StorageItem::from_bytes(serialize_state_root_record(&root)),
            )
            .unwrap();
        cache.try_commit().unwrap();
    }
    state_store.begin_physical_batch();
    assert!(state_store.on_local_roots_batch_committed(std::slice::from_ref(&root)));
    state_store.finish_physical_batch(false);
    assert_eq!(state_store.local_root_index_opt(), Some(3));
}
