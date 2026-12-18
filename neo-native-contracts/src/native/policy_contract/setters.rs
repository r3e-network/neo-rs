//!
//! setters.rs - Setter methods for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/setters.rs`.
//!
//! Import adaptation:
//! - `crate::smart_contract::native::security_fixes::{...}` → `crate::native::security_fixes::{...}`
//! - `crate::smart_contract::application_engine::FEE_FACTOR` → `neo_smart_contract::application_engine::FEE_FACTOR`
//! - `crate::smart_contract::native::contract_management::ContractManagement` → `crate::native::contract_management::ContractManagement`
//! - `crate::smart_contract::ContractState` → `neo_smart_contract::contract_state::ContractState`
//! - `crate::persistence::seek_direction::SeekDirection` → `neo_storage::persistence::seek_direction::SeekDirection`

use super::*;
use crate::native::security_fixes::{PermissionValidator, ReentrancyGuardType, SecurityContext};

impl PolicyContract {
    /// Returns the single value argument of a `set*` method, faulting with the
    /// shared arity diagnostic when the call passed anything else.
    fn single_value_argument<'a>(args: &'a [Vec<u8>], method_name: &str) -> Result<&'a Vec<u8>> {
        if args.len() != 1 {
            return Err(Error::native_contract(format!(
                "{method_name} requires value argument"
            )));
        }
        Ok(&args[0])
    }

    pub(super) fn set_fee_per_byte(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        // Enter reentrancy guard
        let _guard = SecurityContext::enter_guard(ReentrancyGuardType::PolicyUpdate)?;

        let value =
            Self::parse_i64_argument(Self::single_value_argument(args, "setFeePerByte")?, "value")?;

        // Validate range (C# PolicyContract.SetFeePerByte allows 0 <= value <= 100_000_000)
        PermissionValidator::validate_range(value, 0, 100_000_000, "FeePerByte")
            .map_err(|e| Error::invalid_operation(e.to_string()))?;

        Self::assert_committee(engine)?;

        self.put_setting(
            engine,
            Self::fee_per_byte_key().suffix(),
            &Self::encode_i64(value),
        )?;

        Ok(Vec::new())
    }

    pub(super) fn set_exec_fee_factor(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let value = Self::parse_u32_argument(
            Self::single_value_argument(args, "setExecFeeFactor")?,
            "value",
        )?;

        let max_value = if engine.is_hardfork_enabled(Hardfork::HfFaun) {
            Self::MAX_EXEC_FEE_FACTOR * neo_smart_contract::application_engine::FEE_FACTOR as u32
        } else {
            Self::MAX_EXEC_FEE_FACTOR
        };

        Self::ensure_setting_in_range("ExecFeeFactor", value, max_value)?;

        Self::assert_committee(engine)?;

        self.put_setting(
            engine,
            Self::exec_fee_factor_key().suffix(),
            &Self::encode_u32(value),
        )?;
        Ok(Vec::new())
    }

    pub(super) fn set_storage_price(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let value = Self::parse_u32_argument(
            Self::single_value_argument(args, "setStoragePrice")?,
            "value",
        )?;
        Self::ensure_setting_in_range("StoragePrice", value, Self::MAX_STORAGE_PRICE)?;

        Self::assert_committee(engine)?;

        self.put_setting(
            engine,
            Self::storage_price_key().suffix(),
            &Self::encode_u32(value),
        )?;
        Ok(Vec::new())
    }

    pub(super) fn set_milliseconds_per_block(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let value = Self::parse_u32_argument(
            Self::single_value_argument(args, "setMillisecondsPerBlock")?,
            "value",
        )?;
        Self::ensure_setting_in_range(
            "MillisecondsPerBlock",
            value,
            Self::MAX_MILLISECONDS_PER_BLOCK,
        )?;

        Self::assert_committee(engine)?;

        let old_time = self.read_u32_setting(
            engine,
            Self::milliseconds_per_block_key().suffix(),
            engine.protocol_settings().milliseconds_per_block,
        )?;

        self.put_setting(
            engine,
            Self::milliseconds_per_block_key().suffix(),
            &Self::encode_u32(value),
        )?;

        engine
            .send_notification(
                self.hash,
                Self::MILLISECONDS_PER_BLOCK_CHANGED_EVENT_NAME.to_string(),
                vec![
                    StackItem::from_int(old_time as i64),
                    StackItem::from_int(value as i64),
                ],
            )
            .native_err()?;

        Ok(Vec::new())
    }

    pub(super) fn set_max_valid_until_block_increment(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let value = Self::parse_u32_argument(
            Self::single_value_argument(args, "setMaxValidUntilBlockIncrement")?,
            "value",
        )?;
        Self::ensure_setting_in_range(
            "MaxValidUntilBlockIncrement",
            value,
            Self::MAX_MAX_VALID_UNTIL_BLOCK_INCREMENT,
        )?;

        let max_traceable_blocks = self.read_u32_setting(
            engine,
            Self::max_traceable_blocks_key().suffix(),
            engine.protocol_settings().max_traceable_blocks,
        )?;
        if value >= max_traceable_blocks {
            return Err(Error::invalid_operation(format!(
                "MaxValidUntilBlockIncrement must be lower than MaxTraceableBlocks ({value} vs {max_traceable_blocks})"
            )));
        }

        Self::assert_committee(engine)?;

        self.put_setting(
            engine,
            Self::max_valid_until_block_increment_key().suffix(),
            &Self::encode_u32(value),
        )?;
        Ok(Vec::new())
    }

    pub(super) fn set_max_traceable_blocks(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let value = Self::parse_u32_argument(
            Self::single_value_argument(args, "setMaxTraceableBlocks")?,
            "value",
        )?;
        Self::ensure_setting_in_range("MaxTraceableBlocks", value, Self::MAX_MAX_TRACEABLE_BLOCKS)?;

        let old_value = self.read_u32_setting(
            engine,
            Self::max_traceable_blocks_key().suffix(),
            engine.protocol_settings().max_traceable_blocks,
        )?;
        if value > old_value {
            return Err(Error::invalid_operation(format!(
                "MaxTraceableBlocks can not be increased (old {old_value}, new {value})"
            )));
        }

        let max_valid_until = self.read_u32_setting(
            engine,
            Self::max_valid_until_block_increment_key().suffix(),
            engine.protocol_settings().max_valid_until_block_increment,
        )?;
        if value <= max_valid_until {
            return Err(Error::invalid_operation(format!(
                "MaxTraceableBlocks must be larger than MaxValidUntilBlockIncrement ({value} vs {max_valid_until})"
            )));
        }

        Self::assert_committee(engine)?;

        self.put_setting(
            engine,
            Self::max_traceable_blocks_key().suffix(),
            &Self::encode_u32(value),
        )?;
        Ok(Vec::new())
    }

    /// Rejects a policy setting value outside `[1, max]`.
    fn ensure_setting_in_range(name: &str, value: u32, max: u32) -> Result<()> {
        if value == 0 || value > max {
            return Err(Error::invalid_operation(format!(
                "{name} must be between [1, {max}], got {value}"
            )));
        }
        Ok(())
    }

    /// Writes a policy setting into this contract's storage.
    fn put_setting(
        &self,
        engine: &mut ApplicationEngine,
        key_suffix: &[u8],
        value: &[u8],
    ) -> Result<()> {
        let context = engine.get_native_storage_context(&self.hash)?;
        engine.put_storage_item(&context, key_suffix, value)
    }

    /// Storage key of a deployed method, resolved for whitelist fee entries.
    fn whitelist_entry_key(
        &self,
        engine: &ApplicationEngine,
        contract_hash: &UInt160,
        method: &str,
        arg_count: u32,
    ) -> Result<StorageKey> {
        let contract =
            crate::native::contract_management::ContractManagement::get_contract_from_snapshot(
                engine.snapshot_cache().as_ref(),
                contract_hash,
            )?
            .ok_or_else(|| Error::invalid_operation("Is not a valid contract"))?;
        let method_descriptor = contract
            .manifest
            .abi
            .methods
            .iter()
            .find(|m| m.name == method && m.parameters.len() == arg_count as usize)
            .ok_or_else(|| {
                Error::invalid_operation(format!(
                    "Method {method} with {arg_count} args was not found in {contract_hash}"
                ))
            })?;
        Ok(Self::whitelist_fee_contract_key(
            contract_hash,
            method_descriptor.offset,
        ))
    }

    /// Emits `WhitelistFeeChanged`; `fixed_fee` is `None` for removals.
    fn notify_whitelist_fee_changed(
        &self,
        engine: &mut ApplicationEngine,
        contract_hash: &UInt160,
        method: &str,
        arg_count: u32,
        fixed_fee: Option<i64>,
    ) -> Result<()> {
        let fixed_fee = match fixed_fee {
            Some(fee) => StackItem::from_int(fee),
            None => StackItem::Null,
        };
        engine
            .send_notification(
                self.hash,
                "WhitelistFeeChanged".to_string(),
                vec![
                    StackItem::ByteString(contract_hash.to_bytes().clone()),
                    StackItem::ByteString(method.as_bytes().to_vec()),
                    StackItem::from_int(arg_count),
                    fixed_fee,
                ],
            )
            .native_err()
    }

    pub(super) fn set_attribute_fee(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 2 {
            return Err(Error::native_contract(
                "setAttributeFee requires attributeType and value arguments".to_string(),
            ));
        }

        let attribute_type = Self::parse_u8_argument(&args[0], "attributeType")?;
        let allow_notary_assisted = engine.is_hardfork_enabled(Hardfork::HfEchidna);
        Self::validate_attribute_type(attribute_type, allow_notary_assisted)?;

        let value = Self::parse_u32_argument(&args[1], "value")?;
        if value > Self::MAX_ATTRIBUTE_FEE {
            return Err(Error::invalid_operation(format!(
                "AttributeFee must be less than {}",
                Self::MAX_ATTRIBUTE_FEE
            )));
        }

        Self::assert_committee(engine)?;

        self.put_setting(
            engine,
            &Self::attribute_fee_suffix(attribute_type),
            &Self::encode_u32(value),
        )?;
        Ok(Vec::new())
    }

    pub(super) fn set_whitelist_fee_contract(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 4 {
            return Err(Error::native_contract(
                "setWhitelistFeeContract requires 4 arguments".to_string(),
            ));
        }

        let contract_hash = UInt160::from_bytes(&args[0])
            .map_err(|e| Error::invalid_argument(format!("Invalid contract hash: {e}")))?;
        let method = std::str::from_utf8(&args[1])
            .map_err(|_| Error::native_contract("Invalid method name string"))?;

        let arg_count = Self::parse_u32_argument(&args[2], "argCount")?;
        let fixed_fee = Self::parse_i64_argument(&args[3], "fixedFee")?;

        if fixed_fee < 0 {
            return Err(Error::native_contract(format!(
                "FixedFee must be non-negative, got {fixed_fee}"
            )));
        }

        Self::assert_committee(engine)?;

        let key = self.whitelist_entry_key(engine, &contract_hash, method, arg_count)?;

        // Match C# PolicyContract.SetWhitelistFeeContract: if an entry already
        // exists for `(contract_hash, method.offset)`, update only `fixed_fee`
        // and retain its existing `method` and `arg_count` in storage.
        let mut whitelisted = {
            let snapshot = engine.snapshot_cache();
            snapshot
                .try_get(&key)
                .and_then(|item| Self::deserialize_whitelisted_contract(&item.value_bytes()).ok())
        }
        .unwrap_or_else(|| WhitelistedContract {
            contract_hash,
            method: method.to_string(),
            arg_count,
            fixed_fee,
        });
        whitelisted.fixed_fee = fixed_fee;

        let bytes = Self::serialize_whitelisted_contract(&whitelisted)?;

        self.put_setting(engine, key.suffix(), &bytes)?;
        engine.invalidate_fee_whitelist_cache();

        self.notify_whitelist_fee_changed(
            engine,
            &contract_hash,
            method,
            arg_count,
            Some(fixed_fee),
        )?;

        Ok(Vec::new())
    }

    pub(super) fn remove_whitelist_fee_contract(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 3 {
            return Err(Error::native_contract(
                "removeWhitelistFeeContract requires 3 arguments".to_string(),
            ));
        }

        let contract_hash = UInt160::from_bytes(&args[0])
            .map_err(|e| Error::invalid_argument(format!("Invalid contract hash: {e}")))?;
        let method = std::str::from_utf8(&args[1])
            .map_err(|_| Error::native_contract("Invalid method name string"))?;
        let arg_count = Self::parse_u32_argument(&args[2], "argCount")?;

        Self::assert_committee(engine)?;

        let key = self.whitelist_entry_key(engine, &contract_hash, method, arg_count)?;

        let context = engine.get_native_storage_context(&self.hash)?;

        // Check existence?
        if engine.get_storage_item(&context, key.suffix()).is_none() {
            return Err(Error::invalid_operation("Whitelist not found"));
        }

        engine.delete_storage_item(&context, key.suffix())?;
        engine.invalidate_fee_whitelist_cache();

        self.notify_whitelist_fee_changed(engine, &contract_hash, method, arg_count, None)?;

        Ok(Vec::new())
    }

    pub(crate) fn clean_whitelist(
        &self,
        engine: &mut ApplicationEngine,
        contract: &neo_smart_contract::contract_state::ContractState,
    ) -> Result<usize> {
        let prefix = StorageKey::new(self.id, Self::whitelist_fee_contract_prefix(&contract.hash));
        let entries: Vec<(StorageKey, Vec<u8>)> = {
            let snapshot = engine.snapshot_cache();
            snapshot
                .find(
                    Some(&prefix),
                    neo_storage::persistence::seek_direction::SeekDirection::Forward,
                )
                .map(|(key, item)| (key, item.value_bytes().to_vec()))
                .collect()
        };
        if entries.is_empty() {
            return Ok(0);
        }

        let context = engine.get_native_storage_context(&self.hash)?;
        let mut count = 0usize;
        for (key, bytes) in entries {
            engine.delete_storage_item(&context, key.suffix())?;
            count += 1;

            if bytes.is_empty() {
                continue;
            }

            let whitelist = Self::deserialize_whitelisted_contract(&bytes)?;

            self.notify_whitelist_fee_changed(
                engine,
                &contract.hash,
                &whitelist.method,
                whitelist.arg_count,
                None,
            )?;
        }
        if count > 0 {
            engine.invalidate_fee_whitelist_cache();
        }

        Ok(count)
    }
}
