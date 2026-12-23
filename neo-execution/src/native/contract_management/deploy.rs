//!
//! deploy.rs - Contract deployment for ContractManagement
//!
//! Migrated from `neo-core/src/smart_contract/native/contract_management/deploy.rs`.
//! `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`,
//! `crate::script_validation` → `neo_vm` (thin re-export in neo-core),
//! `crate::smart_contract::call_flags::CallFlags` → `neo_primitives::CallFlags`,
//! `crate::smart_contract::manifest::*` → `crate::manifest::*`,
//! `crate::smart_contract::native::security_fixes::*` → `crate::native::security_fixes::*`.
//!

use super::*;
use crate::manifest::contract_manifest::MAX_MANIFEST_LENGTH;
use crate::native::security_fixes::{PermissionValidator, SafeArithmetic};
use neo_protocol::Hardfork;
use neo_vm::validate_script;

impl ContractManagement {
    /// Deploys a new contract
    pub fn deploy(
        &self,
        engine: &mut ApplicationEngine,
        nef_file: Vec<u8>,
        manifest_bytes: Vec<u8>,
        data: Vec<u8>,
    ) -> Result<ContractState> {
        self.deploy_with_vm(engine, None, nef_file, manifest_bytes, data)
    }

    /// Variant of [`Self::deploy`] accepting the active scoped
    /// [`neo_vm::ExecutionEngine`] when invoked from inside a host syscall.
    pub(super) fn deploy_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        nef_file: Vec<u8>,
        manifest_bytes: Vec<u8>,
        data: Vec<u8>,
    ) -> Result<ContractState> {
        self.deploy_with_vm_and_data_item(engine, vm, nef_file, manifest_bytes, data, None)
    }

    pub(super) fn deploy_with_vm_and_data_item(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        nef_file: Vec<u8>,
        manifest_bytes: Vec<u8>,
        data: Vec<u8>,
        data_override: Option<&StackItem>,
    ) -> Result<ContractState> {
        // C# v3.11.3: metadata requires States | AllowNotify; post-Aspidochelone requires CallFlags.All.
        if engine.is_hardfork_enabled(Hardfork::HfAspidochelone)
            && let Ok(flags) = engine.get_current_call_flags()
            && !flags.contains(neo_primitives::CallFlags::ALL)
        {
            return Err(Error::invalid_operation(format!(
                "Cannot call Deploy with the flag {flags:?}."
            )));
        }

        // Require Transaction container (matching C# `engine.ScriptContainer is Transaction tx`,
        // which does not read `tx.Sender` until after charging deployment fee and validating NEF/manifest).
        if !engine.has_transaction_container() {
            return Err(Error::invalid_operation(
                "Deploy must be invoked by a transaction",
            ));
        }

        // 3. Reject empty NEF / manifest before charging deployment fee
        if nef_file.is_empty() {
            return Err(Error::invalid_argument(
                "NEF file length cannot be zero".to_string(),
            ));
        }
        if manifest_bytes.is_empty() {
            return Err(Error::invalid_argument(
                "Manifest length cannot be zero".to_string(),
            ));
        }

        let nef_len = nef_file.len();
        let manifest_len = manifest_bytes.len();
        let payload_size = SafeArithmetic::check_add_overflow(nef_len, manifest_len)
            .map_err(|e| Error::invalid_argument(format!("Payload size overflow: {e}")))?;

        // 4. Charge max(storage_price * (nef.len() + manifest.len()), minimum_deployment_fee)
        //    BEFORE NEF deserialization, manifest parsing, script validation, or duplicate/block checks.
        let snapshot = engine.snapshot_cache();
        let deployment_fee = self.get_minimum_deployment_fee_from_snapshot(snapshot.as_ref())?;
        let storage_fee =
            SafeArithmetic::check_mul_overflow(engine.storage_price() as u64, payload_size as u64)
                .map_err(|e| {
                    Error::invalid_argument(format!("Storage fee calculation overflow: {e}"))
                })?;
        let minimum_fee = u64::try_from(deployment_fee.max(0)).unwrap_or(0);
        let fee_to_charge = storage_fee.max(minimum_fee);
        PermissionValidator::validate_range(fee_to_charge, 0, u64::MAX / 2, "Deployment fee")
            .map_err(|e| Error::invalid_argument(format!("Invalid deployment fee: {e}")))?;
        if fee_to_charge > 0 {
            engine.charge_execution_fee(fee_to_charge)?;
        }

        if manifest_bytes.len() > MAX_MANIFEST_LENGTH {
            return Err(Error::invalid_argument(
                "Manifest exceeds maximum allowed length".to_string(),
            ));
        }

        // 5. Parse and validate NEF file (matches C# `nefFile.AsSerializable<NefFile>()`, which ignores trailing bytes)
        let mut reader = MemoryReader::new(&nef_file);
        let nef = <NefFile as neo_primitives::codec::Serializable>::deserialize(&mut reader)
            .map_err(|e| Error::serialization(format!("Invalid NEF file: {e}")))?;

        Self::validate_nef_file(&nef)?;

        // 6. Parse and validate manifest using C# ContractManifest.Parse semantics
        let manifest = ContractManifest::parse_bytes(&manifest_bytes)?;

        // C# parses deploy manifests with `LegacyContractPermissionDescriptorComparer`
        // until `HF_Huyao`, so the duplicate rule below is height dependent.
        Self::validate_manifest(&manifest, !engine.is_hardfork_enabled(Hardfork::HfHuyao))?;

        // Neo v3.11.6 (PR #4815): `ContractManagement.Deploy` always validates scripts strictly.
        let script = validate_script(&nef.script, true)
            .map_err(|e| Error::invalid_data(format!("Invalid contract script: {e}")))?;
        Self::validate_script_and_abi(&script, &manifest.abi)?;

        // Resolve sender right where C# evaluates `tx.Sender` -> `Signers[0].Account`.
        let sender = engine.get_transaction_sender().ok_or_else(|| {
            Error::invalid_operation("Deploy transaction must have at least one signer")
        })?;

        // Calculate contract hash
        let contract_hash = Self::calculate_contract_hash(&sender, nef.checksum, &manifest.name);
        Self::validate_manifest_groups(&manifest, &contract_hash)?;
        Self::validate_manifest_serialization(&manifest, engine.execution_limits())?;

        // Ensure hash is not blocked by policy
        let policy = PolicyContract::new();
        if policy
            .is_blocked_snapshot(snapshot.as_ref(), &contract_hash)
            .map_err(|e| Error::native_contract(e.to_string()))?
        {
            return Err(Error::invalid_operation(
                "Contract hash is blocked".to_string(),
            ));
        }

        // Check if contract already exists in the current execution snapshot
        if Self::get_contract_from_snapshot(snapshot.as_ref(), &contract_hash)?.is_some() {
            return Err(Error::invalid_operation(
                "Contract already exists".to_string(),
            ));
        }

        // Allocate the next contract ID from the current snapshot (matching C# ContractManagement.Deploy).
        let context = engine.get_native_storage_context(&self.hash)?;
        let contract_id = match engine.get_storage_item(&context, &[PREFIX_NEXT_AVAILABLE_ID]) {
            Some(bytes) => Self::decode_storage_i32(&bytes)
                .ok_or_else(|| Error::invalid_data("Invalid next contract ID in storage"))?,
            None => 1,
        };
        let next_id = contract_id
            .checked_add(1)
            .ok_or_else(|| Error::invalid_operation("Contract ID overflow"))?;

        // Create contract state
        let contract = ContractState::new(contract_id, contract_hash, nef, manifest);

        // Serialize contract state for persistence
        let contract_bytes = Self::serialize_contract_state(&contract)?;
        let contract_hash_bytes = contract_hash.as_bytes();
        let next_id_bytes = Self::encode_storage_i32(next_id);

        // Persist contract metadata in native storage so it survives engine reloads
        // and rolls back atomically on transaction fault.
        // NOTE: contract_count is NOT persisted — C# derives it at runtime.
        engine.put_storage_item(
            &context,
            &Self::contract_storage_key(&contract_hash),
            &contract_bytes,
        )?;
        engine.put_storage_item(
            &context,
            &Self::contract_id_storage_key(contract_id),
            contract_hash_bytes.as_ref(),
        )?;
        engine.put_storage_item(&context, &[PREFIX_NEXT_AVAILABLE_ID], &next_id_bytes)?;
        engine.put_contract_cache(contract_hash, contract.clone());

        // Call contract's _deploy(data, update) method if it matches exact arity (2 parameters).
        if contract
            .manifest
            .abi
            .get_method_ref(
                neo_primitives::ContractBasicMethod::DEPLOY,
                neo_primitives::ContractBasicMethod::DEPLOY_P_COUNT as usize,
            )
            .is_some()
        {
            self.invoke_deploy_hook_with_vm(
                engine,
                vm,
                &contract_hash,
                &data,
                data_override,
                false,
            )?;
        }

        // Emit Deploy event
        engine.emit_notification(&self.hash, "Deploy", &[contract_hash.to_bytes()])?;

        Ok(contract)
    }
}
