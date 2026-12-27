use super::*;
use crate::keystore::tee_integration::{
    PrivacyEncryption, TeeRuntime, TeeRuntimeEnv, privacy_submitter,
};
use neo_execution::Contract;
use neo_execution::ledger::verify_transaction;
use neo_execution::native::{
    AccountState, GasToken, NativeContract,
    fungible_token::{PREFIX_ACCOUNT, PREFIX_TOTAL_SUPPLY},
};
use neo_keystore::tee_mempool::ContentCipher;
use neo_primitives::{TransactionRemovalReason, VerifyResult, WitnessScope};
use neo_protocol::payloads::{Block, Signer, Transaction, Witness};
use neo_rpc_server::{EncryptedTransactionSubmitter, MempoolCiphertext};
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode, ScriptBuilder};
use neo_wallets::KeyPair;
use num_bigint::BigInt;

const TEST_BALANCE: i64 = 500_000_000;

fn fixture(privacy: bool) -> (tempfile::TempDir, Arc<NeoSystem>, Arc<TeeRuntime>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let env = TeeRuntimeEnv {
        backend: Some("software".into()),
        ..Default::default()
    };
    let runtime = Arc::new(
        if privacy {
            TeeRuntime::with_privacy_and_env(path, "fcfs", 8, PrivacyEncryption::TeeSealedKey, &env)
        } else {
            TeeRuntime::new_with_env(path, "fcfs", 8, &env)
        }
        .unwrap(),
    );
    let settings = ProtocolSettings {
        seed_list: vec![],
        network: 99_102_618,
        ..Default::default()
    };
    let system = NeoSystem::new(settings, None, None).unwrap();
    // These isolated ledgers fund up to three accounts. Persisting a block
    // burns fees against total supply as well as the sender balance.
    let mut store = system.context().store_snapshot_cache();
    store
        .try_update(
            StorageKey::create(GasToken::new().id(), PREFIX_TOTAL_SUPPLY),
            StorageItem::from_bytes(BigInt::from(3 * TEST_BALANCE).to_signed_bytes_le()),
        )
        .unwrap();
    store.try_commit().unwrap();
    drop(store);
    // Install directly, with no process-global active runtime or network listener.
    install_tee_mempool_bridge(&system, &runtime).unwrap();
    (dir, system, runtime)
}

/// Either member may authorize the same transfer of fees from this temporary
/// 1-of-2 account. Both signed encodings independently pass normal verification.
fn variants(system: &NeoSystem) -> [Transaction; 2] {
    let keys = [KeyPair::generate().unwrap(), KeyPair::generate().unwrap()];
    let members = keys
        .each_ref()
        .map(|key| key.get_public_key_point().unwrap());
    let contract = Contract::create_multi_sig_contract(1, &members);
    let account = contract.script_hash();
    let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &account);
    let balance = AccountState::with_balance(TEST_BALANCE.into());
    let bytes = BinarySerializer::serialize_stack_value(
        &balance.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .unwrap();
    let mut store = system.context().store_snapshot_cache();
    store
        .try_update(key, StorageItem::from_bytes(bytes))
        .unwrap();
    store.try_commit().unwrap();
    drop(store);

    let mut unsigned = Transaction::new();
    unsigned.set_signers(vec![Signer::new(account, WitnessScope::NONE)]);
    unsigned.set_script(vec![OpCode::PUSH1.byte()]);
    unsigned.set_valid_until_block(42);
    unsigned.set_system_fee(1_000_000);
    unsigned.set_network_fee(100_000_000);
    let data = neo_protocol::get_sign_data_vec(&unsigned, system.settings().network).unwrap();
    let view = system.try_read_snapshot().unwrap();
    let txs = keys.map(|member| {
        let mut invocation = ScriptBuilder::new();
        invocation.emit_push(&member.sign(&data).unwrap());
        let mut tx = unsigned.clone();
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation.to_array(),
            contract.script.clone(),
        )]);
        assert_eq!(
            verify_transaction(&tx, system.settings(), view.data_cache(), None, &[]),
            VerifyResult::Succeed
        );
        tx
    });
    assert_eq!(txs[0].hash(), txs[1].hash());
    assert_ne!(txs[0].witnesses(), txs[1].witnesses());
    txs
}

fn admit(system: &NeoSystem, tx: &Transaction) {
    let view = system.try_read_snapshot().unwrap();
    assert_eq!(
        system
            .mempool()
            .lock()
            .try_add(tx.clone(), view.data_cache(), system.settings()),
        VerifyResult::Succeed
    );
}

