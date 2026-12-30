use super::ordering::{combine_hash, hash_bytes};
use super::*;

impl StackItem {
    /// Creates a deep clone of the stack item.
    ///
    /// The tree is copied on an explicit frame stack and memoised by compound
    /// identity, so a chain nested as deep as `MaxStackSize` is copied without
    /// adding one native frame per level. Cycles are preserved: a compound
    /// reached a second time resolves to the copy that is still being filled.
    #[must_use]
    pub fn deep_clone(&self) -> Self {
        self.deep_clone_with_read_only(false)
    }

    pub(crate) fn deep_clone_with_read_only(&self, set_read_only: bool) -> Self {
        /// The compound that a frame is filling.
        enum Sink {
            /// An `Array` under construction.
            Array(ArrayItem),
            /// A `Struct` under construction.
            Struct(StructItem),
            /// A `Map` under construction; its sub items arrive as key, value,
            /// key, value, ... because the recursive form copied them in that
            /// order.
            Map {
                map: MapItem,
                pending_key: Option<StackItem>,
            },
        }

        /// One compound being copied and the source items it still needs.
        struct Frame {
            sink: Sink,
            target: StackItem,
            preserve_read_only: bool,
            source: std::vec::IntoIter<StackItem>,
        }

        /// Copies an item that has no children of its own, preserving `Buffer`
        /// aliasing and converting `Buffer` -> `ByteString` when `set_read_only`.
        fn clone_leaf(
            item: &StackItem,
            set_read_only: bool,
            buffer_refs: &mut rustc_hash::FxHashMap<usize, StackItem>,
        ) -> Option<StackItem> {
            match item {
                StackItem::Null => Some(StackItem::Null),
                StackItem::Boolean(value) => Some(StackItem::Boolean(*value)),
                StackItem::Integer(value) => Some(StackItem::Integer(value.clone())),
                StackItem::ByteString(value) => Some(StackItem::ByteString(value.clone())),
                StackItem::Buffer(buffer) => {
                    if let Some(known) = buffer_refs.get(&buffer.id()) {
                        Some(known.clone())
                    } else {
                        let copy = if set_read_only {
                            StackItem::ByteString(buffer.with_data(VmBytes::from_slice))
                        } else {
                            StackItem::Buffer(BufferItem::new(buffer.data()))
                        };
                        buffer_refs.insert(buffer.id(), copy.clone());
                        Some(copy)
                    }
                }
                StackItem::Pointer(pointer) => Some(StackItem::Pointer(pointer.clone())),
                StackItem::InteropInterface(interface) => {
                    Some(StackItem::InteropInterface(interface.clone()))
                }
                _ => None,
            }
        }

        /// Opens the copy of a compound and records it in `refs` before any
        /// child is visited.
        fn open(
            item: &StackItem,
            refs: &mut rustc_hash::FxHashMap<CompoundIdentity, StackItem>,
        ) -> Frame {
            match item {
                StackItem::Array(array) => {
                    let preserve_read_only = array.is_read_only();
                    let items = array.items();
                    let copy = ArrayItem::new(Vec::with_capacity(items.len()));
                    let target = StackItem::Array(copy.clone());
                    refs.insert(
                        compound_identity(item).expect("compound item"),
                        target.clone(),
                    );
                    Frame {
                        sink: Sink::Array(copy),
                        target,
                        preserve_read_only,
                        source: items.into_iter(),
                    }
                }
                StackItem::Struct(structure) => {
                    let preserve_read_only = structure.is_read_only();
                    let items = structure.items();
                    let copy = StructItem::new(Vec::with_capacity(items.len()));
                    let target = StackItem::Struct(copy.clone());
                    refs.insert(
                        compound_identity(item).expect("compound item"),
                        target.clone(),
                    );
                    Frame {
                        sink: Sink::Struct(copy),
                        target,
                        preserve_read_only,
                        source: items.into_iter(),
                    }
                }
                StackItem::Map(map) => {
                    let preserve_read_only = map.is_read_only();
                    let copy = MapItem::new(VmOrderedDictionary::new());
                    let target = StackItem::Map(copy.clone());
                    refs.insert(
                        compound_identity(item).expect("compound item"),
                        target.clone(),
                    );
                    let mut source = Vec::with_capacity(map.len() * 2);
                    for (key, value) in map {
                        source.push(key);
                        source.push(value);
                    }
                    Frame {
                        sink: Sink::Map {
                            map: copy,
                            pending_key: None,
                        },
                        target,
                        preserve_read_only,
                        source: source.into_iter(),
                    }
                }
                _ => unreachable!("only compound items are opened"),
            }
        }

        /// Stores a finished child copy in the compound being filled. The
        /// recursive form ignored the `push`/`set` results here as well.
        fn accept(sink: &mut Sink, cloned: StackItem) {
            match sink {
                Sink::Array(array) => {
                    let _ = array.push(cloned);
                }
                Sink::Struct(structure) => {
                    let _ = structure.push(cloned);
                }
                Sink::Map { map, pending_key } => match pending_key.take() {
                    None => *pending_key = Some(cloned),
                    Some(key) => {
                        let _ = map.set(key, cloned);
                    }
                },
            }
        }

        fn finish_frame(
            target: StackItem,
            preserve_read_only: bool,
            set_read_only: bool,
        ) -> StackItem {
            if preserve_read_only || set_read_only {
                match &target {
                    StackItem::Array(array) => array.set_read_only(true),
                    StackItem::Struct(structure) => structure.set_read_only(true),
                    StackItem::Map(map) => map.set_read_only(true),
                    _ => {}
                }
            }
            target
        }

        // Fast path: avoid FxHashMap/Vec allocations for leaves and flat primitive arrays/structs.
        match self {
            StackItem::Null
            | StackItem::Boolean(_)
            | StackItem::Integer(_)
            | StackItem::ByteString(_)
            | StackItem::Pointer(_)
            | StackItem::InteropInterface(_) => return self.clone(),
            StackItem::Buffer(buffer) => {
                return if set_read_only {
                    StackItem::ByteString(buffer.with_data(VmBytes::from_slice))
                } else {
                    StackItem::Buffer(BufferItem::new(buffer.data()))
                };
            }
            StackItem::Array(array) => {
                if let Some(cloned) = array.with_items(|items| {
                    let all_plain = items.iter().all(|e| {
                        matches!(
                            e,
                            StackItem::Null
                                | StackItem::Boolean(_)
                                | StackItem::Integer(_)
                                | StackItem::ByteString(_)
                                | StackItem::Pointer(_)
                                | StackItem::InteropInterface(_)
                        )
                    });
                    if !all_plain {
                        return None;
                    }
                    let mut out = Vec::with_capacity(items.len());
                    for e in items {
                        out.push(e.clone());
                    }
                    Some(out)
                }) {
                    let copy = ArrayItem::new(cloned);
                    if set_read_only || array.is_read_only() {
                        copy.set_read_only(true);
                    }
                    return StackItem::Array(copy);
                }
            }
            StackItem::Struct(structure) => {
                if let Some(cloned) = structure.with_items(|items| {
                    let all_plain = items.iter().all(|e| {
                        matches!(
                            e,
                            StackItem::Null
                                | StackItem::Boolean(_)
                                | StackItem::Integer(_)
                                | StackItem::ByteString(_)
                                | StackItem::Pointer(_)
                                | StackItem::InteropInterface(_)
                        )
                    });
                    if !all_plain {
                        return None;
                    }
                    let mut out = Vec::with_capacity(items.len());
                    for e in items {
                        out.push(e.clone());
                    }
                    Some(out)
                }) {
                    let copy = StructItem::new(cloned);
                    if set_read_only || structure.is_read_only() {
                        copy.set_read_only(true);
                    }
                    return StackItem::Struct(copy);
                }
            }
            StackItem::Map(_) => {}
        }

        let mut refs: rustc_hash::FxHashMap<CompoundIdentity, StackItem> =
            rustc_hash::FxHashMap::default();
        let mut buffer_refs: rustc_hash::FxHashMap<usize, StackItem> =
            rustc_hash::FxHashMap::default();
        let mut frames: Vec<Frame> = Vec::new();
        let mut pending = Some(self.clone());
        let mut cloned = StackItem::Null;

        loop {
            if let Some(item) = pending.take() {
                if let Some(known) =
                    compound_identity(&item).and_then(|identity| refs.get(&identity))
                {
                    cloned = known.clone();
                } else if let Some(leaf) = clone_leaf(&item, set_read_only, &mut buffer_refs) {
                    cloned = leaf;
                } else {
                    let mut frame = open(&item, &mut refs);
                    let first = frame.source.next();
                    frames.push(frame);
                    match first {
                        Some(child) => pending = Some(child),
                        None => {
                            let frame = frames.pop().expect("open frame");
                            cloned =
                                finish_frame(frame.target, frame.preserve_read_only, set_read_only);
                        }
                    }
                    continue;
                }
            }

            if frames.is_empty() {
                return cloned;
            }
            let value = std::mem::replace(&mut cloned, StackItem::Null);
            accept(&mut frames.last_mut().expect("open frame").sink, value);

            let child = frames.last_mut().and_then(|frame| frame.source.next());
            match child {
                Some(child) => pending = Some(child),
                None => {
                    let frame = frames.pop().expect("open frame");
                    cloned = finish_frame(frame.target, frame.preserve_read_only, set_read_only);
                }
            }
        }
    }

