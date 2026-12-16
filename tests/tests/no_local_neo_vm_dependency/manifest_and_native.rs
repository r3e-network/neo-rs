#[allow(unused_imports)]
use super::common::*;

#[test]
fn contract_group_projects_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let contract_group =
        fs::read_to_string(workspace.join("neo-smart-contract/src/manifest/contract_group.rs"))
            .unwrap();

    assert!(
        contract_group.contains("use neo_vm::StackValue;"),
        "ContractGroup should import neo_vm::StackValue directly for manifest projection"
    );
    assert!(
        contract_group.contains("pub fn to_stack_value(&self) -> StackValue"),
        "ContractGroup should expose a direct StackValue projection"
    );
    assert!(
        contract_group
            .contains("pub fn try_from_stack_value(stack_value: StackValue) -> Result<Self>"),
        "ContractGroup should parse direct StackValue inputs before adapting local StackItem"
    );
    assert!(
        contract_group.contains("StackItem::try_from(self.to_stack_value())"),
        "ContractGroup::to_stack_item should adapt from direct StackValue"
    );
    assert!(
        contract_group.contains("StackValue::try_from(stack_item)"),
        "ContractGroup::from_stack_item should adapt into StackValue first"
    );
    assert!(
        contract_group.contains("StackValue::try_from(stack_item.clone())"),
        "ContractGroup::try_from_stack_item_value should adapt borrowed local StackItems \
         into StackValue before parsing"
    );
    for local_builder in [
        "StackItem::from_struct",
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !contract_group.contains(local_builder),
            "ContractGroup should not hand-build stack-item shapes with {local_builder}; build \
             neo_vm::StackValue first"
        );
    }
}

#[test]
fn contract_abi_projects_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let contract_abi =
        read_source(workspace.join("neo-smart-contract/src/manifest/contract_abi.rs"));

    assert!(
        contract_abi.contains("use neo_vm::StackValue;"),
        "ContractAbi should import neo_vm::StackValue directly for manifest projection"
    );
    assert!(
        contract_abi.contains("pub fn to_stack_value(&self) -> StackValue"),
        "ContractAbi should expose a direct StackValue projection"
    );
    assert!(
        contract_abi.contains(
            "pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError>"
        ),
        "ContractAbi should parse direct StackValue inputs before adapting local StackItem"
    );
    assert!(
        contract_abi.contains("self.method_dictionary = None;"),
        "ContractAbi::from_stack_value should invalidate the method cache after replacing methods"
    );
    assert!(
        contract_abi.contains("impl_interoperable!("),
        "ContractAbi should bridge Interoperable through the shared impl_interoperable! \
         adapter instead of hand-writing the StackValue hop"
    );
    assert_shared_interoperable_adapter(&workspace);
    for local_builder in ["StackItem::from_struct", "StackItem::from_array"] {
        assert!(
            !contract_abi.contains(local_builder),
            "ContractAbi should not hand-build stack-item shapes with {local_builder}; build \
             neo_vm::StackValue first"
        );
    }
}

#[test]
fn contract_manifest_and_state_project_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let manifest =
        fs::read_to_string(workspace.join("neo-smart-contract/src/manifest/contract_manifest.rs"))
            .unwrap();
    let contract_state = read_source(workspace.join("neo-smart-contract/src/contract_state.rs"));

    assert!(
        manifest.contains("use neo_vm::StackValue;"),
        "ContractManifest should import neo_vm::StackValue directly for metadata projection"
    );
    assert!(
        manifest.contains("pub fn to_stack_value(&self) -> StackValue"),
        "ContractManifest should expose a direct StackValue projection"
    );
    assert!(
        manifest.contains("pub fn from_stack_value(&mut self, stack_value: StackValue)"),
        "ContractManifest should parse direct StackValue inputs before adapting local StackItem"
    );
    assert!(
        manifest.contains("impl_interoperable!("),
        "ContractManifest should bridge Interoperable through the shared \
         impl_interoperable! adapter instead of hand-writing the StackValue hop"
    );
    for local_builder in [
        "StackItem::from_struct",
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_bool",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !manifest.contains(local_builder),
            "ContractManifest should not hand-build stack-item shapes with {local_builder}; \
             build neo_vm::StackValue first"
        );
    }

    assert!(
        contract_state.contains("use neo_vm::StackValue;"),
        "ContractState should import neo_vm::StackValue directly for metadata projection"
    );
    assert!(
        contract_state.contains("pub fn to_stack_value(&self) -> StackValue"),
        "ContractState should expose a direct StackValue projection"
    );
    assert!(
        contract_state.contains("pub fn from_stack_value(&mut self, stack_value: StackValue)"),
        "ContractState should parse direct StackValue inputs before adapting local StackItem"
    );
    assert!(
        contract_state.contains("self.manifest.to_stack_value()")
            && contract_state.contains("manifest.from_stack_value(items[4].clone())"),
        "ContractState should compose ContractManifest through StackValue, not local StackItem"
    );
    assert!(
        contract_state.contains("impl_interoperable!("),
        "ContractState should bridge Interoperable through the shared \
         impl_interoperable! adapter instead of hand-writing the StackValue hop"
    );
    assert_shared_interoperable_adapter(&workspace);
    for local_builder in [
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !contract_state.contains(local_builder),
            "ContractState should not hand-build stack-item shapes with {local_builder}; \
             build neo_vm::StackValue first"
        );
    }
}

