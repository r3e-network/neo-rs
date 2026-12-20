//! Contract state management for Neo smart contracts.
//!
//! This module provides the ContractState struct which represents the state
//! of a deployed smart contract in the Neo blockchain.

use crate::error::{CoreError, CoreResult};
use crate::method_token::MethodToken;
use crate::{
    helper::Helper,
    manifest::{
        ContractAbi, ContractEventDescriptor, ContractGroup, ContractManifest,
        ContractMethodDescriptor, ContractParameterDefinition, ContractPermission,
        ContractPermissionDescriptor, WildCardContainer,
    },
};
use neo_cryptography::{Base64, Crypto};
use neo_primitives::UInt160;
use neo_primitives::codec::serializable::helper::{
    get_var_size_bytes, get_var_size_serializable_slice, get_var_size_str,
};
use neo_primitives::codec::var_int;
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_vm::{ExecutionEngineLimits, Interoperable, StackItem, StackItemType};
use neo_vm::{OpCode, StackValue};
use num_traits::ToPrimitive;
use serde_json::{Value, json};

/// Represents the state of a deployed smart contract.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContractState {
    /// The unique identifier of the contract.
    pub id: i32,

    /// The update counter of the contract.
    pub update_counter: u16,

    /// The hash of the contract.
    pub hash: UInt160,

    /// The NEF (Neo Executable Format) file of the contract.
    pub nef: NefFile,

    /// The manifest of the contract.
    pub manifest: ContractManifest,
}

/// Represents a NEF (Neo Executable Format) file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NefFile {
    /// The compiler used to compile the contract.
    pub compiler: String,

    /// The source code information.
    pub source: String,

    /// The tokens used in the contract.
    pub tokens: Vec<MethodToken>,

    /// The script of the contract.
    pub script: Vec<u8>,

    /// The checksum of the NEF file.
    pub checksum: u32,
}

impl ContractState {
    /// Creates a new contract state.
    pub fn new(id: i32, hash: UInt160, nef: NefFile, manifest: ContractManifest) -> Self {
        Self {
            id,
            update_counter: 0,
            hash,
            nef,
            manifest,
        }
    }

    /// Creates a new native contract state.
    pub fn new_native(id: i32, hash: UInt160, name: String) -> Self {
        let nef = NefFile::new("native".to_string(), vec![OpCode::RET.byte()]);

        let manifest = ContractManifest::new_native(name);

        Self {
            id,
            update_counter: 0,
            hash,
            nef,
            manifest,
        }
    }

    /// Gets the size of the contract state in bytes.
    pub fn size(&self) -> usize {
        4 + // Id (i32)
        2 + // UpdateCounter (u16)
        UInt160::LENGTH + // Hash (UInt160)
        self.nef.size() + // NefFile
        self.manifest.size() // ContractManifest
    }

    /// Calculates the hash of the contract from its NEF and manifest.
    pub fn calculate_hash(sender: &UInt160, nef_checksum: u32, manifest_name: &str) -> UInt160 {
        Helper::get_contract_hash(sender, nef_checksum, manifest_name)
    }

    /// Converts the contract state to JSON (matches C# ContractState.ToJson).
    pub fn to_json(&self) -> CoreResult<Value> {
        let manifest = self.manifest.to_json()?;
        Ok(json!({
            "id": self.id,
            "updatecounter": self.update_counter,
            "hash": self.hash.to_string(),
            "nef": self.nef.to_json(),
            "manifest": manifest,
        }))
    }

    /// Serializes the contract state directly into the NeoVM binary stack-item
    /// layout, byte-for-byte matching
    /// `BinarySerializer::serialize_stack_value(&self.to_stack_value(), limits)`
    /// without materialising the intermediate `StackValue`/`StackItem` trees.
    pub fn serialize_binary_stack_value(
        &self,
        limits: &ExecutionEngineLimits,
    ) -> Result<Vec<u8>, String> {
        let mut writer = ContractStateBinaryWriter::new(limits);
        writer.write_contract_state(self)?;
        Ok(writer.out)
    }

    /// Projects the contract state directly into a live NeoVM [`StackItem`] tree
    /// in a single pass, bypassing intermediate `StackValue` and `BinarySerializer`.
    #[must_use]
    pub fn to_stack_item_direct(&self) -> StackItem {
        StackItem::from_array(vec![
            StackItem::from_i64(i64::from(self.id)),
            StackItem::from_i64(i64::from(self.update_counter)),
            StackItem::from_byte_string(self.hash.as_byte_slice().as_slice()),
            StackItem::from_byte_string(self.nef.to_bytes()),
            Self::manifest_to_stack_item(&self.manifest),
        ])
    }

