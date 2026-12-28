//! Audit the archive once per node, not once per path per block. During
//! export the streaming visitor may hold a non-reentrant DB lock. Resolve
//! references only after the scan, using the same pinned snapshot in pages.
//! Compare row totals against the fallible stream so a short page is an error.

use super::*;
use neo_mpt::{MemorySnapshot, Node, NodeType, Trie, node_key};
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_storage::persistence::{SeekDirection, StoreSnapshot};
use neo_system::state_service::record_schema as schema;

const PAGE: usize = 512;
const REF_BATCH: usize = 65_536;

#[derive(Default)]
pub(super) struct Coverage {
    pub(super) roots: u64,
    pub(super) signed: u64,
    pub(super) nodes: u64,
}

impl Coverage {
    pub(super) fn verify(&self, view: &dyn StoreSnapshot) -> Result<()> {
        // These keys may be sparse. RPC prefers the signed copy when present.
        scan(
            view,
            &schema::validated_state_root_record_key(0).to_array()[..5],
            self.signed,
            |k, v| {
                let height = u32::from_be_bytes(k[5..].try_into()?);
                let bytes = view
                    .try_get_bytes(&schema::state_root_record_key(height).to_array())
                    .with_context(|| format!("missing local archive root at {height}"))?;
                let local = schema::decode_state_root_record(height, &bytes)
                    .context("malformed local archive root")?;
                let signed = schema::decode_state_root_record(height, v)
                    .context("malformed signed archive root")?;
                ensure!(
                    signed.witness.is_some()
                        && signed.root_hash == local.root_hash
                        && signed.version == local.version,
                    "inconsistent signed archive root at {height}"
                );
                Ok(())
            },
        )?;

        let empty = Trie::<MemorySnapshot>::empty_root_hash();
        let mut refs = Vec::new();
        let mut require = |hash: UInt256| -> Result<()> {
            refs.push(hash.to_array());
            if refs.len() >= REF_BATCH {
                resolve(view, &mut refs)?;
            }
            Ok(())
        };
        scan(
            view,
            &schema::state_root_record_prefix(),
            self.roots,
            |key, v| {
                let height = u32::from_be_bytes(key[5..].try_into()?);
                let root =
                    schema::decode_state_root_record(height, v).context("invalid archive root")?;
                if root.root_hash != empty {
                    require(root.root_hash)?;
                }
                Ok(())
            },
        )?;
        let prefix = schema::trie_node_key(&[neo_mpt::NODE_KEY_PREFIX]).to_array();
        scan(view, &prefix, self.nodes, |key, v| {
            let mut r = MemoryReader::new(v);
            let node = Node::deserialize(&mut r).context("invalid archive trie node")?;
            ensure!(
                r.position() == v.len() && node.try_hash()?.as_ref() == &key[prefix.len()..],
                "indexed archive trie node does not match its key"
            );
            match node.node_type {
                NodeType::BranchNode => {
                    for child in node.children().iter().flatten() {
                        require(child.try_hash()?)?;
                    }
                }
                NodeType::ExtensionNode => {
                    let next = node
                        .next()
                        .filter(|n| n.node_type == NodeType::HashNode)
                        .context("missing archive extension child")?;
                    ensure!(
                        node.key().iter().all(|&n| n < 16),
                        "invalid archive extension path"
                    );
                    require(next.try_hash()?)?;
                }
                NodeType::LeafNode => {}
                _ => bail!("unexpected archive trie node kind"),
            }
            Ok(())
        })?;
        resolve(view, &mut refs)
    }
}

fn scan(
    view: &dyn StoreSnapshot,
    prefix: &[u8],
    expected: u64,
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let mut cursor: Option<Vec<u8>> = None;
    let mut count = 0u64;
    loop {
        let page = view.seek_limited_bytes(
            Some(prefix),
            cursor.as_deref(),
            SeekDirection::Forward,
            PAGE,
        );
        for (key, value) in &page {
            ensure!(
                key.starts_with(prefix) && cursor.as_ref().is_none_or(|last| last < key),
                "unexpected archive page order"
            );
            visit(key, value)?;
            count += 1;
        }
        if page.len() < PAGE {
            break;
        }
        cursor = page.into_iter().next_back().map(|e| e.0);
    }
    ensure!(
        count == expected,
        "incomplete archive scan: read {count} of {expected} rows"
    );
    Ok(())
}

fn resolve(view: &dyn StoreSnapshot, refs: &mut Vec<[u8; 32]>) -> Result<()> {
    refs.sort_unstable();
    refs.dedup();
    for bytes in refs.drain(..) {
        let hash = UInt256::from(bytes);
        let key = schema::trie_node_key(&node_key(&hash));
        // Every node in this same view is individually hash checked by scan.
        ensure!(
            view.with_raw_value_bytes(&key.to_array(), &mut |_| {}),
            "missing referenced archive trie node {hash}"
        );
    }
    Ok(())
}
