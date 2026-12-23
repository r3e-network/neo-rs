//! PolicyContract method table and event metadata.
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/metadata.rs`.
//!
//! Import adaptation:
//! - `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::smart_contract::manifest::ContractEventDescriptor` → `crate::manifest::ContractEventDescriptor`
//! - `crate::smart_contract::native::metadata_macros::event_descriptor` → `crate::native::metadata_macros::event_descriptor`
//! - `crate::smart_contract::native::method_macros::neo_native_contract_methods` → `crate::native::method_macros::neo_native_contract_methods`
//! - `crate::error::CoreError` → `crate::error::CoreError`

use super::PolicyContract;
use crate::manifest::ContractEventDescriptor;
use crate::native::metadata_macros::event_descriptor;
use crate::native::method_macros::neo_native_contract_methods;
use neo_protocol::Hardfork;

macro_rules! policy_method_table {
    ([$($callback:tt)+]; $($args:tt)*) => {
        $($callback)+! {
            $($args)*
            ;
            {
                safe "getFeePerByte", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer => engine_only get_fee_per_byte;
                safe "getExecFeeFactor", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer => engine_only get_exec_fee_factor;
                safe "getExecPicoFeeFactor", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer, active = HfFaun => engine_only get_exec_pico_fee_factor;
                safe "getStoragePrice", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer => engine_only get_storage_price;
                safe "getMillisecondsPerBlock", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer, active = HfEchidna => engine_only get_milliseconds_per_block;
                safe "getMaxValidUntilBlockIncrement", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer, active = HfEchidna => engine_only get_max_valid_until_block_increment;
                safe "getMaxTraceableBlocks", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer, active = HfEchidna => engine_only get_max_traceable_blocks;
                safe "getAttributeFee", fee = Self::CPU_FEE, flags = [READ_STATES], params = [Integer], returns = Integer, deprecated = HfEchidna, names = ["attributeType"] => engine get_attribute_fee;
                safe "getAttributeFee", fee = Self::CPU_FEE, flags = [READ_STATES], params = [Integer], returns = Integer, active = HfEchidna, names = ["attributeType"] => engine get_attribute_fee;
                unsafe "setFeePerByte", fee = Self::CPU_FEE, flags = [STATES], params = [Integer], returns = Void, committee_only = true, names = ["value"] => engine set_fee_per_byte;
                unsafe "setExecFeeFactor", fee = Self::CPU_FEE, flags = [STATES], params = [Integer], returns = Void, committee_only = true, names = ["value"] => engine set_exec_fee_factor;
                unsafe "setStoragePrice", fee = Self::CPU_FEE, flags = [STATES], params = [Integer], returns = Void, committee_only = true, names = ["value"] => engine set_storage_price;
                unsafe "setMillisecondsPerBlock", fee = Self::CPU_FEE, flags = [STATES, ALLOW_NOTIFY], params = [Integer], returns = Void, active = HfEchidna, committee_only = true, names = ["value"] => engine set_milliseconds_per_block;
                unsafe "setMaxValidUntilBlockIncrement", fee = Self::CPU_FEE, flags = [STATES], params = [Integer], returns = Void, active = HfEchidna, committee_only = true, names = ["value"] => engine set_max_valid_until_block_increment;
                unsafe "setMaxTraceableBlocks", fee = Self::CPU_FEE, flags = [STATES], params = [Integer], returns = Void, active = HfEchidna, committee_only = true, names = ["value"] => engine set_max_traceable_blocks;
                unsafe "setAttributeFee", fee = Self::CPU_FEE, flags = [STATES], params = [Integer, Integer], returns = Void, deprecated = HfEchidna, committee_only = true, names = ["attributeType", "value"] => engine set_attribute_fee;
                unsafe "setAttributeFee", fee = Self::CPU_FEE, flags = [STATES], params = [Integer, Integer], returns = Void, active = HfEchidna, committee_only = true, names = ["attributeType", "value"] => engine set_attribute_fee;
                safe "isBlocked", fee = Self::CPU_FEE, flags = [READ_STATES], params = [Hash160], returns = Boolean, names = ["account"] => engine is_blocked;
                unsafe "blockAccount", fee = Self::CPU_FEE, flags = [STATES], params = [Hash160], returns = Boolean, deprecated = HfFaun, committee_only = true, names = ["account"] => engine block_account;
                unsafe "blockAccount", fee = Self::CPU_FEE, flags = [STATES, ALLOW_NOTIFY], params = [Hash160], returns = Boolean, active = HfFaun, committee_only = true, names = ["account"] => engine block_account;
                unsafe "unblockAccount", fee = Self::CPU_FEE, flags = [STATES], params = [Hash160], returns = Boolean, deprecated = HfIara, committee_only = true, names = ["account"] => engine unblock_account;
                unsafe "unblockAccount", fee = Self::CPU_FEE, flags = [STATES, ALLOW_NOTIFY], params = [Hash160], returns = Boolean, active = HfIara, committee_only = true, names = ["account"] => engine unblock_account;
                safe "getBlockedAccounts", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = InteropInterface, active = HfFaun => engine_only get_blocked_accounts;
                unsafe "setWhitelistFeeContract", fee = Self::CPU_FEE, flags = [STATES, ALLOW_NOTIFY], params = [Hash160, String, Integer, Integer], returns = Void, active = HfFaun, deprecated = HfIara, committee_only = true, names = ["contractHash", "method", "argCount", "fixedFee"] => engine set_whitelist_fee_contract;
                unsafe "removeWhitelistFeeContract", fee = Self::CPU_FEE, flags = [STATES, ALLOW_NOTIFY], params = [Hash160, String, Integer], returns = Void, active = HfFaun, deprecated = HfIara, committee_only = true, names = ["contractHash", "method", "argCount"] => engine remove_whitelist_fee_contract;
                safe "getWhitelistFeeContracts", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = InteropInterface, active = HfFaun, deprecated = HfIara => engine_only get_whitelist_fee_contracts;
                unsafe "recoverFund", fee = Self::CPU_FEE, flags = [ALL], params = [Hash160, Hash160], returns = Boolean, active = HfFaun, names = ["account", "token"] => engine recover_fund;
                safe "getHardforkActivationHeight", fee = Self::CPU_FEE, flags = [READ_STATES], params = [String], returns = Integer, active = HfHuyao, nullable = true, names = ["hardfork"] => engine get_hardfork_activation_height;
                unsafe "activateHardfork", fee = Self::CPU_FEE, flags = [STATES, ALLOW_NOTIFY], params = [String, Integer], returns = Void, active = HfHuyao, committee_only = true, names = ["hardfork", "activationDelay"] => engine activate_hardfork;
                safe "getTemporaryStorageMaxTTL", fee = Self::CPU_FEE, flags = [READ_STATES], params = [], returns = Integer, active = HfHuyao => engine_only get_temporary_storage_max_ttl;
                unsafe "setTemporaryStorageMaxTTL", fee = Self::CPU_FEE, flags = [STATES], params = [Integer], returns = Void, active = HfHuyao, committee_only = true, names = ["value"] => engine set_temporary_storage_max_ttl;
            }
        }
    };

    ($callback:ident; $($args:tt)*) => {
        policy_method_table!([$callback]; $($args)*)
    };
}

neo_native_contract_methods!(
    PolicyContract,
    table = policy_method_table,
    aliases = [],
    unknown =
        |method| crate::error::CoreError::native_contract(format!("Unknown method: {method}"))
);

impl PolicyContract {
    pub(super) fn event_descriptors(
        hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        block_height: u32,
    ) -> Vec<ContractEventDescriptor> {
        if !hf_checker(Hardfork::HfEchidna, block_height) {
            return Vec::new();
        }

        let mut events = vec![event_descriptor!(
            Self::MILLISECONDS_PER_BLOCK_CHANGED_EVENT_NAME,
            expect = "MillisecondsPerBlockChanged",
            ["old" => Integer, "new" => Integer]
        )];

        if hf_checker(Hardfork::HfFaun, block_height) {
            events.push(event_descriptor!(
                "WhitelistFeeChanged",
                [
                    "contract" => Hash160,
                    "method" => String,
                    "argCount" => Integer,
                    "fee" => Any,
                ]
            ));

            events.push(event_descriptor!(
                "RecoveredFund",
                ["account" => Hash160]
            ));
        }

        if hf_checker(Hardfork::HfHuyao, block_height) {
            events.push(event_descriptor!(
                "HardforkActivationScheduled",
                ["hardfork" => String, "activationHeight" => Integer]
            ));
        }

        if hf_checker(Hardfork::HfIara, block_height) {
            events.push(event_descriptor!(
                "AccountBlocked",
                ["account" => Hash160]
            ));
            events.push(event_descriptor!(
                "AccountUnblocked",
                ["account" => Hash160]
            ));
        }

        events
    }
}