    fn manifest_to_stack_item(manifest: &ContractManifest) -> StackItem {
        let groups = StackItem::from_array(
            manifest
                .groups
                .iter()
                .map(|group| {
                    let pub_key_bytes = group
                        .pub_key
                        .encode_point(true)
                        .unwrap_or_else(|_| group.pub_key.to_bytes());
                    StackItem::from_struct(vec![
                        StackItem::from_byte_string(pub_key_bytes),
                        StackItem::from_byte_string(group.signature.as_slice()),
                    ])
                })
                .collect::<Vec<_>>(),
        );

        let mut features: Vec<(&String, &Value)> = manifest.features.iter().collect();
        features.sort_by(|l, r| l.0.as_bytes().cmp(r.0.as_bytes()));
        let features_map = StackItem::from_map(
            features
                .into_iter()
                .map(|(k, v)| {
                    (
                        StackItem::from_byte_string(k.as_bytes()),
                        StackItem::from_byte_string(
                            neo_vm::JsonSerializer::encode_value_csharp_compatible(v),
                        ),
                    )
                })
                .collect::<Vec<_>>(),
        );

        let standards = StackItem::from_array(
            manifest
                .supported_standards
                .iter()
                .map(|s| StackItem::from_byte_string(s.as_bytes()))
                .collect::<Vec<_>>(),
        );

        let methods = StackItem::from_array(
            manifest
                .abi
                .methods
                .iter()
                .map(|m| {
                    let params = StackItem::from_array(
                        m.parameters
                            .iter()
                            .map(|p| {
                                StackItem::from_struct(vec![
                                    StackItem::from_byte_string(p.name.as_bytes()),
                                    StackItem::from_i64(i64::from(p.param_type as u8)),
                                ])
                            })
                            .collect::<Vec<_>>(),
                    );
                    StackItem::from_struct(vec![
                        StackItem::from_byte_string(m.name.as_bytes()),
                        params,
                        StackItem::from_i64(i64::from(m.return_type as u8)),
                        StackItem::from_i64(i64::from(m.offset)),
                        StackItem::Boolean(m.safe),
                    ])
                })
                .collect::<Vec<_>>(),
        );

        let events = StackItem::from_array(
            manifest
                .abi
                .events
                .iter()
                .map(|e| {
                    let params = StackItem::from_array(
                        e.parameters
                            .iter()
                            .map(|p| {
                                StackItem::from_struct(vec![
                                    StackItem::from_byte_string(p.name.as_bytes()),
                                    StackItem::from_i64(i64::from(p.param_type as u8)),
                                ])
                            })
                            .collect::<Vec<_>>(),
                    );
                    StackItem::from_struct(vec![
                        StackItem::from_byte_string(e.name.as_bytes()),
                        params,
                    ])
                })
                .collect::<Vec<_>>(),
        );

        let abi = StackItem::from_struct(vec![methods, events]);

        let perm_descriptor = |desc: &ContractPermissionDescriptor| match desc {
            ContractPermissionDescriptor::Wildcard => StackItem::Null,
            ContractPermissionDescriptor::Hash(h) => {
                StackItem::from_byte_string(h.as_byte_slice().as_slice())
            }
            ContractPermissionDescriptor::Group(g) => StackItem::from_byte_string(
                g.encode_point(true).unwrap_or_else(|_| g.to_bytes()),
            ),
        };

        let permissions = StackItem::from_array(
            manifest
                .permissions
                .iter()
                .map(|perm| {
                    let methods_item = match &perm.methods {
                        WildCardContainer::Wildcard => StackItem::Null,
                        WildCardContainer::List(list) => StackItem::from_array(
                            list.iter()
                                .map(|m| StackItem::from_byte_string(m.as_bytes()))
                                .collect::<Vec<_>>(),
                        ),
                    };
                    StackItem::from_struct(vec![perm_descriptor(&perm.contract), methods_item])
                })
                .collect::<Vec<_>>(),
        );

        let trusts = match &manifest.trusts {
            WildCardContainer::Wildcard => StackItem::Null,
            WildCardContainer::List(list) => {
                StackItem::from_array(list.iter().map(perm_descriptor).collect::<Vec<_>>())
            }
        };

        let extra = match &manifest.extra {
            Some(extra) => StackItem::from_byte_string(
                crate::manifest::contract_manifest::json::encode_extra_csharp_compatible(extra),
            ),
            None => StackItem::from_byte_string(b"null".as_slice()),
        };

        StackItem::from_struct(vec![
            StackItem::from_byte_string(manifest.name.as_bytes()),
            groups,
            features_map,
            standards,
            abi,
            permissions,
            trusts,
            extra,
        ])
    }
}

