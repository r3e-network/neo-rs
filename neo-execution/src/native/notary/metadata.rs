//! Notary native method metadata table.
//!
//! Migrated from `neo-core/src/smart_contract/native/notary/metadata.rs`.
//! `crate::smart_contract::native::NativeMethod` becomes
//! `crate::native::NativeMethod` and `crate::smart_contract::native::
//! method_macros::neo_native_methods` becomes
//! `crate::native::method_macros::neo_native_methods`.

use super::Notary;
use crate::native::NativeMethod;
use crate::native::method_macros::neo_native_methods;

impl Notary {
    pub(super) fn native_methods() -> Vec<NativeMethod> {
        neo_native_methods![
            safe "balanceOf", fee = 1 << 15, flags = [READ_STATES], params = [Hash160], returns = Integer, names = ["account"];
            safe "expirationOf", fee = 1 << 15, flags = [READ_STATES], params = [Hash160], returns = Integer, names = ["account"];
            safe "getMaxNotValidBeforeDelta", fee = 1 << 15, flags = [READ_STATES], params = [], returns = Integer;
            safe "verify", fee = 1 << 15, flags = [READ_STATES], params = [ByteArray], returns = Boolean, names = ["signature"];
            unsafe "onNEP17Payment", fee = 1 << 15, flags = [STATES], params = [Hash160, Integer, Any], returns = Void, names = ["from", "amount", "data"];
            unsafe "lockDepositUntil", fee = 1 << 15, flags = [STATES], params = [Hash160, Integer], returns = Boolean, names = ["account", "till"];
            unsafe "withdraw", fee = 1 << 15, flags = [ALL], params = [Hash160, Hash160], returns = Boolean, names = ["from", "to"];
            unsafe "setMaxNotValidBeforeDelta", fee = 1 << 15, flags = [STATES], params = [Integer], returns = Void, committee_only = true, names = ["value"];
        ]
    }
}
