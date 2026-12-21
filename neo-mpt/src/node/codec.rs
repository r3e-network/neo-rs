use super::super::error::{MptError, MptResult};
use super::super::node_type::NodeType;
use super::super::profile::MptProfile;
use super::{
    BRANCH_CHILD_COUNT, ExtensionKey, MAX_KEY_LENGTH, MAX_NODE_DESERIALIZE_DEPTH, MAX_VALUE_LENGTH,
    Node, NodeBody,
};
use neo_primitives::codec::serializable::helper::{get_var_size, get_var_size_bytes};
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use neo_primitives::{UINT256_SIZE, UInt256};
use std::sync::{Arc, OnceLock};

impl Node {
    /// Returns the bytes that are written to the store for this node.
    pub(crate) fn stored_bytes(&self) -> MptResult<Vec<u8>> {
        self.stored_bytes_with_reference(self.reference)
    }

    /// Variant of [`Self::stored_bytes`] that encodes an explicit `reference`
    /// count without requiring mutation of `self.reference`.
    pub(crate) fn stored_bytes_with_reference(&self, reference: u32) -> MptResult<Vec<u8>> {
        let body = self.to_array_without_reference_profiled(None)?;
        Ok(append_reference(body, self.node_type, reference))
    }

    /// Appends `reference` to a pre-encoded node body without re-serializing.
    #[inline]
    pub(crate) fn stored_bytes_from_preimage(
        preimage: Vec<u8>,
        node_type: NodeType,
        reference: u32,
    ) -> Vec<u8> {
        append_reference(preimage, node_type, reference)
    }

    /// Returns the size of the serialized node in bytes.
    pub fn byte_size(&self) -> usize {
        let mut size = 1; // node type byte
        match self.node_type {
            NodeType::BranchNode => {
                size += self.branch_size();
                size += get_var_size(u64::from(self.reference));
            }
            NodeType::ExtensionNode => {
                size += self.extension_size();
                size += get_var_size(u64::from(self.reference));
            }
            NodeType::LeafNode => {
                size += self.leaf_size();
                size += get_var_size(u64::from(self.reference));
            }
            NodeType::HashNode => {
                size += self.hash_size();
            }
            NodeType::Empty => {}
        }
        size
    }

    /// Returns the serialized size when used as a child of another node.
    #[inline]
    pub fn byte_size_as_child(&self) -> usize {
        match self.node_type {
            NodeType::BranchNode
            | NodeType::ExtensionNode
            | NodeType::LeafNode
            | NodeType::HashNode => 1 + UINT256_SIZE,
            NodeType::Empty => 1,
        }
    }

    /// Serializes the node without the `reference` field.
    pub fn to_array_without_reference(&self) -> MptResult<Vec<u8>> {
        self.to_array_without_reference_profiled(None)
    }

    pub(super) fn to_array_without_reference_profiled(
        &self,
        profile: Option<&MptProfile>,
    ) -> MptResult<Vec<u8>> {
        match &self.body {
            NodeBody::Branch(children) => {
                // A branch has at most seventeen hash-encoded children, most of which
                // are empty in typical sparse tries. Compute the exact encoded byte
                // capacity in one scan to avoid over-allocating 562 bytes per node.
                // Reserve 1 extra byte so append_reference(reference = 1) pushes in place.
                let estimated_size: usize = 1 + children
                    .iter()
                    .map(|slot| slot.as_deref().map_or(1, Self::byte_size_as_child))
                    .sum::<usize>();
                let mut data = Vec::with_capacity(estimated_size + 1);
                data.push(NodeType::BranchNode.to_byte());
                for slot in children {
                    if let Some(child) = slot.as_deref() {
                        if !Self::push_encoded_child(&mut data, child, profile)? {
                            return self.to_array_without_reference_via_writer(profile);
                        }
                    } else {
                        data.push(NodeType::Empty.to_byte());
                    }
                }
                return Ok(data);
            }
            NodeBody::Extension { key, next } => {
                if let Some(next) = next {
                    let key_size = get_var_size_bytes(key);
                    let mut data = Vec::with_capacity(1 + key_size + next.byte_size_as_child() + 1);
                    data.push(NodeType::ExtensionNode.to_byte());
                    push_var_bytes(&mut data, key);
                    if Self::push_encoded_child(&mut data, next, profile)? {
                        return Ok(data);
                    }
                }
            }
            NodeBody::Leaf(value) => {
                let mut data = Vec::with_capacity(1 + get_var_size_bytes(value) + 1);
                data.push(NodeType::LeafNode.to_byte());
                push_var_bytes(&mut data, value);
                return Ok(data);
            }
            NodeBody::Hash(_) | NodeBody::Empty => {}
        }

        self.to_array_without_reference_via_writer(profile)
    }

