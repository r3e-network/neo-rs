#![allow(clippy::mutable_key_type)]

//! Contract manifest implementation.
//!
//! Represents the manifest of a smart contract which declares the features
//! and permissions it will use when deployed.

pub(crate) mod json;
#[cfg(test)]
mod tests;
mod validation;

use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use crate::manifest::{
    ContractAbi, ContractGroup, ContractPermission, ContractPermissionDescriptor, WildCardContainer,
};
use json::parse_extra_bytes;
use neo_primitives::codec::serializable::helper::{get_var_size, get_var_size_str};
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_primitives::constants::{MAX_SCRIPT_LENGTH, MAX_SCRIPT_SIZE};
use neo_vm::Interoperable;
use neo_vm::StackItem;
use neo_vm::StackValue;
use serde::{Deserialize, Serialize};
use serde_json::{self, Value};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Maximum length of a contract manifest in bytes.
pub const MAX_MANIFEST_LENGTH: usize = u16::MAX as usize;

fn map_json_error(err: serde_json::Error) -> IoError {
    IoError::invalid_data(err.to_string())
}

fn write_json_item<T: serde::Serialize>(item: &T, writer: &mut BinaryWriter) -> IoResult<()> {
    let json = serde_json::to_string(item).map_err(map_json_error)?;
    writer.write_var_string(&json)
}

fn read_json_item<T: for<'de> serde::Deserialize<'de>>(
    reader: &mut MemoryReader,
    max_len: usize,
) -> IoResult<T> {
    let json = reader.read_var_string(max_len)?;
    serde_json::from_str(&json).map_err(map_json_error)
}

/// Represents the manifest of a smart contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractManifest {
    /// The name of the contract.
    pub name: String,

    /// The groups that the contract belongs to.
    #[serde(default)]
    pub groups: Vec<ContractGroup>,

    /// The features supported by the contract.
    #[serde(default)]
    pub features: HashMap<String, Value>,

    /// The standards supported by the contract.
    #[serde(default, rename = "supportedstandards")]
    pub supported_standards: Vec<String>,

    /// The ABI (Application Binary Interface) of the contract.
    pub abi: ContractAbi,

    /// The permissions required by the contract.
    #[serde(default)]
    pub permissions: Vec<ContractPermission>,

    /// The contracts and groups that this contract trusts.
    #[serde(default)]
    pub trusts: WildCardContainer<ContractPermissionDescriptor>,

    /// Additional metadata.
    #[serde(default)]
    pub extra: Option<Value>,
}

// Hashing excludes `features` and `extra`: they hold arbitrary JSON values
// (`serde_json::Value` is not `Hash`). Every other field participates so that
// manifests stay usable in hash-based collections (SDK parity).
impl Hash for ContractManifest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.groups.hash(state);
        self.supported_standards.hash(state);
        self.abi.hash(state);
        self.permissions.hash(state);
        self.trusts.hash(state);
    }
}

impl ContractManifest {
    /// Creates a new contract manifest.
    pub fn new(name: String) -> Self {
        Self {
            name,
            groups: Vec::new(),
            features: HashMap::new(),
            supported_standards: Vec::new(),
            abi: ContractAbi::default(),
            permissions: vec![ContractPermission::default_wildcard()],
            trusts: WildCardContainer::create_wildcard(),
            extra: None,
        }
    }

    /// Creates a new native contract manifest.
    pub fn new_native(name: String) -> Self {
        Self {
            name,
            groups: Vec::new(),
            features: HashMap::new(),
            supported_standards: Vec::new(),
            abi: ContractAbi::default(),
            permissions: vec![ContractPermission::default_wildcard()],
            trusts: WildCardContainer::default(),
            extra: None,
        }
    }

