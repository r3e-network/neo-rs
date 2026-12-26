//!
//! native_impl.rs - NativeContract trait implementation for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/native_impl.rs`.
//!
//! Import adaptation:
//! - `crate::impl_native_contract` → `crate::impl_native_contract`
//! - `crate::smart_contract::application_engine::FEE_FACTOR` → `crate::application_engine::FEE_FACTOR`
//! - `crate::persistence::seek_direction::SeekDirection` → `neo_storage::persistence::seek_direction::SeekDirection`
//! - `crate::impl_default_via_new!` → `neo_storage::impl_default_via_new!`

use super::*;
use crate::error::CoreResult;
use crate::impl_native_contract;

impl NativeContract for PolicyContract {
    impl_native_contract!(hash, "PolicyContract", methods, events = event_descriptors);

    fn id(&self) -> i32 {
        self.id
    }

    fn invoke_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        match method {
            "blockAccount" => self.block_account_with_vm(engine, Some(vm), args),
            "recoverFund" => self.recover_fund_with_vm(engine, Some(vm), args),
            _ => self.invoke_method(engine, method, args),
        }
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
            "isBlocked" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != ADDRESS_SIZE {
                    return None;
                }
                let account = UInt160::from_bytes(bytes).ok()?;
                Some((|| {
                    let context = engine.get_native_storage_context(&self.hash)?;
                    let key = Self::blocked_account_suffix(&account);
                    Ok(StackItem::Boolean(
                        engine.contains_storage_item(&context, &key),
                    ))
                })())
            }
            "getFeePerByte" if args.is_empty() => Some(
                self.read_i64_setting(
                    engine,
                    Self::fee_per_byte_key().suffix(),
                    Self::DEFAULT_FEE_PER_BYTE as i64,
                )
                .map(StackItem::from_i64),
            ),
            "getExecFeeFactor" if args.is_empty() => Some((|| {
                let faun_enabled = engine.is_hardfork_enabled(Hardfork::HfFaun);
                let fee_factor = crate::application_engine::FEE_FACTOR as u64;
                let default = if faun_enabled {
                    u64::from(Self::DEFAULT_EXEC_FEE_FACTOR) * fee_factor
                } else {
                    u64::from(Self::DEFAULT_EXEC_FEE_FACTOR)
                };
                let value =
                    self.read_u64_setting(engine, Self::exec_fee_factor_key().suffix(), default)?;
                let out = if faun_enabled {
                    value / fee_factor
                } else {
                    value
                };
                Ok(StackItem::from_int(BigInt::from(out)))
            })()),
            "getExecPicoFeeFactor" if args.is_empty() => Some(
                self.read_u64_setting(
                    engine,
                    Self::exec_fee_factor_key().suffix(),
                    u64::from(Self::DEFAULT_EXEC_FEE_FACTOR)
                        * (crate::application_engine::FEE_FACTOR as u64),
                )
                .map(|v| StackItem::from_int(BigInt::from(v))),
            ),
            "getStoragePrice" if args.is_empty() => Some(
                self.read_u32_setting(
                    engine,
                    Self::storage_price_key().suffix(),
                    Self::DEFAULT_STORAGE_PRICE,
                )
                .map(|v| StackItem::from_i64(i64::from(v))),
            ),
            "getMillisecondsPerBlock" if args.is_empty() => {
                let default = engine.protocol_settings().milliseconds_per_block;
                Some(
                    self.read_u32_setting(
                        engine,
                        Self::milliseconds_per_block_key().suffix(),
                        default,
                    )
                    .map(|v| StackItem::from_i64(i64::from(v))),
                )
            }
            "getMaxValidUntilBlockIncrement" if args.is_empty() => {
                let default = engine.protocol_settings().max_valid_until_block_increment;
                Some(
                    self.read_u32_setting(
                        engine,
                        Self::max_valid_until_block_increment_key().suffix(),
                        default,
                    )
                    .map(|v| StackItem::from_i64(i64::from(v))),
                )
            }
            "getMaxTraceableBlocks" if args.is_empty() => {
                let default = engine.protocol_settings().max_traceable_blocks;
                Some(
                    self.read_u32_setting(
                        engine,
                        Self::max_traceable_blocks_key().suffix(),
                        default,
                    )
                    .map(|v| StackItem::from_i64(i64::from(v))),
                )
            }
            "getAttributeFee" if args.len() == 1 => {
                let StackItem::Integer(v) = &args[0] else {
                    return None;
                };
                let attribute_type = v.to_i64().and_then(|n| u8::try_from(n).ok())?;
                Some((|| {
                    let allow_notary_assisted = engine.is_hardfork_enabled(Hardfork::HfEchidna);
                    Self::validate_attribute_type(attribute_type, allow_notary_assisted)?;
                    let value = self.read_u32_setting(
                        engine,
                        &Self::attribute_fee_suffix(attribute_type),
                        Self::DEFAULT_ATTRIBUTE_FEE,
                    )?;
                    Ok(StackItem::from_i64(i64::from(value)))
                })())
            }
            "getHardforkActivationHeight" if args.len() == 1 => {
                let bytes = crate::native::helpers::stack_item_to_byte_arg(&args[0])?;
                let name = std::str::from_utf8(bytes.as_ref()).ok()?;
                let Some(hardfork) = Hardfork::try_parse_exact(name) else {
                    return Some(Ok(StackItem::Null));
                };
                let height = Self::try_get_activation_height_from_storage(
                    engine.snapshot_cache().as_ref(),
                    hardfork,
                );
                Some(Ok(height.map_or(StackItem::Null, |h| {
                    StackItem::from_i64(i64::from(h))
                })))
            }
            _ => None,
        }
    }

    fn initialize(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        self.initialize_for_hardfork(engine, None)?;
        if engine.is_hardfork_enabled(Hardfork::HfEchidna) {
            self.initialize_for_hardfork(engine, Some(Hardfork::HfEchidna))?;
        }
        if engine.is_hardfork_enabled(Hardfork::HfFaun)
            && engine.hardfork_activation_height(Hardfork::HfFaun)
                == Some(engine.current_block_index())
        {
            self.initialize_for_hardfork(engine, Some(Hardfork::HfFaun))?;
        }
        if engine.is_hardfork_enabled(Hardfork::HfHuyao)
            && engine.hardfork_activation_height(Hardfork::HfHuyao)
                == Some(engine.current_block_index())
        {
            self.initialize_for_hardfork(engine, Some(Hardfork::HfHuyao))?;
        }
        Ok(())
    }

    fn initialize_for_hardfork(
        &self,
        engine: &mut ApplicationEngine,
        hardfork: Option<Hardfork>,
    ) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();

        if hardfork == self.active_in() {
            if snapshot_ref.try_get(&Self::fee_per_byte_key()).is_none() {
                engine.set_storage(
                    Self::fee_per_byte_key(),
                    StorageItem::from_bytes(Self::encode_i64(Self::DEFAULT_FEE_PER_BYTE as i64)),
                )?;
            }

            if snapshot_ref.try_get(&Self::exec_fee_factor_key()).is_none() {
                engine.set_storage(
                    Self::exec_fee_factor_key(),
                    StorageItem::from_bytes(Self::encode_u32(Self::DEFAULT_EXEC_FEE_FACTOR)),
                )?;
            }

            if snapshot_ref.try_get(&Self::storage_price_key()).is_none() {
                engine.set_storage(
                    Self::storage_price_key(),
                    StorageItem::from_bytes(Self::encode_u32(Self::DEFAULT_STORAGE_PRICE)),
                )?;
            }
        }

        if hardfork == Some(Hardfork::HfEchidna) {
            let notary_key =
                Self::attribute_fee_key(TransactionAttributeType::NotaryAssisted as u8);
            if snapshot_ref.try_get(&notary_key).is_none() {
                engine.set_storage(
                    notary_key,
                    StorageItem::from_bytes(Self::encode_u32(
                        Self::DEFAULT_NOTARY_ASSISTED_ATTRIBUTE_FEE,
                    )),
                )?;
            }

            if snapshot_ref
                .try_get(&Self::milliseconds_per_block_key())
                .is_none()
            {
                engine.set_storage(
                    Self::milliseconds_per_block_key(),
                    StorageItem::from_bytes(Self::encode_u32(
                        engine.protocol_settings().milliseconds_per_block,
                    )),
                )?;
            }

            if snapshot_ref
                .try_get(&Self::max_valid_until_block_increment_key())
                .is_none()
            {
                engine.set_storage(
                    Self::max_valid_until_block_increment_key(),
                    StorageItem::from_bytes(Self::encode_u32(
                        engine.protocol_settings().max_valid_until_block_increment,
                    )),
                )?;
            }

            if snapshot_ref
                .try_get(&Self::max_traceable_blocks_key())
                .is_none()
            {
                engine.set_storage(
                    Self::max_traceable_blocks_key(),
                    StorageItem::from_bytes(Self::encode_u32(
                        engine.protocol_settings().max_traceable_blocks,
                    )),
                )?;
            }
        }

        if hardfork == Some(Hardfork::HfFaun) {
            // Neo v3.11.6 (`PolicyContract.cs:174-180`): scale ExecFeeFactor
            // unconditionally by `ApplicationEngine.FeeFactor` (using 64-bit
            // arithmetic so pre-Faun committee values up to 1,000,000 do not
            // overflow u32 or get skipped).
            if let Some(item) = snapshot_ref.try_get(&Self::exec_fee_factor_key()) {
                let value = BigInt::from_signed_bytes_le(&item.value_bytes())
                    .to_u64()
                    .ok_or_else(|| {
                        Error::native_contract("ExecFeeFactor exceeds u64 capacity".to_string())
                    })?;
                let scaled = value
                    .checked_mul(crate::application_engine::FEE_FACTOR as u64)
                    .ok_or_else(|| {
                        Error::native_contract(
                            "Scaled ExecFeeFactor exceeds u64 capacity".to_string(),
                        )
                    })?;
                engine.set_storage(
                    Self::exec_fee_factor_key(),
                    StorageItem::from_bytes(Self::encode_u64(scaled)),
                )?;
            }

            // Add timestamp to ALL blocked accounts at Faun activation.
            let timestamp = engine
                .get_current_block_time()
                .map_err(Error::invalid_operation)?;
            let timestamp_bytes = Self::encode_u64(timestamp);
            let prefix_key = StorageKey::create(Self::ID, Self::PREFIX_BLOCKED_ACCOUNT);
            let all_keys: Vec<StorageKey> = snapshot_ref
                .find(
                    Some(&prefix_key),
                    neo_storage::types::SeekDirection::Forward,
                )
                .map(|(key, _)| key)
                .collect();
            for key in all_keys {
                engine.set_storage(key, StorageItem::from_bytes(timestamp_bytes.clone()))?;
            }
        }

        if hardfork == Some(Hardfork::HfHuyao) {
            // Neo v3.11.6 (`PolicyContract.cs:190-203`): only runs at HF_Huyao
            // activation, never re-runs at HF_Iara or subsequent hardforks.
            if snapshot_ref
                .try_get(&Self::temporary_storage_max_ttl_key())
                .is_none()
            {
                engine.set_storage(
                    Self::temporary_storage_max_ttl_key(),
                    StorageItem::from_bytes(Self::encode_u64(Self::MAX_TEMPORARY_STORAGE_MAX_TTL)),
                )?;
            }

            let config_heights: Vec<(Hardfork, u32)> = engine
                .protocol_settings()
                .hardforks
                .iter()
                .filter(|(hardfork, _)| hardfork.is_config_managed())
                .map(|(hardfork, height)| (*hardfork, *height))
                .collect();
            for (hardfork, height) in config_heights {
                let key = Self::hardfork_key(hardfork);
                if snapshot_ref.try_get(&key).is_none() {
                    engine.set_storage(key, StorageItem::from_bytes(Self::encode_u32(height)))?;
                }
            }
        }

        Ok(())
    }

    fn direct_policy_fee_settings(
        &self,
        engine: &ApplicationEngine,
        faun_enabled: bool,
        on_persist_transition: bool,
    ) -> Option<(Option<i64>, Option<u32>)> {
        use crate::application_engine::FEE_FACTOR;
        use crate::application_engine::storage_context::StorageContext;

        let context = StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let stored_exec = engine
            .get_storage_item(&context, &[Self::PREFIX_EXEC_FEE_FACTOR])
            .and_then(|bytes| super::helpers::decode_signed_le_u64(&bytes))
            .and_then(|v| i64::try_from(v).ok());
        let exec_fee_factor = if faun_enabled {
            match stored_exec {
                Some(value) if value != 0 => Some(if on_persist_transition {
                    value.saturating_mul(FEE_FACTOR)
                } else {
                    value
                }),
                Some(_) => None,
                None => Some(i64::from(Self::DEFAULT_EXEC_FEE_FACTOR) * FEE_FACTOR),
            }
        } else {
            stored_exec
                .or(Some(i64::from(Self::DEFAULT_EXEC_FEE_FACTOR)))
                .filter(|&value| value != 0)
                .and_then(|value| value.checked_mul(FEE_FACTOR))
        };
        let storage_price =
            match engine.get_storage_item(&context, &[Self::PREFIX_STORAGE_PRICE]) {
                None => Some(Self::DEFAULT_STORAGE_PRICE),
                Some(bytes) => super::helpers::decode_signed_le_u32(&bytes),
            }
            .filter(|&value| value != 0);
        Some((exec_fee_factor, storage_price))
    }
}

