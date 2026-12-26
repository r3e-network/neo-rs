//!
//! helpers.rs - Helper methods for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/helpers.rs`.
//!
//! Import adaptation:
//! - `crate::smart_contract::contract::Contract` → `crate::contract::Contract`
//! - `crate::smart_contract::native::neo_token::NeoToken` → `crate::native::neo_token::NeoToken`

use super::*;
use crate::contract::Contract;
use crate::native::neo_token::NeoToken;

impl PolicyContract {
    pub(super) fn encode_bigint(value: &BigInt) -> Vec<u8> {
        if value.is_zero() {
            return Vec::new();
        }

        let mut bytes = value.to_signed_bytes_le();
        let negative = value.sign() == Sign::Minus;
        if let Some(last) = bytes.last() {
            let sign_bit_set = last & 0x80 != 0;
            if !negative && sign_bit_set {
                bytes.push(0);
            } else if negative && !sign_bit_set {
                bytes.push(0xFF);
            }
        }
        bytes
    }

    pub(super) fn encode_i64(value: i64) -> Vec<u8> {
        if value >= 0 {
            return Self::encode_unsigned_le(value as u64, 8);
        }
        Self::encode_bigint(&BigInt::from(value))
    }

    pub(super) fn encode_u32(value: u32) -> Vec<u8> {
        Self::encode_unsigned_le(u64::from(value), 4)
    }

    pub(super) fn encode_u64(value: u64) -> Vec<u8> {
        Self::encode_unsigned_le(value, 8)
    }

    /// Minimal signed little-endian two's-complement encoding of a non-negative integer,
    /// matching `encode_bigint(&BigInt::from(value))` without allocating a `BigInt`.
    fn encode_unsigned_le(value: u64, byte_len: usize) -> Vec<u8> {
        if value == 0 {
            return Vec::new();
        }
        let le = value.to_le_bytes();
        let mut n = byte_len;
        while n > 1 && le[n - 1] == 0 {
            n -= 1;
        }
        let sign_byte = (le[n - 1] & 0x80) != 0;
        let mut out = Vec::with_capacity(n + usize::from(sign_byte));
        out.extend_from_slice(&le[..n]);
        if sign_byte {
            out.push(0);
        }
        out
    }

    pub(super) fn parse_u8_argument(arg: &[u8], name: &str) -> Result<u8> {
        BigInt::from_signed_bytes_le(arg)
            .to_u8()
            .ok_or_else(|| Error::native_contract(format!("{name} is out of range")))
    }

    pub(super) fn parse_u32_argument(arg: &[u8], name: &str) -> Result<u32> {
        BigInt::from_signed_bytes_le(arg)
            .to_u32()
            .ok_or_else(|| Error::native_contract(format!("{name} is out of range")))
    }

    pub(super) fn parse_i64_argument(arg: &[u8], name: &str) -> Result<i64> {
        BigInt::from_signed_bytes_le(arg)
            .to_i64()
            .ok_or_else(|| Error::native_contract(format!("{name} is out of range")))
    }

    pub(super) fn parse_u64_argument(arg: &[u8], name: &str) -> Result<u64> {
        BigInt::from_signed_bytes_le(arg)
            .to_u64()
            .ok_or_else(|| Error::native_contract(format!("{name} is out of range")))
    }

    pub(super) fn fee_per_byte_key() -> StorageKey {
        StorageKey::create(Self::ID, Self::PREFIX_FEE_PER_BYTE)
    }

    pub(super) fn exec_fee_factor_key() -> StorageKey {
        StorageKey::create(Self::ID, Self::PREFIX_EXEC_FEE_FACTOR)
    }

    pub(super) fn storage_price_key() -> StorageKey {
        StorageKey::create(Self::ID, Self::PREFIX_STORAGE_PRICE)
    }

    pub(super) fn milliseconds_per_block_key() -> StorageKey {
        StorageKey::create(Self::ID, Self::PREFIX_MILLISECONDS_PER_BLOCK)
    }

    pub(super) fn max_valid_until_block_increment_key() -> StorageKey {
        StorageKey::create(Self::ID, Self::PREFIX_MAX_VALID_UNTIL_BLOCK_INCREMENT)
    }