/// Direct binary writer mirroring the `StackValue` projection of
/// [`ContractState`] and the `StackItem` serialization layout, including its
/// item-count and byte-size limit checks.
struct ContractStateBinaryWriter {
    out: Vec<u8>,
    max_size: usize,
    remaining_items: i64,
}

impl ContractStateBinaryWriter {
    fn new(limits: &ExecutionEngineLimits) -> Self {
        Self {
            out: Vec::with_capacity(256),
            max_size: limits.max_item_size as usize,
            remaining_items: i64::from(limits.max_stack_size),
        }
    }

    #[inline]
    fn begin_item(&mut self) -> Result<(), String> {
        self.remaining_items -= 1;
        if self.remaining_items < 0 {
            return Err("Too many items".to_string());
        }
        Ok(())
    }

    #[inline]
    fn check_size(&self) -> Result<(), String> {
        if self.out.len() > self.max_size {
            Err("Serialized data exceeds limit".to_string())
        } else {
            Ok(())
        }
    }

    fn write_null(&mut self) -> Result<(), String> {
        self.begin_item()?;
        self.out.push(StackItemType::Any.to_byte());
        self.check_size()
    }

    fn write_bool(&mut self, value: bool) -> Result<(), String> {
        self.begin_item()?;
        self.out.push(StackItemType::Boolean.to_byte());
        self.out.push(u8::from(value));
        self.check_size()
    }

    fn write_integer_i64(&mut self, value: i64) -> Result<(), String> {
        self.begin_item()?;
        self.out.push(StackItemType::Integer.to_byte());
        if value == 0 {
            self.out.push(0);
        } else {
            let bytes = value.to_le_bytes();
            let mut len = bytes.len();
            while len > 1 {
                let last = bytes[len - 1];
                let prev = bytes[len - 2];
                let redundant_sign_byte =
                    (last == 0x00 && prev & 0x80 == 0) || (last == 0xff && prev & 0x80 != 0);
                if !redundant_sign_byte {
                    break;
                }
                len -= 1;
            }
            var_int::write_var_bytes(&bytes[..len], &mut self.out);
        }
        self.check_size()
    }

    fn write_bytestring(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.begin_item()?;
        self.out.push(StackItemType::ByteString.to_byte());
        var_int::write_var_bytes(bytes, &mut self.out);
        self.check_size()
    }

    fn write_container_header(
        &mut self,
        item_type: StackItemType,
        len: usize,
    ) -> Result<(), String> {
        self.begin_item()?;
        self.out.push(item_type.to_byte());
        var_int::write_var_int(len as u64, &mut self.out);
        self.check_size()
    }

    fn write_contract_state(&mut self, state: &ContractState) -> Result<(), String> {
        self.write_container_header(StackItemType::Array, 5)?;
        self.write_integer_i64(i64::from(state.id))?;
        self.write_integer_i64(i64::from(state.update_counter))?;
        let hash_bytes = state.hash.as_bytes();
        self.write_bytestring(&hash_bytes)?;
        let nef_bytes = state.nef.to_bytes();
        self.write_bytestring(&nef_bytes)?;
        self.write_manifest(&state.manifest)
    }

    fn write_manifest(&mut self, manifest: &ContractManifest) -> Result<(), String> {
        self.write_container_header(StackItemType::Struct, 8)?;
        self.write_bytestring(manifest.name.as_bytes())?;

        self.write_container_header(StackItemType::Array, manifest.groups.len())?;
        for group in &manifest.groups {
            self.write_group(group)?;
        }

        let mut features: Vec<(&String, &Value)> = manifest.features.iter().collect();
        features.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
        self.write_container_header(StackItemType::Map, features.len())?;
        for (key, value) in features {
            self.write_bytestring(key.as_bytes())?;
            let encoded = neo_vm::JsonSerializer::encode_value_csharp_compatible(value);
            self.write_bytestring(&encoded)?;
        }

        self.write_container_header(StackItemType::Array, manifest.supported_standards.len())?;
        for standard in &manifest.supported_standards {
            self.write_bytestring(standard.as_bytes())?;
        }

        self.write_abi(&manifest.abi)?;

        self.write_container_header(StackItemType::Array, manifest.permissions.len())?;
        for permission in &manifest.permissions {
            self.write_permission(permission)?;
        }

        match &manifest.trusts {
            WildCardContainer::Wildcard => self.write_null()?,
            WildCardContainer::List(trusts) => {
                self.write_container_header(StackItemType::Array, trusts.len())?;
                for trust in trusts {
                    self.write_permission_descriptor(trust)?;
                }
            }
        }

        match &manifest.extra {
            Some(extra) => {
                let encoded =
                    crate::manifest::contract_manifest::json::encode_extra_csharp_compatible(extra);
                self.write_bytestring(&encoded)?;
            }
            None => self.write_bytestring(b"null")?,
        }
        Ok(())
    }

