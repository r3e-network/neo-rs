//! Library surface of `neo-node` hosting the isolated probe worker.

#![cfg_attr(not(test), deny(unsafe_code))]
#![warn(missing_docs)]

/// Capability-restricted detached transaction prevalidation worker (merged from `neo-probe`).
pub mod probe;
