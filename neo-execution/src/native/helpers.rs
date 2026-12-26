// Copyright (C) 2015-2025 The Neo Project.
//
// helpers.rs mirrors the naming and call sites used by the C# native contracts
// for dBFT consensus wiring, providing a consistent facade for the Rust port.

use super::NeoToken;
use crate::application_engine::ApplicationEngine;
use crate::contract::Contract;
use crate::error::{CoreError, CoreResult};
use neo_cryptography::ECPoint;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::BinarySerializer;
use neo_vm::StackItem;
use neo_vm::StackValue;
use num_bigint::BigInt;
use num_traits::Zero;

use std::borrow::Cow;

pub use crate::application_engine::NativeChainQueries;

/// Converts a `StackItem` to bytes following C# `ApplicationEngine` /
/// `marshal_native_argument` rules for `ByteArray` / `String` / `Hash160` /
/// `Hash256` / `PublicKey` / `Signature` native parameters (zero-copy for
/// `ByteString`, also accepting `Buffer`, `Integer`, and `Boolean`).
#[inline]
pub(crate) fn stack_item_to_byte_arg(item: &StackItem) -> Option<Cow<'_, [u8]>> {
    match item {
        StackItem::ByteString(bytes) => Some(Cow::Borrowed(bytes.as_slice())),
        StackItem::Buffer(_) | StackItem::Integer(_) | StackItem::Boolean(_) => {
            item.as_bytes().ok().map(Cow::Owned)
        }
        _ => None,
    }
}

/// Converts a `StackItem` to `BigInt` following C# `marshal_native_argument`
/// rules for `Integer` native parameters (`Integer`, `Boolean`, `ByteString`).
#[inline]
pub(crate) fn stack_item_to_int_arg(item: &StackItem) -> Option<BigInt> {
    match item {
        StackItem::Integer(v) => Some(v.to_bigint()),
        StackItem::Boolean(_) | StackItem::ByteString(_) => item.as_int().ok(),
        _ => None,
    }
}

/// Converts a native-contract Boolean argument (raw ABI bytes) to `bool`.
///
/// The dispatcher flattens every argument to its byte representation before a
/// native method runs, so the originating `StackItem` kind is no longer
/// visible. Neo converts Boolean parameters through `StackItem.GetBoolean()`,
/// where any non-zero integer value is `true`; inspecting only byte zero would
/// turn `Integer(256)` (encoded `[0x00, 0x01]`) into `false`.
///
/// Rebuilding a `ByteString` and delegating to [`StackItem::as_bool`] restores
/// that conversion. Byte strings beyond the VM integer size keep Neo's
/// byte-wise truthiness instead of failing the conversion.
pub(crate) fn parse_bool_arg(arg: &[u8]) -> bool {
    StackItem::from_byte_string(arg.to_vec())
        .as_bool()
        .unwrap_or_else(|_| arg.iter().any(|byte| *byte != 0))
}

/// Serializes a [`StackValue`] to bytes using default engine limits,
/// mapping errors to [`CoreError::native_contract`].
///
/// This consolidates the repeated pattern:
/// ```ignore
/// BinarySerializer::serialize_stack_value(&val, &ExecutionEngineLimits::default())
///     .map_err(CoreError::native_contract)?
/// ```
pub(crate) fn serialize_stack_value_native(value: &StackValue) -> CoreResult<Vec<u8>> {
    use neo_vm::ExecutionEngineLimits;
    BinarySerializer::serialize_stack_value(value, &ExecutionEngineLimits::default())
        .map_err(CoreError::native_contract)
}

/// Decodes a stored `Any`-typed payload back to the StackItem it was serialized
/// from, using default engine limits. An empty payload is `null`; undecodable
/// bytes are kept as a byte string.
///
/// C# parity for NEP-17 transfer `data`: `Contract.CallNative` serialized the
/// original StackItem through `BinarySerializer`, so it is deserialized back and
/// the queued `onNEP17Payment` receives the same StackItem type as in C# (e.g.
/// `Integer(90)`, not a ByteString of the 3 serialized bytes).
pub(crate) fn stack_item_from_payload(data: &[u8]) -> StackItem {
    use neo_vm::ExecutionEngineLimits;
    if data.is_empty() {
        return StackItem::null();
    }
    BinarySerializer::deserialize(data, &ExecutionEngineLimits::default(), None)
        .unwrap_or_else(|_| StackItem::from_byte_string(data.to_vec()))
}