    pub(in super::super) fn to_array_without_reference_via_writer(
        &self,
        profile: Option<&MptProfile>,
    ) -> MptResult<Vec<u8>> {
        let mut writer = BinaryWriter::with_capacity(self.byte_size());
        self.serialize_without_reference_profiled(&mut writer, profile)?;
        Ok(writer.into_bytes())
    }

    fn push_encoded_child(
        out: &mut Vec<u8>,
        child: &Self,
        profile: Option<&MptProfile>,
    ) -> MptResult<bool> {
        match &child.body {
            NodeBody::Empty => {
                out.push(NodeType::Empty.to_byte());
                Ok(true)
            }
            NodeBody::Hash(hash) => {
                out.push(NodeType::HashNode.to_byte());
                out.extend_from_slice(hash.as_ref());
                Ok(true)
            }
            NodeBody::Branch(_) | NodeBody::Extension { .. } | NodeBody::Leaf(_) => {
                let hash = child.try_hash_profiled(profile)?;
                out.push(NodeType::HashNode.to_byte());
                out.extend_from_slice(hash.as_ref());
                Ok(true)
            }
        }
    }

    /// Serializes the node as a child according to the C# implementation rules.
    pub fn serialize_as_child(&self, writer: &mut BinaryWriter) -> MptResult<()> {
        self.serialize_as_child_profiled(writer, None)
    }

    pub(crate) fn serialize_as_child_profiled(
        &self,
        writer: &mut BinaryWriter,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        match self.node_type {
            NodeType::BranchNode | NodeType::ExtensionNode | NodeType::LeafNode => {
                let hash = self.try_hash_profiled(profile)?;
                writer.write_u8(NodeType::HashNode.to_byte())?;
                writer.write_bytes(hash.as_ref()).map_err(MptError::from)
            }
            NodeType::HashNode | NodeType::Empty => {
                Serializable::serialize(self, writer).map_err(MptError::from)
            }
        }
    }

    /// Clones the node into the representation used while embedded inside another node.
    pub fn clone_as_child(&self) -> Self {
        match self.node_type {
            NodeType::BranchNode | NodeType::ExtensionNode | NodeType::LeafNode => {
                Self::new_hash(self.hash())
            }
            NodeType::HashNode | NodeType::Empty => self.clone(),
        }
    }

    fn branch_size(&self) -> usize {
        self.children()
            .iter()
            .map(|slot| slot.as_deref().map_or(1, Self::byte_size_as_child))
            .sum()
    }

    fn extension_size(&self) -> usize {
        let NodeBody::Extension { key, next } = &self.body else {
            return 0;
        };
        debug_assert!(
            next.is_some(),
            "extension node missing child during size computation"
        );
        let key_size = get_var_size_bytes(key);
        key_size
            + next
                .as_ref()
                .map_or_default(|child| child.byte_size_as_child())
    }

    fn leaf_size(&self) -> usize {
        get_var_size_bytes(self.value())
    }

    const fn hash_size(&self) -> usize {
        UINT256_SIZE
    }

    fn serialize_without_reference(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.serialize_without_reference_profiled(writer, None)
    }

