use super::*;
use crate::iterators::IteratorInterop;
use neo_cryptography::Hex;
impl ApplicationEngine {
    /// Gets the raw value stored under the given key in the context's storage.
    ///
    /// This is the single read choke point for script syscalls and native
    /// contracts alike, so it is also where read-write set instrumentation
    /// records the observed key.
    pub fn get_storage_item(&self, context: &StorageContext, key: &[u8]) -> Option<Vec<u8>> {
        self.get_storage_item_with_key(context, &StorageKey::from_slice(context.id, key))
    }
    /// Owned-key variant of [`get_storage_item`](Self::get_storage_item) that moves `key`
    /// directly into the lookup [`StorageKey`] without copying.
    pub fn get_storage_item_owned(
        &self,
        context: &StorageContext,
        key: Vec<u8>,
    ) -> Option<Vec<u8>> {
        self.get_storage_item_with_key(context, &StorageKey::new(context.id, key))
    }

    /// Clears per-overlay deferred read-tracking state when a child overlay is
    /// created, recycled, or unloaded so recycled `Arc` pointers start fresh.
    #[inline]
    pub(crate) fn clear_overlay_read_tracking(&self, overlay_ptr: usize) {
        {
            let mut active = self.overlays_with_iterator.borrow_mut();
            if let Some(pos) = active.iter().position(|&p| p == overlay_ptr) {
                active.swap_remove(pos);
            }
        }
        {
            let mut pending = self.read_keys_before_find.borrow_mut();
            if !pending.is_empty() {
                pending.retain(|(p, _)| *p != overlay_ptr);
            }
        }
    }

    /// Promotes any `Storage.Get` keys read on the **active** `snapshot_cache`
    /// overlay prior to its first `Storage.Find` into that overlay's live-cell
    /// table, leaving parent/sibling overlays untouched so C# `DataCache.Seek`
    /// and `ClonedCache.SeekInternal` aliasing stays 100% exact.
    #[inline]
    pub(crate) fn promote_reads_for_storage_iterator(&self) {
        let cur_ptr = Arc::as_ptr(&self.snapshot_cache) as usize;
        {
            let mut active = self.overlays_with_iterator.borrow_mut();
            if active.contains(&cur_ptr) {
                return;
            }
            active.push(cur_ptr);
        }
        let keys: Vec<StorageKey> = {
            let mut guard = self.read_keys_before_find.borrow_mut();
            if guard.is_empty() {
                return;
            }
            let mut extracted = Vec::new();
            let mut keep = Vec::new();
            for (ptr, key) in guard.drain(..) {
                if ptr == cur_ptr {
                    extracted.push(key);
                } else {
                    keep.push((ptr, key));
                }
            }
            *guard = keep;
            extracted
        };
        for key in keys {
            let _ = self.snapshot_cache.get_tracked(&key);
        }
    }

    #[inline]
    fn get_tracked_lazy(&self, storage_key: &StorageKey) -> Option<StorageItem> {
        if !self.snapshot_cache.has_access_observer() {
            let cur_ptr = Arc::as_ptr(&self.snapshot_cache) as usize;
            if !self.overlays_with_iterator.borrow().contains(&cur_ptr) {
                let item = self.snapshot_cache.get(storage_key);
                if item.is_some() {
                    let mut guard = self.read_keys_before_find.borrow_mut();
                    if !guard
                        .iter()
                        .rev()
                        .take(4)
                        .any(|(p, k)| *p == cur_ptr && k == storage_key)
                    {
                        guard.push((cur_ptr, storage_key.clone()));
                    }
                }
                return item;
            }
        }
        self.snapshot_cache.get_tracked(storage_key)
    }

    /// Checks whether a value exists under `key` without materializing a `Vec<u8>`.
    #[inline]
    pub fn contains_storage_item(&self, context: &StorageContext, key: &[u8]) -> bool {
        let storage_key = StorageKey::from_slice(context.id, key);
        let present = self.get_tracked_lazy(&storage_key).is_some();
        if !self.snapshot_cache.has_access_observer() {
            self.record_rw_storage_read(context.id, storage_key.key(), present);
        }
        present
    }

