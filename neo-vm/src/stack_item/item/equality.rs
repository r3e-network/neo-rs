use super::*;

impl StackItem {
    /// Checks if two stack items are equal.
    pub fn equals(&self, other: &Self) -> VmResult<bool> {
        // Fast path: avoid HashSet/RandomState allocation and clones for all
        // non-compound pairs and cross-type mismatches.
        match (self, other) {
            (Self::Null, Self::Null) => return Ok(true),
            (Self::Boolean(a), Self::Boolean(b)) => return Ok(a == b),
            (Self::Integer(a), Self::Integer(b)) => return Ok(a == b),
            (Self::ByteString(a), Self::ByteString(b)) => return Ok(a == b),
            (Self::Buffer(a), Self::Buffer(b)) => return Ok(a.id() == b.id()),
            (Self::Pointer(a), Self::Pointer(b)) => return Ok(a == b),
            (Self::InteropInterface(a), Self::InteropInterface(b)) => {
                return Ok(Arc::ptr_eq(a, b) || a.value_equals(b.as_ref()).unwrap_or(false));
            }
            (Self::Array(_), Self::Array(_))
            | (Self::Struct(_), Self::Struct(_))
            | (Self::Map(_), Self::Map(_)) => {}
            _ => return Ok(false),
        }
        self.equals_with_refs(other, &mut std::collections::HashSet::new())
    }

    /// Checks if two stack items are equal with execution limits (aligns with C# API).
    ///
    /// C# equality is deliberately asymmetric across item kinds:
    /// - primitives compare by value (type-strict);
    /// - `Buffer`, `Array` and `Map` compare by reference;
    /// - `Struct` compares structurally, bounded by `MaxStackSize` and
    ///   `MaxComparableSize`;
    /// - `ByteString` comparisons consume `MaxComparableSize`.
    ///
    /// The previous implementation reused the un-bounded structural `equals`
    /// here, which made `EQUAL` on arrays/maps consensus-incompatible and
    /// allowed unbounded recursive comparisons.
    pub fn equals_with_limits(
        &self,
        other: &Self,
        limits: &ExecutionEngineLimits,
    ) -> VmResult<bool> {
        let mut budget = LimitBudget {
            remaining_stack: u64::from(limits.max_stack_size),
            remaining_comparable: i64::from(limits.max_comparable_size),
        };
        self.equals_with_budget_inner::<false>(other, &mut budget)
    }

    /// Pre-`HF_Huyao` equality check: identical to [`Self::equals_with_limits`]
    /// except that [`StackItem::Pointer`] compares script identity by `Arc::ptr_eq`.
    pub fn equals_with_limits_pointer_ref(
        &self,
        other: &Self,
        limits: &ExecutionEngineLimits,
    ) -> VmResult<bool> {
        let mut budget = LimitBudget {
            remaining_stack: u64::from(limits.max_stack_size),
            remaining_comparable: i64::from(limits.max_comparable_size),
        };
        self.equals_with_budget_inner::<true>(other, &mut budget)
    }