    fn serialize_without_reference_profiled(
        &self,
        writer: &mut BinaryWriter,
        profile: Option<&MptProfile>,
    ) -> IoResult<()> {
        writer.write_u8(self.node_type.to_byte())?;
        match self.node_type {
            NodeType::BranchNode => self.serialize_branch_profiled(writer, profile)?,
            NodeType::ExtensionNode => self.serialize_extension_profiled(writer, profile)?,
            NodeType::LeafNode => self.serialize_leaf(writer)?,
            NodeType::HashNode => self.serialize_hash(writer)?,
            NodeType::Empty => {}
        }
        Ok(())
    }

    fn serialize_branch_profiled(
        &self,
        writer: &mut BinaryWriter,
        profile: Option<&MptProfile>,
    ) -> IoResult<()> {
        for slot in self.children() {
            if let Some(child) = slot.as_deref() {
                child
                    .serialize_as_child_profiled(writer, profile)
                    .map_err(|e| IoError::invalid_data(e.to_string()))?;
            } else {
                writer.write_u8(NodeType::Empty.to_byte())?;
            }
        }
        Ok(())
    }

    fn serialize_extension_profiled(
        &self,
        writer: &mut BinaryWriter,
        profile: Option<&MptProfile>,
    ) -> IoResult<()> {
        let NodeBody::Extension { key, next } = &self.body else {
            return Err(IoError::invalid_data(
                "extension node payload mismatch during serialization",
            ));
        };
        let Some(next) = next.as_ref() else {
            return Err(IoError::invalid_data(
                "extension node without child during serialization",
            ));
        };
        writer.write_var_bytes(key)?;
        next.serialize_as_child_profiled(writer, profile)
            .map_err(|e| IoError::invalid_data(e.to_string()))
    }

    fn serialize_leaf(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        // C# LeafNode serialization writes only the value.
        // The path to the leaf is encoded in the trie structure
        // (extension keys + branch positions), NOT in the leaf itself.
        writer.write_var_bytes(self.value())
    }

    fn serialize_hash(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        let NodeBody::Hash(hash) = self.body else {
            return Err(IoError::invalid_data("hash node without cached hash"));
        };
        writer.write_bytes(hash.as_ref())
    }

    fn deserialize_child(reader: &mut MemoryReader, depth: usize) -> IoResult<Option<Arc<Self>>> {
        let child_depth = depth + 1;
        if child_depth > MAX_NODE_DESERIALIZE_DEPTH {
            return Err(IoError::invalid_data("MPT node nesting depth exceeded"));
        }
        let child_type = NodeType::from_byte(reader.read_byte()?).map_err(IoError::invalid_data)?;
        match child_type {
            NodeType::Empty => Ok(None),
            NodeType::HashNode => {
                let hash = Self::deserialize_hash(reader)?;
                Ok(Some(Arc::new(Self::new_hash(hash))))
            }
            _ => Err(IoError::invalid_data(
                "serialized MPT child must be Empty or HashNode",
            )),
        }
    }

    fn deserialize_branch_with_depth(
        reader: &mut MemoryReader,
        depth: usize,
    ) -> IoResult<Box<[Option<Arc<Self>>; BRANCH_CHILD_COUNT]>> {
        let mut children = [const { None }; BRANCH_CHILD_COUNT];
        for slot in &mut children {
            *slot = Self::deserialize_child(reader, depth)?;
        }
        Ok(Box::new(children))
    }

    fn deserialize_extension_with_depth(
        reader: &mut MemoryReader,
        depth: usize,
    ) -> IoResult<(ExtensionKey, Option<Arc<Self>>)> {
        let key = reader.read_var_bytes(MAX_KEY_LENGTH)?;
        if key.is_empty() {
            return Err(IoError::invalid_data("extension node key cannot be empty"));
        }
        let next = Self::deserialize_child(reader, depth)?.or_else(|| Some(Arc::new(Self::new())));
        Ok((ExtensionKey::from_vec(key), next))
    }

    fn deserialize_leaf(reader: &mut MemoryReader) -> IoResult<Vec<u8>> {
        reader.read_var_bytes(MAX_VALUE_LENGTH)
    }

