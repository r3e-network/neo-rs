//! Library surface of `neo-node` hosting the isolated probe worker and online validator.

#![cfg_attr(not(test), deny(unsafe_code))]
#![warn(missing_docs)]

/// Capability-restricted detached transaction prevalidation worker (merged from `neo-probe`).
pub mod probe;
/// Embeddable Node-as-a-Library SDK (`NeoNodeBuilder`).
pub mod sdk;
/// Online `neo-cli` / `neo-go` state validation and fail-closed RPC gateway (merged from `neo-validator`).
#[forbid(unsafe_code)]
pub mod validator;