    /// Gets the size of the manifest in bytes.
    pub fn size(&self) -> usize {
        // NOTE: The binary manifest format embeds several fields as JSON strings (matching the C#
        // node). Size calculations must mirror `serialize_io` exactly.
        let mut size = 0usize;

        size += get_var_size_str(&self.name);

        size += get_var_size(self.groups.len() as u64);
        for group in &self.groups {
            let group_json = serde_json::to_string(group).unwrap_or_default();
            size += get_var_size_str(&group_json);
        }

        let features_json = serde_json::to_string(&self.features).unwrap_or_default();
        size += get_var_size_str(&features_json);

        size += get_var_size(self.supported_standards.len() as u64);
        for standard in &self.supported_standards {
            size += get_var_size_str(standard);
        }

        let abi_json = serde_json::to_string(&self.abi).unwrap_or_default();
        size += get_var_size_str(&abi_json);

        size += get_var_size(self.permissions.len() as u64);
        for permission in &self.permissions {
            let permission_json = serde_json::to_string(permission).unwrap_or_default();
            size += get_var_size_str(&permission_json);
        }

        match &self.trusts {
            WildCardContainer::Wildcard => size += 1,
            WildCardContainer::List(trusts) => {
                size += 1 + get_var_size(trusts.len() as u64);
                for trust in trusts {
                    let trust_json = serde_json::to_string(trust).unwrap_or_default();
                    size += get_var_size_str(&trust_json);
                }
            }
        }

        let extra_json = self
            .extra
            .as_ref()
            .and_then(|value| serde_json::to_string(value).ok())
            .unwrap_or_default();
        size += get_var_size_str(&extra_json);

        size
    }

    /// Gets a method from the ABI by name.
    pub fn get_method(
        &self,
        name: &str,
    ) -> Option<&crate::manifest::contract_method_descriptor::ContractMethodDescriptor> {
        self.abi.methods.iter().find(|m| m.name == name)
    }

    /// Checks if the contract supports a specific standard.
    pub fn supports_standard(&self, standard: &str) -> bool {
        self.supported_standards.contains(&standard.to_string())
    }

    /// Serializes the contract manifest to bytes.
    pub fn serialize(&self, writer: &mut BinaryWriter) -> Result<()> {
        self.serialize_io(writer)
            .map_err(|e| Error::serialization(e.to_string()))
    }

    fn serialize_io(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_var_string(&self.name)?;

        writer.write_var_int(self.groups.len() as u64)?;
        for group in &self.groups {
            self.serialize_contract_group(group, writer)?;
        }

        let features_json = serde_json::to_string(&self.features).map_err(map_json_error)?;
        writer.write_var_string(&features_json)?;

        writer.write_var_int(self.supported_standards.len() as u64)?;
        for standard in &self.supported_standards {
            writer.write_var_string(standard)?;
        }

        self.serialize_contract_abi(&self.abi, writer)?;

        writer.write_var_int(self.permissions.len() as u64)?;
        for permission in &self.permissions {
            self.serialize_contract_permission(permission, writer)?;
        }

        match &self.trusts {
            WildCardContainer::Wildcard => writer.write_bool(true)?,
            WildCardContainer::List(trusts) => {
                writer.write_bool(false)?;
                writer.write_var_int(trusts.len() as u64)?;
                for trust in trusts {
                    let trust_json = serde_json::to_string(trust).map_err(map_json_error)?;
                    writer.write_var_string(&trust_json)?;
                }
            }
        }

        let extra_json = match &self.extra {
            Some(value) => serde_json::to_string(value).map_err(map_json_error)?,
            None => String::new(),
        };
        writer.write_var_string(&extra_json)?;

        Ok(())
    }

    /// Deserializes the contract manifest from bytes.
    pub fn deserialize(reader: &mut MemoryReader) -> Result<Self> {
        Self::deserialize_io(reader).map_err(|e| Error::serialization(e.to_string()))
    }