neo_storage::impl_default_via_new!(PolicyContract);

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::TriggerType;
    use neo_protocol::payloads::Block;
    use neo_storage::persistence::PersistenceDataCache;
    use std::sync::Arc;

    #[test]
    fn policy_faun_scales_large_exec_fee_factor_and_iara_does_not_rerun_huyao() {
        let mut settings = ProtocolSettings::default();
        settings.hardforks.insert(Hardfork::HfFaun, 10);
        settings.hardforks.insert(Hardfork::HfHuyao, 20);

        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut block = Block::new();
        block.header.set_index(10);
        block.header.set_timestamp(1_700_000_000_000);

        let mut engine = ApplicationEngine::new(
            TriggerType::OnPersist,
            None,
            Arc::clone(&snapshot),
            Some(block),
            settings,
            crate::application_engine::TEST_MODE_GAS,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");

        // Pre-Faun ExecFeeFactor of 1_000_000 exceeds MAX_EXEC_FEE_FACTOR (100)
        // and overflows u32 when multiplied by FEE_FACTOR (10_000).
        engine
            .set_storage(
                PolicyContract::exec_fee_factor_key(),
                StorageItem::from_bytes(PolicyContract::encode_u32(1_000_000)),
            )
            .expect("seed pre-faun exec fee factor");

        let policy = PolicyContract::new();
        policy
            .initialize_for_hardfork(&mut engine, Some(Hardfork::HfFaun))
            .expect("faun init");

        let scaled = engine
            .snapshot_cache()
            .try_get(&PolicyContract::exec_fee_factor_key())
            .and_then(|item| super::super::helpers::decode_signed_le_u64(&item.value_bytes()))
            .expect("scaled exec fee factor");
        assert_eq!(scaled, 10_000_000_000);

        // Stack-item fast dispatch must handle post-Faun u64 values > u32::MAX
        // identically to C# `PolicyContract.GetExecFeeFactor` / `GetExecPicoFeeFactor`.
        let exec_fee_item = policy
            .try_invoke_stack_items(&mut engine, "getExecFeeFactor", &[], false)
            .expect("stack dispatch")
            .expect("getExecFeeFactor > u32::MAX must not fault");
        assert_eq!(
            exec_fee_item.as_int().expect("int"),
            BigInt::from(1_000_000u64)
        );
        let pico_fee_item = policy
            .try_invoke_stack_items(&mut engine, "getExecPicoFeeFactor", &[], false)
            .expect("stack dispatch")
            .expect("getExecPicoFeeFactor > u32::MAX must not fault");
        assert_eq!(
            pico_fee_item.as_int().expect("int"),
            BigInt::from(10_000_000_000u64)
        );

        // Activating HF_Iara must NOT re-run HF_Huyao initialization (e.g., must not
        // write temporary_storage_max_ttl_key).
        policy
            .initialize_for_hardfork(&mut engine, Some(Hardfork::HfIara))
            .expect("iara init");
        assert!(
            engine
                .snapshot_cache()
                .try_get(&PolicyContract::temporary_storage_max_ttl_key())
                .is_none(),
            "HF_Iara must not re-run HF_Huyao initialization"
        );
    }
}