    /// Creates an immutable deep copy (`neo-vm` v3.11.5 PR #628: `Array`/`Struct`/`Map`
    /// become read-only and `Buffer` becomes `ByteString`).
    pub fn deep_copy(&self, _limits: &ExecutionEngineLimits) -> VmResult<Self> {
        Ok(self.deep_clone_with_read_only(true))
    }

    /// Clears all references to other stack items.
    pub fn clear_references(&mut self) {
        match self {
            Self::Array(array) => {
                let _ = array.clear();
            }
            Self::Struct(structure) => {
                let _ = structure.clear();
            }
            Self::Map(map) => {
                let _ = map.clear();
            }
            _ => {}
        }
    }
    /// Computes a deterministic hash code compatible with the C# implementation.
    ///
    /// Child hashes are collected on a value stack and combined in source order
    /// when their parent finishes, so a deeply nested item does not consume
    /// native stack. A compound that (through a cycle) contains itself
    /// contributes `0` instead of being folded forever.
    #[must_use]
    pub fn hash_code(&self) -> i32 {
        enum Task {
            /// Hash this item.
            Item(StackItem),
            /// Fold the `children` hashes that sit on the top of `hashes`.
            Finish {
                identity: CompoundIdentity,
                children: usize,
            },
        }

        const MAX_HASH_STEPS: usize = 131_072;

        fn leaf_hash(item: &StackItem) -> Option<i32> {
            match item {
                StackItem::Null => Some(0),
                StackItem::Boolean(value) => Some(i32::from(*value)),
                StackItem::Integer(value) => Some(hash_bytes(&value.to_signed_bytes_le())),
                StackItem::ByteString(bytes) => Some(hash_bytes(bytes)),
                StackItem::Buffer(buffer) => Some(buffer.with_data(hash_bytes)),
                StackItem::Pointer(pointer) => {
                    let script_ptr = pointer.script() as *const Script as usize as u64;
                    let mut hash = 17;
                    hash = combine_hash(hash, (script_ptr & 0xFFFF_FFFF) as i32);
                    hash = combine_hash(hash, ((script_ptr >> 32) & 0xFFFF_FFFF) as i32);
                    hash = combine_hash(hash, pointer.position() as i32);
                    Some(hash)
                }
                StackItem::InteropInterface(interface) => {
                    let addr = Arc::as_ptr(interface).cast::<()>() as usize as u64;
                    let mut hash = 17;
                    hash = combine_hash(hash, (addr & 0xFFFF_FFFF) as i32);
                    hash = combine_hash(hash, ((addr >> 32) & 0xFFFF_FFFF) as i32);
                    Some(hash)
                }
                _ => None,
            }
        }

        if let Some(hash) = leaf_hash(self) {
            return hash;
        }
        let mut tasks = vec![Task::Item(self.clone())];
        let mut hashes: Vec<i32> = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut memo: std::collections::HashMap<CompoundIdentity, i32> =
            std::collections::HashMap::new();
        let mut cycled_stack: Vec<bool> = Vec::new();
        let mut steps = 0usize;

        while let Some(task) = tasks.pop() {
            match task {
                Task::Item(item) => {
                    if let Some(hash) = leaf_hash(&item) {
                        hashes.push(hash);
                        continue;
                    }
                    let Some(identity) = compound_identity(&item) else {
                        continue;
                    };
                    if let Some(&cached) = memo.get(&identity) {
                        hashes.push(cached);
                        continue;
                    }
                    if !visited.insert(identity) {
                        if let Some(parent_cycled) = cycled_stack.last_mut() {
                            *parent_cycled = true;
                        }
                        hashes.push(0);
                        continue;
                    }
                    steps += 1;
                    if steps > MAX_HASH_STEPS {
                        visited.remove(&identity);
                        if let Some(parent_cycled) = cycled_stack.last_mut() {
                            *parent_cycled = true;
                        }
                        hashes.push(0);
                        continue;
                    }
                    let children: Vec<StackItem> = match &item {
                        StackItem::Array(array) => array.items(),
                        StackItem::Struct(structure) => structure.items(),
                        StackItem::Map(map) => {
                            let entries = map.items();
                            entries
                                .iter()
                                .flat_map(|(key, value)| [key.clone(), value.clone()])
                                .collect()
                        }
                        _ => Vec::new(),
                    };
                    cycled_stack.push(false);
                    tasks.push(Task::Finish {
                        identity,
                        children: children.len(),
                    });
                    for child in children.into_iter().rev() {
                        tasks.push(Task::Item(child));
                    }
                }
                Task::Finish { identity, children } => {
                    visited.remove(&identity);
                    let cycled = cycled_stack.pop().unwrap_or(false);
                    if cycled && let Some(parent_cycled) = cycled_stack.last_mut() {
                        *parent_cycled = true;
                    }
                    let start = hashes.len() - children;
                    let mut hash = combine_hash(17, children as i32);
                    for child in &hashes[start..] {
                        hash = combine_hash(hash, *child);
                    }
                    hashes.truncate(start);
                    if !cycled {
                        memo.insert(identity, hash);
                    }
                    hashes.push(hash);
                }
            }
        }

        hashes.pop().unwrap_or(0)
    }
}