    fn deserialize_io(reader: &mut MemoryReader) -> IoResult<Self> {
        let name = reader.read_var_string(MAX_SCRIPT_SIZE)?; // Max MAX_SCRIPT_SIZE chars for name

        // Deserialize groups
        let groups_count = reader.read_var_int(256)? as usize; // Max 256 groups
        let mut groups = Vec::with_capacity(groups_count);
        for _ in 0..groups_count {
            let group = Self::deserialize_contract_group(reader)?;
            groups.push(group);
        }

        // Deserialize features
        let features_json = reader.read_var_string(MAX_SCRIPT_LENGTH)?; // Max 64KB for features
        let features = serde_json::from_str(&features_json).map_err(map_json_error)?;

        // Deserialize supported standards
        let standards_count = reader.read_var_int(256)? as usize; // Max 256 standards
        let mut supported_standards = Vec::with_capacity(standards_count);
        for _ in 0..standards_count {
            let standard = reader.read_var_string(256)?; // Max 256 chars per standard
            supported_standards.push(standard);
        }

        // Deserialize ABI
        let abi = Self::deserialize_contract_abi(reader)?;

        // Deserialize permissions
        let permissions_count = reader.read_var_int(256)? as usize; // Max 256 permissions
        let mut permissions = Vec::with_capacity(permissions_count);
        for _ in 0..permissions_count {
            let permission = Self::deserialize_contract_permission(reader)?;
            permissions.push(permission);
        }

        // Deserialize trusts
        let is_wildcard = reader.read_bool()?;
        let trusts = if is_wildcard {
            WildCardContainer::create_wildcard()
        } else {
            let trusts_count = reader.read_var_int(256)? as usize;
            let mut entries = Vec::with_capacity(trusts_count);
            for _ in 0..trusts_count {
                let trust_json = reader.read_var_string(MAX_SCRIPT_SIZE)?;
                let trust: ContractPermissionDescriptor =
                    serde_json::from_str(&trust_json).map_err(map_json_error)?;
                entries.push(trust);
            }
            WildCardContainer::create(entries)
        };

        // Deserialize extra
        let extra_json = reader.read_var_string(MAX_SCRIPT_LENGTH)?; // Max 64KB for extra
        let extra = if extra_json.is_empty() {
            None
        } else {
            Some(serde_json::from_str(&extra_json).map_err(map_json_error)?)
        };

        Ok(Self {
            name,
            groups,
            features,
            supported_standards,
            abi,
            permissions,
            trusts,
            extra,
        })
    }

    fn serialize_contract_group(
        &self,
        group: &ContractGroup,
        writer: &mut BinaryWriter,
    ) -> IoResult<()> {
        write_json_item(group, writer)
    }

    fn deserialize_contract_group(reader: &mut MemoryReader) -> IoResult<ContractGroup> {
        read_json_item(reader, MAX_SCRIPT_SIZE)
    }

    fn serialize_contract_abi(&self, abi: &ContractAbi, writer: &mut BinaryWriter) -> IoResult<()> {
        write_json_item(abi, writer)
    }

    fn deserialize_contract_abi(reader: &mut MemoryReader) -> IoResult<ContractAbi> {
        read_json_item(reader, MAX_SCRIPT_LENGTH)
    }

    fn serialize_contract_permission(
        &self,
        permission: &ContractPermission,
        writer: &mut BinaryWriter,
    ) -> IoResult<()> {
        write_json_item(permission, writer)
    }

    fn deserialize_contract_permission(reader: &mut MemoryReader) -> IoResult<ContractPermission> {
        read_json_item(reader, MAX_SCRIPT_SIZE)
    }
}

impl Serializable for ContractManifest {
    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        Self::deserialize_io(reader)
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.serialize_io(writer)
    }

    fn size(&self) -> usize {
        self.size()
    }
}

impl_interoperable!(
    ContractManifest,
    "ContractManifest expects Struct stack item: {error}",
    "ContractManifest StackValue conversion failed: {error}"
);

impl ContractManifest {
    /// Converts the manifest into a VM stack-value struct matching the
    /// C# `ContractManifest` stack layout (name, groups, features, standards,
    /// ABI, permissions, trusts, extra).
    pub fn to_stack_value(&self) -> StackValue {
        let group_items = self
            .groups
            .iter()
            .map(ContractGroup::to_stack_value)
            .collect::<Vec<_>>();

        let mut feature_entries = Vec::with_capacity(self.features.len());
        for (key, value) in &self.features {
            let json_bytes = neo_vm::JsonSerializer::encode_value_csharp_compatible(value);
            feature_entries.push((
                StackValue::ByteString(key.as_bytes().to_vec()),
                StackValue::ByteString(json_bytes),
            ));
        }
        feature_entries.sort_by(|(left, _), (right, _)| {
            left.to_byte_string_bytes()
                .cmp(&right.to_byte_string_bytes())
        });

        let standards_items = self
            .supported_standards
            .iter()
            .map(|standard| StackValue::ByteString(standard.as_bytes().to_vec()))
            .collect::<Vec<_>>();

        let permission_items = self
            .permissions
            .iter()
            .map(ContractPermission::to_stack_value)
            .collect::<Vec<_>>();

        let trusts_item = match &self.trusts {
            WildCardContainer::Wildcard => StackValue::Null,
            WildCardContainer::List(trusts) => StackValue::Array(
                trusts
                    .iter()
                    .map(ContractPermissionDescriptor::to_stack_value)
                    .collect(),
            ),
        };

        let extra_bytes = match &self.extra {
            Some(extra) => json::encode_extra_csharp_compatible(extra),
            None => b"null".to_vec(),
        };

        StackValue::Struct(vec![
            StackValue::ByteString(self.name.as_bytes().to_vec()),
            StackValue::Array(group_items),
            StackValue::Map(feature_entries),
            StackValue::Array(standards_items),
            self.abi.to_stack_value(),
            StackValue::Array(permission_items),
            trusts_item,
            StackValue::ByteString(extra_bytes),
        ])
    }

