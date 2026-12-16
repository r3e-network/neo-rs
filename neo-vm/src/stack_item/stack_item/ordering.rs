use super::*;

// Implement PartialEq to allow stack items to be compared and used as keys in collections
impl PartialEq for StackItem {
    fn eq(&self, other: &Self) -> bool {
        self.equals(other).unwrap_or(false)
    }
}

impl Eq for StackItem {}
// Implement PartialOrd and Ord to allow stack items to be used as keys in BTreeMap
// Production-ready implementation matching C# StackItem comparison exactly
impl PartialOrd for StackItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StackItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // 1. First compare by type (matches C# StackItem type hierarchy).
        let type_order = self
            .stack_item_type()
            .to_byte()
            .cmp(&other.stack_item_type().to_byte());
        if type_order != std::cmp::Ordering::Equal {
            return type_order;
        }

        // 2. Zero-allocation fast path for all primitive / non-compound values.
        if let (Some(a_id), Some(b_id)) = (compound_identity(self), compound_identity(other)) {
            if a_id == b_id {
                return std::cmp::Ordering::Equal;
            }
            return cmp_compounds_iteratively(self, other);
        }

        cmp_non_compound_same_type(self, other)
    }
}

fn cmp_non_compound_same_type(left: &StackItem, right: &StackItem) -> std::cmp::Ordering {
    match (left, right) {
        (StackItem::Null, StackItem::Null) => std::cmp::Ordering::Equal,
        (StackItem::Boolean(a), StackItem::Boolean(b)) => a.cmp(b),
        (StackItem::Integer(a), StackItem::Integer(b)) => a.cmp(b),
        (StackItem::ByteString(a), StackItem::ByteString(b)) => a.cmp(b),
        (StackItem::Buffer(a), StackItem::Buffer(b)) => a.cmp(b),
        (StackItem::ByteString(a), StackItem::Buffer(b)) => {
            b.with_data(|data| a.as_slice().cmp(data))
        }
        (StackItem::Buffer(a), StackItem::ByteString(b)) => {
            a.with_data(|data| data.cmp(b.as_slice()))
        }
        (StackItem::Pointer(a), StackItem::Pointer(b)) => a.cmp(b),
        _ => match (left, right) {
            (StackItem::Null, _) => std::cmp::Ordering::Less,
            (_, StackItem::Null) => std::cmp::Ordering::Greater,
            (StackItem::Boolean(_), StackItem::Integer(_)) => std::cmp::Ordering::Less,
            (StackItem::Integer(_), StackItem::Boolean(_)) => std::cmp::Ordering::Greater,
            (StackItem::Boolean(_), StackItem::ByteString(_)) => std::cmp::Ordering::Less,
            (StackItem::ByteString(_), StackItem::Boolean(_)) => std::cmp::Ordering::Greater,
            (StackItem::Integer(_), StackItem::ByteString(_)) => std::cmp::Ordering::Less,
            (StackItem::ByteString(_), StackItem::Integer(_)) => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        },
    }
}

fn cmp_compounds_iteratively(left: &StackItem, right: &StackItem) -> std::cmp::Ordering {
    let mut stack: Vec<(StackItem, StackItem)> = vec![(left.clone(), right.clone())];
    let mut visited: std::collections::HashSet<(CompoundIdentity, CompoundIdentity)> =
        std::collections::HashSet::new();

    while let Some((a, b)) = stack.pop() {
        let type_order = a
            .stack_item_type()
            .to_byte()
            .cmp(&b.stack_item_type().to_byte());
        if type_order != std::cmp::Ordering::Equal {
            return type_order;
        }

        if let (Some(id_a), Some(id_b)) = (compound_identity(&a), compound_identity(&b))
            && (id_a == id_b || !visited.insert((id_a, id_b)))
        {
            continue;
        }

        match (&a, &b) {
            (StackItem::Array(arr_a), StackItem::Array(arr_b)) => {
                let a_items = arr_a.items();
                let b_items = arr_b.items();
                let len_cmp = a_items.len().cmp(&b_items.len());
                if len_cmp != std::cmp::Ordering::Equal {
                    return len_cmp;
                }
                for pair in a_items.into_iter().zip(b_items).rev() {
                    stack.push(pair);
                }
            }
            (StackItem::Struct(st_a), StackItem::Struct(st_b)) => {
                let a_items = st_a.items();
                let b_items = st_b.items();
                let len_cmp = a_items.len().cmp(&b_items.len());
                if len_cmp != std::cmp::Ordering::Equal {
                    return len_cmp;
                }
                for pair in a_items.into_iter().zip(b_items).rev() {
                    stack.push(pair);
                }
            }
            (StackItem::Map(map_a), StackItem::Map(map_b)) => {
                let len_cmp = map_a.len().cmp(&map_b.len());
                if len_cmp != std::cmp::Ordering::Equal {
                    return len_cmp;
                }
                let mut a_pairs: Vec<(StackItem, StackItem)> = map_a.items().into_iter().collect();
                let mut b_pairs: Vec<(StackItem, StackItem)> = map_b.items().into_iter().collect();
                a_pairs.sort_by(|x, y| x.0.cmp(&y.0));
                b_pairs.sort_by(|x, y| x.0.cmp(&y.0));
                for ((key_a, val_a), (key_b, val_b)) in a_pairs.into_iter().zip(b_pairs).rev() {
                    stack.push((val_a, val_b));
                    stack.push((key_a, key_b));
                }
            }
            _ => {
                let item_cmp = cmp_non_compound_same_type(&a, &b);
                if item_cmp != std::cmp::Ordering::Equal {
                    return item_cmp;
                }
            }
        }
    }

    std::cmp::Ordering::Equal
}

pub(super) const fn combine_hash(current: i32, value: i32) -> i32 {
    current.wrapping_mul(397).wrapping_add(value)
}

pub(super) fn hash_bytes(bytes: &[u8]) -> i32 {
    bytes
        .iter()
        .fold(17, |hash, byte| combine_hash(hash, i32::from(*byte)))
}
