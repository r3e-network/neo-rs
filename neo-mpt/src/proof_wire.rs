//! Wire encoding of state proofs, shared by the StateService RPC surface and
//! light clients.
//!
//! Mirrors `Neo.Plugins.StateService.StatePlugin` (`GetProof` / `VerifyProof`):
//!
//! ```text
//! proof = VarBytes(storage key) ++ VarInt(node count) ++ VarBytes(node)*
//! ```
//!
//! The storage key is the little-endian contract id followed by the contract
//! key, and every node is serialized without its reference count, exactly as
//! `Trie::try_get_proof` emits it. Both ends of a proof exchange (the node
//! serving `getproof` / `verifyproof` and a client verifying it offline) use
//! this module so the layout has a single definition.

use neo_primitives::codec::{BinaryWriter, MemoryReader};
use neo_primitives::{UINT256_SIZE, UInt256};

use super::error::MptResult;
use super::node::{BRANCH_CHILD_COUNT, MAX_KEY_LENGTH, MAX_VALUE_LENGTH};
use super::{MptError, verify_proof};

/// Upper bound on the nodes of one proof: a path visits at most one node per
/// key nibble plus the value child of the last branch.
pub const MAX_PROOF_NODES: usize = MAX_KEY_LENGTH + 1;

/// Upper bound on the size of a storage key carried by a proof, in bytes.
pub const MAX_PROOF_KEY_BYTES: usize = MAX_KEY_LENGTH / 2;

/// Serialized size of the widest branch node: a type byte plus one type byte
/// and hash per child. Branches are the widest nodes that carry no value; an
/// extension only adds a key and one tagged hash.
const BRANCH_NODE_BYTES: usize = 1 + BRANCH_CHILD_COUNT * (1 + UINT256_SIZE);

/// Largest serialized proof node. The widest one is a leaf: a type byte plus a
/// `VarBytes` value (a five-byte length prefix `0xFE` + `u32` and up to
/// [`MAX_VALUE_LENGTH`] bytes).
pub const MAX_PROOF_NODE_BYTES: usize = {
    let leaf = 1 + 5 + MAX_VALUE_LENGTH;
    assert!(
        leaf >= BRANCH_NODE_BYTES,
        "a leaf must be the widest serialized proof node"
    );
    leaf
};

/// A state proof for one storage key: the key plus the trie nodes along its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateProof {
    /// Storage key the proof testifies about: little-endian contract id ++ key.
    pub key: Vec<u8>,
    /// Trie nodes along the path, each serialized without its reference count.
    pub nodes: Vec<Vec<u8>>,
}

impl StateProof {
    /// Builds a proof from its parts, rejecting a key or node outside trie limits.
    ///
    /// # Errors
    ///
    /// Returns [`MptError::Key`] for an empty or oversized key and
    /// [`MptError::InvalidOperation`] for an empty node list, an oversized node
    /// or more nodes than a key path can visit.
    pub fn new(key: Vec<u8>, nodes: Vec<Vec<u8>>) -> MptResult<Self> {
        if key.is_empty() {
            return Err(MptError::key(
                "the key cannot be empty; at least one nibble is required",
            ));
        }
        if key.len() > MAX_PROOF_KEY_BYTES {
            return Err(MptError::key(format!(
                "key length {} exceeds maximum {}",
                key.len(),
                MAX_PROOF_KEY_BYTES
            )));
        }
        if nodes.is_empty() || nodes.len() > MAX_PROOF_NODES {
            return Err(MptError::invalid(format!(
                "proof node count {} is outside 1..={MAX_PROOF_NODES}",
                nodes.len()
            )));
        }
        if nodes
            .iter()
            .any(|node| node.is_empty() || node.len() > MAX_PROOF_NODE_BYTES)
        {
            return Err(MptError::invalid(format!(
                "proof node size is outside 1..={MAX_PROOF_NODE_BYTES} bytes"
            )));
        }
        Ok(Self { key, nodes })
    }