/// Encodes an integer the way Neo N3 C# stores and returns it
/// (`BigInteger.ToByteArrayStandard()`).
///
/// The encoding is minimal little-endian two's-complement, with zero encoded as
/// an empty slice `[]` (matching C# `StorageItem(BigInteger)`).
pub(crate) fn encode_bigint(value: &BigInt) -> Vec<u8> {
    if value.is_zero() {
        return Vec::new();
    }
    value.to_signed_bytes_le()
}

/// Encodes an unsigned 64-bit integer as minimal signed little-endian bytes,
/// matching `BigInt::from(value).to_signed_bytes_le()` (including `0 -> [0]`)
/// without allocating a `BigInt`.
pub(crate) fn encode_u64_signed_le(value: u64) -> Vec<u8> {
    if value == 0 {
        return vec![0];
    }
    let le = value.to_le_bytes();
    let mut n = 8;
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

/// Decodes an integer stored the way [`encode_bigint`] writes it:
/// little-endian two's-complement bytes as read back from storage.
pub(crate) fn decode_bigint(bytes: &[u8]) -> BigInt {
    BigInt::from_signed_bytes_le(bytes)
}

/// Facade exposing helper methods with the same names/semantics used by the C# port
/// where possible. These route to protocol settings or native contracts when available.
#[derive(Debug)]
pub struct NativeHelpers;

impl NativeHelpers {
    /// Returns the next block validators from the protocol/native NEO contract.
    /// In the absence of a full native contract, fallback to standby validators
    /// truncated to ValidatorsCount, matching current C# defaults on genesis.
    pub fn get_next_block_validators(settings: &ProtocolSettings) -> Vec<ECPoint> {
        settings.standby_validators()
    }

    /// Computes the next block validators from the protocol/native NEO contract.
    /// Until full native logic is available, reuse the same selection as GetNextBlockValidators.
    pub fn compute_next_block_validators(settings: &ProtocolSettings) -> Vec<ECPoint> {
        settings.standby_validators()
    }

    /// Computes the BFT multi-signature address (C# Contract.GetBFTAddress equivalent).
    #[inline]
    pub fn get_bft_address(validators: &[ECPoint]) -> UInt160 {
        neo_protocol::contract_scripts::get_bft_address(validators)
    }

    /// Computes the multi-signature committee address from the current committee list.
    /// Until the native NEO contract is fully ported, this uses the standby committee from
    /// protocol settings to mirror the default initialization path in the C# implementation.
    pub fn committee_address(
        settings: &ProtocolSettings,
        snapshot: Option<&PersistenceDataCache>,
    ) -> UInt160 {
        let committee = snapshot
            .and_then(|cache| NeoToken::new().committee_from_snapshot(cache))
            .filter(|members| !members.is_empty())
            .unwrap_or_else(|| settings.standby_committee.clone());

        if committee.is_empty() {
            return UInt160::default();
        }

        let len = committee.len();
        let m = len.saturating_sub((len.saturating_sub(1)) / 2);
        Contract::create_multi_sig_contract(m, &committee).script_hash()
    }

    /// Fails, naming `method`, unless the current committee multi-signature
    /// account witnesses the call.
    pub fn require_committee_witness(engine: &ApplicationEngine, method: &str) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        let committee_address =
            Self::committee_address(engine.protocol_settings(), Some(snapshot.as_ref()));
        if !engine.check_witness_hash(&committee_address)? {
            return Err(CoreError::native_contract(format!(
                "{method} requires committee witness"
            )));
        }
        Ok(())
    }

    /// Calls `method` of `contract` on behalf of `caller`, as a native contract
    /// does, and runs the callee to completion.
    pub fn call_contract_method(
        engine: &mut ApplicationEngine,
        caller: &UInt160,
        contract: &UInt160,
        method: &str,
        has_return_value: bool,
        args: Vec<StackItem>,
    ) -> CoreResult<()> {
        Self::call_contract_method_with_vm(
            engine,
            None,
            caller,
            contract,
            method,
            has_return_value,
            args,
        )
    }

    /// Variant of [`Self::call_contract_method`] that accepts the active scoped
    /// [`neo_vm::ExecutionEngine`] when invoked from inside a host syscall.
    pub fn call_contract_method_with_vm(
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        caller: &UInt160,
        contract: &UInt160,
        method: &str,
        has_return_value: bool,
        args: Vec<StackItem>,
    ) -> CoreResult<()> {
        let state = match vm {
            Some(vm) => {
                let original_depth = vm.invocation_stack().len();
                engine.call_from_native_contract_dynamic_with_vm(
                    vm,
                    caller,
                    contract,
                    method,
                    has_return_value,
                    args,
                )?;
                engine.execute_until_invocation_stack_depth_with_vm(vm, original_depth)
            }
            None => {
                let original_depth = engine.invocation_stack().len();
                engine.call_from_native_contract_dynamic(
                    caller,
                    contract,
                    method,
                    has_return_value,
                    args,
                )?;
                engine.execute_until_invocation_stack_depth(original_depth)
            }
        };
        if state == neo_vm::VmState::FAULT {
            let message = engine.fault_exception().map_or_else(
                || format!("VM execution faulted during {method}"),
                ToString::to_string,
            );
            return Err(CoreError::invalid_operation(message));
        }
        Ok(())
    }

    /// Gets the supplied composition's current height, or zero without a provider.
    pub fn current_index(queries: Option<&dyn NativeChainQueries>) -> u32 {
        queries.map_or(
            0,
            crate::application_engine::NativeChainQueries::current_block_index,
        )
    }

    /// Gets the hash at the supplied composition's current height, or zero if unavailable.
    pub fn current_hash(queries: Option<&dyn NativeChainQueries>) -> UInt256 {
        if let Some(queries) = queries {
            let height = queries.current_block_index();
            if let Some(hash) = queries.block_hash_at(height) {
                return hash;
            }
        }
        UInt256::default()
    }

    /// Determines whether the committee should refresh at the given height (+1) according to C# logic.
    pub fn should_refresh_committee(next_height: u32, committee_members_count: usize) -> bool {
        if committee_members_count == 0 {
            return false;
        }
        let count_u32 = u32::try_from(committee_members_count).unwrap_or(u32::MAX);
        next_height.is_multiple_of(count_u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Queries {
        height: u32,
        hash: Option<UInt256>,
        calls: Mutex<Vec<Option<u32>>>,
    }

    impl NativeChainQueries for Queries {
        fn current_block_index(&self) -> u32 {
            self.calls.lock().unwrap().push(None);
            self.height
        }

        fn block_hash_at(&self, index: u32) -> Option<UInt256> {
            self.calls.lock().unwrap().push(Some(index));
            self.hash
        }
    }

    #[test]
    fn provider_free_helpers_keep_zero_fallbacks() {
        assert_eq!(NativeHelpers::current_index(None), 0);
        assert_eq!(NativeHelpers::current_hash(None), UInt256::zero());
    }

    #[test]
    fn current_hash_reads_height_before_hash_and_keeps_missing_hash_fallback() {
        let queries = Queries {
            height: 42,
            hash: None,
            calls: Mutex::new(Vec::new()),
        };
        assert_eq!(NativeHelpers::current_hash(Some(&queries)), UInt256::zero());
        assert_eq!(*queries.calls.lock().unwrap(), vec![None, Some(42)]);
    }

    #[test]
    fn explicit_query_providers_do_not_share_state() {
        let first = Queries {
            height: 3,
            hash: Some(UInt256::from_bytes(&[3; 32]).unwrap()),
            calls: Mutex::new(Vec::new()),
        };
        let second = Queries {
            height: 9,
            hash: Some(UInt256::from_bytes(&[9; 32]).unwrap()),
            calls: Mutex::new(Vec::new()),
        };
        assert_eq!(NativeHelpers::current_index(Some(&first)), 3);
        assert!(second.calls.lock().unwrap().is_empty());
        assert_eq!(
            NativeHelpers::current_hash(Some(&second)),
            second.hash.unwrap()
        );
        assert_eq!(*first.calls.lock().unwrap(), vec![None]);
    }

    #[test]
    fn encode_bigint_encodes_zero_as_empty_slice() {
        assert!(encode_bigint(&BigInt::zero()).is_empty());
        assert_eq!(decode_bigint(&[]), BigInt::zero());
    }
}
