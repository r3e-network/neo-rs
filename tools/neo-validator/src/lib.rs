//! Online `neo-cli` / `neo-go` state validation and fail-closed RPC gateways.

#![forbid(unsafe_code)]

pub mod audit;
pub mod config;
pub mod discovery;
pub mod executor;
#[cfg(feature = "gateway")]
pub mod gateway;
pub mod state;
pub mod synchronizer;
pub use synchronizer::RecordedIncidentError;
pub mod upstream;
