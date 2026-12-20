//! Oracle event emission.
//!
//! Migrated from `neo-core/src/smart_contract/native/oracle_contract/events.rs`.
//! Import adaptation: `crate::UInt160` → `neo_primitives::UInt160`;
//! `crate::error::*` → `crate::error::*`; `crate::neo_vm::StackItem`
//! → `neo_vm::StackItem`; `crate::smart_contract::application_engine::*` →
//! `crate::application_engine::*`.

use super::{OracleContract, PendingRequest};
use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError as Error, CoreResult as Result};
use neo_primitives::UInt160;
use neo_vm::StackItem;

impl OracleContract {
    pub(super) fn emit_oracle_request(
        &self,
        engine: &mut ApplicationEngine,
        id: u64,
        contract: UInt160,
        request: &PendingRequest,
    ) -> Result<()> {
        let id_i64 = i64::try_from(id)
            .map_err(|_| Error::native_contract("Oracle request id exceeds i64::MAX"))?;
        let state = vec![
            StackItem::from_int(id_i64),
            StackItem::from_byte_string(contract.as_byte_slice().as_slice()),
            StackItem::from_byte_string(request.url.as_bytes()),
            match &request.filter {
                Some(filter) => StackItem::from_byte_string(filter.as_bytes()),
                None => StackItem::null(),
            },
        ];
        engine
            .send_notification(self.hash, "OracleRequest".to_string(), state)
            .map_err(Error::native_contract)
    }

    pub(super) fn emit_oracle_response(
        &self,
        engine: &mut ApplicationEngine,
        request_id: u64,
        request: &PendingRequest,
    ) -> Result<()> {
        let id_i64 = i64::try_from(request_id)
            .map_err(|_| Error::native_contract("Oracle request id exceeds i64::MAX"))?;
        let state = vec![
            StackItem::from_int(id_i64),
            StackItem::from_byte_string(request.original_tx_id.as_byte_slice().as_slice()),
        ];
        engine
            .send_notification(self.hash, "OracleResponse".to_string(), state)
            .map_err(Error::native_contract)
    }
}
