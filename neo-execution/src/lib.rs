//! Unified Neo N3 execution engine, manifests, storage, and native contracts.

#![deny(unsafe_code)]

#[macro_use]
mod interop_impls;

pub mod application_engine;
pub mod contract;
pub mod contract_parameter;
pub mod contract_state;
pub mod diagnostic;
pub mod env_flags;
pub mod error;
pub mod execution_context_state;
pub mod helper;
pub mod interop_descriptor;
pub mod interop_parameter_descriptor;
pub mod iterators;
pub mod log_event_args;
/// Ledger persistence and block/transaction validation (merged from `neo-ledger`, feature `ledger`).
#[cfg(feature = "ledger")]
#[forbid(unsafe_code)]
pub mod ledger;
pub mod manifest;
pub mod method_token;
/// Interop wrappers projecting Neo protocol types onto VM stack items.
pub mod protocol_projection;
/// Pure in-memory stateless block execution kernel (`zkNeo` / stateless witness foundation).
#[cfg(feature = "ledger")]
#[forbid(unsafe_code)]
pub mod stateless;
pub mod storage_item;
pub mod validator_attribute;
pub mod witness_verification;

// Compatibility re-exports preserving the pre-decomposition `neo-core`
// module paths that downstream native-contract sources still reference.
// `binary_serializer` canonically lives in `neo-vm`; `storage_context` and the
// NEP-17 fast path are application-host concerns and live in
// `application_engine`; `application_engine_contract` is the
// `application_engine::contract` module.
pub use application_engine::contract as application_engine_contract;
pub use application_engine::storage_context;

// Additional re-exports for common types
pub use application_engine::ApplicationEngine;
pub use contract::Contract;
pub use contract_parameter::{ContractParameter, ContractParameterValue};
pub use contract_state::{ContractState, NefFile};
pub use diagnostic::Diagnostic;
pub use error::{CoreError, CoreResult, ToNativeError};
pub use execution_context_state::ExecutionContextState;
pub use helper::Helper;
pub use iterators::StorageIterator;
pub use log_event_args::LogEventArgs;
pub use manifest::{
    ContractAbi, ContractEventDescriptor, ContractGroup, ContractManifest,
    ContractMethodDescriptor, ContractParameterDefinition, ContractPermission,
    ContractPermissionDescriptor, WildCardContainer,
};
pub use method_token::MethodToken;
pub use storage_item::StorageItemExt;

// === Native contracts (merged from neo-native-contracts) ===

/// Deterministic genesis block construction from protocol settings.
pub mod genesis;
/// Startup hydration policy for persisted native-contract metadata.
pub mod hydration;
pub mod native;

// Re-export the native-contract surface at the crate root so downstream crates
// (neo-ledger, neo-system) can keep using the pre-decomposition
// `crate::X` paths that `neo-core` used to provide.
pub use native::*;

// Genesis lives here (not in neo-core) so the native-contract storage
// initialization and the genesis block that seeds it stay in one crate.
pub use genesis::create_genesis_block;
pub use hydration::{NativeHydrationError, hydrate_native_contracts, metadata_hydration_contracts};

/// Oracle module re-export for convenience
pub mod oracle {
    pub use crate::native::oracle_contract::OracleContract;
    pub use crate::native::oracle_request::OracleRequest;
}

// The canonical, production native-service composition lives in
// `native::composition`. It is re-exported here so that
// `crate::default_native_services()` denotes exactly one thing
// across the workspace: the complete composition with the snapshot-backed
// `StandardNativeStateReader` and the `StandardWitnessHashResolver`.
pub use native::composition::{default_native_services, header_verifying_script_hashes};
