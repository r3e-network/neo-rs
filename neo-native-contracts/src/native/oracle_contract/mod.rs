//! Oracle native contract implementation.
//!
//! The Oracle contract manages external data requests and responses,
//! enabling smart contracts to access off-chain data sources.
//!
//! Migrated from `neo-core/src/smart_contract/native/oracle_contract/mod.rs`.
//! Import adaptation: `crate::error::*` → `neo_smart_contract::error::*`;
//! `crate::smart_contract::application_engine::*` →
//! `neo_smart_contract::application_engine::*`; `crate::smart_contract::native::*`
//! → `crate::native::*`; `crate::{UInt160, UInt256}` →
//! `neo_primitives::{UInt160, UInt256}`.

use crate::native::NativeMethod;
use neo_primitives::{UInt160, UInt256};
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::{CoreError as Error, CoreResult as Result};

mod config;
mod events;
mod metadata;
mod native_impl;
mod post_persist;
mod pricing;
mod queries;
mod request;
mod response;
mod storage;
mod verification;

pub use config::{OracleConfig, OracleConfigBuilder};

const DEFAULT_PRICE: i64 = 50_000_000;
const PREFIX_PRICE: u8 = 0x05;
const PREFIX_REQUEST: u8 = 0x07;
const PREFIX_ID_LIST: u8 = 0x06;
const PREFIX_REQUEST_ID: u8 = 0x09;
const MAX_PENDING_PER_URL: usize = 256;

/// Maximum request URL length, in bytes (C# `OracleContract.MaxUrlLength`).
pub(super) const MAX_URL_LENGTH: usize = 256;
/// Maximum filter length, in bytes (C# `OracleContract.MaxFilterLength`).
pub(super) const MAX_FILTER_LENGTH: usize = 128;
/// Maximum callback method length, in bytes (C# `OracleContract.MaxCallbackLength`).
pub(super) const MAX_CALLBACK_LENGTH: usize = 32;
/// Maximum serialized user-data length, in bytes (C# `OracleContract.MaxUserDataLength`).
///
/// C# enforces this against the *serialized* `StackItem`
/// (`BinarySerializer.Serialize(userData, MaxUserDataLength, ...)`), so a
/// `ByteString` payload's usable maximum is 512 minus the type byte and the
/// variable-length size prefix. Enforcing it against the raw payload keeps us
/// within one varint-prefix of the reference behaviour instead of the previous
/// 128x-too-permissive `BLOCK_MAX_TX_WIRE_LIMIT` (65_535), which let this node
/// accept Oracle requests every C# node rejects.
pub(super) const MAX_USER_DATA_LENGTH: usize = 512;

#[derive(Debug, Clone)]
struct PendingRequest {
    id: u64,
    original_tx_id: UInt256,
    gas_for_response: i64,
    url: String,
    filter: Option<String>,
    callback_contract: UInt160,
    callback_method: String,
    user_data: Vec<u8>,
}

/// The Oracle native contract.
#[derive(Debug)]
pub struct OracleContract {
    id: i32,
    hash: UInt160,
    methods: &'static [NativeMethod],
    /// Oracle configuration.
    config: OracleConfig,
}

impl OracleContract {
    const ID: i32 = -9;

    /// Creates a new Oracle contract.
    pub fn new() -> Self {
        // Oracle contract hash: 0xfe924b7cfe89ddd271abaf7210a80a7e11178758
        let hash =
            crate::native::static_contract_hash!("0xfe924b7cfe89ddd271abaf7210a80a7e11178758");

        Self {
            id: Self::ID,
            hash,
            methods: crate::native::static_native_methods!(OracleContract::native_methods()),
            config: OracleConfig::default(),
        }
    }

    fn invoke_get_price(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if !args.is_empty() {
            return Err(Error::invalid_operation(
                "getPrice does not accept arguments".to_string(),
            ));
        }
        let snapshot = engine.snapshot_cache();
        // C# `getPrice` returns the stored BigInteger; keep the variable-width
        // signed-LE encoding instead of narrowing to a fixed 8-byte i64.
        Ok(self.get_price_value(snapshot.as_ref()).to_signed_bytes_le())
    }

    fn invoke_finish(&self, engine: &mut ApplicationEngine, _args: &[Vec<u8>]) -> Result<Vec<u8>> {
        self.finish(engine)
    }

    fn invoke_verify(&self, engine: &mut ApplicationEngine, _args: &[Vec<u8>]) -> Result<Vec<u8>> {
        self.verify(engine)
    }
}

#[cfg(test)]
mod tests;
