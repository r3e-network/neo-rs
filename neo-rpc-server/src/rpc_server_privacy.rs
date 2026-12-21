//! Encrypted transaction submission endpoint (privacy mode, strictly opt-in).
//!
//! The `sendrawtransactionencrypted` method exists only when the node
//! explicitly enables privacy mode and installs an
//! [`EncryptedTransactionSubmitter`] into the RPC server. Without an installed
//! submitter the method is never registered, so the RPC method surface is
//! byte-identical to the pre-privacy behavior.
//!
//! Wire format (mirrors the repo convention of base64 payloads plus hex
//! hashes):
//! - parameter 1: transaction hash (hex, same parsing as other hash params)
//! - parameter 2: `MempoolCiphertext` envelope (base64)
//!
//! The transaction hash is required before decryption because the AEAD layers
//! bind the ciphertext to the hash as associated data, so the caller must
//! commit to the hash up front.
//!
//! On success the response is the relay result plus the serialized enclave
//! attestation report (base64), including the enclave measurements, so the
//! client can verify which enclave code decrypted its transaction.

use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    expect_base64_param_with_decode_message, expect_hash_param, internal_error, invalid_params,
};
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_cryptography::Base64;
use neo_primitives::UInt256;
use neo_protocol::payloads::transaction::Transaction;
use serde_json::{Value, json};
use std::sync::Arc;

/// Opaque encrypted mempool transaction envelope (privacy mode).
///
/// The RPC layer only carries the envelope: the bytes are exactly what the
/// client submitted (base64-decoded) and are never inspected here. The
/// installed [`EncryptedTransactionSubmitter`] decodes and opens them with its
/// TEE crypto layer, binding the ciphertext to the claimed transaction hash
/// as associated data, and fails closed on any problem.
#[derive(Debug, Clone)]
pub struct MempoolCiphertext {
    data: Vec<u8>,
}

impl MempoolCiphertext {
    fn decode(bytes: &[u8]) -> Result<Self, String> {
        Ok(Self {
            data: bytes.to_vec(),
        })
    }

    /// Wraps raw wire bytes (the base64-decoded envelope produced by the
    /// client) into a ciphertext handle.
    ///
    /// The node-side [`EncryptedTransactionSubmitter`] implementation uses
    /// this together with [`MempoolCiphertext::as_bytes`] to hand the envelope
    /// to its own TEE crypto layer for AEAD decryption.
    #[must_use]
    pub fn from_wire_bytes(bytes: Vec<u8>) -> Self {
        Self { data: bytes }
    }

    /// Returns the raw wire bytes of the envelope.
    ///
    /// The bytes are the encoded TEE ciphertext envelope exactly as submitted
    /// by the client; no transformation is applied.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
}

/// Host-side decrypting submitter installed by neo-node when privacy mode is
/// explicitly enabled in configuration.
///
/// The implementation is provided by the node (see `neo-node::tee_integration`)
/// and owns the configured key encapsulation plus the enclave attestation
/// service. neo-rpc itself stays free of node-specific wiring.
pub trait EncryptedTransactionSubmitter: Send + Sync {
    /// Decrypts `ciphertext` under the configured key encapsulation, binding it
    /// to the claimed transaction hash, and returns the decoded transaction.
    ///
    /// Fails closed (Err) on any envelope, KEM, AEAD, or transaction decode
    /// problem; never returns partially decrypted data.
    fn open_encrypted(
        &self,
        tx_hash: &UInt256,
        ciphertext: &MempoolCiphertext,
    ) -> Result<Arc<Transaction>, String>;

    /// Serialized enclave attestation report (including measurements) returned
    /// to submitting clients.
    fn attestation_report(&self) -> Result<Vec<u8>, String>;

    /// Admits an encrypted envelope into the private TEE mempool without
    /// inserting plaintext into the public mempool or broadcasting it over P2P.
    ///
    /// Returns the transaction hash on admission. Default implementation falls
    /// back to validating via [`Self::open_encrypted`].
    fn submit_ciphertext(
        &self,
        tx_hash: &UInt256,
        ciphertext: &MempoolCiphertext,
    ) -> Result<(), String> {
        let _ = self.open_encrypted(tx_hash, ciphertext)?;
        Ok(())
    }

    /// Returns client-facing privacy-mode metadata (KEM mode, epoch id,
    /// attestation report) so callers can construct valid encrypted envelopes.
    fn privacy_info(&self) -> Result<Value, String> {
        let report = self.attestation_report()?;
        Ok(json!({
            "enabled": true,
            "attestationreport": Base64::encode(report),
        }))
    }
}

/// Privacy-mode RPC method registration.
#[derive(Debug)]
pub struct RpcServerPrivacy;

impl RpcServerPrivacy {
    /// Handlers for the opt-in encrypted submission and privacy-info endpoints.
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "sendrawtransactionencrypted" => Self::send_raw_transaction_encrypted,
            "getprivacyinfo" => Self::get_privacy_info,
            "getteeattestation" => Self::get_tee_attestation,
        ]
    }

    fn get_privacy_info(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let submitter = server
            .privacy_submitter()
            .ok_or_else(|| invalid_params("getprivacyinfo requires privacy mode to be enabled"))?;
        submitter
            .privacy_info()
            .map_err(|err| internal_error(format!("Privacy info unavailable: {err}")))
    }

    fn get_tee_attestation(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let submitter = server.privacy_submitter().ok_or_else(|| {
            invalid_params("getteeattestation requires privacy mode to be enabled")
        })?;
        let report = submitter
            .attestation_report()
            .map_err(|err| internal_error(format!("Attestation report unavailable: {err}")))?;
        Ok(json!({
            "attestationreport": Base64::encode(report),
        }))
    }

    fn send_raw_transaction_encrypted(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        const METHOD: &str = "sendrawtransactionencrypted";

        let submitter = server.privacy_submitter().ok_or_else(|| {
            invalid_params("sendrawtransactionencrypted requires privacy mode to be enabled")
        })?;

        let tx_hash = expect_hash_param(params, 0, METHOD)?;
        let raw = expect_base64_param_with_decode_message(
            params,
            1,
            METHOD,
            "Invalid encrypted transaction payload",
        )?;
        let ciphertext = MempoolCiphertext::decode(&raw).map_err(|err| {
            invalid_params(format!("Invalid encrypted transaction payload: {err}"))
        })?;

        // Admit strictly into the encrypted TEE mempool — NEVER relay decrypted
        // plaintext through the public tx_router_actor / P2P gossip layer.
        submitter
            .submit_ciphertext(&tx_hash, &ciphertext)
            .map_err(|err| invalid_params(format!("Encrypted transaction rejected: {err}")))?;

        let report = submitter
            .attestation_report()
            .map_err(|err| internal_error(format!("Attestation report unavailable: {err}")))?;

        Ok(json!({
            "hash": tx_hash.to_string(),
            "privacy": true,
            "relayed": false,
            "attestationreport": Base64::encode(report),
        }))
    }
}
