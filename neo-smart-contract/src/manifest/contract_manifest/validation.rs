use super::ContractManifest;
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::manifest::{ContractPermissionDescriptor, WildCardContainer};
use neo_primitives::UInt160;
use std::collections::HashSet;

impl ContractManifest {
    /// Validates the manifest.
    pub fn validate(&self) -> Result<()> {
        self.validate_impl()
    }

    /// Validates the manifest with the permission-descriptor duplicate rule
    /// used before `HF_Huyao`.
    ///
    /// C# v3.11.2 parses deploy/update manifests with
    /// `LegacyContractPermissionDescriptorComparer` until `HF_Huyao` is
    /// active. Its `Equals` treats any two descriptors with the same
    /// wildcard-ness as equal, but C# only calls it for entries whose
    /// `GetHashCode` already matches (the duplicates are collected with
    /// `ToDictionary`). Two wildcards share one hash code, while two
    /// different concrete descriptors only meet through a 32-bit hash
    /// collision, so before `HF_Huyao` the duplicate rule is value equality
    /// as well. Comparing every pair with the wildcard test rejects every
    /// manifest that lists two concrete contracts, including mainnet's first
    /// deployment (tx `0x931d69ae...198fbc`), and makes the node state
    /// diverge from the chain. The deploy rule is consensus-visible.
    pub fn validate_with_legacy_permission_descriptors(&self) -> Result<()> {
        self.validate_impl()
    }

    fn validate_impl(&self) -> Result<()> {
        // Validate name
        if self.name.is_empty() {
            return Err(Error::invalid_data("Contract name cannot be empty"));
        }

        if !self.features.is_empty() {
            return Err(Error::invalid_data("Features field must be empty"));
        }

        let mut seen_standards = HashSet::new();
        for standard in &self.supported_standards {
            if standard.is_empty() {
                return Err(Error::invalid_data(
                    "Supported standards cannot include empty strings",
                ));
            }
            if !seen_standards.insert(standard) {
                return Err(Error::invalid_data("Supported standards must be unique"));
            }
        }

        // Validate groups (C# ContractManifest.Parse enforces raw byte length <= 65535;
        // post-parse validation must not reject manifests whose internal Size() sum exceeds 65535).
        let mut group_keys = Vec::new();
        for group in &self.groups {
            group.validate()?;
            if group_keys.iter().any(|key| key == &group.pub_key) {
                return Err(Error::invalid_data(
                    "Duplicate group public key in manifest",
                ));
            }
            group_keys.push(group.pub_key.clone());
        }

        // Validate permissions. Neo N3 allows empty permissions arrays, which
        // means the contract is not allowed to call any external methods.
        let mut permission_contracts = Vec::new();
        for permission in &self.permissions {
            permission.validate()?;
            if permission_contracts
                .iter()
                .any(|contract| contract == &permission.contract)
            {
                return Err(Error::invalid_data(
                    "Duplicate permission contract in manifest",
                ));
            }
            permission_contracts.push(permission.contract.clone());
        }

        if let WildCardContainer::List(trusts) = &self.trusts {
            let mut seen_trusts = Vec::new();
            for trust in trusts {
                if seen_trusts.iter().any(|existing| existing == trust) {
                    return Err(Error::invalid_data("Duplicate trust entry in manifest"));
                }
                seen_trusts.push(trust.clone());
                if let ContractPermissionDescriptor::Group(pub_key) = trust
                    && !pub_key.is_valid()
                {
                    return Err(Error::invalid_data("Invalid group public key in trusts"));
                }
            }
        }

        // Validate ABI
        self.abi.validate().map_err(Error::invalid_data)?;

        Ok(())
    }

    /// Checks if the contract can call another contract.
    ///
    /// Matches C# `ContractState.CanCall`: outgoing call authorization is governed
    /// exclusively by `permissions`; `trusts` applies only to trusted callbacks
    /// / incoming notifications and never grants outgoing call rights.
    pub fn can_call(
        &self,
        target_manifest: &ContractManifest,
        target_hash: &UInt160,
        target_method: &str,
    ) -> bool {
        self.permissions
            .iter()
            .any(|permission| permission.is_allowed(target_manifest, target_hash, target_method))
    }
}
