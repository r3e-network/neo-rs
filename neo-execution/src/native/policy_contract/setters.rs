//!
//! setters.rs - Setter methods for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/setters.rs`.
//!
//! Import adaptation:
//! - `crate::smart_contract::native::security_fixes::{...}` → `crate::native::security_fixes::{...}`
//! - `crate::smart_contract::application_engine::FEE_FACTOR` → `crate::application_engine::FEE_FACTOR`
//! - `crate::smart_contract::native::contract_management::ContractManagement` → `crate::native::contract_management::ContractManagement`
//! - `crate::smart_contract::ContractState` → `crate::contract_state::ContractState`
//! - `crate::persistence::seek_direction::SeekDirection` → `neo_storage::persistence::seek_direction::SeekDirection`

use super::*;
use crate::native::security_fixes::PermissionValidator;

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

        let max_value = Self::MAX_EXEC_FEE_FACTOR * crate::application_engine::FEE_FACTOR as u32;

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
                Self::MILLISECONDS_PER_BLOCK_CHANGED_EVENT_NAME,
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
        _engine: &mut ApplicationEngine,
        _args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        // Neo v3.11.6 (PR #4928): contract fee whitelist has been removed.
        Err(Error::invalid_operation(
            "Contract fee whitelist has been removed.",
        ))
    }

    pub(super) fn remove_whitelist_fee_contract(
        &self,
        _engine: &mut ApplicationEngine,
        _args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        // Neo v3.11.6 (PR #4928): contract fee whitelist has been removed.
        Err(Error::invalid_operation(
            "Contract fee whitelist has been removed.",
        ))
    }

    pub(crate) fn clean_whitelist(
        &self,
        _engine: &mut ApplicationEngine,
        _contract: &crate::contract_state::ContractState,
    ) -> Result<usize> {
        // Neo v3.11.6 (PR #4928): contract fee whitelist has been removed.
        Ok(0)
    }
}
