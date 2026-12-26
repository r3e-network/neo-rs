//!
//! native_impl.rs - NativeContract trait implementation for ContractManagement
//!
//! Migrated from
//! `neo-core/src/smart_contract/native/contract_management/native_impl.rs`.
//! `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`;
//! the serializer and `Interoperable` move to `neo_vm`, `StorageContext` moves to
//! `crate::storage_context`; manifest types move to
//! `crate::manifest`;
//! `crate::impl_default_via_new!` → `neo_storage::impl_default_via_new!`.
//!

use super::*;
use crate::error::CoreResult;
use crate::impl_native_contract;
use crate::storage_context::StorageContext;
use neo_vm::ExecutionEngineLimits;

fn contract_query_cache_enabled() -> bool {
    crate::env_flags::contract_query_cache_enabled()
}

fn put_storage_if_changed(
    engine: &mut ApplicationEngine,
    context: &StorageContext,
    key: &[u8],
    value: &[u8],
) -> Result<()> {
    if let Some(existing) = engine.get_storage_item(context, key)
        && existing == value
    {
        return Ok(());
    }
    engine.put_storage_item(context, key, value)?;
    Ok(())
}

/// Serializes a deployed contract's state for the `getContract`-family
/// responses.
fn serialize_contract_state(contract: &ContractState) -> Result<Vec<u8>> {
    contract
        .serialize_binary_stack_value(&ExecutionEngineLimits::default())
        .map_err(|e| Error::serialization(format!("Failed to serialize contract state: {e}")))
}

impl NativeContract for ContractManagement {
    impl_native_contract!(metadata_only: hash, "ContractManagement", methods, events = event_descriptors);

