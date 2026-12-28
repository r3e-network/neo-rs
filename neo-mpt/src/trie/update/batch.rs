//! Divide-and-conquer sorted batch update for full-state MPT tries.

use super::*;
#[cfg(feature = "parallel")]
use rayon::prelude::*;

const PARALLEL_BATCH_MIN_ITEMS: usize = 64;

pub(crate) struct BatchItem {
    start: usize,
    end: usize,
    value: Option<Vec<u8>>,
}

/// Compacts all `Some(_)` put items to the front of `slice` in place while
/// preserving their sorted key order, avoiding temporary `Vec<PutItem>` heap allocs.
#[inline]
fn compact_puts_in_place(slice: &mut [BatchItem]) -> &mut [BatchItem] {
    let mut write = 0usize;
    for read in 0..slice.len() {
        if slice[read].value.is_some() {
            if write != read {
                slice.swap(write, read);
            }
            write += 1;
        }
    }
    &mut slice[..write]
}

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    fn validate_batch_slices(items: &[(Vec<u8>, Option<Vec<u8>>)]) -> MptResult<(usize, bool)> {
        let mut total_key_bytes = 0usize;
        let mut strictly_sorted = true;
        for (idx, (key, value)) in items.iter().enumerate() {
            if key.is_empty() {
                return Err(MptError::key(
                    "the key cannot be empty; at least one nibble is required",
                ));
            }
            let nibble_len = key.len().saturating_mul(2);
            if nibble_len > MAX_KEY_LENGTH {
                return Err(MptError::key(format!(
                    "key length {nibble_len} exceeds maximum {MAX_KEY_LENGTH}"
                )));
            }
            if let Some(val) = value {
                Self::ensure_value_length(val)?;
            }
            total_key_bytes += key.len();
            if idx > 0 && items[idx - 1].0 >= *key {
                strictly_sorted = false;
            }
        }
        Ok((total_key_bytes, strictly_sorted))
    }

    #[inline]
    fn extend_nibbles(out: &mut Vec<u8>, key: &[u8]) {
        for &byte in key {
            out.push(byte >> 4);
            out.push(byte & 0x0F);
        }
    }

    fn push_arena_key_nibbles(&mut self, key: &[u8]) -> (usize, usize) {
        let start = self.nibble_arena.len();
        Self::extend_nibbles(&mut self.nibble_arena, key);
        let end = self.nibble_arena.len();
        self.batch_ranges.push((start, end));
        (start, end)
    }

    fn apply_prepared_arena_batch(
        &mut self,
        batch: &mut [BatchItem],
        parallel: bool,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        if !self.root.is_empty() {
            Self::prefetch_arena_ranges(
                &mut self.cache,
                &mut self.root,
                profile,
                &self.nibble_arena,
                &self.batch_ranges,
                &mut self.prefetch_frontier,
                &mut self.prefetch_active,
            )?;
        }

        #[cfg(feature = "parallel")]
        let budget = if parallel {
            rayon::current_num_threads().saturating_mul(4).max(8)
        } else {
            0
        };
        #[cfg(not(feature = "parallel"))]
        let budget = {
            let _ = parallel;
            0
        };
        let _ = Self::apply_batch_node(
            Some(&mut self.cache),
            self.full_state,
            profile,
            &mut self.root,
            &self.nibble_arena,
            batch,
            0,
            parallel,
            budget,
        )?;
        Ok(())
    }

    /// Applies a pre-sorted batch of `(key, Option<value>)` updates in place
    /// without cloning owned values on full-state tries.
    ///
    /// Falls back cleanly to sequential `put_owned`/`delete` on non-full-state
    /// tries, tiny batches, or non-strictly-sorted inputs while returning the
    /// exact same canonical errors for invalid key/value sizes.
    pub fn apply_sorted_owned_batch(
        &mut self,
        mut items: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        parallel: bool,
    ) -> MptResult<()> {
        self.apply_sorted_owned_batch_draining(&mut items, parallel)
    }

    /// Draining variant of [`Self::apply_sorted_owned_batch`] that moves each
    /// element while preserving the caller's outer vector allocation across calls.
    pub fn apply_sorted_owned_batch_draining(
        &mut self,
        items: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
        parallel: bool,
    ) -> MptResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let (total_key_bytes, strictly_sorted) = match Self::validate_batch_slices(items) {
            Ok(meta) => meta,
            Err(err) => {
                items.clear();
                return Err(err);
            }
        };

        let profile = self.profile.clone();
        let _timer = MptProfileTimer::new(profile.as_deref(), MptProfileStage::Update);

        if !self.full_state || items.len() < 4 || !strictly_sorted {
            let mut arena = std::mem::take(&mut self.nibble_arena);
            arena.clear();
            arena.reserve(total_key_bytes * 2);
            let mut ranges = std::mem::take(&mut self.batch_ranges);
            ranges.clear();
            ranges.reserve(items.len());
            for (key, _) in items.iter() {
                let start = arena.len();
                Self::extend_nibbles(&mut arena, key);
                ranges.push((start, arena.len()));
            }
            let mut result = Ok(());
            for ((_, value), &(start, end)) in items.drain(..).zip(ranges.iter()) {
                let path = &arena[start..end];
                let outcome = match value {
                    Some(val) => self.put_validated_nibbles_owned(path, val),
                    None => self.delete_validated_nibbles(path).map(|_| ()),
                };
                if let Err(error) = outcome {
                    result = Err(error);
                    break;
                }
            }
            items.clear();
            arena.clear();
            ranges.clear();
            self.nibble_arena = arena;
            self.batch_ranges = ranges;
            return result;
        }

        self.nibble_arena.clear();
        self.nibble_arena.reserve(total_key_bytes * 2);
        self.batch_ranges.clear();
        self.batch_ranges.reserve(items.len());
        let mut batch = std::mem::take(&mut self.batch_items);
        batch.clear();
        batch.reserve(items.len());
        for (key, value) in items.drain(..) {
            let (start, end) = self.push_arena_key_nibbles(&key);
            batch.push(BatchItem { start, end, value });
        }

        let res = self.apply_prepared_arena_batch(&mut batch, parallel, profile.as_deref());
        batch.clear();
        self.batch_items = batch;
        res
    }

    /// Borrowed-slice variant of [`Self::apply_sorted_owned_batch`] without cloning keys.
    pub fn apply_sorted_batch(
        &mut self,
        items: &[(Vec<u8>, Option<Vec<u8>>)],
        parallel: bool,
    ) -> MptResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let (total_key_bytes, strictly_sorted) = Self::validate_batch_slices(items)?;

        let profile = self.profile.clone();
        let _timer = MptProfileTimer::new(profile.as_deref(), MptProfileStage::Update);

        if !self.full_state || items.len() < 4 || !strictly_sorted {
            let mut arena = std::mem::take(&mut self.nibble_arena);
            arena.clear();
            arena.reserve(total_key_bytes * 2);
            let mut ranges = std::mem::take(&mut self.batch_ranges);
            ranges.clear();
            ranges.reserve(items.len());
            for (key, _) in items {
                let start = arena.len();
                Self::extend_nibbles(&mut arena, key);
                ranges.push((start, arena.len()));
            }
            let mut result = Ok(());
            for ((_, value), &(start, end)) in items.iter().zip(ranges.iter()) {
                let path = &arena[start..end];
                let outcome = match value {
                    Some(val) => self.put_validated_nibbles_owned(path, val.clone()),
                    None => self.delete_validated_nibbles(path).map(|_| ()),
                };
                if let Err(error) = outcome {
                    result = Err(error);
                    break;
                }
            }
            arena.clear();
            ranges.clear();
            self.nibble_arena = arena;
            self.batch_ranges = ranges;
            return result;
        }

        self.nibble_arena.clear();
        self.nibble_arena.reserve(total_key_bytes * 2);
        self.batch_ranges.clear();
        self.batch_ranges.reserve(items.len());
        let mut batch = std::mem::take(&mut self.batch_items);
        batch.clear();
        batch.reserve(items.len());
        for (key, value) in items {
            let (start, end) = self.push_arena_key_nibbles(key);
            batch.push(BatchItem {
                start,
                end,
                value: value.clone(),
            });
        }

        let res = self.apply_prepared_arena_batch(&mut batch, parallel, profile.as_deref());
        batch.clear();
        self.batch_items = batch;
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_batch_node(
        mut cache: Option<&mut MptCache<S>>,
        full_state: bool,
        profile: Option<&MptProfile>,
        node: &mut Node,
        arena: &[u8],
        slice: &mut [BatchItem],
        depth: usize,
        parallel: bool,
        budget: usize,
    ) -> MptResult<bool> {
        if slice.is_empty() {
            return Ok(false);
        }
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("MPT put depth limit exceeded"));
        }

        match node.node_type {
            NodeType::Empty => {
                let puts = compact_puts_in_place(slice);
                if puts.is_empty() {
                    return Ok(false);
                }
                *node = build_from_sorted_puts(arena, puts, depth, parallel, budget)?;
                Ok(true)
            }
            NodeType::HashNode => {
                let cache_ref = cache.as_deref_mut().ok_or_else(|| {
                    MptError::storage("cache required to resolve hash during trie put")
                })?;
                let resolved = cache_ref
                    .resolve_node(&node.hash())?
                    .ok_or_else(|| MptError::storage("unable to resolve hash during trie put"))?;
                if resolved.node_type == NodeType::HashNode {
                    return Err(MptError::invalid(
                        "hash node resolved to another hash node during trie put",
                    ));
                }
                *node = resolved;
                Self::apply_batch_node(
                    cache, full_state, profile, node, arena, slice, depth, parallel, budget,
                )
            }
            NodeType::LeafNode => {
                if slice[0].end == slice[0].start + depth {
                    let first_val = slice[0].value.take();
                    match first_val {
                        Some(val) => {
                            let same = val.as_slice() == node.value();
                            if !same {
                                *node = Node::new_leaf(val);
                            }
                            if slice.len() == 1 {
                                return Ok(!same);
                            }
                            let puts = compact_puts_in_place(&mut slice[1..]);
                            if puts.is_empty() {
                                return Ok(!same);
                            }
                            let mut branch = Node::new_branch();
                            let old_leaf = std::mem::take(node);
                            branch.set_child(BRANCH_VALUE_INDEX, old_leaf);
                            populate_branch_with_puts(
                                &mut branch,
                                arena,
                                puts,
                                depth,
                                parallel,
                                budget,
                            )?;
                            *node = branch;
                            return Ok(true);
                        }
                        None => {
                            *node = Node::new();
                            if slice.len() == 1 {
                                return Ok(true);
                            }
                            let _ = Self::apply_batch_node(
                                cache,
                                full_state,
                                profile,
                                node,
                                arena,
                                &mut slice[1..],
                                depth,
                                parallel,
                                budget,
                            )?;
                            return Ok(true);
                        }
                    }
                }

                let puts = compact_puts_in_place(slice);
                if puts.is_empty() {
                    return Ok(false);
                }
                let mut branch = Node::new_branch();
                let old_leaf = std::mem::take(node);
                branch.set_child(BRANCH_VALUE_INDEX, old_leaf);
                populate_branch_with_puts(&mut branch, arena, puts, depth, parallel, budget)?;
                *node = branch;
                Ok(true)
            }
            NodeType::ExtensionNode => {
                let ext_len = node.key().len();
                let first_path = &arena[slice[0].start + depth..slice[0].end];
                let last_idx = slice.len() - 1;
                let last_path = &arena[slice[last_idx].start + depth..slice[last_idx].end];
                if first_path.starts_with(node.key()) && last_path.starts_with(node.key()) {
                    let mutated = {
                        let next = node
                            .get_next_mut()
                            .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                        Self::apply_batch_node(
                            cache,
                            full_state,
                            profile,
                            next,
                            arena,
                            slice,
                            depth + ext_len,
                            parallel,
                            budget,
                        )?
                    };
                    if !mutated {
                        return Ok(false);
                    }
                    if node.next().is_none_or(|n| n.is_empty()) {
                        *node = node.take_next().unwrap_or_default();
                        return Ok(true);
                    }
                    if node
                        .next()
                        .is_some_and(|n| n.node_type == NodeType::ExtensionNode)
                    {
                        let mut next_node = node.take_next().ok_or_else(|| {
                            MptError::invalid("extension node missing child during take")
                        })?;
                        let next_key = next_node.take_key_inline();
                        let next_next = next_node.take_next_arc();
                        node.extend_key(&next_key);
                        node.set_next_arc(next_next);
                    }
                    node.set_dirty();
                    return Ok(true);
                }

                // Items diverge from or terminate inside this extension's key:
                // execute sequentially through the canonical single-key paths.
                let cache_ref = cache.as_deref_mut().ok_or_else(|| {
                    MptError::storage("cache required for extension divergence during trie put")
                })?;
                let mut any_mutated = false;
                for item in slice.iter_mut() {
                    let path = &arena[item.start + depth..item.end];
                    match item.value.take() {
                        Some(val) => {
                            Self::put_internal_inner(
                                cache_ref,
                                full_state,
                                profile,
                                node,
                                path,
                                Node::new_leaf(val),
                                depth,
                            )?;
                            any_mutated = true;
                        }
                        None => {
                            if Self::try_delete_node_inner(
                                cache_ref, full_state, profile, node, path, depth,
                            )? {
                                any_mutated = true;
                            }
                        }
                    }
                }
                Ok(any_mutated)
            }
            NodeType::BranchNode => {
                // Partition sorted `slice` into contiguous bucket ranges for up to 17 slots.
                let mut bucket_ranges: [(usize, usize, bool); BRANCH_CHILD_COUNT] =
                    [(0, 0, false); BRANCH_CHILD_COUNT];
                let mut cursor = 0usize;
                if slice[0].end == slice[0].start + depth {
                    let has_delete = slice[0].value.is_none();
                    bucket_ranges[BRANCH_VALUE_INDEX] = (0, 1, has_delete);
                    cursor = 1;
                }
                while cursor < slice.len() {
                    let nibble = arena[slice[cursor].start + depth] as usize;
                    let start = cursor;
                    let mut has_delete = slice[cursor].value.is_none();
                    cursor += 1;
                    while cursor < slice.len()
                        && arena[slice[cursor].start + depth] as usize == nibble
                    {
                        if slice[cursor].value.is_none() {
                            has_delete = true;
                        }
                        cursor += 1;
                    }
                    bucket_ranges[nibble] = (start, cursor, has_delete);
                }

                // Parallel/serial build pass for empty child slots directly over
                // disjoint sub-slices of `slice` without allocating `Vec<PutItem>`.
                let mut handled_empty = [false; 16];
                let mut empty_count = 0usize;
                let mut empty_parallel_total = 0usize;
                for (nibble, &(start, end, _)) in bucket_ranges.iter().enumerate().take(16) {
                    if start < end && node.child(nibble).is_none() {
                        handled_empty[nibble] = true;
                        empty_count += 1;
                        empty_parallel_total += end - start;
                    }
                }

                let mut any_mutated = false;
                let mut any_deleted = false;

                if empty_count > 0 {
                    if parallel
                        && budget > 1
                        && empty_count >= 2
                        && empty_parallel_total >= PARALLEL_BATCH_MIN_ITEMS
                    {
                        let child_budget = (budget / empty_count).max(1);
                        let mut empty_tasks: Vec<(usize, &mut [BatchItem])> =
                            Vec::with_capacity(empty_count);
                        let mut tail: &mut [BatchItem] = slice;
                        let mut consumed = 0usize;
                        for (nibble, &(start, end, _)) in bucket_ranges.iter().enumerate().take(16)
                        {
                            if !handled_empty[nibble] {
                                continue;
                            }
                            let skip = start - consumed;
                            let (_, after_skip) = tail.split_at_mut(skip);
                            let (sub, rest) = after_skip.split_at_mut(end - start);
                            tail = rest;
                            consumed = end;
                            empty_tasks.push((nibble, sub));
                        }
                        #[cfg(feature = "parallel")]
                        let built: Vec<MptResult<(usize, Option<Node>)>> = empty_tasks
                            .into_par_iter()
                            .map(|(nibble, sub)| {
                                let puts = compact_puts_in_place(sub);
                                if puts.is_empty() {
                                    return Ok((nibble, None));
                                }
                                let child = build_from_sorted_puts(
                                    arena,
                                    puts,
                                    depth + 1,
                                    true,
                                    child_budget,
                                )?;
                                Ok((nibble, Some(child)))
                            })
                            .collect();
                        #[cfg(not(feature = "parallel"))]
                        let built: Vec<MptResult<(usize, Option<Node>)>> = {
                            let _ = child_budget;
                            empty_tasks
                                .into_iter()
                                .map(|(nibble, sub)| {
                                    let puts = compact_puts_in_place(sub);
                                    if puts.is_empty() {
                                        return Ok((nibble, None));
                                    }
                                    let child =
                                        build_from_sorted_puts(arena, puts, depth + 1, false, 0)?;
                                    Ok((nibble, Some(child)))
                                })
                                .collect()
                        };
                        for res in built {
                            if let (nibble, Some(child)) = res? {
                                node.set_child(nibble, child);
                                any_mutated = true;
                            }
                        }
                    } else {
                        for (nibble, &(start, end, _)) in bucket_ranges.iter().enumerate().take(16)
                        {
                            if !handled_empty[nibble] {
                                continue;
                            }
                            let puts = compact_puts_in_place(&mut slice[start..end]);
                            if !puts.is_empty() {
                                let child =
                                    build_from_sorted_puts(arena, puts, depth + 1, false, 0)?;
                                node.set_child(nibble, child);
                                any_mutated = true;
                            }
                        }
                    }
                }

                // Value slot if any
                let (v_start, v_end, v_has_delete) = bucket_ranges[BRANCH_VALUE_INDEX];
                if v_start < v_end {
                    let item = &mut slice[v_start];
                    match item.value.take() {
                        Some(val) => {
                            node.set_child(BRANCH_VALUE_INDEX, Node::new_leaf(val));
                            any_mutated = true;
                        }
                        None => {
                            if node.child(BRANCH_VALUE_INDEX).is_some() {
                                node.clear_child(BRANCH_VALUE_INDEX);
                                any_mutated = true;
                                if v_has_delete {
                                    any_deleted = true;
                                }
                            }
                        }
                    }
                }

                // Populated non-empty child slots: parallelize independent resolved
                // put subtrees when work exceeds `PARALLEL_BATCH_MIN_ITEMS`.
                let mut handled_populated = [false; 16];
                if parallel && budget > 1 {
                    let mut eligible_slots = [false; 16];
                    let mut eligible_count = 0usize;
                    let mut eligible_items = 0usize;
                    for (nibble, &(start, end, has_delete)) in
                        bucket_ranges.iter().enumerate().take(16)
                    {
                        if start < end
                            && !handled_empty[nibble]
                            && !has_delete
                            && let Some(child) = node.child(nibble)
                            && slice_paths_resolved_puts_only(
                                child,
                                arena,
                                &slice[start..end],
                                depth + 1,
                            )
                        {
                            eligible_slots[nibble] = true;
                            eligible_count += 1;
                            eligible_items += end - start;
                        }
                    }

                    if eligible_count >= 2 && eligible_items >= PARALLEL_BATCH_MIN_ITEMS {
                        let child_budget = (budget / eligible_count).max(1);
                        let mut tasks: Vec<(usize, Node, &mut [BatchItem])> =
                            Vec::with_capacity(eligible_count);
                        // Split `slice` in-place into disjoint mutable sub-slices by sorted
                        // bucket offset, avoiding per-bucket Vec<BatchItem> allocations.
                        let mut tail: &mut [BatchItem] = slice;
                        let mut consumed = 0usize;
                        for (nibble, &(start, end, _)) in bucket_ranges.iter().enumerate().take(16)
                        {
                            if !eligible_slots[nibble] {
                                continue;
                            }
                            handled_populated[nibble] = true;
                            let skip = start - consumed;
                            let (_, after_skip) = tail.split_at_mut(skip);
                            let (sub, rest) = after_skip.split_at_mut(end - start);
                            tail = rest;
                            consumed = end;
                            let child_slot = node.get_child_mut(nibble).ok_or_else(|| {
                                MptError::invalid("branch child index out of bounds")
                            })?;
                            let child = std::mem::take(child_slot);
                            tasks.push((nibble, child, sub));
                        }
                        #[cfg(feature = "parallel")]
                        let results: Vec<MptResult<(usize, Node, bool)>> = tasks
                            .into_par_iter()
                            .map(|(nibble, mut child, sub)| {
                                let mutated = Self::apply_batch_node(
                                    None,
                                    full_state,
                                    profile,
                                    &mut child,
                                    arena,
                                    sub,
                                    depth + 1,
                                    true,
                                    child_budget,
                                )?;
                                Ok((nibble, child, mutated))
                            })
                            .collect();
                        #[cfg(not(feature = "parallel"))]
                        let results: Vec<MptResult<(usize, Node, bool)>> = {
                            let _ = child_budget;
                            tasks
                                .into_iter()
                                .map(|(nibble, mut child, sub)| {
                                    let mutated = Self::apply_batch_node(
                                        None,
                                        full_state,
                                        profile,
                                        &mut child,
                                        arena,
                                        sub,
                                        depth + 1,
                                        false,
                                        0,
                                    )?;
                                    Ok((nibble, child, mutated))
                                })
                                .collect()
                        };
                        for res in results {
                            let (nibble, child, mutated) = res?;
                            if child.is_empty() {
                                node.clear_child(nibble);
                            } else {
                                node.set_child(nibble, child);
                            }
                            if mutated {
                                any_mutated = true;
                            }
                        }
                    }
                }

                for (nibble, &(start, end, has_delete)) in bucket_ranges.iter().enumerate().take(16)
                {
                    if start >= end || handled_empty[nibble] || handled_populated[nibble] {
                        continue;
                    }
                    let mutated = {
                        let child = node
                            .get_child_mut(nibble)
                            .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                        Self::apply_batch_node(
                            cache.as_deref_mut(),
                            full_state,
                            profile,
                            child,
                            arena,
                            &mut slice[start..end],
                            depth + 1,
                            parallel,
                            budget,
                        )?
                    };
                    if mutated {
                        any_mutated = true;
                        if node.child(nibble).is_some_and(|c| c.is_empty()) {
                            node.clear_child(nibble);
                            if has_delete {
                                any_deleted = true;
                            }
                        } else if has_delete {
                            any_deleted = true;
                        }
                    }
                }

                if !any_mutated {
                    return Ok(false);
                }

                if any_deleted {
                    let cache_ref = cache.ok_or_else(|| {
                        MptError::storage("cache required to collapse branch after delete")
                    })?;
                    Self::collapse_branch_after_delete(cache_ref, node)?;
                } else {
                    node.set_dirty();
                }
                Ok(true)
            }
        }
    }

    fn collapse_branch_after_delete(cache: &mut MptCache<S>, node: &mut Node) -> MptResult<()> {
        let mut indexes = [0u8; 2];
        let mut count = 0usize;
        for (i, slot) in node.children().iter().enumerate() {
            if slot.as_ref().is_some_and(|c| !c.is_empty()) {
                indexes[count] = i as u8;
                count += 1;
                if count > 1 {
                    node.set_dirty();
                    return Ok(());
                }
            }
        }
        if count == 0 {
            *node = Node::new();
            return Ok(());
        }
        let last_index = indexes[0];
        let Some(last_child_arc) = node.children()[last_index as usize].clone() else {
            *node = Node::new();
            return Ok(());
        };
        if last_index as usize == BRANCH_VALUE_INDEX {
            *node = match Arc::try_unwrap(last_child_arc) {
                Ok(n) => n,
                Err(arc) => (*arc).clone(),
            };
            return Ok(());
        }
        let mut last_child = if last_child_arc.node_type == NodeType::HashNode {
            let resolved = cache
                .resolve_node(&last_child_arc.hash())?
                .ok_or_else(|| MptError::storage("unable to resolve hash during trie delete"))?;
            if resolved.node_type == NodeType::HashNode {
                return Err(MptError::invalid(
                    "hash node resolved to another hash node during trie delete",
                ));
            }
            resolved
        } else {
            match Arc::try_unwrap(last_child_arc) {
                Ok(n) => n,
                Err(arc) => (*arc).clone(),
            }
        };
        if last_child.node_type == NodeType::ExtensionNode {
            last_child.prepend_key_byte(last_index);
            last_child.set_dirty();
            *node = last_child;
        } else {
            *node = Node::new_extension_from_slice(&[last_index], last_child)?;
        }
        Ok(())
    }
}