    pub(super) fn max_traceable_blocks_key() -> StorageKey {
        StorageKey::create(Self::ID, Self::PREFIX_MAX_TRACEABLE_BLOCKS)
    }

    pub(super) fn temporary_storage_max_ttl_key() -> StorageKey {
        StorageKey::create(Self::ID, Self::PREFIX_TEMP_STORAGE_MAX_TTL)
    }

    /// Builds the storage key of a committee-activated hardfork height.
    ///
    /// Matches C# `PolicyContract.CreateHardforkKey`:
    /// `CreateStorageKey(Prefix_Hardfork, Hardforks.GetName(hardfork))`.
    pub(super) fn hardfork_key(hardfork: Hardfork) -> StorageKey {
        StorageKey::from_prefix_and_suffix(
            Self::ID,
            Self::PREFIX_HARDFORK,
            hardfork.raw_name().as_bytes(),
        )
    }

    pub(super) fn blocked_account_key(account: &UInt160) -> StorageKey {
        StorageKey::create_with_uint160(Self::ID, Self::PREFIX_BLOCKED_ACCOUNT, account)
    }

    #[inline]
    pub(super) fn blocked_account_suffix(account: &UInt160) -> [u8; 1 + ADDRESS_SIZE] {
        let mut suffix = [0u8; 1 + ADDRESS_SIZE];
        suffix[0] = Self::PREFIX_BLOCKED_ACCOUNT;
        suffix[1..].copy_from_slice(&account.as_bytes());
        suffix
    }

    pub(super) fn whitelist_fee_contract_key(
        contract_hash: &UInt160,
        method_offset: i32,
    ) -> StorageKey {
        let mut key = [0u8; 1 + ADDRESS_SIZE + 4];
        key[0] = Self::PREFIX_WHITELISTED_FEE_CONTRACTS;
        key[1..1 + ADDRESS_SIZE].copy_from_slice(&contract_hash.as_bytes());
        key[1 + ADDRESS_SIZE..].copy_from_slice(&method_offset.to_be_bytes());
        StorageKey::from_slice(Self::ID, &key)
    }

    pub(super) fn whitelist_fee_contract_prefix_key(contract_hash: &UInt160) -> StorageKey {
        StorageKey::create_with_uint160(
            Self::ID,
            Self::PREFIX_WHITELISTED_FEE_CONTRACTS,
            contract_hash,
        )
    }

    pub(super) fn attribute_fee_key(attribute_type: u8) -> StorageKey {
        StorageKey::create_with_byte(Self::ID, Self::PREFIX_ATTRIBUTE_FEE, attribute_type)
    }

    #[inline]
    pub(super) fn attribute_fee_suffix(attribute_type: u8) -> [u8; 2] {
        [Self::PREFIX_ATTRIBUTE_FEE, attribute_type]
    }

    pub(super) fn assert_committee(engine: &ApplicationEngine) -> Result<()> {
        if !engine.check_committee_witness()? {
            return Err(Error::invalid_operation(
                "Invalid committee signature. It should be a multisig(len(committee) - (len(committee) - 1) / 2)).".to_string(),
            ));
        }
        Ok(())
    }

    pub(super) fn assert_almost_full_committee(engine: &ApplicationEngine) -> Result<UInt160> {
        let snapshot = engine.snapshot_cache();
        let committee = NeoToken::new()
            .committee_from_snapshot(snapshot.as_ref())
            .filter(|members| !members.is_empty())
            .unwrap_or_else(|| engine.protocol_settings().standby_committee.clone());

        let len = committee.len();
        if len == 0 {
            return Err(Error::invalid_operation(
                "Committee is not initialized".to_string(),
            ));
        }

        let min = std::cmp::max(1, len.saturating_sub((len.saturating_sub(1)) / 2));
        let m = std::cmp::max(min, len.saturating_sub(2));
        let script_hash = Contract::create_multi_sig_contract(m, &committee).script_hash();

        if !engine.check_witness_hash(&script_hash)? {
            return Err(Error::invalid_operation(
                "Invalid committee signature. It should be a multisig(max(1,len(committee) - 2))."
                    .to_string(),
            ));
        }

        Ok(script_hash)
    }