#[test]
fn contract_management_persisted_contract_state_uses_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let source = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/contract_management/mod.rs"),
    )
    .unwrap();
    let storage_write_section = source
        .split("pub(super) fn serialize_contract_state")
        .nth(1)
        .and_then(|tail| tail.split("pub fn deserialize_contract_state").next())
        .expect("contract-management ContractState storage write section");
    let storage_read_section = source
        .split("pub fn deserialize_contract_state")
        .nth(1)
        .and_then(|tail| tail.split("fn invoke_deploy_hook").next())
        .expect("contract-management ContractState storage read section");

    assert!(
        source.contains("use neo_vm::StackValue;")
            || source.contains("use neo_vm::{ExecutionEngineLimits, StackValue};"),
        "ContractManagement persisted ContractState storage should import neo_vm::StackValue"
    );
    assert!(
        (storage_write_section.contains("contract.to_stack_value()")
            && storage_write_section.contains("BinarySerializer::serialize_stack_value"))
            || storage_write_section.contains(".serialize_binary_stack_value("),
        "ContractManagement persisted ContractState writes should serialize direct StackValue"
    );
    assert!(
        storage_read_section.contains("BinarySerializer::deserialize_stack_value(bytes)")
            && storage_read_section.contains("contract.from_stack_value(value)"),
        "ContractManagement persisted ContractState reads should deserialize direct StackValue"
    );
    assert!(
        !storage_write_section.contains("contract.to_stack_item()")
            && !storage_write_section.contains("BinarySerializer::serialize("),
        "ContractManagement persisted ContractState writes should not bounce through StackItem"
    );
    assert!(
        !storage_read_section.contains("BinarySerializer::deserialize(bytes")
            && !storage_read_section.contains("contract_state_from_stack_item")
            && !source.contains("fn contract_state_from_stack_item"),
        "ContractManagement persisted ContractState reads should not parse through local StackItem"
    );
}

#[test]
fn contract_management_manifest_validation_uses_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let source = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/contract_management/validation.rs"),
    )
    .unwrap();
    let validation_section = source
        .split("pub(super) fn validate_manifest_serialization")
        .nth(1)
        .and_then(|tail| tail.split("pub(super) fn validate_script_and_abi").next())
        .expect("contract-management manifest serialization validation section");

    assert!(
        validation_section.contains("BinarySerializer::serialize_stack_value")
            && validation_section.contains("manifest.to_stack_value()"),
        "ContractManagement manifest validation should serialize ContractManifest through direct \
         neo_vm::StackValue projection"
    );
    assert!(
        !validation_section.contains("manifest.to_stack_item()")
            && !validation_section.contains("BinarySerializer::serialize(")
            && !source.contains("use crate::smart_contract::interoperable::Interoperable;"),
        "ContractManagement manifest validation should not bounce through local StackItem or \
         Interoperable"
    );
}