    fn deserialize_hash(reader: &mut MemoryReader) -> IoResult<UInt256> {
        let bytes = reader.read_array::<UINT256_SIZE>()?;
        UInt256::from_bytes(&bytes).map_err(|e| IoError::invalid_data(e.to_string()))
    }

    fn deserialize_with_depth(reader: &mut MemoryReader, depth: usize) -> IoResult<Self> {
        if depth > MAX_NODE_DESERIALIZE_DEPTH {
            return Err(IoError::invalid_data("MPT node nesting depth exceeded"));
        }
        let node_type = NodeType::from_byte(reader.read_byte()?).map_err(IoError::invalid_data)?;
        match node_type {
            NodeType::BranchNode => {
                let children = Self::deserialize_branch_with_depth(reader, depth)?;
                let reference = u32::try_from(reader.read_var_uint()?)
                    .map_err(|_| IoError::invalid_data("node reference overflow"))?;
                Ok(Self {
                    node_type,
                    dirty: false,
                    reference,
                    cached_hash: OnceLock::new(),
                    body: NodeBody::Branch(children),
                })
            }
            NodeType::ExtensionNode => {
                let (key, next) = Self::deserialize_extension_with_depth(reader, depth)?;
                let reference = u32::try_from(reader.read_var_uint()?)
                    .map_err(|_| IoError::invalid_data("node reference overflow"))?;
                Ok(Self {
                    node_type,
                    dirty: false,
                    reference,
                    cached_hash: OnceLock::new(),
                    body: NodeBody::Extension { key, next },
                })
            }
            NodeType::LeafNode => {
                let value = Self::deserialize_leaf(reader)?;
                let reference = u32::try_from(reader.read_var_uint()?)
                    .map_err(|_| IoError::invalid_data("node reference overflow"))?;
                Ok(Self {
                    node_type,
                    dirty: false,
                    reference,
                    cached_hash: OnceLock::new(),
                    body: NodeBody::Leaf(value),
                })
            }
            NodeType::HashNode => {
                let hash = Self::deserialize_hash(reader)?;
                Ok(Self::new_hash(hash))
            }
            NodeType::Empty => Ok(Self::new()),
        }
    }
}

impl Serializable for Node {
    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        Self::deserialize_with_depth(reader, 0)
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        self.serialize_without_reference(writer)?;
        match self.node_type {
            NodeType::BranchNode | NodeType::ExtensionNode | NodeType::LeafNode => {
                writer.write_var_uint(u64::from(self.reference))?;
            }
            NodeType::HashNode | NodeType::Empty => {}
        }
        Ok(())
    }

    fn size(&self) -> usize {
        self.byte_size()
    }
}

fn push_var_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    neo_primitives::codec::var_int::write_var_int(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

pub(crate) fn append_reference(mut body: Vec<u8>, node_type: NodeType, reference: u32) -> Vec<u8> {
    if matches!(
        node_type,
        NodeType::BranchNode | NodeType::ExtensionNode | NodeType::LeafNode
    ) {
        neo_primitives::codec::var_int::write_var_int(u64::from(reference), &mut body);
    }
    body
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_append_reference_matches_node_type() {
        let tag: u8 = kani::any();
        kani::assume(tag <= 0x04);
        let Some(nt) = NodeType::from_byte_checked(tag) else {
            unreachable!();
        };
        let reference: u32 = kani::any();
        let mut body = Vec::with_capacity(10);
        body.push(tag);
        let encoded = append_reference(body, nt, reference);
        assert!(encoded[0] == tag);
        match nt {
            NodeType::BranchNode | NodeType::ExtensionNode | NodeType::LeafNode => {
                let expected_var_len =
                    neo_primitives::codec::var_int::encoded_len(u64::from(reference));
                assert!(encoded.len() == 1 + expected_var_len);
                assert!(
                    neo_primitives::codec::var_int::read_var_int_prefix(&encoded[1..])
                        == Some((u64::from(reference), expected_var_len))
                );
            }
            NodeType::HashNode | NodeType::Empty => {
                assert!(encoded.len() == 1);
            }
        }
    }
}
