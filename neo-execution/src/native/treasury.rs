//! The Treasury native contract.
//!
//! Migrated from `neo-core/src/smart_contract/native/treasury.rs`.
//!
//! Import adaptation:
//! - `crate::UInt160` → `neo_primitives::UInt160`
//! - `crate::error::{CoreError, CoreResult}` → `crate::error::{...}`
//! - `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `crate::application_engine::ApplicationEngine`
//! - `crate::smart_contract::native::method_macros::neo_native_methods` → `super::method_macros::neo_native_methods`
//! - `crate::smart_contract::native::{NativeContract, NativeMethod}` → `super::{NativeContract, NativeMethod}` (re-exported by the native module root)
//! - `crate::smart_contract::helper::Helper` → `crate::helper::Helper`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::impl_default_via_new!` → `neo_storage::impl_default_via_new!` (the macro is `#[macro_export]`-ed from the `neo-storage` crate root)

use super::method_macros::neo_native_methods;
use super::{NativeContract, NativeMethod};
use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError as Error, CoreResult};
use crate::impl_native_contract;
use neo_primitives::UInt160;
use neo_protocol::Hardfork;

/// The Treasury native contract.
#[derive(Debug)]
pub struct TreasuryContract {
    id: i32,
    hash: UInt160,
    methods: &'static [NativeMethod],
}

impl TreasuryContract {
    const ID: i32 = -11;
    const NAME: &'static str = "Treasury";

    /// Creates a new Treasury contract.
    pub fn new() -> Self {
        Self {
            id: Self::ID,
            hash: crate::helper::Helper::get_contract_hash(&UInt160::zero(), 0, Self::NAME),
            methods: crate::native::static_native_methods!(TreasuryContract::native_methods()),
        }
    }

    /// Declares the Treasury method table.
    fn native_methods() -> Vec<NativeMethod> {
        neo_native_methods![
            safe "verify", fee = 1 << 5, flags = [READ_STATES], params = [], returns = Boolean;
            safe "onNEP17Payment", fee = 1 << 5, flags = [], params = [Hash160, Integer, Any], returns = Void, deprecated = HfHuyao, names = ["from", "amount", "data"];
            safe "onNEP17Payment", fee = 1 << 5, flags = [], params = [Hash160, Integer, Any], returns = Void, active = HfHuyao, names = ["from", "amount", "data"];
            safe "onNEP11Payment", fee = 1 << 5, flags = [], params = [Hash160, Integer, ByteArray, Any], returns = Void, deprecated = HfHuyao, names = ["from", "amount", "tokenId", "data"];
            safe "onNEP11Payment", fee = 1 << 5, flags = [], params = [Hash160, Integer, ByteArray, Any], returns = Void, active = HfHuyao, names = ["from", "amount", "tokenId", "data"];
        ]
    }

    /// Dispatches a Treasury method invocation.
    fn invoke_method(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        _args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        match method {
            "verify" => {
                let check = engine.check_committee_witness()?;
                Ok(vec![u8::from(check)])
            }
            "onNEP17Payment" => Ok(Vec::new()),
            "onNEP11Payment" => Ok(Vec::new()),
            _ => Err(Error::invalid_operation(format!(
                "Method {method} not found in Treasury"
            ))),
        }
    }
}

neo_storage::impl_default_via_new!(TreasuryContract);

impl NativeContract for TreasuryContract {
    impl_native_contract!(hash, Self::NAME, methods);

    fn id(&self) -> i32 {
        self.id
    }

    fn active_in(&self) -> Option<Hardfork> {
        Some(Hardfork::HfFaun)
    }

    fn activations(&self) -> Vec<Hardfork> {
        vec![Hardfork::HfFaun]
    }

    fn supported_standards_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> Vec<String> {
        vec![
            "NEP-26".to_string(),
            "NEP-27".to_string(),
            "NEP-30".to_string(),
        ]
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        huyao_enabled: bool,
    ) -> Option<CoreResult<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        match method {
            "verify" if args.is_empty() => Some(
                engine
                    .check_committee_witness()
                    .map(StackItem::Boolean),
            ),
            "onNEP17Payment" if args.len() == 3 => {
                let valid_from = match &args[0] {
                    StackItem::Null => huyao_enabled,
                    StackItem::ByteString(b) => b.len() == neo_primitives::UINT160_SIZE,
                    _ => false,
                };
                if !valid_from || !matches!(args[1], StackItem::Integer(_)) {
                    return None;
                }
                Some(Ok(StackItem::Null))
            }
            "onNEP11Payment" if args.len() == 4 => {
                let valid_from = match &args[0] {
                    StackItem::Null => huyao_enabled,
                    StackItem::ByteString(b) => b.len() == neo_primitives::UINT160_SIZE,
                    _ => false,
                };
                if !valid_from
                    || !matches!(args[1], StackItem::Integer(_))
                    || !matches!(args[2], StackItem::ByteString(_))
                {
                    return None;
                }
                Some(Ok(StackItem::Null))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_protocol::ProtocolSettings;

    #[test]
    fn treasury_used_hardforks_and_versioned_methods_include_huyao() {
        let treasury = TreasuryContract::new();
        let used = treasury.used_hardforks();
        assert!(used.contains(&Hardfork::HfFaun));
        assert!(used.contains(&Hardfork::HfHuyao));

        let mut settings = ProtocolSettings::default();
        settings.hardforks.insert(Hardfork::HfFaun, 10);
        settings.hardforks.insert(Hardfork::HfHuyao, 20);

        let pre_huyao: Vec<_> = treasury
            .methods()
            .iter()
            .filter(|m| m.is_active(&settings, 15))
            .collect();
        assert_eq!(pre_huyao.len(), 3);
        assert!(
            pre_huyao
                .iter()
                .filter(|m| m.name != "verify")
                .all(|m| m.deprecated_in == Some(Hardfork::HfHuyao) && m.active_in.is_none())
        );

        let post_huyao: Vec<_> = treasury
            .methods()
            .iter()
            .filter(|m| m.is_active(&settings, 20))
            .collect();
        assert_eq!(post_huyao.len(), 3);
        assert!(
            post_huyao
                .iter()
                .filter(|m| m.name != "verify")
                .all(|m| m.active_in == Some(Hardfork::HfHuyao) && m.deprecated_in.is_none())
        );
    }
}
