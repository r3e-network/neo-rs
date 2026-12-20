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
                let default = if faun_enabled {
                    Self::DEFAULT_EXEC_FEE_FACTOR * crate::application_engine::FEE_FACTOR as u32
                } else {
                    Self::DEFAULT_EXEC_FEE_FACTOR
                };
                let value =
                    self.read_u32_setting(engine, Self::exec_fee_factor_key().suffix(), default)?;
                let out = if faun_enabled {
                    value / crate::application_engine::FEE_FACTOR as u32
                } else {
                    value
                };
                Ok(StackItem::from_i64(i64::from(out)))
            })()),
            "getExecPicoFeeFactor" if args.is_empty() => Some(
                self.read_u32_setting(
                    engine,
                    Self::exec_fee_factor_key().suffix(),
                    Self::DEFAULT_EXEC_FEE_FACTOR * crate::application_engine::FEE_FACTOR as u32,
                )
                .map(|v| StackItem::from_i64(i64::from(v))),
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
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                let name = std::str::from_utf8(bytes).ok()?;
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
        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();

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

        if engine.is_hardfork_enabled(Hardfork::HfFaun)
            && let Some(&faun_height) = engine.protocol_settings().hardforks.get(&Hardfork::HfFaun)
            && engine.current_block_index() == faun_height
        {
            // v3.9.1: Scale exec fee factor by ApplicationEngine.FeeFactor at Faun activation.
            //
            // C# ref: `var item = engine.SnapshotCache.GetAndChange(_execFeeFactor)
            //           ?? throw new InvalidOperationException();
            //          item.Set((uint)(BigInteger)item * ApplicationEngine.FeeFactor);`
            //
            // Keep this branch idempotent so repeated initialization against the
            // same snapshot cannot over-scale the stored value.
            if let Some(item) = snapshot_ref.try_get(&Self::exec_fee_factor_key()) {
                let value = BigInt::from_signed_bytes_le(&item.value_bytes())
                    .to_u32()
                    .ok_or_else(|| {
                        Error::native_contract("ExecFeeFactor exceeds u32 capacity".to_string())
                    })?;
                if value <= Self::MAX_EXEC_FEE_FACTOR {
                    let scaled = value.saturating_mul(crate::application_engine::FEE_FACTOR as u32);
                    engine.set_storage(
                        Self::exec_fee_factor_key(),
                        StorageItem::from_bytes(Self::encode_u32(scaled)),
                    )?;
                }
            }

            // v3.9.1: Add timestamp to ALL blocked accounts at Faun activation.
            //
            // C# ref: `engine.SnapshotCache.GetAndChange(key).Set(time)`
            // for every entry under Prefix_BlockedAccount.  This ensures
            // recoverFund has a valid timestamp for the 1-year waiting period.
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

        if engine.is_hardfork_enabled(Hardfork::HfEchidna) {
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

        if engine.is_hardfork_enabled(Hardfork::HfHuyao) {
            // v3.11.2: TemporaryStorage TTL cap plus a snapshot of the
            // configuration-managed activation heights, so later hardfork
            // checks can be answered from Policy storage alone.
            //
            // C# ref: `engine.SnapshotCache.Add(_tempStorageMaxTTL,
            //           new StorageItem(MaxTemporaryStorageMaxTTL));` followed by
            //          `SnapshotCache.Add(CreateHardforkKey(hf), height)` for
            //          every `hf <= LastConfigManagedHardfork` present in the
            //          configuration.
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
    ) -> Option<(Option<u32>, Option<u32>)> {
        use crate::application_engine::FEE_FACTOR;
        use crate::application_engine::storage_context::StorageContext;

        let context = StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let stored_exec = engine
            .get_storage_item(&context, &[Self::PREFIX_EXEC_FEE_FACTOR])
            .and_then(|bytes| super::helpers::decode_signed_le_u32(&bytes));
        let fee_factor = FEE_FACTOR as u32;
        let exec_fee_factor = if faun_enabled {
            match stored_exec {
                Some(value) if value != 0 => Some(if on_persist_transition {
                    value.saturating_mul(fee_factor)
                } else {
                    value
                }),
                Some(_) => None,
                None => Some(Self::DEFAULT_EXEC_FEE_FACTOR * fee_factor),
            }
        } else {
            stored_exec
                .or(Some(Self::DEFAULT_EXEC_FEE_FACTOR))
                .filter(|&value| value != 0)
                .map(|value| value * fee_factor)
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