#[test]
fn native_pure_data_states_project_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();

    let transaction_state =
        fs::read_to_string(workspace.join("neo-native-contracts/src/native/transaction_state.rs"))
            .unwrap();
    assert!(
        transaction_state.contains("use neo_vm::StackValue;")
            || transaction_state.contains("use neo_vm::{StackValue, VmState as VMState};"),
        "TransactionState should import neo_vm::StackValue directly for native data projection"
    );
    assert!(
        transaction_state.contains("pub fn to_stack_value(&self) -> StackValue"),
        "TransactionState should expose a direct StackValue projection"
    );
    assert!(
        transaction_state.contains(
            "pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError>"
        ),
        "TransactionState should parse direct StackValue inputs"
    );
    assert!(
        !transaction_state.contains("use crate::smart_contract::interoperable::Interoperable")
            && !transaction_state.contains("impl Interoperable for TransactionState")
            && !transaction_state.contains("from_stack_item")
            && !transaction_state.contains("to_stack_item")
            && !transaction_state.contains("StackItem::try_from")
            && !transaction_state.contains("StackValue::try_from(stack_item)"),
        "TransactionState is pure persisted ledger data and should use StackValue directly, \
         without local StackItem adapters"
    );
    for local_builder in [
        "StackItem::from_struct",
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !transaction_state.contains(local_builder),
            "TransactionState should not hand-build stack-item shapes with {local_builder}; build \
             neo_vm::StackValue first"
        );
    }

    let oracle_request =
        read_source(workspace.join("neo-native-contracts/src/native/oracle_request.rs"));
    let oracle_storage = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/oracle_contract/storage.rs"),
    )
    .unwrap();
    assert!(
        oracle_request.contains("use neo_vm::StackValue;"),
        "OracleRequest should import neo_vm::StackValue directly for native data projection"
    );
    assert!(
        oracle_request.contains("pub use neo_protocol::OracleRequest;")
            && !oracle_request.contains("pub struct OracleRequest"),
        "OracleRequest data must be the single neo-protocol definition, re-exported by the native \
         contract"
    );
    assert!(
        oracle_request.contains("pub trait OracleRequestStackProjection")
            && oracle_request.contains("fn to_stack_value(&self) -> StackValue")
            && oracle_request.contains(
                "fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError>"
            ),
        "OracleRequest should expose a direct StackValue projection from the native contract"
    );
    assert!(
        !oracle_request.contains("use crate::neo_vm::StackItem")
            && !oracle_request.contains("impl Interoperable for OracleRequest")
            && !oracle_request.contains("from_stack_item")
            && !oracle_request.contains("to_stack_item"),
        "OracleRequest is pure native request data and should not keep local StackItem adapters"
    );
    for local_builder in [
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_byte_string",
        "StackItem::null",
    ] {
        assert!(
            !oracle_request.contains(local_builder),
            "OracleRequest should not hand-build stack-item shapes with {local_builder}; build \
             neo_vm::StackValue first"
        );
    }
    let oracle_request_storage_section = oracle_storage
        .split("fn read_id_list")
        .next()
        .expect("Oracle request storage section");
    assert!(
        oracle_request_storage_section.contains("use neo_vm::StackValue;")
            && oracle_request_storage_section.contains("BinarySerializer::serialize_stack_value")
            && oracle_request_storage_section.contains("BinarySerializer::deserialize_stack_value")
            && oracle_request_storage_section.contains("OracleRequest::new(")
            && oracle_request_storage_section.contains(".to_stack_value()"),
        "Oracle request storage should serialize/deserialize direct neo_vm::StackValue \
         projections"
    );
    assert!(
        !oracle_request_storage_section.contains("BinarySerializer::serialize(&stack_item")
            && !oracle_request_storage_section.contains("let stack_item =")
            && !oracle_request_storage_section.contains("StackItem::from_array(vec![")
            && !oracle_request_storage_section
                .contains("StackItem::from_byte_string(request.original_tx_id.to_bytes())"),
        "Oracle request storage is pure persisted data and should not hand-build a local \
         StackItem array"
    );

    let trimmed_block =
        read_source(workspace.join("neo-native-contracts/src/native/trimmed_block.rs"));
    assert!(
        trimmed_block.contains("use neo_vm::StackValue;"),
        "TrimmedBlock should import neo_vm::StackValue directly for native data projection"
    );
    assert!(
        trimmed_block.contains("pub fn to_stack_value(&self) -> StackValue"),
        "TrimmedBlock should expose a direct StackValue projection"
    );
    assert!(
        trimmed_block.contains("StackItem::try_from(self.to_stack_value())"),
        "TrimmedBlock::to_stack_item should adapt from direct StackValue"
    );
    for local_builder in [
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !trimmed_block.contains(local_builder),
            "TrimmedBlock should not hand-build stack-item shapes with {local_builder}; build \
             neo_vm::StackValue first"
        );
    }

    let deposit_section =
        read_source(workspace.join("neo-native-contracts/src/native/notary/deposit.rs"));
    assert!(
        deposit_section.contains("use neo_vm::StackValue;"),
        "Notary Deposit should import neo_vm::StackValue directly for native data projection"
    );
    assert!(
        deposit_section.contains("pub fn to_stack_value(&self) -> StackValue")
            && deposit_section.contains("pub fn from_stack_value")
            && deposit_section.contains("stack_value: StackValue"),
        "Notary Deposit should expose direct StackValue projection and parsing"
    );
    assert!(
        !deposit_section.contains("impl Interoperable for Deposit")
            && !deposit_section.contains("from_stack_item")
            && !deposit_section.contains("to_stack_item"),
        "Notary Deposit uses custom persisted encoding and should not keep local StackItem \
         adapters"
    );

    let hash_index_state =
        fs::read_to_string(workspace.join("neo-native-contracts/src/native/hash_index_state.rs"))
            .unwrap();
    assert!(
        hash_index_state.contains("use neo_vm::StackValue;"),
        "HashIndexState should import neo_vm::StackValue directly for native data projection"
    );
    assert!(
        hash_index_state.contains("pub fn to_stack_value(&self) -> StackValue")
            && hash_index_state.contains("pub fn from_stack_value"),
        "HashIndexState should expose direct StackValue projection and parsing"
    );
    assert!(
        !hash_index_state.contains("use crate::neo_vm::StackItem")
            && !hash_index_state.contains("impl Interoperable for HashIndexState")
            && !hash_index_state.contains("from_stack_item")
            && !hash_index_state.contains("to_stack_item"),
        "HashIndexState is pure ledger data and should not keep local StackItem adapters"
    );

    let account_state =
        read_source(workspace.join("neo-native-contracts/src/native/account_state.rs"));
    let gas_token = read_source(workspace.join("neo-native-contracts/src/native/gas_token/mod.rs"));
    assert!(
        account_state.contains("use neo_vm::StackValue;"),
        "native AccountState should import neo_vm::StackValue directly for native data \
         projection"
    );
    assert!(
        account_state.contains("pub fn to_stack_value(&self) -> StackValue")
            && account_state.contains("pub fn from_stack_value"),
        "native AccountState should expose direct StackValue projection and parsing"
    );
    assert!(
        !account_state.contains("use crate::neo_vm::StackItem")
            && !account_state.contains("impl Interoperable for AccountState")
            && !account_state.contains("from_stack_item")
            && !account_state.contains("to_stack_item"),
        "native AccountState is pure persisted GAS data and should not keep local StackItem \
         adapters"
    );
    assert!(
        gas_token.contains("BinarySerializer::deserialize_stack_value(bytes.as_ref())")
            && gas_token.contains("state.from_stack_value(stack_value)")
            && !gas_token.contains("state.from_stack_item(stack_item)"),
        "GAS account state reads should deserialize directly into neo_vm::StackValue"
    );
    assert!(
        (gas_token.contains("BinarySerializer::serialize_stack_value")
            || gas_token.contains("serialize_stack_value_native(&state.to_stack_value())"))
            && gas_token.contains("&state.to_stack_value()")
            && !gas_token.contains("&state.to_stack_item()?"),
        "GAS account state writes should serialize direct StackValue projections"
    );

    let policy_contract = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/policy_contract/mod.rs"),
    )
    .unwrap();
    let policy_whitelist_section = policy_contract
        .split("/// Whitelisted fee contract info.")
        .nth(1)
        .and_then(|tail| tail.split("/// The Policy native contract.").next())
        .expect("Policy WhitelistedContract section");
    assert!(
        policy_contract.contains("use neo_vm::StackValue;")
            || policy_contract.contains("use neo_vm::{ExecutionEngineLimits, StackValue};"),
        "Policy WhitelistedContract should import neo_vm::StackValue directly for \
         native policy data projection"
    );
    assert!(
        policy_contract.contains("pub fn to_stack_value(&self) -> StackValue"),
        "Policy WhitelistedContract should expose a direct StackValue projection"
    );
    assert!(
        policy_contract
            .contains("pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<()>"),
        "Policy WhitelistedContract should parse direct StackValue inputs before adapting \
         local StackItem"
    );
    assert!(
        !policy_whitelist_section.contains("impl Interoperable for WhitelistedContract")
            && !policy_whitelist_section.contains("from_stack_item")
            && !policy_whitelist_section.contains("to_stack_item")
            && !policy_whitelist_section.contains("StackItem::try_from"),
        "Policy WhitelistedContract is pure persisted policy data and should not keep local \
         StackItem adapters"
    );
    for local_builder in [
        "StackItem::from_struct",
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !policy_contract.contains(local_builder),
            "Policy WhitelistedContract should not hand-build stack-item shapes with \
             {local_builder}; build neo_vm::StackValue first"
        );
    }
}