    /// Walks the pair in depth-first order using an explicit LIFO stack.
    ///
    /// Matches C# `Struct.Equals(StackItem? other, ExecutionEngineLimits limits)`:
    /// pushes the root pair onto a LIFO stack, pops one pair per iteration,
    /// decrements `MaxStackSize` and (for non-`ByteString` left items)
    /// `MaxComparableSize` at pop time, and pushes children in forward order so
    /// the last element is popped first.
    fn equals_with_budget_inner<const POINTER_REF_EQ: bool>(
        &self,
        other: &Self,
        budget: &mut LimitBudget,
    ) -> VmResult<bool> {
        fn compare_byte_strings(a: &VmBytes, b: &VmBytes, remaining: &mut i64) -> VmResult<bool> {
            if *remaining == 0 || (a.len() as i64) > *remaining {
                return Err(VmError::invalid_operation_msg(format!(
                    "The operand exceeds the maximum comparable size, {}/{}",
                    a.len(),
                    *remaining
                )));
            }
            if (b.len() as i64) > *remaining {
                return Err(VmError::invalid_operation_msg(format!(
                    "The operand exceeds the maximum comparable size, {}/{}",
                    b.len(),
                    *remaining
                )));
            }
            let compared = a.len().max(b.len()).max(1) as i64;
            *remaining -= compared;
            Ok(a.content_eq(b))
        }

        // Fast path: avoid heap allocations for all non-Struct pairs.
        match (self, other) {
            (Self::Null, Self::Null) => return Ok(true),
            (Self::Boolean(a), Self::Boolean(b)) => return Ok(a == b),
            (Self::Integer(a), Self::Integer(b)) => return Ok(a == b),
            (Self::ByteString(a), Self::ByteString(b)) => {
                return compare_byte_strings(a, b, &mut budget.remaining_comparable);
            }
            (Self::Pointer(a), Self::Pointer(b)) => {
                return Ok(if POINTER_REF_EQ {
                    a.ptr_eq_script(b)
                } else {
                    a == b
                });
            }
            (Self::Buffer(a), Self::Buffer(b)) => return Ok(a.id() == b.id()),
            (Self::Array(a), Self::Array(b)) => return Ok(a.id() == b.id()),
            (Self::Map(a), Self::Map(b)) => return Ok(a.id() == b.id()),
            (Self::InteropInterface(a), Self::InteropInterface(b)) => {
                return Ok(Arc::ptr_eq(a, b) || a.value_equals(b.as_ref()).unwrap_or(false));
            }
            (Self::ByteString(a), _) => {
                if budget.remaining_comparable == 0
                    || (a.len() as i64) > budget.remaining_comparable
                {
                    return Err(VmError::invalid_operation_msg(format!(
                        "The operand exceeds the maximum comparable size, {}/{}",
                        a.len(),
                        budget.remaining_comparable
                    )));
                }
                return Ok(false);
            }
            (Self::Struct(_), Self::Struct(_)) => {}
            _ => return Ok(false),
        }

        let mut stack = vec![(self.clone(), other.clone())];

        while let Some((left, right)) = stack.pop() {
            if budget.remaining_stack == 0 {
                return Err(VmError::invalid_operation_msg(
                    "Too many struct items to compare in struct comparison",
                ));
            }
            budget.remaining_stack -= 1;

            if let Self::ByteString(a) = left {
                match right {
                    Self::ByteString(b) => {
                        if !compare_byte_strings(&a, &b, &mut budget.remaining_comparable)? {
                            return Ok(false);
                        }
                    }
                    _ => {
                        if budget.remaining_comparable == 0
                            || (a.len() as i64) > budget.remaining_comparable
                        {
                            return Err(VmError::invalid_operation_msg(format!(
                                "The operand exceeds the maximum comparable size, {}/{}",
                                a.len(),
                                budget.remaining_comparable
                            )));
                        }
                        return Ok(false);
                    }
                }
                continue;
            }

            if budget.remaining_comparable == 0 {
                return Err(VmError::invalid_operation_msg(
                    "The operand exceeds the maximum comparable size in struct comparison",
                ));
            }
            budget.remaining_comparable -= 1;

            match (left, right) {
                (Self::Null, Self::Null) => {}
                (Self::Boolean(a), Self::Boolean(b)) if a == b => {}
                (Self::Integer(a), Self::Integer(b)) if a == b => {}
                (Self::Pointer(a), Self::Pointer(b))
                    if if POINTER_REF_EQ {
                        a.ptr_eq_script(&b)
                    } else {
                        a == b
                    } => {}
                (Self::Buffer(a), Self::Buffer(b)) if a.id() == b.id() => {}
                (Self::Array(a), Self::Array(b)) if a.id() == b.id() => {}
                (Self::Map(a), Self::Map(b)) if a.id() == b.id() => {}
                (Self::InteropInterface(a), Self::InteropInterface(b))
                    if Arc::ptr_eq(&a, &b) || a.value_equals(b.as_ref()).unwrap_or(false) => {}
                (Self::Struct(a), Self::Struct(b)) => {
                    if a.id() == b.id() {
                        continue;
                    }
                    let left_items = a.items();
                    let right_items = b.items();
                    if left_items.len() != right_items.len() {
                        return Ok(false);
                    }
                    for (left_child, right_child) in left_items.into_iter().zip(right_items) {
                        stack.push((left_child, right_child));
                    }
                }
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Checks if two stack items are equal with reference tracking to handle cycles.
    ///
    /// The pair is compared on an explicit frame stack, so an array or struct
    /// nested as deep as `MaxStackSize` compares without adding one native
    /// frame per level. The verdict — and the moments at which a pair leaves
    /// the visited set — is the same as the previous recursive form.
    fn equals_with_refs(
        &self,
        other: &Self,
        visited: &mut std::collections::HashSet<(CompoundIdentity, CompoundIdentity)>,
    ) -> VmResult<bool> {
        /// A compound pair whose elements are being compared.
        enum Frame {
            /// An `Array` or `Struct`, compared element by element.
            Sequence {
                left: Vec<StackItem>,
                right: Vec<StackItem>,
                /// Index of the next element to compare.
                index: usize,
                key: Option<(CompoundIdentity, CompoundIdentity)>,
            },
            /// A `Map`, compared entry by entry: for every left entry, search
            /// the right entries for one whose key and value are both equal.
            Map {
                left: Vec<(StackItem, StackItem)>,
                right: Vec<(StackItem, StackItem)>,
                left_index: usize,
                right_index: usize,
                stage: Stage,
                key: Option<(CompoundIdentity, CompoundIdentity)>,
            },
        }

        #[derive(Clone, Copy)]
        enum Stage {
            Key,
            Value,
        }

        /// What the comparison of one pair produced.
        enum Outcome {
            /// Decided without descending. `release` is false where the
            /// recursive form returned early, which skipped removing the pair
            /// from the visited set.
            Decided {
                value: bool,
                release: bool,
                key: Option<(CompoundIdentity, CompoundIdentity)>,
            },
            /// Descend into `frame`, starting with the given pair.
            Descend {
                frame: Box<Frame>,
                first: (StackItem, StackItem),
            },
        }

        /// What an open frame needs next.
        enum Advance {
            /// Compare the given pair.
            Request(StackItem, StackItem),
            /// The frame is done; `release` tells whether its pair leaves the
            /// visited set.
            Done { release: bool },
        }

        fn frame_key(frame: &Frame) -> Option<(CompoundIdentity, CompoundIdentity)> {
            match frame {
                Frame::Sequence { key, .. } | Frame::Map { key, .. } => *key,
            }
        }

        /// Compares two element-wise compared compounds (`Array`, `Struct`): unequal
        /// lengths or an empty pair is decided here, anything else descends into a
        /// `Frame::Sequence` with the first pair to compare.
        fn sequence(
            left_items: Vec<StackItem>,
            right_items: Vec<StackItem>,
            key: Option<(CompoundIdentity, CompoundIdentity)>,
        ) -> Outcome {
            if left_items.len() != right_items.len() {
                return Outcome::Decided {
                    value: false,
                    release: false,
                    key,
                };
            }
            let Some(first) = left_items
                .first()
                .map(|item| (item.clone(), right_items[0].clone()))
            else {
                return Outcome::Decided {
                    value: true,
                    release: true,
                    key,
                };
            };
            Outcome::Descend {
                frame: Box::new(Frame::Sequence {
                    left: left_items,
                    right: right_items,
                    index: 1,
                    key,
                }),
                first,
            }
        }

        /// Compares one pair. Growth of the visited set is undone by the
        /// caller, at the point the recursive form did it.
        fn compare_pair(
            left: &StackItem,
            right: &StackItem,
            visited: &mut std::collections::HashSet<(CompoundIdentity, CompoundIdentity)>,
        ) -> Outcome {
            let key = match (compound_identity(left), compound_identity(right)) {
                (Some(left_id), Some(right_id)) => {
                    if visited.contains(&(left_id, right_id))
                        || visited.contains(&(right_id, left_id))
                    {
                        return Outcome::Decided {
                            value: true,
                            release: false,
                            key: None,
                        };
                    }
                    let key = (left_id, right_id);
                    visited.insert(key);
                    Some(key)
                }
                _ => None,
            };

            // C# Neo VM PrimitiveType.Equals is TYPE-STRICT: only items of the
            // SAME concrete primitive type (Integer, ByteString, Boolean)
            // compare equal, and only by value within that type. Cross-type
            // comparison (e.g. `Integer(1) == ByteString([0x01])`) returns
            // FALSE in C#, even when the byte representations match.
            let decided = |value: bool| Outcome::Decided {
                value,
                release: true,
                key,
            };
            match (left, right) {
                (StackItem::Null, StackItem::Null) => decided(true),
                // Buffer uses reference equality (compound type in C# Neo VM).
                (StackItem::Buffer(a), StackItem::Buffer(b)) => decided(a.id() == b.id()),
                (StackItem::Buffer(_), _) | (_, StackItem::Buffer(_)) => decided(false),
                (StackItem::Boolean(a), StackItem::Boolean(b)) => decided(a == b),
                (StackItem::Integer(a), StackItem::Integer(b)) => decided(a == b),
                (StackItem::ByteString(a), StackItem::ByteString(b)) => decided(a == b),
                (a, b)
                    if matches!(
                        a,
                        StackItem::Boolean(_) | StackItem::Integer(_) | StackItem::ByteString(_)
                    ) && matches!(
                        b,
                        StackItem::Boolean(_) | StackItem::Integer(_) | StackItem::ByteString(_)
                    ) =>
                {
                    decided(false)
                }
                (StackItem::Pointer(a), StackItem::Pointer(b)) => decided(a == b),
                (StackItem::InteropInterface(a), StackItem::InteropInterface(b)) => {
                    decided(Arc::ptr_eq(a, b) || a.value_equals(b.as_ref()).unwrap_or(false))
                }
                (StackItem::Array(a), StackItem::Array(b)) => sequence(a.items(), b.items(), key),
                (StackItem::Struct(a), StackItem::Struct(b)) => sequence(a.items(), b.items(), key),
                (StackItem::Map(a), StackItem::Map(b)) => {
                    if a.len() != b.len() {
                        return Outcome::Decided {
                            value: false,
                            release: false,
                            key,
                        };
                    }
                    let left_entries: Vec<_> = a
                        .items()
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    let right_entries: Vec<_> = b
                        .items()
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    let Some(first) = left_entries
                        .first()
                        .map(|(left_key, _)| (left_key.clone(), right_entries[0].0.clone()))
                    else {
                        return decided(true);
                    };
                    Outcome::Descend {
                        frame: Box::new(Frame::Map {
                            left: left_entries,
                            right: right_entries,
                            left_index: 0,
                            right_index: 0,
                            stage: Stage::Key,
                            key,
                        }),
                        first,
                    }
                }
                _ => decided(false),
            }
        }

        /// Consumes the verdict of a child comparison and says what the frame
        /// needs next. A swallowed error becomes `false`, matching the
        /// `unwrap_or(false)` of the recursive map search.
        fn advance(frame: &mut Frame, result: &mut VmResult<bool>) -> Advance {
            match frame {
                Frame::Sequence {
                    left, right, index, ..
                } => {
                    if !matches!(result, Ok(true)) {
                        return Advance::Done { release: false };
                    }
                    if *index >= left.len() {
                        return Advance::Done { release: true };
                    }
                    let pair = (left[*index].clone(), right[*index].clone());
                    *index += 1;
                    Advance::Request(pair.0, pair.1)
                }
                Frame::Map {
                    left,
                    right,
                    left_index,
                    right_index,
                    stage,
                    ..
                } => {
                    if matches!(result, Ok(true)) {
                        match stage {
                            Stage::Key => {
                                *stage = Stage::Value;
                                let left_value = left[*left_index].1.clone();
                                let right_value = right[*right_index].1.clone();
                                return Advance::Request(left_value, right_value);
                            }
                            Stage::Value => {
                                // This left entry found a match.
                                *left_index += 1;
                                if *left_index >= left.len() {
                                    return Advance::Done { release: true };
                                }
                                *right_index = 0;
                            }
                        }
                    } else {
                        // The candidate failed, or its comparison errored and
                        // the error was swallowed: try the next candidate.
                        *result = Ok(false);
                        *right_index += 1;
                        if *right_index >= right.len() {
                            return Advance::Done { release: false };
                        }
                    }
                    *stage = Stage::Key;
                    let left_key = left[*left_index].0.clone();
                    let right_key = right[*right_index].0.clone();
                    Advance::Request(left_key, right_key)
                }
            }
        }

        let mut frames: Vec<Frame> = Vec::new();
        let mut equal_memo: std::collections::HashSet<(CompoundIdentity, CompoundIdentity)> =
            std::collections::HashSet::new();
        let mut hit_cycle: Vec<bool> = Vec::new();
        let mut pending = Some((self.clone(), other.clone()));
        let mut result: VmResult<bool> = Ok(true);

        loop {
            if let Some((left, right)) = pending.take() {
                if let (Some(left_id), Some(right_id)) =
                    (compound_identity(&left), compound_identity(&right))
                    && (equal_memo.contains(&(left_id, right_id))
                        || equal_memo.contains(&(right_id, left_id)))
                {
                    result = Ok(true);
                } else {
                    match compare_pair(&left, &right, visited) {
                        Outcome::Decided {
                            value,
                            release,
                            key,
                        } => {
                            if let Some(key) = key {
                                if release {
                                    visited.remove(&key);
                                }
                            } else if value
                                && compound_identity(&left).is_some()
                                && compound_identity(&right).is_some()
                            {
                                // Hit an active ancestor cycle in `visited`.
                                if let Some(top) = hit_cycle.last_mut() {
                                    *top = true;
                                }
                            }
                            result = Ok(value);
                        }
                        Outcome::Descend { frame, first } => {
                            frames.push(*frame);
                            hit_cycle.push(false);
                            pending = Some(first);
                            continue;
                        }
                    }
                }
            }

            let Some(frame) = frames.last_mut() else {
                return result;
            };
            match advance(frame, &mut result) {
                Advance::Request(left, right) => pending = Some((left, right)),
                Advance::Done { release } => {
                    let frame = frames.pop().expect("open frame");
                    let cycled = hit_cycle.pop().unwrap_or(false);
                    if cycled && let Some(top) = hit_cycle.last_mut() {
                        *top = true;
                    }
                    if let Some(key) = frame_key(&frame)
                        && release
                    {
                        visited.remove(&key);
                        if !cycled && matches!(result, Ok(true)) {
                            equal_memo.insert(key);
                        }
                    }
                }
            }
        }
    }
}
