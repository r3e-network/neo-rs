// Copyright (c) 2024 R3E Network
// This file is part of the neo-rs project
// Licensed under the MIT License
// See LICENSE file for details

//! # Neo RPC
//!
//! Thin facade over the two extracted RPC crates (Phase 2 S5). The
//! implementation lives in `neo-rpc-server` (HTTP/WebSocket server, methods,
//! middleware, application logs, token tracker) and `neo-rpc-client` (typed
//! client, builders, shared error/serialization vocabulary); this crate only
//! freezes the historical `neo_rpc::*` paths that still have consumers — all
//! server-side, behind the `server` feature:
//!
//! ```text
//! neo_rpc::server           -> neo_rpc_server
//! neo_rpc::application_logs -> neo_rpc_server::application_logs
//! neo_rpc::tokens_tracker   -> neo_rpc_server::tokens_tracker
//! ```
//!
//! The client-side surface (`neo_rpc::client`, `neo_rpc::error`,
//! `neo_rpc::error_code` and the root client type re-exports) had zero
//! consumers after the extraction and is gone; import that vocabulary from
//! `neo_rpc_client` directly.
//!
//! ## Features
//!
//! - `server`: re-export the server crate and its application-logs /
//!   token-tracker subsystems (what `neo-node` enables). `jsonrpsee-server`
//!   and the `full` aggregate build on it.
//! - Default: no features; the facade declares no dependencies.

/// RPC server implementation (requires `server` feature).
#[cfg(feature = "server")]
pub use neo_rpc_server as server;

/// RPC-owned Application Logs subsystem (parity with Neo.Plugins.ApplicationLogs).
#[cfg(feature = "server")]
pub use neo_rpc_server::application_logs;

/// RPC-owned NEP-11/NEP-17 token tracker.
#[cfg(feature = "server")]
pub use neo_rpc_server::tokens_tracker;
