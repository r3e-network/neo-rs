use super::ContractManifest;
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::manifest::{ContractPermissionDescriptor, WildCardContainer};
use neo_primitives::UInt160;
use std::collections::HashSet;

fn legacy_uint160_hash_key(hash: &UInt160) -> (u32, u32, u32) {
    let b = hash.as_byte_slice();
    let v1 = u64::from_le_bytes(b[0..8].try_into().expect("20-byte UInt160"));
    let v2 = u64::from_le_bytes(b[8..16].try_into().expect("20-byte UInt160"));
    let v3 = u32::from_le_bytes(b[16..20].try_into().expect("20-byte UInt160"));
    (
        (v1 as u32) ^ ((v1 >> 32) as u32),
        (v2 as u32) ^ ((v2 >> 32) as u32),
        v3,
    )
}

impl ContractManifest {
    /// Validates the manifest.
    pub fn validate(&self) -> Result<()> {
        self.validate_impl()
    }

    /// Validates the manifest with the permission-descriptor duplicate rule
    /// used before `HF_Huyao`.
    ///
    /// C# v3.11.6 parses deploy/update manifests with
    /// `LegacyContractPermissionDescriptorComparer` until `HF_Huyao` is
    /// active. Its `Equals` treats any two descriptors with the same
    /// wildcard-ness as equal whenever `ToDictionary` hits the same
    /// `GetHashCode`. For `UInt160` descriptors, .NET `ulong.GetHashCode()`
    /// XORs the two 32-bit halves of `_value1` and `_value2`, so distinct
    /// hashes with the same `((v1_lo ^ v1_hi), (v2_lo ^ v2_hi), v3)` tuple
    /// collide deterministically across every .NET process.
    pub fn validate_with_legacy_permission_descriptors(&self) -> Result<()> {
        self.validate_impl()?;

        let mut permission_hashes = HashSet::with_capacity(self.permissions.len());
        for permission in &self.permissions {
            if let ContractPermissionDescriptor::Hash(hash) = &permission.contract
                && !permission_hashes.insert(legacy_uint160_hash_key(hash))
            {
                return Err(Error::invalid_data(
                    "Duplicate permission contract hash code in manifest",
                ));
            }
        }

        if let WildCardContainer::List(trusts) = &self.trusts {
            let mut trust_hashes = HashSet::with_capacity(trusts.len());
            for trust in trusts {
                if let ContractPermissionDescriptor::Hash(hash) = trust
                    && !trust_hashes.insert(legacy_uint160_hash_key(hash))
                {
                    return Err(Error::invalid_data("Duplicate trust hash code in manifest"));
                }
            }
        }

        Ok(())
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
        let mut group_keys = HashSet::with_capacity(self.groups.len());
        for group in &self.groups {
            group.validate()?;
            if !group_keys.insert(&group.pub_key) {
                return Err(Error::invalid_data(
                    "Duplicate group public key in manifest",
                ));
            }
        }

        // Validate permissions. Neo N3 allows empty permissions arrays, which
        // means the contract is not allowed to call any external methods.
        let mut permission_contracts = HashSet::with_capacity(self.permissions.len());
        for permission in &self.permissions {
            permission.validate()?;
            if !permission_contracts.insert(&permission.contract) {
                return Err(Error::invalid_data(
                    "Duplicate permission contract in manifest",
                ));
            }
        }

        if let WildCardContainer::List(trusts) = &self.trusts {
            let mut seen_trusts = HashSet::with_capacity(trusts.len());
            for trust in trusts {
                if !seen_trusts.insert(trust) {
                    return Err(Error::invalid_data("Duplicate trust entry in manifest"));
                }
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