    /// Restores the manifest from a stack value produced by `to_stack_value`.
    pub fn from_stack_value(&mut self, stack_value: StackValue) -> std::result::Result<(), Error> {
        let StackValue::Struct(items) = stack_value else {
            return Err(Error::invalid_format(
                "ContractManifest expects Struct stack value",
            ));
        };

        if items.len() < 8 {
            return Err(Error::invalid_format(format!(
                "ContractManifest stack value must contain 8 elements, found {}",
                items.len()
            )));
        }

        let name_bytes = items[0]
            .to_byte_string_bytes()
            .ok_or_else(|| Error::invalid_format("ContractManifest name must be ByteString"))?;
        self.name = String::from_utf8(name_bytes)
            .map_err(|_| Error::invalid_format("ContractManifest name must be valid UTF-8"))?;

        let StackValue::Array(groups) = &items[1] else {
            return Err(Error::invalid_format(
                "ContractManifest groups must be an Array",
            ));
        };
        self.groups = groups
            .iter()
            .filter_map(|item| ContractGroup::try_from_stack_value(item.clone()).ok())
            .collect();

        if let StackValue::Map(features) = &items[2] {
            if !features.is_empty() {
                tracing::warn!("ContractManifest features map is not empty, ignoring");
            }
        } else {
            return Err(Error::invalid_format(
                "ContractManifest features must be a Map",
            ));
        }
        self.features.clear();

        let StackValue::Array(standards) = &items[3] else {
            return Err(Error::invalid_format(
                "ContractManifest supported standards must be an Array",
            ));
        };
        self.supported_standards = standards
            .iter()
            .filter_map(|item| {
                let bytes = item.to_byte_string_bytes()?;
                String::from_utf8(bytes).ok()
            })
            .collect();

        let mut abi = ContractAbi::default();
        abi.from_stack_value(items[4].clone())?;
        self.abi = abi;

        let StackValue::Array(permissions) = &items[5] else {
            return Err(Error::invalid_format(
                "ContractManifest permissions must be an Array",
            ));
        };
        self.permissions = permissions
            .iter()
            .map(|item| {
                let mut permission = ContractPermission::default_wildcard();
                permission.from_stack_value(item.clone())?;
                Ok(permission)
            })
            .collect::<Result<Vec<_>>>()?;

        self.trusts = match &items[6] {
            StackValue::Null => WildCardContainer::create_wildcard(),
            StackValue::Array(trusts) => WildCardContainer::create(
                trusts
                    .iter()
                    .filter_map(|item| {
                        ContractPermissionDescriptor::from_stack_value(item.clone()).ok()
                    })
                    .collect(),
            ),
            _ => {
                return Err(Error::invalid_format(
                    "ContractManifest trusts must be Null or Array",
                ));
            }
        };

        self.extra = match &items[7] {
            StackValue::Null => None,
            StackValue::ByteString(bytes) | StackValue::Buffer(bytes) => {
                parse_extra_bytes(bytes.as_slice())
            }
            other => {
                tracing::error!(
                    "ContractManifest extra must be byte string or null, found {:?}",
                    other.compact_type_tag()
                );
                None
            }
        };

        Ok(())
    }
}

impl Default for ContractManifest {
    fn default() -> Self {
        Self {
            name: "DefaultContract".to_string(),
            groups: Vec::new(),
            features: HashMap::new(),
            supported_standards: Vec::new(),
            abi: ContractAbi::default(),
            permissions: vec![ContractPermission::default_wildcard()],
            trusts: WildCardContainer::Wildcard,
            extra: None,
        }
    }
}
