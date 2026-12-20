//! Online `neo-cli` / `neo-go` state validation and fail-closed RPC gateways.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod audit;
pub mod config;
pub mod discovery;
pub mod executor;
#[cfg(feature = "gateway")]
pub mod gateway;
pub mod state;
pub mod synchronizer;
pub mod upstream;