#[test]
fn policy_whitelist_storage_uses_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let policy_contract = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/policy_contract/mod.rs"),
    )
    .unwrap();
    let setters = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/policy_contract/setters.rs"),
    )
    .unwrap();
    let snapshot = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/policy_contract/snapshot.rs"),
    )
    .unwrap();
    let set_section = setters
        .split("pub(super) fn set_whitelist_fee_contract")
        .nth(1)
        .and_then(|tail| {
            tail.split("pub(super) fn remove_whitelist_fee_contract")
                .next()
        })
        .expect("policy whitelist setter section");
    let clean_section = setters
        .split("pub(crate) fn clean_whitelist")
        .nth(1)
        .expect("policy whitelist clean section");
    let snapshot_section = snapshot
        .split("pub fn get_whitelisted_fee")
        .nth(1)
        .expect("policy whitelist snapshot reader section");

    assert!(
        policy_contract.contains("fn serialize_whitelisted_contract")
            && policy_contract.contains("BinarySerializer::serialize_stack_value")
            && policy_contract.contains("whitelisted.to_stack_value()"),
        "Policy whitelist storage writes should serialize direct StackValue projections"
    );
    assert!(
        policy_contract.contains("fn deserialize_whitelisted_contract")
            && policy_contract.contains("BinarySerializer::deserialize_stack_value(bytes)")
            && policy_contract.contains("whitelist.from_stack_value(stack_value)"),
        "Policy whitelist storage reads should deserialize direct StackValue projections"
    );
    assert!(
        set_section.contains("Self::serialize_whitelisted_contract(&whitelisted)")
            && !set_section.contains("whitelisted.to_stack_item()")
            && !set_section.contains("BinarySerializer::serialize("),
        "Policy setWhitelistFeeContract should not persist through local StackItem"
    );
    assert!(
        clean_section.contains("Self::deserialize_whitelisted_contract(&bytes)")
            && !clean_section.contains("BinarySerializer::deserialize(")
            && !clean_section.contains("from_stack_item(stack_item)"),
        "Policy clean_whitelist should not read persisted whitelist entries through local StackItem"
    );
    assert!(
        snapshot_section.contains("Self::deserialize_whitelisted_contract(&bytes)")
            && !snapshot_section.contains("BinarySerializer::deserialize(")
            && !snapshot_section.contains("from_stack_item(stack_item)"),
        "Policy get_whitelisted_fee should not read persisted whitelist entries through local \
         StackItem"
    );
}

