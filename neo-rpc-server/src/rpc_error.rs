// Copyright (C) 2015-2025 The Neo Project.
//
// This module mirrors Neo.Plugins.RpcServer.RpcError from the C# codebase while
// following idiomatic Rust patterns. It provides strongly-typed error instances
// that can be serialised to JSON responses for the RPC subsystem.

use serde_json::{Map, Value};
use std::fmt;

/// Represents a JSON-RPC error returned by the RPC server (matches the C#
/// `RpcError` class semantics).
///
/// As in Neo v3.11.6, only null and empty data are omitted. All other
/// detail, including leading and trailing whitespace, is preserved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcError {
    code: i32,
    message: String,
    data: Option<String>,
}

impl std::error::Error for RpcError {}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code)?;
        if let Some(data) = self.data.as_deref() {
            write!(f, " - {data}")?;
        }
        Ok(())
    }
}

macro_rules! rpc_error_constructors {
    (
        $(
            $(#[$meta:meta])*
            $name:ident => ($code:expr_2021, $message:expr_2021 $(, data = $data:expr_2021)?);
        )+
    ) => {
        $(
            $(#[$meta])*
            #[must_use]
            pub fn $name() -> Self {
                Self::new($code, $message, rpc_error_constructors!(@data $($data)?))
            }
        )+
    };

    (@data) => {
        None
    };

    (@data $data:expr_2021) => {
        Some($data.to_string())
    };
}

impl RpcError {
    /// Creates a new `RpcError` instance.
    pub fn new(code: i32, message: impl Into<String>, data: Option<String>) -> Self {
        Self::from_parts(code, message, data)
    }

    /// Creates a new `RpcError` without an additional data payload.
    pub fn with_code(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Creates an error from owned parts without copying its optional data.
    pub fn from_parts(code: i32, message: impl Into<String>, data: Option<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: data.filter(|value| !value.is_empty()),
        }
    }

    /// Returns the JSON-RPC error code.
    #[must_use]
    pub const fn code(&self) -> i32 {
        self.code
    }

    /// Returns the human readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns any additional error data when available.
    #[must_use]
    pub fn data(&self) -> Option<&str> {
        self.data.as_deref()
    }

    /// Creates a copy of the error carrying an additional data payload.
    pub fn with_data(&self, data: impl Into<String>) -> Self {
        Self::from_parts(self.code, self.message.clone(), Some(data.into()))
    }

    /// Returns the formatted error message used for exceptions/logging.
    #[must_use]
    pub fn error_message(&self) -> String {
        match self.data.as_deref() {
            Some(data) => format!("{} - {data}", self.message),
            None => self.message.clone(),
        }
    }

    /// Serialises the error into a JSON object (matches C# `ToJson`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("code".to_string(), Value::from(self.code));
        obj.insert("message".to_string(), Value::String(self.error_message()));
        if let Some(data) = self.data.as_deref() {
            obj.insert("data".to_string(), Value::String(data.to_string()));
        }
        Value::Object(obj)
    }

    rpc_error_constructors! {
        /// Invalid JSON-RPC request (spec defined).
        invalid_request => (-32600, "Invalid request");
        /// Unknown RPC method.
        method_not_found => (-32601, "Method not found");
        /// Invalid method parameters.
        invalid_params => (-32602, "Invalid params");
        /// Internal JSON-RPC error.
        internal_server_error => (-32603, "Internal server RpcError");
        /// Server-side rate limiting triggered.
        ///
        /// Uses the JSON-RPC server error range (-32000..-32099).
        too_many_requests => (-32001, "Too many requests");
        /// Malformed JSON payload.
        bad_request => (-32700, "Bad request");
        /// Unknown block referenced in the request.
        unknown_block => (-101, "Unknown block");
        /// Unknown contract referenced in the request.
        unknown_contract => (-102, "Unknown contract");
        /// Unknown transaction referenced in the request.
        unknown_transaction => (-103, "Unknown transaction");
        /// Unknown storage item referenced in the request.
        unknown_storage_item => (-104, "Unknown storage item");
        /// Unknown script container referenced in the request.
        unknown_script_container => (-105, "Unknown script container");
        /// Unknown state root referenced in the request.
        unknown_state_root => (-106, "Unknown state root");
        /// Unknown iterator identifier.
        unknown_iterator => (-108, "Unknown iterator");
        /// Unknown iterator session identifier.
        unknown_session => (-107, "Unknown session");
        /// Unknown block height.
        unknown_height => (-109, "Unknown height");
        /// Insufficient funds inside a wallet context.
        insufficient_funds_wallet => (-300, "Insufficient funds in wallet");
        /// Wallet fee limit exceeded.
        wallet_fee_limit => (
            -301,
            "Wallet fee limit exceeded",
            data = "The necessary fee is more than the MaxFee, this transaction is failed. Please increase your MaxFee value."
        );
        /// No wallet opened.
        no_opened_wallet => (-302, "No opened wallet");
        /// Wallet not found.
        wallet_not_found => (-303, "Wallet not found");
        /// Wallet type not supported.
        wallet_not_supported => (-304, "Wallet not supported");
        /// Account not found in wallet.
        unknown_account => (-305, "Unknown account");
        /// Inventory verification failed.
        verification_failed => (-500, "Inventory verification failed");
        /// Inventory already exists.
        already_exists => (-501, "Inventory already exists");
        /// Mempool capacity reached.
        mempool_cap_reached => (-502, "Memory pool capacity reached");
        /// Inventory already present in pool.
        already_in_pool => (-503, "Already in pool");
        /// Insufficient network fee supplied.
        insufficient_network_fee => (-504, "Insufficient network fee");
        /// Policy check failed.
        policy_failed => (-505, "Policy check failed");
        /// Transaction script invalid.
        invalid_script => (-506, "Invalid transaction script");
        /// Invalid transaction attribute.
        invalid_attribute => (-507, "Invalid transaction attribute");
        /// Invalid signature detected.
        invalid_signature => (-508, "Invalid signature");
        /// Inventory payload size invalid.
        invalid_size => (-509, "Invalid inventory size");
        /// Transaction expired.
        expired_transaction => (-510, "Expired transaction");
        /// Insufficient funds to cover fees.
        insufficient_funds => (-511, "Insufficient funds for fee");
        /// Contract verification routine invalid.
        invalid_contract_verification => (-512, "Invalid contract verification function");
        /// Access denied for the requested operation.
        access_denied => (-600, "Access denied");
        /// Iterator session feature disabled.
        sessions_disabled => (-601, "State iterator sessions disabled");
        /// Oracle service disabled.
        oracle_disabled => (-602, "Oracle service disabled");
        /// Oracle request already finished.
        oracle_request_finished => (-603, "Oracle request already finished");
        /// Oracle request not found.
        oracle_request_not_found => (-604, "Oracle request not found");
        /// Node is not designated oracle node.
        oracle_not_designated_node => (-605, "Not a designated oracle node");
        /// Requested state is not supported (old state).
        unsupported_state => (-606, "Old state not supported");
        /// Invalid state proof supplied.
        invalid_proof => (-607, "Invalid state proof");
        /// Contract execution failed.
        execution_failed => (-608, "Contract execution failed");
        /// Maximum concurrent iterator sessions reached.
        session_capacity_exceeded => (-609, "Session capacity exceeded");
    }
}

impl From<RpcError> for Value {
    fn from(error: RpcError) -> Self {
        error.to_json()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn rpc_error_access_denied_json() {
        let json = RpcError::access_denied().to_json().to_string();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        assert_eq!(
            parsed.get("code").and_then(serde_json::Value::as_f64),
            Some(-600.0)
        );
        assert_eq!(
            parsed.get("message").and_then(|v| v.as_str()),
            Some("Access denied")
        );
    }

    #[test]
    fn rpc_error_data_only_on_wallet_fee_limit() {
        let errors = vec![
            RpcError::invalid_request(),
            RpcError::method_not_found(),
            RpcError::invalid_params(),
            RpcError::internal_server_error(),
            RpcError::too_many_requests(),
            RpcError::bad_request(),
            RpcError::unknown_block(),
            RpcError::unknown_contract(),
            RpcError::unknown_transaction(),
            RpcError::unknown_storage_item(),
            RpcError::unknown_script_container(),
            RpcError::unknown_state_root(),
            RpcError::unknown_iterator(),
            RpcError::unknown_session(),
            RpcError::unknown_height(),
            RpcError::insufficient_funds_wallet(),
            RpcError::wallet_fee_limit(),
            RpcError::no_opened_wallet(),
            RpcError::wallet_not_found(),
            RpcError::wallet_not_supported(),
            RpcError::unknown_account(),
            RpcError::verification_failed(),
            RpcError::already_exists(),
            RpcError::mempool_cap_reached(),
            RpcError::already_in_pool(),
            RpcError::insufficient_network_fee(),
            RpcError::policy_failed(),
            RpcError::invalid_script(),
            RpcError::invalid_attribute(),
            RpcError::invalid_signature(),
            RpcError::invalid_size(),
            RpcError::expired_transaction(),
            RpcError::insufficient_funds(),
            RpcError::invalid_contract_verification(),
            RpcError::access_denied(),
            RpcError::sessions_disabled(),
            RpcError::oracle_disabled(),
            RpcError::oracle_request_finished(),
            RpcError::oracle_request_not_found(),
            RpcError::oracle_not_designated_node(),
            RpcError::unsupported_state(),
            RpcError::invalid_proof(),
            RpcError::execution_failed(),
            RpcError::session_capacity_exceeded(),
        ];

        for error in &errors {
            if error.code() == RpcError::wallet_fee_limit().code() {
                assert!(error.data().is_some());
            } else {
                assert!(error.data().is_none());
            }
        }
    }

    #[test]
    fn rpc_error_wallet_fee_limit_json_includes_data() {
        let error = RpcError::wallet_fee_limit();
        let json = error.to_json().to_string();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        let data = parsed.get("data").and_then(|v| v.as_str()).expect("data");
        assert_eq!(data, error.data().expect("data"));
        let message = parsed
            .get("message")
            .and_then(|v| v.as_str())
            .expect("message");
        assert!(message.contains(error.message()));
        assert!(message.contains(data));
    }

    #[test]
    fn rpc_error_strings_are_unique() {
        let errors = vec![
            RpcError::invalid_request(),
            RpcError::method_not_found(),
            RpcError::invalid_params(),
            RpcError::internal_server_error(),
            RpcError::too_many_requests(),
            RpcError::bad_request(),
            RpcError::unknown_block(),
            RpcError::unknown_contract(),
            RpcError::unknown_transaction(),
            RpcError::unknown_storage_item(),
            RpcError::unknown_script_container(),
            RpcError::unknown_state_root(),
            RpcError::unknown_iterator(),
            RpcError::unknown_session(),
            RpcError::unknown_height(),
            RpcError::insufficient_funds_wallet(),
            RpcError::wallet_fee_limit(),
            RpcError::no_opened_wallet(),
            RpcError::wallet_not_found(),
            RpcError::wallet_not_supported(),
            RpcError::unknown_account(),
            RpcError::verification_failed(),
            RpcError::already_exists(),
            RpcError::mempool_cap_reached(),
            RpcError::already_in_pool(),
            RpcError::insufficient_network_fee(),
            RpcError::policy_failed(),
            RpcError::invalid_script(),
            RpcError::invalid_attribute(),
            RpcError::invalid_signature(),
            RpcError::invalid_size(),
            RpcError::expired_transaction(),
            RpcError::insufficient_funds(),
            RpcError::invalid_contract_verification(),
            RpcError::access_denied(),
            RpcError::sessions_disabled(),
            RpcError::oracle_disabled(),
            RpcError::oracle_request_finished(),
            RpcError::oracle_request_not_found(),
            RpcError::oracle_not_designated_node(),
            RpcError::unsupported_state(),
            RpcError::invalid_proof(),
            RpcError::execution_failed(),
            RpcError::session_capacity_exceeded(),
        ];

        let mut seen = HashSet::new();
        for error in errors {
            let key = error.to_string();
            assert!(seen.insert(key));
        }
    }

    #[test]
    fn rpc_error_omits_only_absent_and_empty_data() {
        for data in [None, Some(String::new())] {
            let error = RpcError::new(-32700, "Parse error", data);
            assert_eq!(error.data(), None);
            assert_eq!(error.error_message(), "Parse error");
            assert!(error.to_json().get("data").is_none());
        }
        for detail in ["  \n  ", "  detail  ", "Invalid Address: ", "\u{3000}λ\t中"] {
            let data = detail.to_owned();
            let original = data.as_ptr();
            let error = RpcError::invalid_params().with_data(data);
            assert_eq!(error.data(), Some(detail));
            assert_eq!(error.data().unwrap().as_ptr(), original);
            assert_eq!(
                error.to_string(),
                format!("Invalid params (-32602) - {detail}")
            );
            let json = error.to_json();
            assert_eq!(json["data"], detail);
            assert_eq!(json["message"], format!("Invalid params - {detail}"));
        }
    }
}