    /// Reads a storage entry directly into a VM [`StackItem`] without forcing
    /// an intermediate `Vec<u8>` allocation for inline `<= 32B` values or shared
    /// `Arc<[u8]>` values (`> 32B`).
    #[inline]
    pub fn get_storage_stack_item(
        &self,
        context: &StorageContext,
        key: &[u8],
    ) -> Option<StackItem> {
        let storage_key = StorageKey::from_slice(context.id, key);
        let item = self.get_tracked_lazy(&storage_key);
        if !self.snapshot_cache.has_access_observer() {
            self.record_rw_storage_read(context.id, storage_key.key(), item.is_some());
        }
        item.map(|item| {
            let bytes = if let Some(shared) = item.as_shared_arc() {
                neo_vm::stack_item::VmBytes::from_arc(shared)
            } else if let Some(raw) = item.borrowed_value() {
                neo_vm::stack_item::VmBytes::from_slice(raw)
            } else {
                neo_vm::stack_item::VmBytes::from_vec(item.into_bytes())
            };
            StackItem::ByteString(bytes)
        })
    }

    #[inline]
    fn get_storage_item_with_key(
        &self,
        context: &StorageContext,
        storage_key: &StorageKey,
    ) -> Option<Vec<u8>> {
        let item = self.get_tracked_lazy(storage_key);
        // When an access observer is attached to `snapshot_cache`, `get_tracked`
        // already notified the same `RwSetTracker`; skip duplicate Mutex lock + insert.
        if !self.snapshot_cache.has_access_observer() {
            self.record_rw_storage_read(context.id, storage_key.key(), item.is_some());
        }
        item.map(StorageItem::into_bytes)
    }
    pub(super) fn validate_find_options(&self, options: FindOptions) -> Result<(), String> {
        options.validate()
    }
    /// Puts a value, charging dynamic storage fees for the added bytes
    /// (matching the C# `ApplicationEngine` storage accounting).
    pub fn put_storage_item(
        &mut self,
        context: &StorageContext,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        self.put_storage_item_with_item(
            context,
            StorageKey::from_slice(context.id, key),
            StorageItem::from_slice(value),
        )
    }
    /// Owned-buffer variant of [`put_storage_item`](Self::put_storage_item) that moves
    /// `key` and `value` directly into storage without re-cloning.
    pub fn put_storage_item_owned(
        &mut self,
        context: &StorageContext,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<()> {
        self.put_storage_item_with_item(
            context,
            StorageKey::new(context.id, key),
            StorageItem::from_bytes(value),
        )
    }

    /// Native-only write variant when the caller already knows whether `storage_key`
    /// currently exists in the snapshot, avoiding a redundant `get_value_len_unobserved`
    /// lookup while preserving exact `Added` vs `Changed` track state and RW-set recording.
    pub fn put_native_storage_item_with_hint(
        &mut self,
        context: &StorageContext,
        storage_key: StorageKey,
        value: Vec<u8>,
        existed: bool,
    ) -> Result<()> {
        debug_assert!(
            context.id < 0,
            "put_native_storage_item_with_hint is only valid for native contracts"
        );
        if context.id >= 0 {
            return self.put_storage_item_with_key(context, storage_key, value);
        }
        if !self.snapshot_cache.has_access_observer() {
            self.record_rw_storage_write(context.id, storage_key.key());
        }
        let item = StorageItem::from_bytes(value);
        if existed {
            self.snapshot_cache.update(storage_key, item);
        } else {
            self.snapshot_cache.add(storage_key, item);
        }
        self.invalidate_shared_cache_for_native_write(context.id);
        Ok(())
    }

    /// Batched native-only variant of [`put_native_storage_item_with_hint`](Self::put_native_storage_item_with_hint)
    /// that stages every write under one snapshot write lock while preserving
    /// per-key `Added`/`Changed` track state and RW-set write recording.
    pub fn put_native_storage_items_batch_with_hints(
        &mut self,
        context: &StorageContext,
        entries: Vec<(StorageKey, Vec<u8>, bool)>,
    ) -> Result<()> {
        debug_assert!(
            context.id < 0,
            "put_native_storage_items_batch_with_hints is only valid for native contracts"
        );
        if context.id >= 0 {
            for (storage_key, value, _) in entries {
                self.put_storage_item_with_key(context, storage_key, value)?;
            }
            return Ok(());
        }
        let has_observer = self.snapshot_cache.has_access_observer();
        let mut staged = Vec::with_capacity(entries.len());
        for (storage_key, value, existed) in entries {
            if !has_observer {
                self.record_rw_storage_write(context.id, storage_key.key());
            }
            staged.push((storage_key, StorageItem::from_bytes(value), existed));
        }
        self.snapshot_cache
            .try_stage_batch_with_hints(staged)
            .map_err(|error| Error::invalid_operation(error.to_string()))?;
        self.invalidate_shared_cache_for_native_write(context.id);
        Ok(())
    }

    /// Stack-array variant of [`put_native_storage_items_batch_with_hints`](Self::put_native_storage_items_batch_with_hints)
    /// that avoids allocating the caller entry vector for fixed-size native write
    /// batches (e.g. the two account/supply writes of a GAS transfer or mint).
    pub fn put_native_storage_items_batch_with_hints_array<const N: usize>(
        &mut self,
        context: &StorageContext,
        entries: [(StorageKey, Vec<u8>, bool); N],
    ) -> Result<()> {
        debug_assert!(
            context.id < 0,
            "put_native_storage_items_batch_with_hints_array is only valid for native contracts"
        );
        if context.id >= 0 {
            for (storage_key, value, _) in entries {
                self.put_storage_item_with_key(context, storage_key, value)?;
            }
            return Ok(());
        }
        if !self.snapshot_cache.has_access_observer() {
            for (storage_key, _, _) in &entries {
                self.record_rw_storage_write(context.id, storage_key.key());
            }
        }
        self.snapshot_cache
            .try_stage_array_with_hints(entries)
            .map_err(|error| Error::invalid_operation(error.to_string()))?;
        self.invalidate_shared_cache_for_native_write(context.id);
        Ok(())
    }

    fn put_storage_item_with_key(
        &mut self,
        context: &StorageContext,
        storage_key: StorageKey,
        value: Vec<u8>,
    ) -> Result<()> {
        self.put_storage_item_with_item(context, storage_key, StorageItem::from_bytes(value))
    }

    pub(super) fn put_storage_item_with_item(
        &mut self,
        context: &StorageContext,
        storage_key: StorageKey,
        item: StorageItem,
    ) -> Result<()> {
        let key_len = storage_key.key().len();
        let existing_len = self.snapshot_cache.get_value_len_unobserved(&storage_key);
        let value_len = item.value().len();
        let new_data_size = if let Some(old_len) = existing_len {
            // Use raw value byte length to match C# item.Value.Length.
            // StorageItem.size() includes a var-length prefix which is wrong here.
            if value_len == 0 {
                0
            } else if value_len <= old_len && value_len > 0 {
                ((value_len.saturating_sub(1)) / 4) + 1
            } else if old_len == 0 {
                // Matches C# ApplicationEngine.Storage.cs:193 — `newDataSize = value.Length`
                value_len
            } else {
                ((old_len.saturating_sub(1)) / 4) + 1 + value_len.saturating_sub(old_len)
            }
        } else {
            // New storage item: C# ApplicationEngine.Storage.cs:183 — `newDataSize = key.Length + value.Length`
            key_len + value_len
        };
        // Native contracts (negative contract IDs) are charged through native
        // method metadata / explicit runtime fees, not via Storage.Put dynamic
        // byte-cost accounting.
        if new_data_size > 0 && context.id >= 0 {
            let fee_units = new_data_size as u64;
            let storage_price = self.get_storage_price() as u64;
            if let Err(err) = self.add_runtime_fee(fee_units.saturating_mul(storage_price)) {
                // Dynamic storage fee sizing observed whether `storage_key` already
                // existed, so record the read even when the charge itself fails with OOG.
                self.record_rw_storage_read(context.id, storage_key.key(), existing_len.is_some());
                return Err(err);
            }
        }
        if !self.snapshot_cache.has_access_observer() {
            self.record_rw_storage_write(context.id, storage_key.key());
        }
        if existing_len.is_some() {
            self.snapshot_cache.update(storage_key, item);
        } else {
            self.snapshot_cache.add(storage_key, item);
        }
        self.invalidate_shared_cache_for_native_write(context.id);
        Ok(())
    }
    /// Deletes the storage entry for the given key from the context's storage.
    pub fn delete_storage_item(&mut self, context: &StorageContext, key: &[u8]) -> Result<()> {
        self.delete_storage_item_with_key(context, StorageKey::from_slice(context.id, key))
    }
    /// Owned-key variant of [`delete_storage_item`](Self::delete_storage_item) that moves
    /// `key` directly into [`StorageKey`] without copying.
    pub fn delete_storage_item_owned(
        &mut self,
        context: &StorageContext,
        key: Vec<u8>,
    ) -> Result<()> {
        self.delete_storage_item_with_key(context, StorageKey::new(context.id, key))
    }

    #[inline]
    fn delete_storage_item_with_key(
        &mut self,
        context: &StorageContext,
        storage_key: StorageKey,
    ) -> Result<()> {
        if !self.snapshot_cache.has_access_observer() {
            self.record_rw_storage_write(context.id, storage_key.key());
        }
        self.snapshot_cache.delete(&storage_key);
        self.invalidate_shared_cache_for_native_write(context.id);
        Ok(())
    }
    /// Pushes a verifiable script container onto the VM stack as an interop
    /// interface (`System.Runtime.GetScriptContainer`).
    pub fn push_interop_container(&mut self, container: Arc<dyn Verifiable>) -> Result<(), String> {
        // The native `StackItem` model has no integer interop handle
        // (`StackItem::Interop(u64)` was a neo-vm-rs concept). Interop objects are
        // carried inline as `StackItem::InteropInterface`. For a verifiable
        // container we project it to a structured stack item, matching
        // `System.Runtime.GetScriptContainer`. The historical opaque `Interop(0)`
        // sentinel is intentionally not reproduced; no in-tree caller needs it.
        if let Some(transaction) = container.as_any().downcast_ref::<Transaction>() {
            let item = crate::protocol_projection::transaction_to_stack_item(transaction)
                .map_err(|e| e.to_string())?;
            self.push(item)
        } else {
            Err("Script container does not implement Interoperable".to_string())
        }
    }
    /// Pops an iterator reference from the stack and returns its engine-side id.
    pub fn pop_iterator_id(&mut self) -> Result<u32, String> {
        let item = self.pop()?;
        // Native iterators are `StackItem::InteropInterface(IteratorInterop { id })`.
        item.as_interface::<IteratorInterop>()
            .map(super::super::iterators::iterator_interop::IteratorInterop::id)
            .map_err(|_| "Expected Iterator InteropInterface".to_string())
    }
    /// Advances the iterator with the given id, returning whether a value is available.
    pub fn iterator_next_internal(&mut self, iterator_id: u32) -> Result<bool, String> {
        let block_index = self.current_block_index();
        let track_rw = self
            .rw_set_tracking
            .load(std::sync::atomic::Ordering::Relaxed);
        let iterator = self
            .storage_iterators
            .get_mut(&iterator_id)
            .ok_or_else(|| format!("Iterator {iterator_id} not found"))?;
        let materialized = iterator.materialize_if_needed(track_rw)?;
        let has_next = iterator.try_next()?;
        let yielded_key = if track_rw && has_next {
            iterator.current_storage_key().cloned()
        } else {
            None
        };
        if Self::should_trace_block(block_index) {
            let (position, len, key) = iterator.trace_position();
            eprintln!(
                "TRACE iterator block={block_index} id={iterator_id} next={has_next} position={position:?} len={len} key={}",
                key.map_or_default(Hex::encode),
            );
        }
        if let Some((context_id, prefix, keys)) = materialized {
            self.record_rw_prefix_read(context_id, &prefix);
            for key in &keys {
                self.record_rw_storage_read_key(key);
            }
        }
        if let Some(key) = yielded_key.as_ref() {
            self.record_rw_storage_read_key(key);
        }
        Ok(has_next)
    }
    /// Returns the current value of the iterator with the given id.
    pub fn iterator_value_internal(&self, iterator_id: u32) -> Result<StackItem, String> {
        self.iterator_value_with_bytes(iterator_id)
            .map(|(value, _)| value)
    }
    /// Returns the current value of the iterator with the given id, together
    /// with the number of bytes deserialized to produce it (C# v3.11.2
    /// `StorageIterator.Value(out int bytesDeserialized)`).
    pub fn iterator_value_with_bytes(&self, iterator_id: u32) -> Result<(StackItem, i64), String> {
        let iterator = self
            .storage_iterators
            .get(&iterator_id)
            .ok_or_else(|| format!("Iterator {iterator_id} not found"))?;
        let limits = self.cached_limits;
        let (value, bytes_deserialized) = iterator.try_value_with_bytes(&limits)?;
        if Self::should_trace_block(self.current_block_index()) {
            let (position, _, key) = iterator.trace_position();
            eprintln!(
                "TRACE iterator_value block={} id={iterator_id} position={position:?} key={} type={:?} bytes={bytes_deserialized}",
                self.current_block_index(),
                key.map_or_default(Hex::encode),
                value.stack_item_type(),
            );
        }
        Ok((value, bytes_deserialized))
    }
    /// Parses `script_bytes` and loads a new execution context configured by `configure`.
    pub fn load_script_with_state<F>(
        &mut self,
        script_bytes: Vec<u8>,
        rvcount: i32,
        initial_position: usize,
        configure: F,
    ) -> Result<ExecutionContext>
    where
        F: FnOnce(&mut ExecutionContextState),
    {
        let script = Script::from(script_bytes)
            .map_err(|e| Error::invalid_operation(format!("Invalid script: {e}")))?;
        self.load_parsed_script_with_state(script, rvcount, initial_position, configure)
    }

    pub(super) fn load_parsed_script_with_state<F>(
        &mut self,
        script: Script,
        rvcount: i32,
        initial_position: usize,
        configure: F,
    ) -> Result<ExecutionContext>
    where
        F: FnOnce(&mut ExecutionContextState),
    {
        self.load_shared_script_with_state(Arc::new(script), rvcount, initial_position, configure)
    }

    pub(super) fn load_shared_script_with_state<F>(
        &mut self,
        script: Arc<Script>,
        rvcount: i32,
        initial_position: usize,
        configure: F,
    ) -> Result<ExecutionContext>
    where
        F: FnOnce(&mut ExecutionContextState),
    {
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result = self.load_shared_script_with_state_and_vm(
            &mut vm,
            script,
            rvcount,
            initial_position,
            configure,
        );
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        result
    }

    pub(super) fn load_shared_script_with_state_and_vm<F>(
        &mut self,
        engine: &mut ExecutionEngine,
        script: Arc<Script>,
        rvcount: i32,
        initial_position: usize,
        configure: F,
    ) -> Result<ExecutionContext>
    where
        F: FnOnce(&mut ExecutionContextState),
    {
        let (
            call_flags,
            script_hash,
            calling_script_hash,
            called_by_entry,
            context_snapshot,
            new_context,
        ) = {
            let parent_snapshot = Arc::clone(&self.snapshot_cache);
            let context =
                engine.create_context_with_shared_script(script, rvcount, initial_position);
            let state_arc = context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let (call_flags, script_hash, calling_script_hash, called_by_entry, context_snapshot) = {
                let mut state = state_arc.lock();
                configure(&mut state);
                let owns_overlay = state.call_flags.contains(CallFlags::WRITE_STATES)
                    || Arc::ptr_eq(&parent_snapshot, &self.original_snapshot_cache);
                state.owns_snapshot_overlay = owns_overlay;
                // Read-only calls cannot mutate storage, so they share the caller's
                // snapshot directly instead of allocating a transient overlay cache.
                let snapshot_cache = if owns_overlay {
                    let mut recycled = None;
                    while let Some(mut candidate) = self.recycled_overlays.pop() {
                        if let Some(overlay) = Arc::get_mut(&mut candidate)
                            && overlay.reset_child_for_reuse(Arc::clone(&parent_snapshot))
                        {
                            recycled = Some(candidate);
                            break;
                        }
                    }
                    let overlay = recycled
                        .unwrap_or_else(|| Arc::new(parent_snapshot.clone_cache_from_arc()));
                    self.clear_overlay_read_tracking(Arc::as_ptr(&overlay) as usize);
                    overlay
                } else {
                    parent_snapshot
                };
                state.snapshot_cache = Some(Arc::clone(&snapshot_cache));
                let hash = if let Some(existing) = state.script_hash {
                    existing
                } else {
                    // Contract calls already know their deployed contract hash. Avoid
                    // hashing the full script again only to overwrite that value.
                    let script_hash = UInt160::from_bytes(&context.script_hash()).map_err(|e| {
                        Error::invalid_operation(format!("Invalid script hash: {e}"))
                    })?;
                    state.script_hash = Some(script_hash);
                    script_hash
                };
                let (calling_hash, called_by_entry) = match state.calling_context.as_ref() {
                    None => (
                        state
                            .native_calling_script_hash
                            .or(state.calling_script_hash),
                        true,
                    ),
                    Some(ctx) => {
                        let ctx_state_arc = ctx.get_state_with_factory::<ExecutionContextState, _>(
                            ExecutionContextState::new,
                        );
                        let ctx_state = ctx_state_arc.lock();
                        let calling_hash = state
                            .native_calling_script_hash
                            .or(state.calling_script_hash)
                            .or(ctx_state.script_hash)
                            .or_else(|| UInt160::from_bytes(&ctx.script_hash()).ok());
                        // Match C# `CalledByEntryCondition.Match`: true iff the
                        // current context is entry (`calling_context.is_none()`)
                        // or its immediate calling context is entry.
                        let called_by_entry = ctx_state.calling_context.is_none();
                        (calling_hash, called_by_entry)
                    }
                };
                state.called_by_entry = called_by_entry;
                (
                    state.call_flags,
                    hash,
                    calling_hash,
                    called_by_entry,
                    snapshot_cache,
                )
            };
            engine
                .load_context_with_host(context, Some(self))
                .map_err(|e| Error::invalid_operation(e.to_string()))?;
            let new_context = engine
                .current_context()
                .cloned()
                .ok_or_else(|| Error::invalid_operation("Failed to load execution context"))?;
            (
                call_flags,
                script_hash,
                calling_script_hash,
                called_by_entry,
                context_snapshot,
                new_context,
            )
        };
        // Match C# ApplicationEngine.LoadContext: `invocationCounter.TryAdd(state.ScriptHash, 1)`.
        self.invocation_counter.entry(script_hash).or_insert(1);
        self.current_script_hash = Some(script_hash);
        if self.entry_script_hash.is_none() {
            self.entry_script_hash = Some(script_hash);
        }
        self.call_flags = call_flags;
        self.calling_script_hash = calling_script_hash;
        self.current_called_by_entry = called_by_entry;
        self.snapshot_cache = context_snapshot;
        self.sync_cached_vm_state(engine);
        Ok(new_context)
    }
}
