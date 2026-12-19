#![cfg_attr(not(feature = "std"), no_std)]
#![deny(unsafe_code)]
#![warn(missing_docs)]
//! # Neo Primitives
//!
//! Fundamental types for the Neo blockchain implementation.
//!
//! This crate provides the core primitive types used throughout the Neo ecosystem:
//! - `UInt160`: 160-bit unsigned integer (script hashes, addresses)
//! - `UInt256`: 256-bit unsigned integer (transaction/block hashes)
//! - `BigDecimal`: Arbitrary precision decimal for financial calculations
//!
//! ## Design Principles
//!
//! - **Zero dependencies on other neo-* crates**
//! - **C# Neo compatibility**: Matches the behavior of Neo C# implementation
//! - **Efficient**: Optimized for blockchain operations
//!
//! ## Example
//!
//! ```rust
//! use neo_primitives::{UInt160, UInt256};
//!
//! // Create from bytes
//! let hash = UInt256::zero();
//! assert!(hash.is_zero());
//!
//! // Parse from hex string
//! let address_hash = UInt160::parse("0x0000000000000000000000000000000000000001").unwrap();
//! ```

#[cfg(not(feature = "std"))]
extern crate alloc;

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
pub(crate) mod alloc_prelude {
    pub(crate) use alloc::borrow::ToOwned;
    pub(crate) use alloc::boxed::Box;
    pub(crate) use alloc::format;
    pub(crate) use alloc::string::{String, ToString};
    pub(crate) use alloc::vec;
    pub(crate) use alloc::vec::Vec;
}

#[doc(hidden)]
pub use bitflags;

pub mod base58_check;
pub mod big_decimal;
pub mod blockchain;
pub mod call_flags;
/// Zero-copy binary wire codec, caching, compression, and strict JSON helpers.
#[forbid(unsafe_code)]
pub mod codec;
pub mod consensus;
pub mod constants;
pub mod contains_transaction_type;
pub mod contract_basic_method;
pub mod contract_parameter_type;
pub mod contract_task;
/// Crash-safe replacement of a file by its synchronized temporary sibling.
#[cfg(feature = "std")]
pub mod durable_fs;
/// Process configuration read from the environment.
#[cfg(feature = "std")]
pub mod env;
pub mod error;
#[cfg(feature = "std")]
pub mod extensions;
pub mod find_options;
pub mod hardfork;
pub mod hex;
pub mod inventory;
pub mod inventory_type;
#[cfg(feature = "std")]
pub mod log_event_args;
/// Structured log severity levels matching Neo's runtime logging.
pub mod log_level;
/// Macro helpers for compact protocol enum declarations.
pub mod macros;
#[cfg(feature = "std")]
pub mod network_error;
pub mod node_capability_type;
pub mod oracle_response_code;
#[cfg(feature = "random")]
pub mod random;
/// JSON-RPC exception type shared across the workspace.
pub mod rpc_exception;
pub mod serializable_payload;
pub mod storage;
/// Process-wide UTC time source with deterministic test overrides.
#[cfg(feature = "time")]
pub mod time_provider;
pub mod transaction_attribute_type;
pub mod transaction_removal_reason;
pub mod trigger_type;
pub mod uint160;
pub mod uint256;
mod uint_hex;
pub mod unhandled_exception_policy;
pub mod verifiable;
pub mod verify_result;
pub mod witness_condition_type;
/// Protocol witness-rule models (`WitnessCondition` / `WitnessRule`).
pub mod witness_rule;
pub mod witness_rule_action;
pub mod witness_scope;

pub use big_decimal::BigDecimal;
pub use call_flags::CallFlags;
pub use witness_rule_action::WitnessRuleAction;

/// Internal prelude re-exports for `no_std`-compatible macro expansion.
#[cfg(not(feature = "std"))]
#[doc(hidden)]
pub use alloc::{format as __format, string::String as __String};
#[cfg(feature = "std")]
#[doc(hidden)]
pub use std::{format as __format, string::String as __String};

/// Internal logging hook invoked by exported macros so downstream crates can
/// expand `neo-primitives` macros cleanly even when `std`/`tracing` are off.
#[doc(hidden)]
#[inline]
pub fn __log_error(_msg: &str) {
    #[cfg(feature = "std")]
    tracing::error!("{_msg}");
}

#[doc(hidden)]
#[inline]
pub fn __log_warn(_target: &str, _msg: &str) {
    #[cfg(feature = "std")]
    tracing::warn!(target: "neo_primitives", "{_target}: {_msg}");
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub use tests::*;

// Re-exports
pub use constants::*;
pub use contains_transaction_type::ContainsTransactionType;
pub use contract_basic_method::ContractBasicMethod;
pub use contract_parameter_type::ContractParameterType;
pub use contract_task::ContractTask;
pub use error::{PrimitiveError, PrimitiveResult};
pub use find_options::FindOptions;
pub use hardfork::{Hardfork, HardforkParseError};
pub use inventory::Inventory;
pub use inventory_type::InventoryType;
#[cfg(feature = "std")]
pub use log_event_args::LogEventArgs;
pub use log_level::LogLevel;
#[cfg(feature = "std")]
pub use network_error::{NetworkError, NetworkResult};
pub use node_capability_type::NodeCapabilityType;
pub use oracle_response_code::OracleResponseCode;
pub use rpc_exception::RpcException;
pub use transaction_attribute_type::TransactionAttributeType;
pub use transaction_removal_reason::TransactionRemovalReason;
pub use trigger_type::TriggerType;
pub use uint160::{UINT160_SIZE, UInt160};
pub use uint256::{UINT256_SIZE, UInt256};
pub use verifiable::Verifiable;
pub use verify_result::VerifyResult;
pub use witness_condition_type::WitnessConditionType;
pub use witness_rule::{WitnessCondition, WitnessRule};
pub use witness_scope::{InvalidWitnessScopeError, WitnessScope};

// Trait re-exports: `BlockLike` bounds ledger validation, and `RelayError` is the
// relay-failure vocabulary shared with neo-p2p and neo-ledger.
pub use blockchain::{BlockLike, RelayError, RelayResult};
#[cfg(feature = "std")]
pub use extensions::ExtensionsUtility;
pub use serializable_payload::SerializablePayload;
pub use storage::{StorageValue, StorageValueError, StorageValueResult};
pub use unhandled_exception_policy::{UnhandledExceptionPolicy, panic_message};
