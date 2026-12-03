use super::*;
use crate::rpc_server_settings::RpcServerConfig;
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
use neo_wallets::helper::Helper as WalletHelper;
use neo_wallets::wallet::{Wallet, WalletError, WalletResult};
use neo_wallets::{KeyPair, StandardWalletAccount, WalletAccount};

use neo_vm::stack_item::InteropInterface as VmInteropInterface;
use neo_vm::{BinarySerializer, ExecutionEngineLimits, Interoperable, OpCode, ScriptBuilder};
use num_bigint::BigInt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::session::Session;
use crate::test_support::{find_handler, test_system};

fn make_server(config: RpcServerConfig) -> crate::rpc_server::RpcServer {
    crate::rpc_server::RpcServer::new(test_system(), config)
}

fn assert_invalid_params_data(err: &crate::rpc_exception::RpcException, data: &str) {
    assert_eq!(err.code(), -32602);
    assert_eq!(err.message(), "Invalid params");
    assert_eq!(err.data(), Some(data));
}

struct TestWallet {
    name: String,
    account: Arc<dyn WalletAccount>,
    /// Counts account lookups so a test can prove the invocation endpoints
    /// never consult the wallet.
    account_lookups: Arc<AtomicUsize>,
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

fn signature_contract_for_keypair(key_pair: &KeyPair) -> Contract {
    let script = ContractHelper::signature_redeem_script(&key_pair.compressed_public_key());
    Contract::create(vec![ContractParameterType::Signature], script)
}

fn fund_gas(system: &Arc<NeoSystem>, account: UInt160, amount: i64) {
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

fn deploy_verify_contract(system: &Arc<NeoSystem>) -> UInt160 {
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

fn deploy_no_verify_contract(system: &Arc<NeoSystem>) -> UInt160 {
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

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_returns_fault_state_in_result() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = vec![OpCode::ABORT.byte()];
    let params = [Value::String(Base64::encode(script))];
    let result = (invokescript.callback())(&server, &params).expect("invoke result");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state field");
    assert_eq!(state, "FAULT");

    let exception = result
        .get("exception")
        .and_then(Value::as_str)
        .expect("exception field");
    assert!(
        exception.contains("ABORT"),
        "expected ABORT message, got {exception}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_returns_unknown_contract_for_missing_contract() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let unknown = UInt160::zero().to_string();
    let params = [Value::String(unknown)];
    let err = (invokecontractverify.callback())(&server, &params).expect_err("should error");
    assert_eq!(err.code(), -102);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_rejects_invalid_hash() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let params = [Value::String("invalid_script_hash".to_string())];
    let err = (invokecontractverify.callback())(&server, &params).expect_err("invalid hash");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_returns_true_for_deployed_contract() {
    let server = make_server(RpcServerConfig::default());
    let contract_hash = deploy_verify_contract(&server.system());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let params = [Value::String(contract_hash.to_string())];
    let result = (invokecontractverify.callback())(&server, &params).expect("invoke verify");
    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));

    let stack = result
        .get("stack")
        .and_then(Value::as_array)
        .expect("stack");
    let first = stack.first().expect("stack item");
    assert_eq!(first.get("type").and_then(Value::as_str), Some("Boolean"));
    assert_eq!(first.get("value").and_then(Value::as_bool), Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_rejects_missing_verify_method() {
    let server = make_server(RpcServerConfig::default());
    let contract_hash = deploy_no_verify_contract(&server.system());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let params = [Value::String(contract_hash.to_string()), json!([])];
    let err =
        (invokecontractverify.callback())(&server, &params).expect_err("missing verify method");
    assert_eq!(err.code(), -512);
    assert!(err.to_string().contains("haven't got verify method"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_total_supply_matches_csharp() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let neo_hash = NeoToken::new().hash().to_string();
    let params = [
        Value::String(neo_hash),
        Value::String("totalSupply".to_string()),
        Value::Array(Vec::new()),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke totalSupply");

    let script = result
        .get("script")
        .and_then(|value| value.as_str())
        .expect("script");
    assert_eq!(
        script,
        "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS"
    );

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Integer"));
    assert_eq!(
        first.get("value").and_then(|v| v.as_str()),
        Some("100000000")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_symbol_returns_byte_string() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let neo_hash = NeoToken::new().hash().to_string();
    let params = [
        Value::String(neo_hash),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke symbol");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(
        first.get("type").and_then(|v| v.as_str()),
        Some("ByteString")
    );
    assert_eq!(first.get("value").and_then(|v| v.as_str()), Some("TkVP"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_cryptolib_sha256_with_argument_halts() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let crypto_hash = CryptoLib::new().hash().to_string();
    let params = [
        Value::String(crypto_hash),
        Value::String("sha256".to_string()),
        json!([{"type": "ByteArray", "value": "aGVsbG8="}]),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke cryptolib sha256");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(
        first.get("type").and_then(|v| v.as_str()),
        Some("ByteString")
    );
    let value = first
        .get("value")
        .and_then(|v| v.as_str())
        .expect("byte string value");
    assert_eq!(value, "LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=");
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_passes_hash160_in_display_form_to_the_contract() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    // The stored entry is contract id + account prefix + address bytes, holding
    // the serialized account state the native contract writes.
    let account = UInt160::parse("0x0bf916d727c75f2e51e1ab2c476304513da59701").expect("address");
    let mut store = server.system().context().store_snapshot_cache();
    let key = StorageKey::create_with_uint160(
        NeoToken::new().id(),
        neo_native_contracts::native::fungible_token::PREFIX_ACCOUNT,
        &account,
    );
    let state = neo_vm::StackValue::Struct(vec![
        neo_vm::StackValue::BigInteger(BigInt::from(3_000_000).to_signed_bytes_le()),
        neo_vm::StackValue::Integer(0),
        neo_vm::StackValue::Null,
        neo_vm::StackValue::BigInteger(Vec::new()),
    ]);
    let bytes = BinarySerializer::serialize_stack_value(&state, &ExecutionEngineLimits::default())
        .expect("account state");
    store.add(key, StorageItem::from_bytes(bytes));
    store.commit();

    let neo_hash = NeoToken::new().hash().to_string();
    let balance_of = |argument: &str| {
        let params = [
            Value::String(neo_hash.clone()),
            Value::String("balanceOf".to_string()),
            json!([{"type": "Hash160", "value": argument}]),
        ];
        let result = (invokefunction.callback())(&server, &params).expect("invoke balanceOf");
        assert_eq!(result["state"], "HALT");
        result["stack"][0]["value"]
            .as_str()
            .expect("balance")
            .to_string()
    };
    assert_eq!(
        balance_of("0x0bf916d727c75f2e51e1ab2c476304513da59701"),
        "3000000"
    );
    // Supplying the little-endian key bytes as text addresses a different
    // account: the text is always read as the big-endian display form.
    let key_bytes = account
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(balance_of(&key_bytes), "0");

    let params = [
        Value::String(neo_hash),
        Value::String("balanceOf".to_string()),
        json!([{"type": "Hash160", "value": "0x0bf9"}]),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("short hash");
    assert_invalid_params_data(&err, "Invalid Hash160, expected 0x-prefixed hex string");
}

#[test]
fn invoke_arguments_keep_the_integer_width() {
    // C# EmitPush(BigInteger) rounds the width up to PUSHINT8..256.
    let wide = BigInt::from(2).pow(70);
    let parameter = neo_smart_contract::ContractParameter::integer(wide);
    let script = super::helpers::build_dynamic_call_script(
        UInt160::zero(),
        "op",
        std::slice::from_ref(&parameter),
    )
    .expect("script");
    let mut expected_operand = vec![0u8; 8];
    expected_operand.push(0x40);
    expected_operand.extend_from_slice(&[0u8; 7]);
    let mut expected = vec![OpCode::PUSHINT128.byte()];
    expected.extend_from_slice(&expected_operand);
    assert!(
        script.starts_with(&expected),
        "script {script:02x?} must open with PUSHINT128 {expected_operand:02x?}"
    );

    let oversized = neo_smart_contract::ContractParameter::integer(BigInt::from(2).pow(255));
    let err = super::helpers::build_dynamic_call_script(
        UInt160::zero(),
        "op",
        std::slice::from_ref(&oversized),
    )
    .expect_err("wider than PUSHINT256");
    assert_eq!(err.code(), -32603);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_total_supply_matches_csharp() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS";
    let params = [Value::String(script.to_string())];
    let result = (invokescript.callback())(&server, &params).expect("invoke script");

    let echoed = result
        .get("script")
        .and_then(|value| value.as_str())
        .expect("script");
    assert_eq!(echoed, script);

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Integer"));
    assert_eq!(
        first.get("value").and_then(|v| v.as_str()),
        Some("100000000")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_push1_reports_csharp_gas_units() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let params = [Value::String("EQ==".to_string())];
    let result = (invokescript.callback())(&server, &params).expect("invoke push1 script");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let gas = result
        .get("gasconsumed")
        .and_then(|value| value.as_str())
        .expect("gasconsumed");
    // v3.11.2: ProtocolSettings.Default back-fills every config-managed hardfork
    // (through HF_Huyao) to height 0, so dynamic pricing is active at genesis.
    // PUSH1 uses StaticCoefficients[PUSH1] = 2187 (1e-11 GAS) instead of the
    // legacy OpCodePriceTable value, and FeeConsumed divides by the full factor:
    // DivideCeiling(30 * 10000 * 2187 / 10^7) = 66 datoshi (matches C#).
    assert_eq!(gas, "66");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Integer"));
    assert_eq!(first.get("value").and_then(|v| v.as_str()), Some("1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_transfer_returns_false() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = "CxEMFPlu76Cuc+bgteStE4ozsOWTNUdrDBQtYNweHko3YcnMFOes3ceblcI/lRTAHwwIdHJhbnNmZXIMFPVj6kC8KD1NDgXEjqMFs/Kgc0DvQWJ9W1I=";
    let params = [Value::String(script.to_string())];
    let result = (invokescript.callback())(&server, &params).expect("invoke transfer script");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Boolean"));
    assert_eq!(
        first.get("value").and_then(serde_json::Value::as_bool),
        Some(false)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_with_diagnostics_includes_invoked_contract() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS";
    let params = [
        Value::String(script.to_string()),
        Value::Array(Vec::new()),
        Value::Bool(true),
    ];
    let result = (invokescript.callback())(&server, &params).expect("invoke script");

    let diagnostics = result
        .get("diagnostics")
        .and_then(Value::as_object)
        .expect("diagnostics");
    let invoked = diagnostics
        .get("invokedcontracts")
        .expect("invokedcontracts");

    fn collect_hashes(node: &Value, output: &mut Vec<String>) {
        let Some(obj) = node.as_object() else {
            return;
        };
        if let Some(hash) = obj.get("hash").and_then(Value::as_str) {
            output.push(hash.to_string());
        }
        if let Some(children) = obj.get("call").and_then(Value::as_array) {
            for child in children {
                collect_hashes(child, output);
            }
        }
    }

    let mut hashes = Vec::new();
    collect_hashes(invoked, &mut hashes);
    assert!(hashes.contains(&NeoToken::new().hash().to_string()));

    // C# parity (RpcServer.GetInvokeResult in neo-modules): "storagechanges"
    // serializes session.Engine.Snapshot.GetChangeSet() - the uncommitted
    // change set of the engine's cloned snapshot. The script below is a pure
    // read (NEO.totalSupply) against a snapshot that already contains the
    // persisted genesis state, so no storage writes occur and the change set
    // is empty - exactly as in C#.
    let storage_changes = diagnostics
        .get("storagechanges")
        .and_then(Value::as_array)
        .expect("storagechanges");
    assert!(storage_changes.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_rejects_invalid_base64() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let params = [Value::String("not-base64".to_string())];
    let err = (invokescript.callback())(&server, &params).expect_err("invalid base64");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_faults_when_gas_limit_exceeded() {
    let config = RpcServerConfig {
        max_gas_invoke: 1_000_000,
        ..Default::default()
    };
    let max_gas = config.max_gas_invoke;
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let mut builder = ScriptBuilder::new();
    builder.emit_jump(OpCode::JMP_L, 0).expect("jump loop");
    let script = builder.to_array();

    let params = [Value::String(Base64::encode(script))];
    let result = (invokescript.callback())(&server, &params).expect("invoke loop");

    let state = result.get("state").and_then(Value::as_str).expect("state");
    assert_eq!(state, "FAULT");

    let exception = result
        .get("exception")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        exception.to_ascii_lowercase().contains("insufficient gas"),
        "expected insufficient gas error, got: {exception}"
    );

    let gas_consumed = result
        .get("gasconsumed")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<i64>().ok())
        .expect("gasconsumed");
    assert!(gas_consumed >= max_gas);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_script_hash() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let params = [
        Value::String("0x1234".to_string()),
        Value::String("symbol".to_string()),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid hash");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_string_params_with_stable_messages() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let err = (invokefunction.callback())(&server, &[]).expect_err("missing script hash");
    assert_invalid_params_data(&err, "invokefunction expects string parameter 1");

    let params = [
        Value::String(UInt160::zero().to_string()),
        Value::Number(serde_json::Number::from(1)),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("operation type");
    assert_invalid_params_data(&err, "invokefunction expects string parameter 2");
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_signer_scope() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": UInt160::zero().to_string(),
            "scopes": "InvalidScopeValue"
        }
    }]);
    let params = [
        Value::String(UInt160::zero().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid scopes");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_signer_account() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": "NotAValidHash160",
            "scopes": "CalledByEntry"
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid account");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_witness_invocation() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": UInt160::zero().to_string(),
            "scopes": "CalledByEntry"
        },
        "witness": {
            "invocation": "!@#$",
            "verification": Base64::encode([0x01])
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid invocation");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_witness_verification() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": UInt160::zero().to_string(),
            "scopes": "CalledByEntry"
        },
        "witness": {
            "invocation": Base64::encode([0x01]),
            "verification": "!@#$"
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid verification");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_contract_parameter() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let params = [
        Value::String(UInt160::zero().to_string()),
        Value::String("transfer".to_string()),
        json!([
            {"type": "Integer", "value": "NotAnInteger"}
        ]),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid parameter");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_returns_fault_state_for_missing_method() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("nonExistentMethod".to_string()),
        Value::Array(Vec::new()),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke result");

    let state = result.get("state").and_then(Value::as_str).expect("state");
    assert_eq!(state, "FAULT");

    let exception = result
        .get("exception")
        .and_then(Value::as_str)
        .expect("exception");
    assert!(exception.contains("doesn't exist"));
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_sessions_disabled() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    let err = (traverse.callback())(&server, &[]).expect_err("sessions disabled");
    assert_eq!(err.code(), -601);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminate_session_rejects_sessions_disabled() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let terminate = find_handler(&handlers, "terminatesession");

    let err = (terminate.callback())(&server, &[]).expect_err("sessions disabled");
    assert_eq!(err.code(), -601);
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_unknown_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    let params = [
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(1)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("unknown session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_expired_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        session_expiration_time: 0,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    let session = Session::new(
        server.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");
    let session_id = server.store_session(session).expect("store session");

    let params = [
        Value::String(session_id.to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(1)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("expired session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminate_session_rejects_unknown_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let terminate = find_handler(&handlers, "terminatesession");

    let params = [Value::String(uuid::Uuid::new_v4().to_string())];
    let err = (terminate.callback())(&server, &params).expect_err("unknown session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminate_session_rejects_expired_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        session_expiration_time: 0,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let terminate = find_handler(&handlers, "terminatesession");

    let session = Session::new(
        server.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");
    let session_id = server.store_session(session).expect("store session");

    let params = [Value::String(session_id.to_string())];
    let err = (terminate.callback())(&server, &params).expect_err("expired session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_count_limit_exceeded() {
    let config = RpcServerConfig {
        session_enabled: true,
        max_iterator_result_items: 1,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    let params = [
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(2)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("count limit");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_invalid_count_params_with_stable_messages() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");
    let session_id = Value::String(uuid::Uuid::new_v4().to_string());
    let iterator_id = Value::String(uuid::Uuid::new_v4().to_string());

    for count in [
        Value::String("1".to_string()),
        Value::Number(serde_json::Number::from(-1)),
        Value::Number(serde_json::Number::from(u64::from(u32::MAX) + 1)),
    ] {
        let params = [session_id.clone(), iterator_id.clone(), count];
        let err = (traverse.callback())(&server, &params).expect_err("invalid count");
        assert_invalid_params_data(&err, "traverseiterator expects integer parameter 3");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_returns_items_and_can_terminate_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        max_iterator_result_items: 10,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");
    let terminate = find_handler(&handlers, "terminatesession");

    let session = Session::new(
        server.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");

    let entries = vec![
        (
            StorageKey::new(1, vec![0x01]),
            StorageItem::from_bytes(vec![0xaa]),
        ),
        (
            StorageKey::new(1, vec![0x02]),
            StorageItem::from_bytes(vec![0xbb]),
        ),
    ];
    let iterator = StorageIterator::new(entries, 0, FindOptions::None);
    let iterator_id = {
        let mut engine = session.engine_mut();
        engine
            .store_storage_iterator(iterator)
            .expect("store iterator")
    };
    let interop = Arc::new(IteratorInterop::new(iterator_id)) as Arc<dyn VmInteropInterface>;
    let iterator_uuid = session
        .register_iterator_interface(&interop)
        .expect("iterator uuid");

    let session_id = server.store_session(session).expect("store session");
    let params = [
        Value::String(session_id.to_string()),
        Value::String(iterator_uuid.to_string()),
        Value::Number(serde_json::Number::from(10)),
    ];
    let result = (traverse.callback())(&server, &params).expect("traverse result");

    let items = result.as_array().expect("array");
    assert_eq!(items.len(), 2);
    for (index, expected_key, expected_value) in [
        (0usize, vec![0x01u8], vec![0xaau8]),
        (1usize, vec![0x02u8], vec![0xbbu8]),
    ] {
        let entry = items[index].as_object().expect("entry object");
        assert_eq!(entry.get("type").and_then(Value::as_str), Some("Struct"));
        let values = entry
            .get("value")
            .and_then(Value::as_array)
            .expect("value array");
        let key_bytes = values
            .first()
            .and_then(|item| item.get("value"))
            .and_then(Value::as_str)
            .map(|s| Base64::decode(s).expect("base64 key"))
            .expect("key bytes");
        let value_bytes = values
            .get(1)
            .and_then(|item| item.get("value"))
            .and_then(Value::as_str)
            .map(|s| Base64::decode(s).expect("base64 value"))
            .expect("value bytes");
        assert_eq!(key_bytes, expected_key);
        assert_eq!(value_bytes, expected_value);
    }

    let tail = (traverse.callback())(&server, &params).expect("traverse tail");
    assert!(tail.as_array().expect("array").is_empty());

    let terminate_result =
        (terminate.callback())(&server, &[Value::String(session_id.to_string())])
            .expect("terminate session");
    assert_eq!(terminate_result, Value::Bool(true));

    let err = (terminate.callback())(&server, &[Value::String(session_id.to_string())])
        .expect_err("repeated termination");
    assert_eq!(err.code(), -107);

    let err = (traverse.callback())(&server, &params).expect_err("unknown session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_never_signs_with_an_open_wallet() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let settings = Arc::new(ProtocolSettings::default());
    let key_pair = KeyPair::generate().expect("key pair");
    let contract = signature_contract_for_keypair(&key_pair);
    let account = StandardWalletAccount::new_with_key(key_pair, Some(contract), settings, None);
    let account_hash = account.script_hash();
    fund_gas(&server.system(), account_hash, 100_000_000);
    let lookups = Arc::new(AtomicUsize::new(0));
    server.set_wallet(Some(Arc::new(TestWallet {
        name: "test".to_string(),
        account: Arc::new(account),
        account_lookups: Arc::clone(&lookups),
    })));

    let signers = json!([{
        "signer": {
            "account": account_hash.to_string(),
            "scopes": "CalledByEntry"
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("totalSupply".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke result");

    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));
    // The signing bypass is gone: an open wallet plus signers no longer yields
    // a node-signed transaction or a signature context for later collection.
    assert!(result.get("tx").is_none(), "invocation must never sign");
    assert!(
        result.get("pendingsignature").is_none(),
        "invocation must never build a signing context"
    );
    // Simulation is wallet-free: the wallet is not even consulted.
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        0,
        "invocation must not consult the node wallet"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_never_builds_a_signing_context_for_a_locked_signer() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let settings = Arc::new(ProtocolSettings::default());
    let key_pair = KeyPair::generate().expect("key pair");
    let contract = signature_contract_for_keypair(&key_pair);
    let account_hash = contract.script_hash();
    // A locked NEP-2 account has key material in principle but cannot produce a
    // witness right now; this used to surface as a pending signature context.
    let nep2 = key_pair
        .to_nep2("pw", settings.address_version)
        .expect("nep2 payload");
    let account =
        StandardWalletAccount::new_from_encrypted(account_hash, nep2, Some(contract), settings);
    assert!(account.is_locked(), "precondition: account is locked");
    fund_gas(&server.system(), account_hash, 100_000_000);
    let lookups = Arc::new(AtomicUsize::new(0));
    server.set_wallet(Some(Arc::new(TestWallet {
        name: "test".to_string(),
        account: Arc::new(account),
        account_lookups: Arc::clone(&lookups),
    })));

    let signers = json!([{
        "signer": {
            "account": account_hash.to_string(),
            "scopes": "CalledByEntry"
        }
    }]);
    let params = [
        Value::String(Base64::encode([OpCode::PUSH1.byte()])),
        signers,
    ];
    let result = (invokescript.callback())(&server, &params).expect("invoke result");

    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));
    assert!(result.get("tx").is_none(), "invocation must never sign");
    assert!(
        result.get("pendingsignature").is_none(),
        "a signer that cannot sign must not produce a signing context"
    );
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        0,
        "invocation must not consult the node wallet"
    );
}

#[test]
fn invocation_handlers_do_not_require_auth_because_they_never_sign() {
    // Task 20: `invokefunction`/`invokescript` are read-only simulation, so
    // they stay public. If signing is ever added back to this module, the
    // handler must move behind `rpc_handlers![protected; ...]` instead.
    let handlers = RpcServerSmartContract::register_handlers();
    for name in ["invokefunction", "invokescript"] {
        let handler = find_handler(&handlers, name);
        assert!(
            !handler.descriptor().requires_auth(),
            "{name} is read-only simulation and must not advertise signing"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_unclaimed_gas_rejects_invalid_address() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let get_unclaimed_gas = find_handler(&handlers, "getunclaimedgas");

    let params = [Value::String("not-an-address".to_string())];
    let err = (get_unclaimed_gas.callback())(&server, &params).expect_err("invalid address");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_unclaimed_gas_returns_address_string() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let get_unclaimed_gas = find_handler(&handlers, "getunclaimedgas");

    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let params = [Value::String(address.clone())];
    let result = (get_unclaimed_gas.callback())(&server, &params).expect("unclaimed gas");

    let address_value = result
        .get("address")
        .and_then(Value::as_str)
        .expect("address");
    assert_eq!(address_value, address);

    let unclaimed = result
        .get("unclaimed")
        .and_then(Value::as_str)
        .expect("unclaimed");
    assert!(unclaimed.parse::<f64>().is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_zero_count() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    // R-7(a): count=0 used to only refresh the session TTL and let a client
    // hold the session forever without consuming any iterator item.
    let params = [
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(0)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("zero count");
    assert_invalid_params_data(&err, "Invalid iterator items count 0");
}

#[test]
fn stack_item_conversion_charges_and_enforces_response_budget() {
    let item = neo_vm::StackItem::from_int(1i64);

    // A conversion consumes budget shared by the whole response.
    let mut budget = helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    helpers::stack_item_to_json(&item, None, &mut budget).expect("first item fits");
    assert!(
        budget < helpers::DEFAULT_RESPONSE_BUDGET_BYTES,
        "every converted value must be charged against the budget"
    );

    // R-4: once the budget is exhausted the conversion fails instead of
    // materialising further (unbounded) JSON.
    let mut exhausted = 0usize;
    let err = helpers::stack_item_to_json(&item, None, &mut exhausted).expect_err("exhausted");
    assert!(
        err.message().contains("budget"),
        "unexpected message: {}",
        err.message()
    );
    assert_eq!(exhausted, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn store_session_enforces_per_client_quota() {
    let config = RpcServerConfig {
        session_enabled: true,
        max_sessions: 10,
        max_sessions_per_client: 1,
        ..Default::default()
    };
    let server = make_server(config);
    let new_session = || {
        Session::new(
            server.system(),
            vec![OpCode::RET.byte()],
            None,
            None,
            100_000_000,
            None,
        )
        .expect("session")
    };

    server
        .store_session_for_client(new_session(), Some("10.0.0.1"))
        .expect("first session for client");
    let err = server
        .store_session_for_client(new_session(), Some("10.0.0.1"))
        .expect_err("per-client quota");
    assert_eq!(err.code(), -609);
    server
        .store_session_for_client(new_session(), Some("10.0.0.2"))
        .expect("quota is per client");
}

#[test]
fn notification_state_is_the_json_of_one_array_stack_item() {
    let sender = [0x11u8; 20];
    let notification = neo_vm::NotifyEventArgs::new_with_optional_container(
        None,
        UInt160::zero(),
        "Transfer".to_string(),
        vec![
            neo_vm::StackItem::from_byte_string(sender.to_vec()),
            neo_vm::StackItem::from_int(5u8),
        ],
    );

    let mut budget = super::helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    let json = super::helpers::notification_to_json(&notification, None, &mut budget)
        .expect("notification");

    // The canonical wire form every node emits and every client model reads.
    assert_eq!(json["state"]["type"], "Array");
    assert_eq!(json["state"]["value"][0]["type"], "ByteString");
    assert_eq!(json["state"]["value"][1]["value"], "5");
    assert_eq!(json["eventname"], "Transfer");

    // The node's own client model decodes it.
    let token = neo_json::JToken::parse(&json.to_string(), 128).expect("token");
    let parsed = neo_rpc_client::models::RpcNotifyEventArgs::from_json(
        token.as_object().expect("object"),
        &ProtocolSettings::default_settings(),
    )
    .expect("the node's client model reads the node's own notification");
    assert_eq!(parsed.event_name, "Transfer");

    // The Array wrapper is part of the response and is charged like its items.
    let mut budget = 0;
    assert!(super::helpers::notification_to_json(&notification, None, &mut budget).is_err());
}