    /// Serializes the proof into the StateService wire format.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let payload: usize = self.nodes.iter().map(|node| node.len() + 5).sum();
        let mut writer = BinaryWriter::with_capacity(self.key.len() + 5 + 9 + payload);
        // Infallible: the writer only appends to an in-memory buffer.
        let _ = writer.write_var_bytes(&self.key);
        let _ = writer.write_var_uint(self.nodes.len() as u64);
        for node in &self.nodes {
            let _ = writer.write_var_bytes(node);
        }
        writer.into_bytes()
    }

    /// Parses a proof from the StateService wire format.
    ///
    /// # Errors
    ///
    /// Returns an error for truncated input, a key or node outside trie limits,
    /// more nodes than a key path can visit, or trailing bytes after the last
    /// node.
    pub fn decode(bytes: &[u8]) -> MptResult<Self> {
        let mut reader = MemoryReader::new(bytes);
        let key = reader.read_var_bytes(MAX_PROOF_KEY_BYTES)?;
        let count = reader.read_var_int(MAX_PROOF_NODES as u64)?;
        let mut nodes = Vec::with_capacity(count as usize);
        for _ in 0..count {
            nodes.push(reader.read_var_bytes(MAX_PROOF_NODE_BYTES)?);
        }
        if reader.position() != bytes.len() {
            return Err(MptError::invalid(
                "proof carries trailing bytes after the last node",
            ));
        }
        Self::new(key, nodes)
    }

    /// Verifies the proof against `root` and returns the proven value.
    ///
    /// # Errors
    ///
    /// Returns an error when the nodes do not hash-link to `root`, a node is
    /// malformed, or the key is absent from the proven path.
    pub fn verify(&self, root: UInt256) -> MptResult<Vec<u8>> {
        let proof: std::collections::HashSet<Vec<u8>> = self.nodes.iter().cloned().collect();
        let value = verify_proof(root, &self.key, &proof)?;
        if value.len() > MAX_VALUE_LENGTH {
            return Err(MptError::invalid(format!(
                "value length {} exceeds maximum {}",
                value.len(),
                MAX_VALUE_LENGTH
            )));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MptStoreSnapshot, Trie, node::Node};
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[derive(Default)]
    struct MemStore {
        data: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
    }

    impl MptStoreSnapshot for MemStore {
        fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
            Ok(self.data.lock().get(key).cloned())
        }

        fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
            self.data.lock().insert(key, value);
            Ok(())
        }

        fn delete(&self, key: Vec<u8>) -> MptResult<()> {
            self.data.lock().remove(&key);
            Ok(())
        }
    }

    /// Builds a trie with several keys so the proof path has a real branch.
    fn trie_with_entries() -> (UInt256, Arc<MemStore>) {
        let store = Arc::new(MemStore::default());
        let mut trie = Trie::new(store.clone(), None, false);
        for (index, value) in [
            (1u8, b"alpha".as_slice()),
            (0x10, b"beta".as_slice()),
            (0x1f, b"gamma".as_slice()),
            (0xff, b"delta".as_slice()),
        ] {
            trie.put(&[index, 0xab], value).expect("put");
        }
        trie.commit().expect("commit");
        let root = trie.root_hash().expect("root");
        (root, store)
    }

    /// Reopens the committed trie from the store the way a serving node does.
    fn proof_for(store: &Arc<MemStore>, root: UInt256, key: &[u8]) -> Vec<Vec<u8>> {
        let mut trie = Trie::new(Arc::clone(store), Some(root), false);
        let nodes = trie
            .try_get_proof(key)
            .expect("proof")
            .expect("key present");
        let mut nodes: Vec<Vec<u8>> = nodes.into_iter().collect();
        nodes.sort();
        nodes
    }

    #[test]
    fn wire_layout_matches_stateservice_fields() {
        let proof = StateProof::new(
            vec![0xff, 0xff, 0xff, 0xff, 1],
            vec![vec![2, 1, 2], vec![3]],
        )
        .expect("proof");
        let bytes = proof.encode();
        // key: 0x05, four id bytes, key byte; count: 0x02; node 1: 0x03 02 01 02; node 2: 0x01 03
        assert_eq!(
            bytes,
            vec![
                0x05, 0xff, 0xff, 0xff, 0xff, 1, 0x02, 0x03, 2, 1, 2, 0x01, 3
            ]
        );
        assert_eq!(StateProof::decode(&bytes).expect("decode"), proof);
    }

    #[test]
    fn round_trip_verifies_value_and_rejects_other_roots() {
        let (root, store) = trie_with_entries();
        for (key, expected) in [
            ([0x01u8, 0xab].as_slice(), b"alpha".as_slice()),
            ([0x10, 0xab].as_slice(), b"beta".as_slice()),
            ([0x1f, 0xab].as_slice(), b"gamma".as_slice()),
            ([0xff, 0xab].as_slice(), b"delta".as_slice()),
        ] {
            let proof = StateProof::new(key.to_vec(), proof_for(&store, root, key)).expect("proof");
            let decoded = StateProof::decode(&proof.encode()).expect("decode");
            assert_eq!(decoded.verify(root).expect("verify"), expected);
            assert!(decoded.verify(UInt256::from([0x11; 32])).is_err());
        }
    }

    #[test]
    fn tampered_node_or_key_fails_verification() {
        let (root, store) = trie_with_entries();
        let key = [0x10u8, 0xab];
        let nodes = proof_for(&store, root, &key);

        let mut tampered = nodes.clone();
        let last = tampered.last_mut().expect("leaf");
        *last = Node::new_leaf(b"stolen".to_vec())
            .to_array_without_reference()
            .expect("leaf");
        assert!(
            StateProof::new(key.to_vec(), tampered)
                .expect("proof")
                .verify(root)
                .is_err()
        );

        assert!(
            StateProof::new([0x11, 0xab].to_vec(), nodes)
                .expect("proof")
                .verify(root)
                .is_err()
        );
    }

    #[test]
    fn missing_node_fails_verification() {
        let (root, store) = trie_with_entries();
        let mut nodes = proof_for(&store, root, &[0x10, 0xab]);
        assert!(nodes.len() > 1, "path has at least a branch and a leaf");
        nodes.remove(0);
        assert!(
            StateProof::new(vec![0x10, 0xab], nodes)
                .expect("proof")
                .verify(root)
                .is_err()
        );
    }

    #[test]
    fn leaf_with_a_large_value_round_trips() {
        // Wider than the largest branch node, the bound for every other node type.
        let store = Arc::new(MemStore::default());
        let mut trie = Trie::new(store.clone(), None, false);
        let value = vec![0x5a; BRANCH_CHILD_COUNT * (1 + UINT256_SIZE)];
        trie.put(&[0x10, 0xab], &value).expect("put");
        trie.put(&[0x1f, 0xab], b"other").expect("put");
        trie.commit().expect("commit");
        let root = trie.root_hash().expect("root");

        let nodes = proof_for(&store, root, &[0x10, 0xab]);
        assert!(nodes.iter().any(|node| node.len() > BRANCH_NODE_BYTES));
        let proof = StateProof::new(vec![0x10, 0xab], nodes).expect("proof");
        let decoded = StateProof::decode(&proof.encode()).expect("decode");
        assert_eq!(decoded.verify(root).expect("verify"), value);
    }

    #[test]
    fn decode_rejects_malformed_input() {
        let (root, store) = trie_with_entries();
        let key = [0x10u8, 0xab];
        let valid = StateProof::new(key.to_vec(), proof_for(&store, root, &key))
            .expect("proof")
            .encode();

        assert!(StateProof::decode(&[]).is_err());
        assert!(
            StateProof::decode(&valid[..valid.len() - 1]).is_err(),
            "truncated"
        );
        let mut trailing = valid.clone();
        trailing.push(0);
        assert!(StateProof::decode(&trailing).is_err(), "trailing byte");

        let mut empty_key = valid.clone();
        empty_key[0] = 0;
        assert!(StateProof::decode(&empty_key).is_err(), "empty key");

        let mut zero_nodes = valid.clone();
        zero_nodes[3] = 0;
        assert!(StateProof::decode(&zero_nodes).is_err(), "zero nodes");

        let mut huge_count = valid.clone();
        huge_count[3] = 0xfd;
        huge_count.insert(4, 0xff);
        huge_count.insert(5, 0xff);
        assert!(
            StateProof::decode(&huge_count).is_err(),
            "node count above path bound"
        );

        let mut empty_node = valid;
        empty_node.push(0);
        let count = empty_node[3] + 1;
        empty_node[3] = count;
        assert!(StateProof::decode(&empty_node).is_err(), "empty node");
    }

    #[test]
    fn construction_rejects_out_of_range_parts() {
        assert!(StateProof::new(Vec::new(), vec![vec![1]]).is_err());
        assert!(StateProof::new(vec![0; MAX_PROOF_KEY_BYTES + 1], vec![vec![1]]).is_err());
        assert!(StateProof::new(vec![1], Vec::new()).is_err());
        assert!(StateProof::new(vec![1], vec![vec![0; MAX_PROOF_NODE_BYTES + 1]]).is_err());
        assert!(StateProof::new(vec![1], vec![vec![1]; MAX_PROOF_NODES + 1]).is_err());
        assert!(
            StateProof::new(
                vec![0; MAX_PROOF_KEY_BYTES],
                vec![vec![0; MAX_PROOF_NODE_BYTES]]
            )
            .is_ok()
        );
    }

    #[test]
    fn verify_proof_rejects_deep_hash_chain_and_inline_nested_wire_nodes_without_stack_overflow() {
        use crate::node::BRANCH_VALUE_INDEX;
        use neo_cryptography::Crypto;
        use neo_primitives::codec::{MemoryReader, Serializable};

        // 1. Direct HashNode->HashNode indirection must return Err cleanly.
        let leaf = Node::new_leaf(b"v".to_vec())
            .to_array_without_reference()
            .expect("leaf");
        let leaf_hash = UInt256::from_bytes(&Crypto::hash256(&leaf)).unwrap();
        let hash_node_bytes = {
            let mut buf = vec![0x03];
            buf.extend_from_slice(leaf_hash.as_ref());
            buf
        };
        let hash_node_hash = UInt256::from_bytes(&Crypto::hash256(&hash_node_bytes)).unwrap();
        let mut hash_set = std::collections::HashSet::new();
        hash_set.insert(leaf);
        hash_set.insert(hash_node_bytes);
        assert!(crate::verify_proof(hash_node_hash, &[0x01], &hash_set).is_err());

        // 2. Branch node serialized child validation test.
        let mut branch_bytes = vec![0x00]; // BranchNode
        for i in 0..BRANCH_CHILD_COUNT {
            if i == BRANCH_VALUE_INDEX {
                branch_bytes.push(0x03);
                branch_bytes.extend_from_slice(leaf_hash.as_ref());
            } else {
                branch_bytes.push(0x04); // Empty
            }
        }
        branch_bytes.push(0x01);
        let mut branch_reader = MemoryReader::new(&branch_bytes);
        assert!(<Node as Serializable>::deserialize(&mut branch_reader).is_ok());

        // 3. A deeply nested inline ExtensionNode wire payload (exceeding MAX_NODE_DESERIALIZE_DEPTH)
        // must be rejected on deserialization without blowing the stack or creating deep Drop trees.
        let mut deep_inline = vec![0x04]; // Empty child
        for _ in 0..=(crate::node::MAX_NODE_DESERIALIZE_DEPTH + 2) {
            let mut wrapped = vec![0x01, 0x01, 0x00]; // ExtensionNode, key len=1, key=[0x00]
            wrapped.extend_from_slice(&deep_inline);
            wrapped.push(0x01); // reference
            deep_inline = wrapped;
        }
        let mut deep_reader = MemoryReader::new(&deep_inline);
        assert!(<Node as Serializable>::deserialize(&mut deep_reader).is_err());
        let deep_root = UInt256::from_bytes(&Crypto::hash256(&deep_inline)).unwrap();
        let mut proof_nodes = std::collections::HashSet::new();
        proof_nodes.insert(deep_inline);
        assert!(crate::verify_proof(deep_root, &[0x00; 82], &proof_nodes).is_err());

        // 4. Chain of 300 BranchNodes linked in store exceeding traversal budget must return Err cleanly.
        let store = Arc::new(MemStore::default());
        let mut h = leaf_hash;
        for _ in 0..300 {
            let mut branch = vec![0x00];
            branch.extend([0x04u8; 16]); // Empty children 0..15
            branch.push(0x03); // HashNode at value slot (child 16)
            branch.extend_from_slice(h.as_ref());
            h = UInt256::from_bytes(&Crypto::hash256(&branch)).unwrap();
            let mut stored = branch;
            stored.push(1);
            let mut key = vec![0xf0];
            key.extend_from_slice(h.as_ref());
            store.put(key, stored).unwrap();
        }
        let mut trie = Trie::new(store, Some(h), false);
        assert!(trie.get(&[]).is_err());

        // 5. Leaf node carrying MAX_VALUE_LENGTH bytes uses 1 + 5 + MAX_VALUE_LENGTH bytes.
        let encoded_leaf = Node::new_leaf(vec![0xAB; MAX_VALUE_LENGTH])
            .to_array_without_reference()
            .unwrap();
        assert_eq!(encoded_leaf.len(), MAX_PROOF_NODE_BYTES);
        let proof = StateProof::new(vec![0x01, 0x02], vec![encoded_leaf]).unwrap();
        let encoded_proof = proof.encode();
        let decoded_proof = StateProof::decode(&encoded_proof).unwrap();
        assert_eq!(decoded_proof, proof);
    }
}