    fn id(&self) -> i32 {
        self.id
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        _huyao_enabled: bool,
    ) -> Option<CoreResult<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        match method {
            "isContract" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let hash = UInt160::from_bytes(bytes).ok()?;
                Some(
                    Self::is_contract(engine.snapshot_cache().as_ref(), &hash)
                        .map(StackItem::Boolean),
                )
            }
            "getMinimumDeploymentFee" if args.is_empty() => Some(
                self.get_minimum_deployment_fee_from_snapshot(engine.snapshot_cache().as_ref())
                    .map(StackItem::from_i64),
            ),
            "hasMethod" if args.len() == 3 => {
                let (
                    StackItem::ByteString(hash_bytes),
                    StackItem::ByteString(method_bytes),
                    StackItem::Integer(pcount_val),
                ) = (&args[0], &args[1], &args[2])
                else {
                    return None;
                };
                if hash_bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let hash = UInt160::from_bytes(hash_bytes).ok()?;
                let method_str = std::str::from_utf8(method_bytes).ok()?;
                let pcount = pcount_val.to_i64().and_then(|v| i32::try_from(v).ok())?;
                if let Some(contract) = engine.cached_contract_metadata(&hash) {
                    if pcount < -1 || pcount > u16::MAX as i32 {
                        return Some(Err(Error::invalid_argument(
                            "Parameter count is out of range".to_string(),
                        )));
                    }
                    return Some(Ok(StackItem::Boolean(
                        contract.manifest.abi.has_method(method_str, pcount),
                    )));
                }
                Some(
                    self.has_method_from_snapshot(
                        engine.snapshot_cache().as_ref(),
                        &hash,
                        method_str,
                        pcount,
                    )
                    .map(StackItem::Boolean),
                )
            }
            "getContract" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let hash = UInt160::from_bytes(bytes).ok()?;
                if let Some(contract) = engine.cached_contract_metadata(&hash) {
                    return Some(Ok(contract.to_stack_item_direct()));
                }
                Some(
                    Self::get_contract_from_snapshot(engine.snapshot_cache().as_ref(), &hash)
                        .map(|opt| opt.map_or(StackItem::Null, |c| c.to_stack_item_direct())),
                )
            }
            "getContractById" if args.len() == 1 => {
                let StackItem::Integer(id_val) = &args[0] else {
                    return None;
                };
                let id = id_val.to_i64().and_then(|v| i32::try_from(v).ok())?;
                let snapshot = engine.snapshot_cache();
                let Some(item) = snapshot.as_ref().get(&Self::contract_id_key(id)) else {
                    return Some(Ok(StackItem::Null));
                };
                let hash = match UInt160::from_bytes(&item.value_bytes()) {
                    Ok(h) => h,
                    Err(e) => {
                        return Some(Err(Error::invalid_data(format!(
                            "Invalid contract hash by id: {e}"
                        ))));
                    }
                };
                if let Some(contract) = engine.cached_contract_metadata(&hash) {
                    return Some(Ok(contract.to_stack_item_direct()));
                }
                Some(
                    Self::get_contract_from_snapshot(snapshot.as_ref(), &hash)
                        .map(|opt| opt.map_or(StackItem::Null, |c| c.to_stack_item_direct())),
                )
            }
            "getContractHashes" if args.is_empty() => {
                Some(self.get_contract_hashes_iterator(engine).map(|id| {
                    StackItem::from_interface(crate::iterators::IteratorInterop::new(id))
                }))
            }
            "setMinimumDeploymentFee" if args.len() == 1 => {
                let StackItem::Integer(fee_val) = &args[0] else {
                    return None;
                };
                Some(
                    self.set_minimum_deployment_fee_bigint(engine, &fee_val.to_bigint())
                        .map(|()| StackItem::Null),
                )
            }
            _ => None,
        }
    }

    fn try_invoke_stack_items_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        huyao_enabled: bool,
    ) -> Option<CoreResult<neo_vm::StackItem>> {
        use crate::native::helpers::stack_item_to_byte_arg;
        use neo_vm::StackItem;
        if method == "deploy" && (args.len() == 2 || args.len() == 3) {
            let nef = stack_item_to_byte_arg(&args[0])?;
            let manifest = stack_item_to_byte_arg(&args[1])?;
            return Some(
                self.deploy_with_vm_and_data_item(
                    engine,
                    Some(vm),
                    nef.into_owned(),
                    manifest.into_owned(),
                    Vec::new(),
                    args.get(2),
                )
                .map(|contract| contract.to_stack_item_direct()),
            );
        }
        if method == "update" && (args.len() == 2 || args.len() == 3) {
            let nef_bytes = match &args[0] {
                StackItem::Null => None,
                other => Some(stack_item_to_byte_arg(other)?.into_owned()),
            };
            let manifest_bytes = match &args[1] {
                StackItem::Null => None,
                other => Some(stack_item_to_byte_arg(other)?.into_owned()),
            };
            return Some(
                self.update_with_vm_and_data_item(
                    engine,
                    Some(vm),
                    nef_bytes,
                    manifest_bytes,
                    Vec::new(),
                    args.get(2),
                )
                .map(|()| StackItem::Null),
            );
        }
        if method == "destroy" && args.is_empty() {
            return Some(
                self.destroy_with_vm(engine, Some(vm))
                    .map(|()| StackItem::Null),
            );
        }
        self.try_invoke_stack_items(engine, method, args, huyao_enabled)
    }

    fn initialize(&self, _engine: &mut ApplicationEngine) -> CoreResult<()> {
        // Stateless handle over MVCC snapshots: no startup shadow-cache hydration.
        Ok(())
    }

    fn invoke_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        self.invoke_inner(engine, Some(vm), method, args)
    }

    fn invoke(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        self.invoke_inner(engine, None, method, args)
    }

    fn on_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let persisting_block = engine
            .persisting_block()
            .ok_or_else(|| Error::native_contract("No persisting block available"))?;
        let block_height = persisting_block.header.index();

        let has_hf_activation = engine.has_hardfork_activation_at(block_height);
        let snapshot = engine.snapshot_cache();
        let store_generation = snapshot.store_generation();
        let can_cache_defaults = store_generation > 0
            && block_height > 0
            && snapshot.has_backing_store()
            && !snapshot.has_pending_contract_writes(self.id);
        if !has_hf_activation
            && can_cache_defaults
            && engine
                .native_contract_cache_handle()
                .lock()
                .contract_management_defaults_verified()
        {
            return Ok(());
        }

        let context = engine.get_native_storage_context(&self.hash)?;
        // NeoGo's `Management::OnPersist` serves native contract metadata from
        // `ManagementCache` and never probes `PREFIX_NEXT_AVAILABLE_ID` on
        // post-genesis blocks; suspend state-reads capture during OnPersist
        // maintenance so cold/restarted caches match NeoGo identically.
        let _suspend_reads = snapshot.suspend_state_reads_collector();
        let mut _contract_count_changed = false;

        if has_hf_activation {
            let native_contracts = engine.native_contracts();
            for contract in native_contracts {
                let contract_hash = contract.hash();
                let (should_initialize, hardforks_now) = contract.is_initialize_block_with(
                    &|hf| engine.hardfork_activation_height(hf),
                    block_height,
                );
                if !should_initialize {
                    continue;
                }

                let Some(mut contract_state) = contract.contract_state_with(
                    &|hf, h| engine.is_hardfork_enabled_at(hf, h),
                    block_height,
                ) else {
                    continue;
                };

                let existing_state = Self::get_contract_from_snapshot(
                    engine.snapshot_cache().as_ref(),
                    &contract_hash,
                )?;

                let is_new = existing_state.is_none();
                if let Some(existing) = existing_state {
                    contract_state.update_counter = existing.update_counter.saturating_add(1);
                }

                if is_new {
                    _contract_count_changed = true;
                }

                let contract_bytes = Self::serialize_contract_state(&contract_state)?;
                if is_new {
                    // `get_contract_from_snapshot` returned `None`, so any existing state
                    // entry is absent or empty and cannot equal `contract_bytes`.
                    engine.put_storage_item(
                        &context,
                        &Self::contract_storage_key(&contract_hash),
                        &contract_bytes,
                    )?;
                } else {
                    put_storage_if_changed(
                        engine,
                        &context,
                        &Self::contract_storage_key(&contract_hash),
                        &contract_bytes,
                    )?;
                }

                let contract_hash_bytes = contract_hash.as_bytes();
                let contract_id_key = Self::contract_id_storage_key(contract_state.id);
                if is_new {
                    put_storage_if_changed(
                        engine,
                        &context,
                        &contract_id_key,
                        contract_hash_bytes.as_ref(),
                    )?;
                } else if engine
                    .get_storage_item(&context, &contract_id_key)
                    .is_none()
                {
                    // The probe above already proved the key absent; avoid a second read.
                    engine.put_storage_item(
                        &context,
                        &contract_id_key,
                        contract_hash_bytes.as_ref(),
                    )?;
                }

                if contract_hash != self.hash {
                    // Neo v3.11.6 (`ContractManagement.cs:88-110`): run genesis
                    // init (`None`) when first deployed for `active_in().is_none()`,
                    // then run once per activating hardfork in `hardforks_now`.
                    if is_new && contract.active_in().is_none() {
                        contract.initialize_for_hardfork(engine, None)?;
                    }
                    for hf in hardforks_now {
                        contract.initialize_for_hardfork(engine, Some(hf))?;
                    }
                }

                engine.emit_notification(
                    &self.hash,
                    if is_new { "Deploy" } else { "Update" },
                    &[contract_hash.to_bytes()],
                )?;
            }
        }

        let min_fee_missing = engine
            .get_storage_item(&context, &[PREFIX_MINIMUM_DEPLOYMENT_FEE])
            .is_none();
        if min_fee_missing {
            let min_fee_bytes = Self::encode_storage_i64(DEFAULT_MINIMUM_DEPLOYMENT_FEE);
            // The probe above already proved the key absent; avoid a second read.
            engine.put_storage_item(&context, &[PREFIX_MINIMUM_DEPLOYMENT_FEE], &min_fee_bytes)?;
        }

        let next_id_missing = engine
            .get_storage_item(&context, &[PREFIX_NEXT_AVAILABLE_ID])
            .is_none();
        if next_id_missing {
            let next_id_bytes = Self::encode_storage_i32(1);
            engine.put_storage_item(&context, &[PREFIX_NEXT_AVAILABLE_ID], &next_id_bytes)?;
        }

        if can_cache_defaults && !min_fee_missing && !next_id_missing {
            engine
                .native_contract_cache_handle()
                .lock()
                .mark_contract_management_defaults_verified();
        }

        // NOTE: C# ContractManagement does NOT persist a separate contract_count
        // storage entry.  The count is derived at runtime from the contracts
        // collection.  Writing it here would add an extra PREFIX_CONTRACT_COUNT
        // (0x10) key that breaks state-root consensus with the reference
        // implementation.

        Ok(())
    }
}