#[test]
fn neo_token_states_project_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let types = read_source(workspace.join("neo-native-contracts/src/native/neo_token/types.rs"));
    let native_impl = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/neo_token/native_impl.rs"),
    )
    .unwrap();
    let governance = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/neo_token/governance.rs"),
    )
    .unwrap();
    let nep17 = read_source(workspace.join("neo-native-contracts/src/native/neo_token/nep17.rs"));
    let native_account_projection = native_impl
        .split("impl NativeContract for NeoToken")
        .next()
        .expect("NeoAccountState helper section");

    assert!(
        types.contains("use neo_vm::StackValue;"),
        "NeoToken state structs should import neo_vm::StackValue directly for native \
         data projection"
    );
    assert!(
        types
            .matches("pub(super) fn to_stack_value(&self) -> StackValue")
            .count()
            >= 2,
        "NeoAccountState and CandidateState should expose direct StackValue projections"
    );
    assert!(
        types
            .matches("pub(super) fn from_stack_value(value: StackValue) -> Result<Self, String>")
            .count()
            >= 2,
        "NeoAccountState and CandidateState should parse direct StackValue inputs before \
         adapting local StackItem"
    );
    assert!(
        !types.contains("from_stack_item(item: StackItem)")
            && !types.contains("to_stack_item(&self) -> StackItem")
            && !native_impl.contains("to_stack_item(&self) -> StackItem"),
        "NeoToken pure persisted state should not keep local StackItem adapters once storage \
         reads/writes use direct StackValue projections"
    );
    assert!(
        types.contains("BinarySerializer::deserialize_stack_value(bytes)")
            && !types.contains("BinarySerializer::deserialize(bytes"),
        "NeoToken persisted state reads should deserialize directly into neo_vm::StackValue"
    );
    for (name, source) in [
        ("native_impl.rs", native_impl.as_str()),
        ("governance.rs", governance.as_str()),
        ("nep17.rs", nep17.as_str()),
    ] {
        assert!(
            (source.contains("BinarySerializer::serialize_stack_value")
                || source.contains("serialize_stack_value_native(&state.to_stack_value())"))
                && source.contains("&state.to_stack_value()"),
            "{name} should serialize NeoToken persisted state from direct StackValue projections"
        );
        assert!(
            !source.contains("BinarySerializer::serialize(&state.to_stack_item()")
                && !source.contains("BinarySerializer::serialize(&stack_item"),
            "{name} should not serialize NeoToken persisted state through local StackItem"
        );
    }
    for local_builder in [
        "StackItem::from_struct",
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_bool",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !types.contains(local_builder) && !native_account_projection.contains(local_builder),
            "NeoToken state projections should not hand-build stack-item shapes with \
             {local_builder}; build neo_vm::StackValue first"
        );
    }
}