    fn write_group(&mut self, group: &ContractGroup) -> Result<(), String> {
        self.write_container_header(StackItemType::Struct, 2)?;
        let pub_key_bytes = group.pub_key.encode_point(true).unwrap_or_else(|e| {
            tracing::error!("Failed to encode ECPoint: {e}");
            group.pub_key.to_bytes()
        });
        self.write_bytestring(&pub_key_bytes)?;
        self.write_bytestring(&group.signature)
    }

    fn write_abi(&mut self, abi: &ContractAbi) -> Result<(), String> {
        self.write_container_header(StackItemType::Struct, 2)?;
        self.write_container_header(StackItemType::Array, abi.methods.len())?;
        for method in &abi.methods {
            self.write_method(method)?;
        }
        self.write_container_header(StackItemType::Array, abi.events.len())?;
        for event in &abi.events {
            self.write_event(event)?;
        }
        Ok(())
    }

    fn write_method(&mut self, method: &ContractMethodDescriptor) -> Result<(), String> {
        self.write_container_header(StackItemType::Struct, 5)?;
        self.write_name_and_parameters(&method.name, &method.parameters)?;
        self.write_integer_i64(i64::from(method.return_type as u8))?;
        self.write_integer_i64(i64::from(method.offset))?;
        self.write_bool(method.safe)
    }

    fn write_event(&mut self, event: &ContractEventDescriptor) -> Result<(), String> {
        self.write_container_header(StackItemType::Struct, 2)?;
        self.write_name_and_parameters(&event.name, &event.parameters)
    }

    fn write_name_and_parameters(
        &mut self,
        name: &str,
        parameters: &[ContractParameterDefinition],
    ) -> Result<(), String> {
        self.write_bytestring(name.as_bytes())?;
        self.write_container_header(StackItemType::Array, parameters.len())?;
        for parameter in parameters {
            self.write_parameter(parameter)?;
        }
        Ok(())
    }

    fn write_parameter(&mut self, parameter: &ContractParameterDefinition) -> Result<(), String> {
        self.write_container_header(StackItemType::Struct, 2)?;
        self.write_bytestring(parameter.name.as_bytes())?;
        self.write_integer_i64(i64::from(parameter.param_type as u8))
    }

    fn write_permission(&mut self, permission: &ContractPermission) -> Result<(), String> {
        self.write_container_header(StackItemType::Struct, 2)?;
        self.write_permission_descriptor(&permission.contract)?;
        match &permission.methods {
            WildCardContainer::Wildcard => self.write_null()?,
            WildCardContainer::List(methods) => {
                self.write_container_header(StackItemType::Array, methods.len())?;
                for method in methods {
                    self.write_bytestring(method.as_bytes())?;
                }
            }
        }
        Ok(())
    }

    fn write_permission_descriptor(
        &mut self,
        descriptor: &ContractPermissionDescriptor,
    ) -> Result<(), String> {
        match descriptor {
            ContractPermissionDescriptor::Wildcard => self.write_null(),
            ContractPermissionDescriptor::Hash(hash) => {
                let bytes = hash.as_bytes();
                self.write_bytestring(&bytes)
            }
            ContractPermissionDescriptor::Group(group) => {
                let bytes = group.encode_point(true).unwrap_or_else(|e| {
                    tracing::error!("Failed to encode group key: {e}");
                    group.to_bytes()
                });
                self.write_bytestring(&bytes)
            }
        }
    }
}

impl NefFile {
    /// NEF format magic number (`0x3346454E`, ASCII "NEF3"), matching C# `NefFile.Magic`.
    pub const MAGIC: u32 = 0x3346_454E;
    const COMPILER_LENGTH: usize = 64;
    const MAX_SOURCE_LENGTH: usize = 256;
    const MAX_TOKENS: usize = 128;

    /// Creates a new NEF file.
    pub fn new(compiler: String, script: Vec<u8>) -> Self {
        let mut nef = Self {
            compiler,
            source: String::new(),
            tokens: Vec::new(),
            script,
            checksum: 0,
        };
        nef.checksum = Self::compute_checksum(&nef);
        nef
    }

