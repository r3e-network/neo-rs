use super::*;
use alloc::collections::{BTreeMap, BTreeSet};

/// Maximum materialized tree byte budget permitted per interpreter state or clone.
pub(crate) const MAX_MATERIALIZED_BYTES: usize = 32 * 1024 * 1024;

/// Returns `true` if materializing `roots` into unshared trees exceeds `max_nodes` or `max_bytes`,
/// evaluated in O(unique nodes) via post-order memoization on compound IDs.
pub(crate) fn roots_exceed_budget<'a>(
    roots: impl IntoIterator<Item = &'a [StackValue]>,
    max_nodes: usize,
    max_bytes: usize,
) -> bool {
    enum CostStep<'a> {
        Enter(&'a StackValue),
        Leave {
            id: u64,
            nodes_before: usize,
            bytes_before: usize,
        },
    }

    let mut memo: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
    let mut total_expanded_nodes = 0usize;
    let mut total_expanded_bytes = 0usize;
    let mut stack: Vec<CostStep<'a>> = Vec::new();
    for values in roots {
        for v in values {
            stack.push(CostStep::Enter(v));
        }
    }

    while let Some(step) = stack.pop() {
        match step {
            CostStep::Enter(value) => match value {
                StackValue::Array(id, items) | StackValue::Struct(id, items) => {
                    if let Some(&(sub_nodes, sub_bytes)) = memo.get(id) {
                        total_expanded_nodes = total_expanded_nodes.saturating_add(sub_nodes);
                        total_expanded_bytes = total_expanded_bytes.saturating_add(sub_bytes);
                        if total_expanded_nodes > max_nodes || total_expanded_bytes > max_bytes {
                            return true;
                        }
                    } else {
                        let nodes_before = total_expanded_nodes;
                        let bytes_before = total_expanded_bytes;
                        total_expanded_nodes = total_expanded_nodes.saturating_add(1);
                        total_expanded_bytes = total_expanded_bytes.saturating_add(32);
                        if total_expanded_nodes > max_nodes || total_expanded_bytes > max_bytes {
                            return true;
                        }
                        stack.push(CostStep::Leave {
                            id: *id,
                            nodes_before,
                            bytes_before,
                        });
                        for child in items {
                            stack.push(CostStep::Enter(child));
                        }
                    }
                }
                StackValue::Map(id, entries) => {
                    if let Some(&(sub_nodes, sub_bytes)) = memo.get(id) {
                        total_expanded_nodes = total_expanded_nodes.saturating_add(sub_nodes);
                        total_expanded_bytes = total_expanded_bytes.saturating_add(sub_bytes);
                        if total_expanded_nodes > max_nodes || total_expanded_bytes > max_bytes {
                            return true;
                        }
                    } else {
                        let nodes_before = total_expanded_nodes;
                        let bytes_before = total_expanded_bytes;
                        total_expanded_nodes = total_expanded_nodes.saturating_add(1);
                        total_expanded_bytes = total_expanded_bytes.saturating_add(32);
                        if total_expanded_nodes > max_nodes || total_expanded_bytes > max_bytes {
                            return true;
                        }
                        stack.push(CostStep::Leave {
                            id: *id,
                            nodes_before,
                            bytes_before,
                        });
                        for (k, v) in entries {
                            stack.push(CostStep::Enter(k));
                            stack.push(CostStep::Enter(v));
                        }
                    }
                }
                StackValue::Buffer(_, bytes)
                | StackValue::ByteString(bytes)
                | StackValue::BigInteger(bytes) => {
                    total_expanded_nodes = total_expanded_nodes.saturating_add(1);
                    total_expanded_bytes =
                        total_expanded_bytes.saturating_add(bytes.len().saturating_add(32));
                    if total_expanded_nodes > max_nodes || total_expanded_bytes > max_bytes {
                        return true;
                    }
                }
                StackValue::Integer(_)
                | StackValue::Boolean(_)
                | StackValue::Pointer(_)
                | StackValue::Interop(_)
                | StackValue::Iterator(_)
                | StackValue::Null => {
                    total_expanded_nodes = total_expanded_nodes.saturating_add(1);
                    total_expanded_bytes = total_expanded_bytes.saturating_add(32);
                    if total_expanded_nodes > max_nodes || total_expanded_bytes > max_bytes {
                        return true;
                    }
                }
            },
            CostStep::Leave {
                id,
                nodes_before,
                bytes_before,
            } => {
                let sub_nodes = total_expanded_nodes.saturating_sub(nodes_before);
                let sub_bytes = total_expanded_bytes.saturating_sub(bytes_before);
                memo.insert(id, (sub_nodes, sub_bytes));
            }
        }
    }
    false
}

/// Counts the items the canonical reference counter holds for this state,
/// matching C# `ReferenceCounter` where shared compound aliases only count once.
pub(crate) fn counted_items<'a>(
    roots: impl IntoIterator<Item = &'a [StackValue]>,
    limit: usize,
) -> usize {
    let mut count = 0usize;
    let mut pending: Vec<&StackValue> = Vec::new();
    for values in roots {
        count = count.saturating_add(values.len());
        pending.extend(values.iter());
    }
    if count > limit {
        return count;
    }

    let mut seen = BTreeSet::new();
    while let Some(value) = pending.pop() {
        match value {
            StackValue::Array(id, items) | StackValue::Struct(id, items) => {
                if seen.insert(*id) {
                    count = count.saturating_add(items.len());
                    if count > limit {
                        return count;
                    }
                    pending.extend(items.iter());
                }
            }
            StackValue::Map(id, entries) => {
                if seen.insert(*id) {
                    count = count.saturating_add(entries.len().saturating_mul(2));
                    if count > limit {
                        return count;
                    }
                    for (key, value) in entries {
                        pending.push(key);
                        pending.push(value);
                    }
                }
            }
            StackValue::Buffer(_, _)
            | StackValue::Integer(_)
            | StackValue::BigInteger(_)
            | StackValue::ByteString(_)
            | StackValue::Boolean(_)
            | StackValue::Pointer(_)
            | StackValue::Interop(_)
            | StackValue::Iterator(_)
            | StackValue::Null => {}
        }
    }

    count
}