#[test]
fn neo_token_committee_payloads_use_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let committee =
        read_source(workspace.join("neo-native-contracts/src/native/neo_token/committee.rs"));
    let governance =
        read_source(workspace.join("neo-native-contracts/src/native/neo_token/governance.rs"));

    assert!(
        committee.contains("BinarySerializer::deserialize_stack_value(&bytes)")
            && committee.contains("decode_committee_stack_value")
            && committee.contains("decode_committee_with_votes_value"),
        "NeoToken committee cache reads should deserialize direct neo_vm::StackValue payloads"
    );
    assert!(
        committee.contains("StackValue::Array")
            && committee.contains("StackValue::Struct")
            && committee.contains("StackValue::ByteString")
            && committee.contains("StackValue::BigInteger")
            && (committee.contains("BinarySerializer::serialize_stack_value")
                || committee.contains("serialize_stack_value_native")),
        "NeoToken committee cache writes should serialize direct StackValue arrays"
    );
    for local_path in [
        "BinarySerializer::deserialize(&bytes",
        "BinarySerializer::serialize(&array",
        "decode_committee_stack_item",
        "decode_committee_with_votes(stack_item)",
        "StackItem::from_struct",
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !committee.contains(local_path),
            "NeoToken committee cache should not use local StackItem path {local_path}"
        );
    }

    for method in [
        "pub(super) fn get_candidates",
        "pub(super) fn get_committee",
        "pub(super) fn get_next_block_validators",
    ] {
        let section = governance
            .split(method)
            .nth(1)
            .and_then(|tail| tail.split("\n    pub(super) fn ").next())
            .expect("NeoToken governance method section");
        assert!(
            section.contains("StackValue::Array")
                && (section.contains("BinarySerializer::serialize_stack_value")
                    || section.contains("serialize_stack_value_native(")),
            "{method} should serialize its ABI result through neo_vm::StackValue"
        );
        assert!(
            !section.contains("StackItem::from_array")
                && !section.contains("StackItem::from_struct")
                && !section.contains("StackItem::from_byte_string")
                && !section.contains("StackItem::from_int")
                && !section.contains("BinarySerializer::serialize(&array"),
            "{method} should not hand-build local StackItem result payloads"
        );
    }
}