    /// Gets the size of the NEF file in bytes.
    pub fn size(&self) -> usize {
        4 + // Magic (u32)
        Self::COMPILER_LENGTH + // Compiler fixed string (64 bytes)
        get_var_size_str(&self.source) + // Source var string
        1 + // Reserved byte
        get_var_size_serializable_slice(&self.tokens) + // Tokens array (var length + items)
        2 + // Reserved bytes (u16)
        get_var_size_bytes(&self.script) + // Script var bytes
        4 // Checksum (u32)
    }

    /// Computes the NEF checksum using the C# algorithm:
    /// `Hash256(nef_bytes_without_checksum)[..4]` interpreted as little-endian u32.
    fn compute_checksum(nef: &Self) -> u32 {
        let mut writer = BinaryWriter::new();

        // Serialize all fields except checksum in NEF3 format.
        writer.write_u32(Self::MAGIC).expect("writer");

        let compiler_bytes = nef.compiler.as_bytes();
        let mut fixed = [0u8; Self::COMPILER_LENGTH];
        let len = compiler_bytes.len().min(Self::COMPILER_LENGTH);
        fixed[..len].copy_from_slice(&compiler_bytes[..len]);
        writer.write_bytes(&fixed).expect("writer");

        writer.write_var_string(&nef.source).expect("writer");

        writer.write_u8(0).expect("writer"); // reserved
        writer.write_serializable_vec(&nef.tokens).expect("writer");
        writer.write_u16(0).expect("writer"); // reserved
        writer.write_var_bytes(&nef.script).expect("writer");

        let bytes = writer.into_bytes();
        let hash = Crypto::hash256(&bytes);
        u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]])
    }

    /// Recomputes and updates the checksum in-place.
    pub fn update_checksum(&mut self) {
        self.checksum = Self::compute_checksum(self);
    }

    /// Converts the NEF file to bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut writer = BinaryWriter::new();
        if let Err(err) = Serializable::serialize(self, &mut writer) {
            tracing::error!("NEF serialization failed: {err}");
            return Vec::new();
        }
        writer.into_bytes()
    }

    /// Parses a NEF file from bytes.
    /// This matches C# NefFile.Parse exactly.
    pub fn parse(data: &[u8]) -> IoResult<Self> {
        let mut reader = MemoryReader::new(data);
        Self::deserialize(&mut reader)
    }

    /// Converts the NEF file to JSON (matches C# NefFile.ToJson).
    pub fn to_json(&self) -> Value {
        json!({
            "magic": Self::MAGIC,
            "compiler": self.compiler,
            "source": self.source,
            "tokens": self.tokens.iter().map(MethodToken::to_json).collect::<Vec<_>>(),
            "script": Base64::encode(&self.script),
            "checksum": self.checksum,
        })
    }
}

impl_interoperable!(
    ContractState,
    "ContractState expects Array/Struct stack item: {error}",
    "ContractState StackValue conversion failed: {error}"
);

impl ContractState {
    /// Converts the contract state into a VM stack value (array of id, update
    /// counter, hash, NEF, and manifest).
    pub fn to_stack_value(&self) -> StackValue {
        StackValue::Array(vec![
            StackValue::Integer(self.id as i64),
            StackValue::Integer(i64::from(self.update_counter)),
            StackValue::ByteString(self.hash.to_bytes()),
            StackValue::ByteString(self.nef.to_bytes()),
            self.manifest.to_stack_value(),
        ])
    }

    /// Restores the contract state from a stack value produced by `to_stack_value`.
    pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError> {
        let items = match stack_value {
            StackValue::Array(items) | StackValue::Struct(items) => items,
            other => {
                return Err(CoreError::invalid_format(format!(
                    "ContractState expects Array/Struct stack value, found {:?}",
                    other.compact_type_tag()
                )));
            }
        };

        if items.len() < 5 {
            return Err(CoreError::invalid_format(format!(
                "ContractState stack value must contain 5 elements, found {}",
                items.len()
            )));
        }

        let integer_field =
            || CoreError::invalid_format("ContractState field must be Integer-compatible");
        let id = items[0]
            .to_bigint()
            .ok_or_else(integer_field)?
            .to_i32()
            .unwrap_or_default();
        let update_counter = items[1]
            .to_bigint()
            .ok_or_else(integer_field)?
            .to_u16()
            .unwrap_or_default();
        let hash_bytes = items[2]
            .to_byte_string_bytes()
            .ok_or_else(|| CoreError::invalid_format("ContractState hash must be ByteString"))?;
        let hash = UInt160::from_bytes(&hash_bytes).map_err(|_| {
            CoreError::invalid_format("ContractState hash must be valid UInt160 bytes")
        })?;
        let nef_bytes = items[3]
            .to_byte_string_bytes()
            .ok_or_else(|| CoreError::invalid_format("ContractState NEF must be ByteString"))?;
        let nef = NefFile::parse(&nef_bytes)
            .map_err(|_| CoreError::invalid_format("ContractState NEF bytes failed to parse"))?;

        let mut manifest = ContractManifest::new(String::new());
        manifest.from_stack_value(items[4].clone())?;

        self.id = id;
        self.update_counter = update_counter;
        self.hash = hash;
        self.nef = nef;
        self.manifest = manifest;
        Ok(())
    }
}