    pub(super) fn validate_attribute_type(
        attribute_type: u8,
        allow_notary_assisted: bool,
    ) -> Result<TransactionAttributeType> {
        let Some(attr) = TransactionAttributeType::from_byte(attribute_type) else {
            return Err(Error::invalid_operation(format!(
                "Attribute type {attribute_type} is not supported."
            )));
        };

        if !allow_notary_assisted && attr == TransactionAttributeType::NotaryAssisted {
            return Err(Error::invalid_operation(format!(
                "Attribute type {attribute_type} is not supported."
            )));
        }

        Ok(attr)
    }

    pub(super) fn read_u32_setting(
        &self,
        engine: &mut ApplicationEngine,
        key_suffix: &[u8],
        default: u32,
    ) -> Result<u32> {
        let context = crate::application_engine::storage_context::StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let Some(bytes) = engine.get_storage_item(&context, key_suffix) else {
            return Ok(default);
        };
        decode_signed_le_u32(&bytes)
            .ok_or_else(|| Error::native_contract("Stored policy value exceeds u32 capacity"))
    }

    pub(super) fn read_u64_setting(
        &self,
        engine: &mut ApplicationEngine,
        key_suffix: &[u8],
        default: u64,
    ) -> Result<u64> {
        let context = crate::application_engine::storage_context::StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let Some(bytes) = engine.get_storage_item(&context, key_suffix) else {
            return Ok(default);
        };
        decode_signed_le_u64(&bytes)
            .ok_or_else(|| Error::native_contract("Stored policy value exceeds u64 capacity"))
    }

    pub(super) fn read_i64_setting(
        &self,
        engine: &mut ApplicationEngine,
        key_suffix: &[u8],
        default: i64,
    ) -> Result<i64> {
        let context = crate::application_engine::storage_context::StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let Some(bytes) = engine.get_storage_item(&context, key_suffix) else {
            return Ok(default);
        };
        decode_signed_le_i64(&bytes)
            .ok_or_else(|| Error::native_contract("Stored policy value exceeds i64 capacity"))
    }
}

/// Decodes a signed little-endian two's-complement integer into a `u32`,
/// matching `BigInt::from_signed_bytes_le(bytes).to_u32()` without allocating.
pub(super) fn decode_signed_le_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return Some(0);
    }
    if (bytes[bytes.len() - 1] & 0x80) != 0 {
        return None;
    }
    if bytes.len() > 4 && bytes[4..].iter().any(|&byte| byte != 0) {
        return None;
    }
    let mut buffer = [0u8; 4];
    let len = bytes.len().min(4);
    buffer[..len].copy_from_slice(&bytes[..len]);
    Some(u32::from_le_bytes(buffer))
}

/// Decodes a signed little-endian two's-complement integer into a `u64`,
/// matching `BigInt::from_signed_bytes_le(bytes).to_u64()` without allocating.
pub(super) fn decode_signed_le_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return Some(0);
    }
    if (bytes[bytes.len() - 1] & 0x80) != 0 {
        return None;
    }
    if bytes.len() > 8 && bytes[8..].iter().any(|&byte| byte != 0) {
        return None;
    }
    let mut buffer = [0u8; 8];
    let len = bytes.len().min(8);
    buffer[..len].copy_from_slice(&bytes[..len]);
    Some(u64::from_le_bytes(buffer))
}

/// Decodes a signed little-endian two's-complement integer into an `i64`,
/// matching `BigInt::from_signed_bytes_le(bytes).to_i64()` without allocating.
pub(super) fn decode_signed_le_i64(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return Some(0);
    }
    let sign_byte = if (bytes[bytes.len() - 1] & 0x80) != 0 {
        0xFFu8
    } else {
        0x00u8
    };
    if bytes.len() > 8 && bytes[8..].iter().any(|&byte| byte != sign_byte) {
        return None;
    }
    let mut buffer = [sign_byte; 8];
    let len = bytes.len().min(8);
    buffer[..len].copy_from_slice(&bytes[..len]);
    if bytes.len() > 8 {
        let negative = (buffer[7] & 0x80) != 0;
        if negative != (sign_byte == 0xFF) {
            return None;
        }
    }
    Some(i64::from_le_bytes(buffer))
}
