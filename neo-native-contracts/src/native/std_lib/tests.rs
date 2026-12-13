#![allow(dead_code, unused_imports)]
use super::*;
use crate::native::native_contract::NativeContract;
use neo_primitives::{ContractParameterType, TriggerType, UInt160};
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::BinarySerializer;
use num_bigint::BigInt;
use std::collections::HashSet;
use std::sync::Arc;

type StdLibMethodMetadata = (
    &'static str,
    i64,
    &'static [ContractParameterType],
    ContractParameterType,
    Option<Hardfork>,
    &'static [&'static str],
);

fn create_stdlib() -> StdLib {
    StdLib::new()
}

fn make_engine() -> ApplicationEngine {
    ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine")
}

mod part_1;
mod part_2;
