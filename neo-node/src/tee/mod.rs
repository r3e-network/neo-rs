//! Node-side TEE configuration, fair-ordering mempool, and runtime assembly.
//!
//! Moved out of `neo-wallets` so the wallet crate stays free of node mempool
//! and runtime orchestration concerns.

#[allow(unreachable_pub)]
pub(crate) mod config;
#[cfg(feature = "tee")]
#[allow(unreachable_pub)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod mempool;
#[cfg(feature = "tee")]
#[allow(unreachable_pub)]
pub(crate) mod runtime;