impl Serializable for ContractState {
    fn size(&self) -> usize {
        self.size()
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_i32(self.id)?;
        writer.write_u16(self.update_counter)?;
        writer.write_bytes(&self.hash.as_bytes())?;
        Serializable::serialize(&self.nef, writer)?;
        Serializable::serialize(&self.manifest, writer)
            .map_err(|e| IoError::invalid_data(format!("Manifest serialization failed: {e}")))?;
        Ok(())
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let id = reader.read_i32()?;
        let update_counter = reader.read_u16()?;
        let hash = <UInt160 as Serializable>::deserialize(reader)?;
        let nef = <NefFile as Serializable>::deserialize(reader)?;

        let manifest = match ContractManifest::deserialize(reader) {
            Ok(manifest) => manifest,
            Err(e) => {
                return Err(IoError::invalid_data(format!(
                    "Manifest deserialization failed: {e}"
                )));
            }
        };

        Ok(Self {
            id,
            update_counter,
            hash,
            nef,
            manifest,
        })
    }
}

impl Serializable for NefFile {
    fn size(&self) -> usize {
        self.size()
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        use neo_vm::ExecutionEngineLimits;

        writer.write_u32(Self::MAGIC)?;

        // Compiler fixed string (64 bytes)
        let compiler_bytes = self.compiler.as_bytes();
        if compiler_bytes.len() > Self::COMPILER_LENGTH {
            return Err(IoError::invalid_data(format!(
                "Compiler length {} exceeds {} bytes",
                compiler_bytes.len(),
                Self::COMPILER_LENGTH
            )));
        }
        writer.write_bytes(compiler_bytes)?;
        if compiler_bytes.len() < Self::COMPILER_LENGTH {
            let padding = vec![0u8; Self::COMPILER_LENGTH - compiler_bytes.len()];
            writer.write_bytes(&padding)?;
        }

        // Source var string (max 256 bytes)
        if self.source.len() > Self::MAX_SOURCE_LENGTH {
            return Err(IoError::invalid_data(format!(
                "Source length exceeds {} bytes",
                Self::MAX_SOURCE_LENGTH
            )));
        }
        writer.write_var_string(&self.source)?;

        writer.write_u8(0)?; // reserved

        if self.tokens.len() > Self::MAX_TOKENS {
            return Err(IoError::invalid_data(format!(
                "Token count {} exceeds maximum {}",
                self.tokens.len(),
                Self::MAX_TOKENS
            )));
        }
        writer.write_serializable_vec(&self.tokens)?;

        writer.write_u16(0)?; // reserved

        if self.script.is_empty() {
            return Err(IoError::invalid_data("Script cannot be empty"));
        }
        let max_item_size = ExecutionEngineLimits::default().max_item_size as usize;
        if self.script.len() > max_item_size {
            return Err(IoError::invalid_data(format!(
                "Script size {} exceeds MaxItemSize {max_item_size}",
                self.script.len()
            )));
        }
        writer.write_var_bytes(&self.script)?;

        writer.write_u32(self.checksum)?;
        Ok(())
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        use neo_vm::ExecutionEngineLimits;

        let start_position = reader.position();

        let magic = reader.read_u32()?;
        if magic != Self::MAGIC {
            return Err(IoError::invalid_data(format!(
                "NEF deserialization magic mismatch: 0x{magic:08X}"
            )));
        }

        let compiler = reader.read_fixed_string(Self::COMPILER_LENGTH)?;
        let source = reader.read_var_string(Self::MAX_SOURCE_LENGTH)?;

        let reserved = reader.read_byte()?;
        if reserved != 0 {
            return Err(IoError::invalid_data("Reserved byte must be 0"));
        }

        let token_count = reader.read_var_int(Self::MAX_TOKENS as u64)? as usize;
        let tokens = (0..token_count)
            .map(|_| <MethodToken as Serializable>::deserialize(reader))
            .collect::<IoResult<Vec<_>>>()?;

        let reserved2 = reader.read_uint16()?;
        if reserved2 != 0 {
            return Err(IoError::invalid_data(
                "Reserved bytes must be 0".to_string(),
            ));
        }

        let max_item_size = ExecutionEngineLimits::default().max_item_size as usize;
        let script = reader.read_var_bytes(max_item_size)?;
        if script.is_empty() {
            return Err(IoError::invalid_data("Script cannot be empty"));
        }

        let checksum = reader.read_u32()?;

        let nef = NefFile {
            compiler,
            source,
            tokens,
            script,
            checksum,
        };

        let calculated = Self::compute_checksum(&nef);
        if calculated != checksum {
            return Err(IoError::invalid_data("CRC verification fail"));
        }

        let size = reader.position().saturating_sub(start_position);
        if size > max_item_size {
            return Err(IoError::invalid_data("Max vm item size exceed"));
        }

        Ok(nef)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::ContractManifest;
    use neo_vm::StackValue;

    #[test]
    fn contract_state_roundtrip_matches_signed_id() {
        let nef = NefFile::new("compiler".to_string(), vec![1, 2, 3]);
        let manifest = ContractManifest::new("test".to_string());
        let state = ContractState::new(-1, UInt160::zero(), nef.clone(), manifest.clone());

        let mut writer = BinaryWriter::new();
        state.serialize(&mut writer).expect("serialize");
        let bytes = writer.into_bytes();

        let mut reader = MemoryReader::new(&bytes);
        let parsed = ContractState::deserialize(&mut reader).expect("deserialize");

        assert_eq!(parsed.id, state.id);
        assert_eq!(parsed.update_counter, state.update_counter);
        assert_eq!(parsed.hash, state.hash);
        assert_eq!(parsed.nef.script, nef.script);
        assert_eq!(parsed.manifest.name, manifest.name);
        assert_eq!(bytes.len(), state.size());
    }

    #[test]
    fn contract_state_projects_to_stack_value() {
        let hash = UInt160::from_bytes(&[1u8; 20]).expect("hash");
        let nef = NefFile::new("compiler".to_string(), vec![1, 2, 3]);
        let manifest = ContractManifest::new("test".to_string());
        let mut state = ContractState::new(-7, hash, nef.clone(), manifest.clone());
        state.update_counter = 9;

        assert_eq!(
            state.to_stack_value(),
            StackValue::Array(vec![
                StackValue::Integer(-7),
                StackValue::Integer(9),
                StackValue::ByteString(hash.to_bytes()),
                StackValue::ByteString(nef.to_bytes()),
                manifest.to_stack_value(),
            ])
        );
    }

    #[test]
    fn contract_state_reads_stack_value() {
        let hash = UInt160::from_bytes(&[2u8; 20]).expect("hash");
        let nef = NefFile::new("compiler".to_string(), vec![4, 5, 6]);
        let manifest = ContractManifest::new("parsed".to_string());

        let mut state = ContractState::default();
        state
            .from_stack_value(StackValue::Array(vec![
                StackValue::Integer(11),
                StackValue::Integer(3),
                StackValue::ByteString(hash.to_bytes()),
                StackValue::ByteString(nef.to_bytes()),
                manifest.to_stack_value(),
            ]))
            .expect("contract state from stack value");

        assert_eq!(state.id, 11);
        assert_eq!(state.update_counter, 3);
        assert_eq!(state.hash, hash);
        assert_eq!(state.nef.script, nef.script);
        assert_eq!(state.manifest.name, manifest.name);
    }

    #[test]
    fn contract_state_stack_item_projection_matches_stack_value_projection() {
        let hash = UInt160::from_bytes(&[3u8; 20]).expect("hash");
        let nef = NefFile::new("compiler".to_string(), vec![7, 8, 9]);
        let manifest = ContractManifest::new("adapter".to_string());
        let state = ContractState::new(4, hash, nef, manifest);
        let expected = StackItem::try_from(state.to_stack_value()).unwrap();

        assert_eq!(state.to_stack_item().unwrap(), expected);
    }

    #[test]
    fn contract_state_direct_binary_serialization_matches_stack_value_serialization() {
        use crate::manifest::{
            ContractAbi, ContractEventDescriptor, ContractGroup, ContractMethodDescriptor,
            ContractParameterDefinition, ContractPermission, ContractPermissionDescriptor,
            WildCardContainer,
        };
        use neo_cryptography::{ECCurve, ECPoint, Hex};
        use neo_primitives::ContractParameterType;
        use neo_vm::BinarySerializer;
        use serde_json::json;

        let group_key = ECPoint::decode_compressed_with_curve(
            ECCurve::Secp256r1,
            &Hex::try_decode("036b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296")
                .unwrap(),
        )
        .unwrap();
        let parameters = vec![
            ContractParameterDefinition::new("account".to_string(), ContractParameterType::Hash160)
                .unwrap(),
            ContractParameterDefinition::new("amount".to_string(), ContractParameterType::Integer)
                .unwrap(),
        ];
        let mut manifest = ContractManifest::new("rich".to_string());
        manifest
            .groups
            .push(ContractGroup::new(group_key.clone(), vec![0xAB; 64]));
        manifest.features.insert(
            "com.example.feature".to_string(),
            json!({"enabled": true, "version": 2}),
        );
        manifest.supported_standards = vec!["NEP-17".to_string(), "NEP-11".to_string()];
        manifest.abi = ContractAbi::new(
            vec![
                ContractMethodDescriptor::new(
                    "transfer".to_string(),
                    parameters.clone(),
                    ContractParameterType::Boolean,
                    7,
                    true,
                )
                .unwrap(),
                ContractMethodDescriptor::new(
                    "balanceOf".to_string(),
                    parameters[..1].to_vec(),
                    ContractParameterType::Integer,
                    3,
                    true,
                )
                .unwrap(),
            ],
            vec![ContractEventDescriptor::new("Transfer".to_string(), parameters).unwrap()],
        );
        manifest.permissions = vec![
            ContractPermission::default_wildcard(),
            ContractPermission::new(
                ContractPermissionDescriptor::Hash(UInt160::from_bytes(&[9u8; 20]).unwrap()),
                WildCardContainer::List(vec!["transfer".to_string(), "balanceOf".to_string()]),
            ),
            ContractPermission::new(
                ContractPermissionDescriptor::Group(group_key),
                WildCardContainer::List(Vec::new()),
            ),
        ];
        manifest.trusts = WildCardContainer::List(vec![
            ContractPermissionDescriptor::Hash(UInt160::from_bytes(&[5u8; 20]).unwrap()),
            ContractPermissionDescriptor::Wildcard,
        ]);
        manifest.extra = Some(json!({"x": [1, "two"]}));
        let mut state = ContractState::new(
            -3,
            UInt160::from_bytes(&[7u8; 20]).unwrap(),
            NefFile::new("neo-test".to_string(), vec![0x11, 0x22, 0x33]),
            manifest,
        );
        state.update_counter = 42;

        let limits = ExecutionEngineLimits::default();
        let expected = BinarySerializer::serialize_stack_value(&state.to_stack_value(), &limits)
            .expect("stack value serialization");
        let actual = state
            .serialize_binary_stack_value(&limits)
            .expect("direct serialization");
        assert_eq!(actual, expected);
        assert_eq!(state.to_stack_item_direct(), state.to_stack_item().unwrap());

        let mut wildcard_manifest = ContractManifest::new_native("native".to_string());
        wildcard_manifest.supported_standards = vec!["NEP-17".to_string()];
        let wildcard_state = ContractState::new(
            1,
            UInt160::from_bytes(&[2u8; 20]).unwrap(),
            NefFile::new("neo-core-v3.0".to_string(), vec![0x40]),
            wildcard_manifest,
        );
        let expected_wildcard =
            BinarySerializer::serialize_stack_value(&wildcard_state.to_stack_value(), &limits)
                .expect("stack value serialization");
        assert_eq!(
            wildcard_state
                .serialize_binary_stack_value(&limits)
                .expect("direct serialization"),
            expected_wildcard
        );
        assert_eq!(
            wildcard_state.to_stack_item_direct(),
            wildcard_state.to_stack_item().unwrap()
        );

        let small_items = ExecutionEngineLimits {
            max_stack_size: 3,
            ..limits
        };
        assert_eq!(
            state
                .serialize_binary_stack_value(&small_items)
                .unwrap_err(),
            BinarySerializer::serialize_stack_value(&state.to_stack_value(), &small_items)
                .unwrap_err()
        );
        let small_size = ExecutionEngineLimits {
            max_item_size: 8,
            ..limits
        };
        assert_eq!(
            state.serialize_binary_stack_value(&small_size).unwrap_err(),
            BinarySerializer::serialize_stack_value(&state.to_stack_value(), &small_size)
                .unwrap_err()
        );
    }
}