#[test]
fn token_management_states_project_through_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let source =
        read_source(workspace.join("neo-native-contracts/src/native/token_management/state.rs"));
    // Wave 11 moved the shared balance-only AccountState (also persisted by
    // GasToken) next to the native contracts; its projections count together
    // with the TokenManagement-local ones.
    let account_state =
        read_source(workspace.join("neo-native-contracts/src/native/account_state.rs"));
    let storage =
        read_source(workspace.join("neo-native-contracts/src/native/token_management/storage.rs"));
    let state_section = source.as_str();

    assert!(
        source.contains("use neo_vm::StackValue;"),
        "TokenManagement state structs should import neo_vm::StackValue directly for \
         native data projection"
    );
    let combined = format!("{source}{account_state}");
    assert!(
        combined
            .matches("pub fn to_stack_value(&self) -> StackValue")
            .count()
            >= 3,
        "TokenState, AccountState, and NFTState should expose direct StackValue projections"
    );
    assert!(
        combined
            .matches(
                "pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError>"
            )
            .count()
            >= 3,
        "TokenState, AccountState, and NFTState should parse direct StackValue inputs before \
         adapting local StackItem"
    );
    assert!(
        source.matches("impl_state_interoperable!(").count() >= 3,
        "TokenState, AccountState, and NFTState should bridge Interoperable through the \
         shared impl_state_interoperable! adapter"
    );
    assert!(
        source.contains("let stack_value = stack_item_to_stack_value(stack_item, $context)")
            && source.contains("stack_value_to_stack_item(self.to_stack_value(), $context)"),
        "the shared token-management adapter should hop through StackValue before parsing"
    );
    assert!(
        storage.contains("BinarySerializer::deserialize_stack_value_with_limits"),
        "TokenManagement persisted state reads should deserialize directly into \
         neo_vm::StackValue"
    );
    assert!(
        storage.contains("BinarySerializer::serialize_stack_value"),
        "TokenManagement persisted state writes should serialize direct StackValue projections"
    );
    assert!(
        !storage.contains("BinarySerializer::deserialize("),
        "TokenManagement should not deserialize persisted state through local StackItem"
    );
    assert!(
        !storage.contains(".to_stack_item()?"),
        "TokenManagement should not bounce persisted state writes through local StackItem callers"
    );
    for local_builder in [
        "StackItem::from_struct",
        "StackItem::from_array",
        "StackItem::from_int",
        "StackItem::from_bool",
        "StackItem::from_byte_string",
    ] {
        assert!(
            !state_section.contains(local_builder),
            "TokenManagement state projections should not hand-build stack-item shapes with \
             {local_builder}; build neo_vm::StackValue first"
        );
    }
}

#[test]
fn role_management_designated_nodes_storage_uses_neo_vm_rs_stack_value() {
    let workspace = workspace_root();
    let source = fs::read_to_string(
        workspace.join("neo-native-contracts/src/native/role_management/storage.rs"),
    )
    .unwrap();
    let serialization_section = source
        .split("/// Serializes public keys to bytes")
        .nth(1)
        .and_then(|tail| tail.split("/// Parses public keys from bytes").next())
        .expect("role-management public-key serialization section");
    let parsing_section = source
        .split("/// Parses public keys from bytes")
        .nth(1)
        .expect("role-management public-key parsing section");

    assert!(
        source.contains("use neo_vm::StackValue;"),
        "RoleManagement persisted designated-node payloads should import neo_vm::StackValue"
    );
    assert!(
        serialization_section.contains("StackValue::Array")
            && serialization_section.contains("StackValue::ByteString")
            && serialization_section.contains("BinarySerializer::serialize_stack_value"),
        "RoleManagement public-key storage writes should serialize direct StackValue arrays"
    );
    assert!(
        parsing_section.contains("BinarySerializer::deserialize_stack_value(data)")
            && parsing_section.contains("StackValue::Array")
            && parsing_section.contains("to_byte_string_bytes()"),
        "RoleManagement public-key storage reads should deserialize direct StackValue arrays"
    );
    assert!(
        !serialization_section.contains("StackItem::from_array")
            && !serialization_section.contains("StackItem::from_byte_string")
            && !serialization_section.contains("BinarySerializer::serialize(&array"),
        "RoleManagement public-key storage writes should not hand-build local StackItem arrays"
    );
    assert!(
        !parsing_section.contains("BinarySerializer::deserialize(data")
            && !parsing_section.contains("StackItem::Array")
            && !parsing_section.contains(".as_bytes()"),
        "RoleManagement public-key storage reads should not parse through local StackItem"
    );
}

#[test]
fn script_builder_does_not_return_local_script_objects() {
    let workspace = workspace_root();
    let script_builder = read_source(workspace.join("neo-vm/src/script_builder.rs"));
    assert!(!workspace.join("neo-core/src/script_builder.rs").exists());
    assert!(script_builder.contains("pub fn to_array(&self) -> Vec<u8>"));

    assert!(
        !script_builder.contains("use crate::neo_vm::script::Script")
            && !script_builder.contains("pub fn to_script")
            && !script_builder.contains("Script::new_relaxed"),
        "ScriptBuilder should return script bytes only; callers that need the local VM \
         runtime can construct neo_vm::Script explicitly at that boundary"
    );
}