fn seal(runtime: &Arc<TeeRuntime>, tx: &Transaction) {
    let envelope = ContentCipher::seal(
        &tx.to_bytes(),
        &tx.hash().to_array(),
        runtime.intake_kem().unwrap(),
    )
    .unwrap();
    let wire = MempoolCiphertext::from_wire_bytes(envelope.encode().unwrap());
    privacy_submitter(runtime)
        .unwrap()
        .submit_ciphertext(&tx.hash(), &wire)
        .unwrap();
}

fn next_block(parent: &Block, tx: Transaction) -> Block {
    let mut block = Block::new();
    block.header.set_index(parent.index() + 1);
    block.header.set_timestamp(parent.timestamp() + 1);
    block.header.set_prev_hash(parent.hash());
    block.transactions.push(tx);
    block.rebuild_merkle_root();
    block
}

#[tokio::test]
async fn public_eviction_keeps_pending_and_resolved_private_witnesses() {
    let (_dir, system, runtime) = fixture(true);
    let [public, private] = variants(&system);
    let hash = public.hash().to_array();
    admit(&system, &public);
    assert!(runtime.mempool.is_empty());
    seal(&runtime, &private);
    let envelope = runtime.mempool.get_transaction(&hash).unwrap();
    assert!(runtime.mempool.get_resolved_transaction(&hash).is_none());
    let pool = system.mempool();
    assert!(
        pool.lock()
            .evict_transaction(&public.hash(), TransactionRemovalReason::CapacityExceeded)
    );
    assert_eq!(runtime.mempool.get_transaction(&hash), Some(envelope));
    assert_eq!(runtime.mempool.resolve_pending().resolved, 1);

    admit(&system, &public);
    assert!(
        pool.lock()
            .evict_transaction(&public.hash(), TransactionRemovalReason::NoLongerValid)
    );
    assert_eq!(
        runtime.mempool.get_resolved_transaction(&hash),
        Some(private.to_bytes())
    );
    runtime.shutdown().unwrap();
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn committed_batch_retires_private_hashes_without_public_pool_entries() {
    let (_dir, system, runtime) = fixture(true);
    let [first, first_sealed] = variants(&system);
    let [second, second_sealed] = variants(&system);
    let [other, _] = variants(&system);
    seal(&runtime, &first_sealed);
    assert_eq!(runtime.mempool.resolve_pending().resolved, 1);
    seal(&runtime, &second_sealed);
    seal(&runtime, &other);
    assert_eq!(system.mempool().lock().count(), 0);
    let one = next_block(&system.genesis_block(), first);
    let two = next_block(&one, second);
    assert_eq!(system.persist_block_batch(vec![one, two]).unwrap(), 2);
    assert_eq!(runtime.mempool.len(), 1);
    assert!(runtime.mempool.contains(&other.hash().to_array()));
    assert_eq!(runtime.mempool.resolve_pending().resolved, 1);
    assert_eq!(
        runtime.mempool.get_ordered_hashes(8),
        [other.hash().to_array()]
    );
    runtime.shutdown().unwrap();
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn plaintext_mirror_tracks_public_eviction_and_canonical_confirmation() {
    let (_dir, system, runtime) = fixture(false);
    let [public, alternate] = variants(&system);
    let hash = public.hash().to_array();
    admit(&system, &public);
    assert_eq!(
        runtime.mempool.get_transaction(&hash),
        Some(public.to_bytes())
    );
    assert!(
        system
            .mempool()
            .lock()
            .evict_transaction(&public.hash(), TransactionRemovalReason::CapacityExceeded)
    );
    assert!(runtime.mempool.is_empty());
    admit(&system, &public);
    assert!(runtime.mempool.contains(&hash));
    system
        .persist_block(next_block(&system.genesis_block(), alternate))
        .unwrap();
    assert!(runtime.mempool.is_empty());
    runtime.shutdown().unwrap();
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn tee_bridge_installs_once_and_does_not_own_the_runtime() {
    let (_dir, system, runtime) = fixture(false);
    assert!(install_tee_mempool_bridge(&system, &runtime).is_err());
    let weak = Arc::downgrade(&runtime);
    runtime.shutdown().unwrap();
    drop(runtime);
    assert!(weak.upgrade().is_none());
    system.shutdown().await.unwrap();
}
