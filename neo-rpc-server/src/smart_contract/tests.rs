#![allow(dead_code, unused_imports)]

use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use crate::session::Session;
use crate::test_support::{find_handler, test_system};
use neo_cryptography::Base64;
use neo_native_contracts::native::{ContractManagement, CryptoLib, NativeContract, NeoToken};
use neo_primitives::{ContractParameterType, FindOptions, TriggerType, UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
use neo_smart_contract::StorageItemExt;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::contract_state::{ContractState, NefFile};
use neo_smart_contract::helper::Helper as ContractHelper;
use neo_smart_contract::iterators::{IteratorInterop, StorageIterator};
use neo_smart_contract::manifest::{
    ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
};
use neo_storage::persistence::transaction::apply_tracked_items;
use neo_storage::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use neo_vm::stack_item::InteropInterface as VmInteropInterface;
use neo_vm::{BinarySerializer, ExecutionEngineLimits, Interoperable, OpCode, ScriptBuilder};
use neo_wallets::helper::Helper as WalletHelper;
use neo_wallets::wallet::{Wallet, WalletError, WalletResult};
use neo_wallets::{KeyPair, StandardWalletAccount, WalletAccount};
use num_bigint::BigInt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

mod part_1;
mod part_2;
mod part_3;

pub(super) fn make_server(config: RpcServerConfig) -> crate::rpc_server::RpcServer {
    crate::rpc_server::RpcServer::new(test_system(), config)
}

pub(super) fn assert_invalid_params_data(err: &crate::rpc_exception::RpcException, data: &str) {
    assert_eq!(err.code(), -32602);
    assert_eq!(err.message(), "Invalid params");
    assert_eq!(err.data(), Some(data));
}

pub(super) struct TestWallet {
    pub(super) name: String,
    pub(super) account: Arc<dyn WalletAccount>,
    /// Counts account lookups so a test can prove the invocation endpoints
    /// never consult the wallet.
    pub(super) account_lookups: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Wallet for TestWallet {
    fn name(&self) -> &str {
        &self.name
    }

    fn path(&self) -> Option<&str> {
        None
    }

    fn version(&self) -> &neo_wallets::Version {
        static VERSION: neo_wallets::Version = neo_wallets::Version::new(1, 0, 0);
        &VERSION
    }

    fn change_password(&self, _old: &str, _new: &str) -> WalletResult<bool> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn contains(&self, script_hash: &UInt160) -> bool {
        &self.account.script_hash() == script_hash
    }

    fn create_account(&self, _private_key: &[u8]) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn create_account_with_contract(
        &self,
        _contract: Contract,
        _key_pair: Option<KeyPair>,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn create_account_watch_only(
        &self,
        _script_hash: UInt160,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn delete_account(&self, _script_hash: &UInt160) -> WalletResult<bool> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn export(&self, _path: &str, _password: &str) -> WalletResult<()> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
        self.account_lookups.fetch_add(1, Ordering::SeqCst);
        if &self.account.script_hash() == script_hash {
            Some(Arc::clone(&self.account))
        } else {
            None
        }
    }

    fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
        self.account_lookups.fetch_add(1, Ordering::SeqCst);
        vec![Arc::clone(&self.account)]
    }

    fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
        self.account_lookups.fetch_add(1, Ordering::SeqCst);
        Some(Arc::clone(&self.account))
    }

    fn set_default_account(&self, _script_hash: &UInt160) -> WalletResult<()> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn import_wif(&self, _wif: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn import_nep2(&self, _nep2: &str, _password: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn sign(&self, _data: &[u8], _script_hash: &UInt160) -> WalletResult<Vec<u8>> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn unlock(&self, _password: &str) -> WalletResult<bool> {
        Err(WalletError::Other("not supported".to_string()))
    }

    fn lock(&self) {}

    fn verify_password(&self, _password: &str) -> WalletResult<bool> {
        Ok(false)
    }

    fn save(&self) -> WalletResult<()> {
        Err(WalletError::Other("not supported".to_string()))
    }
}

pub(super) fn signature_contract_for_keypair(key_pair: &KeyPair) -> Contract {
    let script = ContractHelper::signature_redeem_script(&key_pair.compressed_public_key());
    Contract::create(vec![ContractParameterType::Signature], script)
}

pub(super) fn fund_gas(system: &Arc<NeoSystem>, account: UInt160, amount: i64) {
    let mut store = system.context().store_snapshot_cache();
    let gas_id = neo_native_contracts::native::composition::standard_registry()
        .get_by_name("GasToken")
        .expect("gas token")
        .id();
    let key = StorageKey::create_with_uint160(
        gas_id,
        neo_native_contracts::native::fungible_token::PREFIX_ACCOUNT,
        &account,
    );
    store.add(key, StorageItem::from_bigint(BigInt::from(amount)));
    store.commit();
}

pub(super) fn deploy_verify_contract(system: &Arc<NeoSystem>) -> UInt160 {
    let mut store_cache = system.context().store_snapshot_cache();
    let snapshot = Arc::new(store_cache.data_cache().clone());

    let mut builder = ScriptBuilder::new();
    builder.emit_push_bool(true);
    builder.emit_opcode(OpCode::RET);
    let nef = NefFile::new("test".to_string(), builder.to_array());

    let verify_method = ContractMethodDescriptor::new(
        "verify".to_string(),
        Vec::<ContractParameterDefinition>::new(),
        ContractParameterType::Boolean,
        0,
        false,
    )
    .expect("verify method");

    let mut manifest = ContractManifest::new("VerifyContract".to_string());
    manifest.abi = ContractAbi::new(vec![verify_method], Vec::new());
    let manifest_json = manifest.to_json().expect("manifest json");
    let manifest_bytes = serde_json::to_vec(&manifest_json).expect("manifest bytes");

    let key_pair = KeyPair::from_private_key(&[0x44u8; 32]).expect("keypair");
    let sender = key_pair.get_script_hash();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
    tx.add_witness(Witness::new());

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        None,
        system.settings().clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");

    let contract_bytes = engine
        .call_native_contract(
            ContractManagement::new().hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");

    let item =
        BinarySerializer::deserialize(&contract_bytes, &ExecutionEngineLimits::default(), None)
            .expect("contract stack item");
    let mut contract = ContractState::default();
    let _ = contract.from_stack_item(item);

    let tracked = engine.snapshot_cache().tracked_items();
    apply_tracked_items(&mut store_cache, tracked);
    store_cache.commit();

    contract.hash
}

pub(super) fn deploy_no_verify_contract(system: &Arc<NeoSystem>) -> UInt160 {
    let mut store_cache = system.context().store_snapshot_cache();
    let snapshot = Arc::new(store_cache.data_cache().clone());

    let mut builder = ScriptBuilder::new();
    builder.emit_push_bool(true);
    builder.emit_opcode(OpCode::RET);
    let nef = NefFile::new("test_noverify".to_string(), builder.to_array());

    let other_method = ContractMethodDescriptor::new(
        "other".to_string(),
        Vec::<ContractParameterDefinition>::new(),
        ContractParameterType::Boolean,
        0,
        false,
    )
    .expect("other method");

    let mut manifest = ContractManifest::new("NoVerifyContract".to_string());
    manifest.abi = ContractAbi::new(vec![other_method], Vec::new());
    let manifest_json = manifest.to_json().expect("manifest json");
    let manifest_bytes = serde_json::to_vec(&manifest_json).expect("manifest bytes");

    let key_pair = KeyPair::from_private_key(&[0x45u8; 32]).expect("keypair");
    let sender = key_pair.get_script_hash();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
    tx.add_witness(Witness::new());

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        None,
        system.settings().clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");

    let contract_bytes = engine
        .call_native_contract(
            ContractManagement::new().hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");

    let item =
        BinarySerializer::deserialize(&contract_bytes, &ExecutionEngineLimits::default(), None)
            .expect("contract stack item");
    let mut contract = ContractState::default();
    let _ = contract.from_stack_item(item);

    let tracked = engine.snapshot_cache().tracked_items();
    apply_tracked_items(&mut store_cache, tracked);
    store_cache.commit();

    contract.hash
}