fn build_from_sorted_puts(
    arena: &[u8],
    puts: &mut [BatchItem],
    depth: usize,
    parallel: bool,
    budget: usize,
) -> MptResult<Node> {
    if puts.is_empty() {
        return Ok(Node::new());
    }
    if puts.len() == 1 {
        let item = &mut puts[0];
        let leaf = Node::new_leaf(item.value.take().unwrap_or_default());
        if item.start + depth == item.end {
            return Ok(leaf);
        }
        return Node::new_extension_from_slice(&arena[item.start + depth..item.end], leaf);
    }

    let first_start = puts[0].start + depth;
    let first_end = puts[0].end;
    let last_idx = puts.len() - 1;
    let last_start = puts[last_idx].start + depth;
    let last_end = puts[last_idx].end;
    let lcp = arena[first_start..first_end]
        .iter()
        .zip(&arena[last_start..last_end])
        .take_while(|(a, b)| a == b)
        .count();

    let mut branch = Node::new_branch();
    populate_branch_with_puts(&mut branch, arena, puts, depth + lcp, parallel, budget)?;
    if lcp == 0 {
        Ok(branch)
    } else {
        Node::new_extension_from_slice(&arena[first_start..first_start + lcp], branch)
    }
}

fn populate_branch_with_puts(
    branch: &mut Node,
    arena: &[u8],
    puts: &mut [BatchItem],
    depth: usize,
    parallel: bool,
    budget: usize,
) -> MptResult<()> {
    let mut cursor = 0usize;
    if puts[0].end == puts[0].start + depth {
        let val = puts[0].value.take().unwrap_or_default();
        branch.set_child(BRANCH_VALUE_INDEX, Node::new_leaf(val));
        cursor = 1;
    }

    let mut bucket_ranges: [(usize, usize, usize); 16] = [(0, 0, 0); 16];
    let mut active_buckets = 0usize;
    let remaining = puts.len().saturating_sub(cursor);
    while cursor < puts.len() {
        let nibble = arena[puts[cursor].start + depth] as usize;
        let start = cursor;
        cursor += 1;
        while cursor < puts.len() && arena[puts[cursor].start + depth] as usize == nibble {
            cursor += 1;
        }
        bucket_ranges[active_buckets] = (nibble, start, cursor);
        active_buckets += 1;
    }

    if parallel && budget > 1 && active_buckets >= 2 && remaining >= PARALLEL_BATCH_MIN_ITEMS {
        let child_budget = (budget / active_buckets).max(1);
        let mut bucket_slices: Vec<(usize, &mut [BatchItem])> = Vec::with_capacity(active_buckets);
        let mut tail: &mut [BatchItem] = puts;
        let mut consumed = 0usize;
        for &(nibble, start, end) in &bucket_ranges[..active_buckets] {
            let skip = start - consumed;
            let (_, after_skip) = tail.split_at_mut(skip);
            let (sub, rest) = after_skip.split_at_mut(end - start);
            tail = rest;
            consumed = end;
            bucket_slices.push((nibble, sub));
        }
        #[cfg(feature = "parallel")]
        let built: Vec<MptResult<(usize, Node)>> = bucket_slices
            .into_par_iter()
            .map(|(nibble, sub)| {
                let child = build_from_sorted_puts(arena, sub, depth + 1, true, child_budget)?;
                Ok((nibble, child))
            })
            .collect();
        #[cfg(not(feature = "parallel"))]
        let built: Vec<MptResult<(usize, Node)>> = {
            let _ = child_budget;
            bucket_slices
                .into_iter()
                .map(|(nibble, sub)| {
                    let child = build_from_sorted_puts(arena, sub, depth + 1, false, 0)?;
                    Ok((nibble, child))
                })
                .collect()
        };
        for res in built {
            let (nibble, child) = res?;
            branch.set_child(nibble, child);
        }
    } else {
        for &(nibble, start, end) in &bucket_ranges[..active_buckets] {
            let child = build_from_sorted_puts(arena, &mut puts[start..end], depth + 1, false, 0)?;
            branch.set_child(nibble, child);
        }
    }
    Ok(())
}

