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
        self.get_storage_item_owned(context, key.to_vec())
    }
    /// Owned-key variant of [`get_storage_item`](Self::get_storage_item) that moves `key`
    /// directly into the lookup [`StorageKey`] without copying.
    pub fn get_storage_item_owned(
        &self,
        context: &StorageContext,
        key: Vec<u8>,
    ) -> Option<Vec<u8>> {
        let storage_key = StorageKey::new(context.id, key);
        let item = self.snapshot_cache.get_tracked(&storage_key);
        self.record_rw_storage_read(context.id, storage_key.key(), item.is_some());
        item.map(StorageItem::into_bytes)
    }
    pub(super) fn validate_find_options(&self, options: FindOptions) -> Result<(), String> {
        if options.bits() & !FindOptions::All.bits() != 0 {
            return Err(format!("Invalid FindOptions value: {options:?}"));
        }
        let keys_only = options.contains(FindOptions::KeysOnly);
        let values_only = options.contains(FindOptions::ValuesOnly);
        let deserialize = options.contains(FindOptions::DeserializeValues);
        let pick_field0 = options.contains(FindOptions::PickField0);
        let pick_field1 = options.contains(FindOptions::PickField1);
        if keys_only && (values_only || deserialize || pick_field0 || pick_field1) {
            return Err("KeysOnly cannot be used with ValuesOnly, DeserializeValues, PickField0, or PickField1".to_string());
        }
        if values_only && (keys_only || options.contains(FindOptions::RemovePrefix)) {
            return Err("ValuesOnly cannot be used with KeysOnly or RemovePrefix".to_string());
        }
        if pick_field0 && pick_field1 {
            return Err("PickField0 and PickField1 cannot be used together".to_string());
        }
        if (pick_field0 || pick_field1) && !deserialize {
            return Err("PickField0 or PickField1 requires DeserializeValues".to_string());
        }
        Ok(())
    }
    /// Puts a value, charging dynamic storage fees for the added bytes
    /// (matching the C# `ApplicationEngine` storage accounting).
    pub fn put_storage_item(
        &mut self,
        context: &StorageContext,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        self.put_storage_item_owned(context, key.to_vec(), value.to_vec())
    }
    /// Owned-buffer variant of [`put_storage_item`](Self::put_storage_item) that moves
    /// `key` and `value` directly into storage without re-cloning.
    pub fn put_storage_item_owned(
        &mut self,
        context: &StorageContext,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<()> {
        let key_len = key.len();
        let storage_key = StorageKey::new(context.id, key);
        let existing_len = self.snapshot_cache.get_value_len_unobserved(&storage_key);
        let value_len = value.len();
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
        let rw_key_len = storage_key.key().len();
        debug_assert_eq!(rw_key_len, key_len);
        self.record_rw_storage_write(context.id, storage_key.key());
        let item = StorageItem::from_bytes(value);
        if existing_len.is_some() {
            self.snapshot_cache.update(storage_key, item);
        } else {
            self.snapshot_cache.add(storage_key, item);
        }
        Ok(())
    }
    /// Deletes the storage entry for the given key from the context's storage.
    pub fn delete_storage_item(&mut self, context: &StorageContext, key: &[u8]) -> Result<()> {
        self.delete_storage_item_owned(context, key.to_vec())
    }
    /// Owned-key variant of [`delete_storage_item`](Self::delete_storage_item) that moves
    /// `key` directly into [`StorageKey`] without copying.
    pub fn delete_storage_item_owned(
        &mut self,
        context: &StorageContext,
        key: Vec<u8>,
    ) -> Result<()> {
        let storage_key = StorageKey::new(context.id, key);
        self.record_rw_storage_write(context.id, storage_key.key());
        self.snapshot_cache.delete(&storage_key);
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
            .map(|interop| interop.id())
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
        if Self::should_trace_block(block_index) {
            let (position, len, key) = iterator.trace_position();
            eprintln!(
                "TRACE iterator block={block_index} id={iterator_id} next={has_next} position={position:?} len={len} key={}",
                key.map(Hex::encode).unwrap_or_default(),
            );
        }
        if let Some((context_id, prefix, keys)) = materialized {
            self.record_rw_prefix_read(context_id, &prefix);
            for key in &keys {
                self.record_rw_storage_read_key(key);
            }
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
        let limits = *self.vm_engine.engine().limits();
        let (value, bytes_deserialized) = iterator.try_value_with_bytes(&limits)?;
        if Self::should_trace_block(self.current_block_index()) {
            let (position, _, key) = iterator.trace_position();
            eprintln!(
                "TRACE iterator_value block={} id={iterator_id} position={position:?} key={} type={:?} bytes={bytes_deserialized}",
                self.current_block_index(),
                key.map(Hex::encode).unwrap_or_default(),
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
        // Ensure the VM has a valid host pointer in case the engine has moved since creation.
        self.attach_host();
        {
            let engine = self.vm_engine.engine_mut();
            let context =
                engine.create_context_with_shared_script(script, rvcount, initial_position);
            let state_arc = context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let (call_flags, script_hash) = {
                let mut state = state_arc.lock();
                // Match Neo C#: each loaded context receives an isolated clone of
                // the current snapshot cache and commits into its parent on unload.
                state.snapshot_cache = Some(Arc::new(self.snapshot_cache.clone_cache_from_arc()));
                configure(&mut state);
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
                (state.call_flags, hash)
            };
            engine
                .load_context(context)
                .map_err(|e| Error::invalid_operation(e.to_string()))?;
            engine.set_call_flags(call_flags);
            // Match C# ApplicationEngine.LoadContext: `invocationCounter.TryAdd(state.ScriptHash, 1)`.
            self.invocation_counter.entry(script_hash).or_insert(1);
        }
        let new_context = self
            .vm_engine
            .engine()
            .current_context()
            .cloned()
            .ok_or_else(|| Error::invalid_operation("Failed to load execution context"))?;
        self.refresh_context_tracking()?;
        Ok(new_context)
    }
}
