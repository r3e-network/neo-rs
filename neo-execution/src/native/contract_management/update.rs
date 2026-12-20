//!
//! update.rs - Contract update for ContractManagement
//!
//! Migrated from `neo-core/src/smart_contract/native/contract_management/update.rs`.
//! Import adaptation:
//! - `crate::hardfork::Hardfork` -> `neo_protocol::Hardfork`
//! - `crate::script_validation` -> `neo_vm` (neo-core re-exported the VM module)
//! - `crate::smart_contract::call_flags::CallFlags` -> `neo_primitives::CallFlags`
//! - `crate::smart_contract::manifest::contract_manifest::MAX_MANIFEST_LENGTH`
//!   -> `crate::manifest::contract_manifest::MAX_MANIFEST_LENGTH`
//! - `crate::neo_primitives::codec::Serializable` -> `neo_primitives::codec::Serializable`
//!

use super::*;
use crate::manifest::contract_manifest::MAX_MANIFEST_LENGTH;
use neo_protocol::Hardfork;
use neo_vm::validate_script;

impl ContractManagement {
    /// Updates an existing contract
    pub fn update(
        &self,
        engine: &mut ApplicationEngine,
        nef_file: Option<Vec<u8>>,
        manifest_bytes: Option<Vec<u8>>,
        data: Vec<u8>,
    ) -> Result<()> {
        self.update_with_vm(engine, None, nef_file, manifest_bytes, data)
    }

    /// Variant of [`Self::update`] accepting the active scoped
    /// [`neo_vm::ExecutionEngine`] when invoked from inside a host syscall.
    pub(super) fn update_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        nef_file: Option<Vec<u8>>,
        manifest_bytes: Option<Vec<u8>>,
        data: Vec<u8>,
    ) -> Result<()> {
        self.update_with_vm_and_data_item(engine, vm, nef_file, manifest_bytes, data, None)
    }

    pub(super) fn update_with_vm_and_data_item(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        nef_file: Option<Vec<u8>>,
        manifest_bytes: Option<Vec<u8>>,
        data: Vec<u8>,
        data_override: Option<&StackItem>,
    ) -> Result<()> {
        // C# v3.11.3: metadata requires States | AllowNotify; post-Aspidochelone requires CallFlags.All.
        if engine.is_hardfork_enabled(Hardfork::HfAspidochelone)
            && let Ok(flags) = engine.get_current_call_flags()
            && !flags.contains(neo_primitives::CallFlags::ALL)
        {
            return Err(Error::invalid_operation(format!(
                "Cannot call Update with the flag {flags:?}."
            )));
        }

        if nef_file.is_none() && manifest_bytes.is_none() {
            return Err(Error::invalid_argument(
                "NEF file and manifest cannot both be empty".to_string(),
            ));
        }

        let nef_len = nef_file.as_ref().map_or(0, std::vec::Vec::len);
        let manifest_len = manifest_bytes.as_ref().map_or(0, std::vec::Vec::len);
        let payload_size = nef_len.saturating_add(manifest_len);
        if payload_size > 0 {
            let storage_fee = (engine.storage_price() as u64).saturating_mul(payload_size as u64);
            if storage_fee > 0 {
                engine.charge_execution_fee(storage_fee)?;
            }
        }

        // Get calling contract hash
        let contract_hash = engine
            .get_calling_script_hash()
            .ok_or_else(|| Error::invalid_operation("No calling context"))?;

        // Get existing contract from the execution snapshot
        let mut contract =
            Self::get_contract_from_snapshot(engine.snapshot_cache().as_ref(), &contract_hash)?
                .ok_or_else(|| Error::invalid_operation("Contract not found"))?;

        if contract.update_counter == u16::MAX {
            return Err(Error::invalid_operation(
                "The contract reached the maximum number of updates.".to_string(),
            ));
        }

        // Update NEF if provided
        if let Some(nef_bytes) = nef_file {
            if nef_bytes.is_empty() {
                return Err(Error::invalid_argument(
                    "NEF file length cannot be zero".to_string(),
                ));
            }
            let mut reader = MemoryReader::new(&nef_bytes);
            let nef = <NefFile as neo_primitives::codec::Serializable>::deserialize(&mut reader)
                .map_err(|e| Error::serialization(format!("Invalid NEF file: {e}")))?;

            Self::validate_nef_file(&nef)?;
            contract.nef = nef;
        }

        // Clean whitelist entries using the old manifest before updates.
        PolicyContract::new().clean_whitelist(engine, &contract)?;

        // Update manifest if provided
        if let Some(manifest_payload) = manifest_bytes {
            if manifest_payload.is_empty() {
                return Err(Error::invalid_argument(
                    "Manifest length cannot be zero".to_string(),
                ));
            }
            if manifest_payload.len() > MAX_MANIFEST_LENGTH {
                return Err(Error::invalid_argument(
                    "Manifest exceeds maximum allowed length".to_string(),
                ));
            }
            let manifest = ContractManifest::parse_bytes(&manifest_payload)?;

            if manifest.name != contract.manifest.name {
                return Err(Error::invalid_operation(
                    "The name of the contract cannot be changed".to_string(),
                ));
            }
            // Same height-dependent duplicate rule as deploy (C# passes
            // `LegacyContractPermissionDescriptorComparer` before `HF_Huyao`).
            Self::validate_manifest(&manifest, !engine.is_hardfork_enabled(Hardfork::HfHuyao))?;
            Self::validate_manifest_groups(&manifest, &contract_hash)?;
            Self::validate_manifest_serialization(&manifest, engine.execution_limits())?;
            contract.manifest = manifest;
        }

        let strict = engine.is_hardfork_enabled(Hardfork::HfBasilisk);
        let script = validate_script(&contract.nef.script, strict)
            .map_err(|e| Error::invalid_data(format!("Invalid contract script: {e}")))?;
        Self::validate_script_and_abi(&script, &contract.manifest.abi)?;

        // Increment update counter
        contract.update_counter += 1;

        // Update storage
        let contract_bytes = Self::serialize_contract_state(&contract)?;

        let context = engine.get_native_storage_context(&self.hash)?;
        engine.put_storage_item(
            &context,
            &Self::contract_storage_key(&contract_hash),
            &contract_bytes,
        )?;

        // Refresh the engine's per-tx contract cache so the queued _deploy
        // invocation picks up the new NEF/manifest (matches C# behavior).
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
                true,
            )?;
        }

        // Emit Update event
        engine.emit_notification(&self.hash, "Update", &[contract_hash.to_bytes()])?;

        Ok(())
    }
}
