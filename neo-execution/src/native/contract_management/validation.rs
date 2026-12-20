//!
//! validation.rs - Validation methods for ContractManagement
//!
//! Migrated from
//! `neo-core/src/smart_contract/native/contract_management/validation.rs`.
//! Import adaptation:
//! - `crate::script_validation::ValidatedScript` -> `neo_vm::ValidatedScript`
//! - `crate::smart_contract::binary_serializer::BinarySerializer`
//!   -> `neo_vm::BinarySerializer`
//! - `crate::smart_contract::helper::Helper` -> `crate::helper::Helper`
//! - `crate::smart_contract::manifest::ContractAbi`
//!   -> `crate::manifest::ContractAbi`
//!

use super::*;
use crate::helper::Helper;
use crate::manifest::ContractAbi;
use neo_vm::ValidatedScript;
use std::collections::HashSet;

impl ContractManagement {
    /// Calculates contract hash using the Neo N3 algorithm (matches C# Helper.GetContractHash).
    pub(super) fn calculate_contract_hash(sender: &UInt160, checksum: u32, name: &str) -> UInt160 {
        Helper::get_contract_hash(sender, checksum, name)
    }

    /// Validates NEF file structure
    pub(super) fn validate_nef_file(nef: &NefFile) -> Result<()> {
        let max_item_size = ExecutionEngineLimits::default().max_item_size as usize;

        if nef.script.is_empty() {
            return Err(Error::invalid_data("Script cannot be empty"));
        }

        if nef.script.len() > max_item_size {
            return Err(Error::invalid_data(format!(
                "Script size {} exceeds MaxItemSize {max_item_size}",
                nef.script.len()
            )));
        }

        // Validate checksum matches C# NEF algorithm.
        let mut cloned = nef.clone();
        cloned.update_checksum();
        if cloned.checksum != nef.checksum {
            return Err(Error::invalid_data("Invalid NEF checksum"));
        }

        Ok(())
    }

    /// Validates contract manifest.
    ///
    /// `legacy_permission_descriptors` selects the duplicate rule used before
    /// `HF_Huyao`, matching C# `LegacyContractPermissionDescriptorComparer`.
    pub(super) fn validate_manifest(
        manifest: &ContractManifest,
        legacy_permission_descriptors: bool,
    ) -> Result<()> {
        if legacy_permission_descriptors {
            manifest.validate_with_legacy_permission_descriptors()
        } else {
            manifest.validate()
        }
    }

    pub(super) fn validate_manifest_groups(
        manifest: &ContractManifest,
        contract_hash: &UInt160,
    ) -> Result<()> {
        for group in &manifest.groups {
            let ok = group.verify_signature(contract_hash.as_byte_slice())?;
            if !ok {
                return Err(Error::invalid_data(
                    "Invalid group signature for contract".to_string(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_manifest_serialization(
        manifest: &ContractManifest,
        limits: &ExecutionEngineLimits,
    ) -> Result<()> {
        BinarySerializer::serialize_stack_value(&manifest.to_stack_value(), limits)
            .map_err(|e| Error::invalid_operation(format!("Invalid manifest: {e}")))?;
        Ok(())
    }

    pub(super) fn validate_script_and_abi(
        script: &ValidatedScript,
        abi: &ContractAbi,
    ) -> Result<()> {
        let mut seen_methods: HashSet<(String, usize)> = HashSet::new();
        for method in &abi.methods {
            if method.offset < 0 {
                return Err(Error::invalid_data(
                    "Contract method offset cannot be negative".to_string(),
                ));
            }
            let offset = method.offset as usize;
            if !script.has_instruction_at(offset) {
                return Err(Error::invalid_data(format!(
                    "Invalid method offset: {offset}"
                )));
            }

            let key = (method.name.clone(), method.parameters.len());
            if !seen_methods.insert(key) {
                return Err(Error::invalid_data(
                    "Duplicate contract method definition".to_string(),
                ));
            }
        }

        let mut seen_events: HashSet<String> = HashSet::new();
        for event in &abi.events {
            if !seen_events.insert(event.name.clone()) {
                return Err(Error::invalid_data("Duplicate event name"));
            }
        }

        Ok(())
    }
}