fn slice_paths_resolved_puts_only(
    node: &Node,
    arena: &[u8],
    slice: &[BatchItem],
    depth: usize,
) -> bool {
    if slice.is_empty() {
        return true;
    }
    match node.node_type {
        NodeType::Empty | NodeType::LeafNode => slice.iter().all(|item| item.value.is_some()),
        NodeType::HashNode => false,
        NodeType::ExtensionNode => {
            let ext_len = node.key().len();
            let first_path = &arena[slice[0].start + depth..slice[0].end];
            let last_idx = slice.len() - 1;
            let last_path = &arena[slice[last_idx].start + depth..slice[last_idx].end];
            first_path.starts_with(node.key())
                && last_path.starts_with(node.key())
                && node.next().is_some_and(|next| {
                    slice_paths_resolved_puts_only(next, arena, slice, depth + ext_len)
                })
        }
        NodeType::BranchNode => {
            let mut cursor = 0usize;
            if slice[0].end == slice[0].start + depth {
                if slice[0].value.is_none() {
                    return false;
                }
                cursor = 1;
            }
            while cursor < slice.len() {
                let nibble = arena[slice[cursor].start + depth] as usize;
                let start = cursor;
                while cursor < slice.len() && arena[slice[cursor].start + depth] as usize == nibble
                {
                    if slice[cursor].value.is_none() {
                        return false;
                    }
                    cursor += 1;
                }
                if let Some(child) = node.child(nibble)
                    && !slice_paths_resolved_puts_only(
                        child,
                        arena,
                        &slice[start..cursor],
                        depth + 1,
                    )
                {
                    return false;
                }
            }
            true
        }
    }
}
