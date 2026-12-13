//! The Treasury native contract.
//!
//! Migrated from `neo-core/src/smart_contract/native/treasury.rs`.
//!
//! Import adaptation:
//! - `crate::UInt160` → `neo_primitives::UInt160`
//! - `crate::error::{CoreError, CoreResult}` → `neo_smart_contract::error::{...}`
//! - `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `neo_smart_contract::application_engine::ApplicationEngine`
//! - `crate::smart_contract::native::method_macros::neo_native_methods` → `super::method_macros::neo_native_methods`
//! - `crate::smart_contract::native::{NativeContract, NativeMethod}` → `super::{NativeContract, NativeMethod}` (re-exported by the native module root)
//! - `crate::smart_contract::helper::Helper` → `neo_smart_contract::helper::Helper`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::impl_default_via_new!` → `neo_storage::impl_default_via_new!` (the macro is `#[macro_export]`-ed from the `neo-storage` crate root)

use super::method_macros::neo_native_methods;
use super::{NativeContract, NativeMethod};
use neo_primitives::UInt160;
use neo_protocol::Hardfork;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::{CoreError as Error, CoreResult};
use neo_smart_contract::impl_native_contract;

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
            hash: neo_smart_contract::helper::Helper::get_contract_hash(
                &UInt160::zero(),
                0,
                Self::NAME,
            ),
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