neo_storage::impl_default_via_new!(ContractManagement);

impl ContractManagement {
    fn invoke_inner(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        match method {
            "getContract" => {
                if args.len() != 1 {
                    return Err(Error::invalid_argument(
                        "getContract requires 1 argument".to_string(),
                    ));
                }
                let hash = UInt160::from_bytes(&args[0])
                    .map_err(|e| Error::invalid_argument(format!("Invalid hash: {e}")))?;
                let cache_enabled = contract_query_cache_enabled();
                if cache_enabled && let Some(cached) = engine.cached_contract_query_result(&hash) {
                    return Ok(cached.unwrap_or_default());
                }
                let result = match Self::get_contract_from_snapshot(
                    engine.snapshot_cache().as_ref(),
                    &hash,
                )? {
                    Some(contract) => Some(serialize_contract_state(&contract)?),
                    None => None,
                };
                if cache_enabled {
                    engine.cache_contract_query_result(hash, result.clone());
                }
                Ok(result.unwrap_or_default())
            }
            "deploy" => {
                if args.len() != 2 && args.len() != 3 {
                    return Err(Error::invalid_argument(
                        "deploy requires 2 or 3 arguments".to_string(),
                    ));
                }
                let nef_bytes = args[0].clone();
                let manifest_bytes = args[1].clone();
                let data = if args.len() == 3 {
                    args[2].clone()
                } else {
                    Vec::new()
                };

                let contract = self.deploy_with_vm(engine, vm, nef_bytes, manifest_bytes, data)?;

                serialize_contract_state(&contract)
            }
            "update" => {
                if args.len() != 2 && args.len() != 3 {
                    return Err(Error::invalid_argument(
                        "update requires 2 or 3 arguments".to_string(),
                    ));
                }

                // Direct Rust `invoke` callers pass raw bytes where emptiness
                // stands in for omitted parameters; `CallNative` enters via
                // `try_invoke_stack_items_with_vm` with exact `StackItem::Null`.
                let nef_bytes = (!args[0].is_empty()).then(|| args[0].clone());
                let manifest_bytes = (!args[1].is_empty()).then(|| args[1].clone());

                let data = if args.len() == 3 {
                    args[2].clone()
                } else {
                    Vec::new()
                };

                self.update_with_vm(engine, vm, nef_bytes, manifest_bytes, data)?;
                Ok(vec![])
            }
            "destroy" => {
                if !args.is_empty() {
                    return Err(Error::invalid_argument(
                        "destroy requires no arguments".to_string(),
                    ));
                }
                self.destroy_with_vm(engine, vm)?;
                Ok(vec![])
            }
            "getMinimumDeploymentFee" => {
                if !args.is_empty() {
                    return Err(Error::invalid_argument(
                        "getMinimumDeploymentFee requires no arguments".to_string(),
                    ));
                }
                let fee = self
                    .get_minimum_deployment_fee_from_snapshot(engine.snapshot_cache().as_ref())?;
                Ok(BigInt::from(fee).to_signed_bytes_le())
            }
            "setMinimumDeploymentFee" => {
                if args.len() != 1 {
                    return Err(Error::invalid_argument(
                        "setMinimumDeploymentFee requires 1 argument".to_string(),
                    ));
                }
                let value = BigInt::from_signed_bytes_le(&args[0]);
                self.set_minimum_deployment_fee_bigint(engine, &value)?;
                Ok(vec![])
            }
            "hasMethod" => {
                if args.len() != 3 {
                    return Err(Error::invalid_argument(
                        "hasMethod requires 3 arguments".to_string(),
                    ));
                }
                let hash = UInt160::from_bytes(&args[0])
                    .map_err(|e| Error::invalid_argument(format!("Invalid hash: {e}")))?;
                let method = std::str::from_utf8(&args[1])
                    .map_err(|e| Error::invalid_argument(format!("Invalid method string: {e}")))?;
                let pcount = Self::decode_storage_i32(&args[2]).ok_or_else(|| {
                    Error::invalid_argument("Invalid parameter count".to_string())
                })?;
                let result = self.has_method_from_snapshot(
                    engine.snapshot_cache().as_ref(),
                    &hash,
                    method,
                    pcount,
                )?;
                Ok(vec![u8::from(result)])
            }
            "isContract" => {
                if args.len() != 1 {
                    return Err(Error::invalid_argument(
                        "isContract requires 1 argument".to_string(),
                    ));
                }
                let hash = UInt160::from_bytes(&args[0])
                    .map_err(|e| Error::invalid_argument(format!("Invalid hash: {e}")))?;
                let result = Self::is_contract(engine.snapshot_cache().as_ref(), &hash)?;
                Ok(vec![u8::from(result)])
            }
            "getContractById" => {
                if args.len() != 1 {
                    return Err(Error::invalid_argument(
                        "getContractById requires 1 argument".to_string(),
                    ));
                }
                let id = Self::decode_storage_i32(&args[0])
                    .ok_or_else(|| Error::invalid_argument("Invalid contract ID".to_string()))?;
                match Self::get_contract_by_id_from_snapshot(engine.snapshot_cache().as_ref(), id)?
                {
                    Some(contract) => Ok(serialize_contract_state(&contract)?),
                    None => Ok(vec![]),
                }
            }
            "getContractHashes" => {
                if !args.is_empty() {
                    return Err(Error::invalid_argument(
                        "getContractHashes requires no arguments".to_string(),
                    ));
                }
                let iterator_id = self.get_contract_hashes_iterator(engine)?;
                Ok(iterator_id.to_le_bytes().to_vec())
            }
            _ => Err(Error::native_contract(format!("Method {method} not found"))),
        }
    }

    /// Returns `true` when `ContractManagement` already persisted its default fee and next-id keys.
    pub fn defaults_present_in_snapshot<S>(&self, snapshot: &S) -> bool
    where
        S: neo_storage::persistence::ReadOnlyStoreGeneric<StorageKey, neo_storage::StorageItem>,
    {
        let min_fee_key = StorageKey::create(self.id, PREFIX_MINIMUM_DEPLOYMENT_FEE);
        let next_id_key = StorageKey::create(self.id, PREFIX_NEXT_AVAILABLE_ID);
        snapshot.try_get(&min_fee_key).is_some() && snapshot.try_get(&next_id_key).is_some()
    }
}
