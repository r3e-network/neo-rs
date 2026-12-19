use super::*;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::{
    SeekDirection,
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    storage::StorageError,
    store::OnNewSnapshotDelegate,
    write_store::WriteStore,
};
use neo_storage::{StorageItem, StorageKey};
use std::any::Any;

#[derive(Clone)]
struct FailingStore;

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for FailingStore {
    fn try_get(&self, _key: &Vec<u8>) -> Option<Vec<u8>> {
        None
    }

    fn find(
        &self,
        _key_prefix: Option<&Vec<u8>>,
        _direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        Box::new(std::iter::empty())
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for FailingStore {
    fn try_get(&self, _key: &StorageKey) -> Option<StorageItem> {
        None
    }

    fn find(
        &self,
        _key_prefix: Option<&StorageKey>,
        _direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        Box::new(std::iter::empty())
    }
}

impl ReadOnlyStore for FailingStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for FailingStore {
    fn delete(&mut self, _key: Vec<u8>) -> Result<(), StorageError> {
        Ok(())
    }

    fn put(&mut self, _key: Vec<u8>, _value: Vec<u8>) -> Result<(), StorageError> {
        Ok(())
    }
}

impl Store for FailingStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        Arc::new(FailingSnapshot {
            store: Arc::new(self.clone()),
        })
    }

    fn on_new_snapshot(&self, _handler: OnNewSnapshotDelegate) {}

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct FailingSnapshot {
    store: Arc<dyn Store>,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for FailingSnapshot {
    fn try_get(&self, _key: &Vec<u8>) -> Option<Vec<u8>> {
        None
    }

    fn find(
        &self,
        _key_prefix: Option<&Vec<u8>>,
        _direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        Box::new(std::iter::empty())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for FailingSnapshot {
    fn delete(&mut self, _key: Vec<u8>) -> Result<(), StorageError> {
        Ok(())
    }

    fn put(&mut self, _key: Vec<u8>, _value: Vec<u8>) -> Result<(), StorageError> {
        Ok(())
    }
}

impl StoreSnapshot for FailingSnapshot {
    fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.store)
    }

    fn try_commit(&mut self) -> neo_storage::persistence::store_snapshot::SnapshotCommitResult {
        Err(StorageError::CommitFailed(
            "injected tracker commit failure".to_string(),
        ))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tracker_base_commit_propagates_snapshot_try_commit_failure() {
    let system = NeoSystem::new(ProtocolSettings::mainnet(), None, None).expect("neo system");
    let mut tracker = TrackerBase::new(Arc::new(FailingStore), 100, true, system);
    tracker.reset_batch();

    let err = tracker
        .commit()
        .expect_err("tracker commit should propagate snapshot commit failure");

    assert!(
        err.error_message()
            .contains("injected tracker commit failure")
    );
}

fn balance_of_script(asset: &UInt160, caller: [u8; 20]) -> Vec<u8> {
    TrackerBase::call_script(
        asset,
        &[ContractCall {
            method: "balanceOf",
            args: vec![caller.to_vec()],
        }],
    )
    .expect("balanceOf script")
}

/// Pins the exact script the trackers execute against token contracts, so a
/// change to the emitter cannot silently alter the queries.
#[test]
fn call_script_emits_one_packed_contract_call() {
    let asset = UInt160::zero();
    let script = balance_of_script(&asset, [0xAA; 20]);

    let mut expected = vec![OpCode::PUSHDATA1.byte(), 20];
    expected.extend_from_slice(&[0xAA; 20]);
    expected.push(OpCode::PUSH1.byte());
    expected.push(OpCode::PACK.byte());
    expected.push(OpCode::PUSH5.byte());
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(b"balanceOf".len() as u8);
    expected.extend_from_slice(b"balanceOf");
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(20);
    expected.extend_from_slice(&asset.to_bytes());
    expected.push(OpCode::SYSCALL.byte());
    expected.extend_from_slice(&neo_vm::interop_hash("System.Contract.Call").to_le_bytes());

    assert_eq!(script, expected);
}

#[test]
fn call_script_chains_calls_in_order() {
    let asset = UInt160::zero();
    let first = balance_of_script(&asset, [0xAA; 20]);
    let second = balance_of_script(&asset, [0xBB; 20]);
    let both = TrackerBase::call_script(
        &asset,
        &[
            ContractCall {
                method: "balanceOf",
                args: vec![vec![0xAA; 20]],
            },
            ContractCall {
                method: "balanceOf",
                args: vec![vec![0xBB; 20]],
            },
        ],
    )
    .expect("chained balanceOf script");

    assert_eq!(both, [first, second].concat());
}

#[test]
fn call_script_pushes_multiple_args_in_reverse_order() {
    let asset = UInt160::zero();
    let owner = vec![0xAA; 20];
    let token_id = vec![0xBB; 4];
    let script = TrackerBase::call_script(
        &asset,
        &[ContractCall {
            method: "balanceOf",
            args: vec![owner.clone(), token_id.clone()],
        }],
    )
    .expect("divisible balanceOf script");

    let mut expected = vec![OpCode::PUSHDATA1.byte(), 4];
    expected.extend_from_slice(&token_id);
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(20);
    expected.extend_from_slice(&owner);
    expected.push(OpCode::PUSH2.byte());
    expected.push(OpCode::PACK.byte());
    expected.push(OpCode::PUSH5.byte());
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(b"balanceOf".len() as u8);
    expected.extend_from_slice(b"balanceOf");
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(20);
    expected.extend_from_slice(&asset.to_bytes());
    expected.push(OpCode::SYSCALL.byte());
    expected.extend_from_slice(&neo_vm::interop_hash("System.Contract.Call").to_le_bytes());

    assert_eq!(script, expected);
}

#[test]
fn get_transfer_record_enforces_nep11_token_id_64_byte_bound() {
    let asset = UInt160::from([0x12; 20]);
    let from = UInt160::from([0x34; 20]);
    let to = UInt160::from([0x56; 20]);
    let valid_items = vec![
        StackItem::from_byte_string(from.to_bytes()),
        StackItem::from_byte_string(to.to_bytes()),
        StackItem::from_int(1),
        StackItem::from_byte_string(vec![0xAB; 64]),
    ];
    let valid = TrackerBase::get_transfer_record(&asset, &valid_items)
        .expect("64-byte NEP-11 tokenId must be accepted");
    assert_eq!(valid.token_id, Some(vec![0xAB; 64]));

    let oversized_items = vec![
        StackItem::from_byte_string(from.to_bytes()),
        StackItem::from_byte_string(to.to_bytes()),
        StackItem::from_int(1),
        StackItem::from_byte_string(vec![0xAB; 65]),
    ];
    assert!(
        TrackerBase::get_transfer_record(&asset, &oversized_items).is_none(),
        "65-byte NEP-11 tokenId must be rejected"
    );

    let non_bytes_items = vec![
        StackItem::from_byte_string(from.to_bytes()),
        StackItem::from_byte_string(to.to_bytes()),
        StackItem::from_int(1),
        StackItem::from_int(7),
    ];
    assert!(
        TrackerBase::get_transfer_record(&asset, &non_bytes_items).is_none(),
        "non-ByteString NEP-11 tokenId must be rejected"
    );
}
