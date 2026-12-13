//! Oracle RPC endpoints
//!
//! Implements the oracle-node-to-oracle-node `submitoracleresponse` endpoint,
//! mirroring C# `Neo.Plugins.OracleService.RpcServer.SubmitOracleResponse`.
//!
//! Security model (fail-closed):
//! - Submissions are only accepted through the node's running
//!   [`OracleService`], never by injecting a transaction into the mempool
//!   directly from RPC input.
//! - The service enforces the full authorization chain: the submitting public
//!   key must belong to the designated oracle node set, the request must exist
//!   and not be finished, and both the message and transaction signatures must
//!   verify before the response transaction is relayed.
//! - When the service is missing or not running, submission is rejected with
//!   an explicit error instead of being silently accepted.

use neo_cryptography::{ECCurve, ECPoint};
use neo_system::oracle_service::{OracleService, OracleServiceError};
use serde_json::{Value, json};

use super::rpc_error::RpcError;
use super::rpc_exception::RpcException;
use super::rpc_helpers::{expect_base64_param, internal_error, invalid_params};
use super::rpc_server::{RpcHandler, RpcServer};

/// Oracle RPC service implementation.
#[derive(Debug)]
pub struct RpcServerOracle;

impl RpcServerOracle {
    /// Registers all Oracle RPC handlers.
    ///
    /// Available methods:
    /// - `submitoracleresponse` - Submit an oracle response signature
    ///   (requires the oracle service and a designated oracle node)
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "submitoracleresponse" => Self::submit_oracle_response,
        ]
    }

    /// `submitoracleresponse` - Records an oracle response signature.
    ///
    /// This endpoint is used by peer oracle nodes to aggregate response
    /// signatures; the wire format matches the payload produced by
    /// `OracleService::send_response_signature`.
    ///
    /// Parameters:
    /// - `oracle_pub` (string, base64): the submitting oracle node's public key
    /// - `request_id` (number): the oracle request id
    /// - `tx_sign` (string, base64): the signature of the response transaction
    /// - `msg_sign` (string, base64): the signature of the submission message
    ///
    /// Returns:
    /// - Empty JSON object `{}` once the signature is recorded (matches C# `OracleService.SubmitOracleResponse`)
    ///
    /// Reference: C# Neo.Plugins.OracleService RpcServer.SubmitOracleResponse
    fn submit_oracle_response(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        const METHOD: &str = "submitoracleresponse";
        const PARAM_COUNT: usize = 4;

        // Authorization gate, fail-closed: submissions must flow through the
        // oracle service, which re-validates designation, request state and
        // signatures. A node without the oracle service never accepts one.
        let service = server
            .system()
            .get_service::<OracleService>()
            .map_err(internal_error)?
            .ok_or_else(|| {
                RpcException::from(
                    RpcError::oracle_disabled()
                        .with_data("Oracle service is not enabled on this node"),
                )
            })?;

        if params.len() < PARAM_COUNT {
            return Err(invalid_params(format!(
                "{METHOD} expects {PARAM_COUNT} parameters: oracle public key (base64), request id, transaction signature (base64), message signature (base64)"
            )));
        }

        let oracle_pub_bytes = expect_base64_param(params, 0, METHOD)?;
        let oracle_pub = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &oracle_pub_bytes)
            .map_err(|err| invalid_params(format!("Invalid oracle public key: {err}")))?;

        let request_id = params[1]
            .as_u64()
            .ok_or_else(|| invalid_params(format!("{METHOD} expects a numeric request id")))?;

        let tx_sign = expect_base64_param(params, 2, METHOD)?;
        let msg_sign = expect_base64_param(params, 3, METHOD)?;

        // Delegate to the real oracle service path. The service enforces the
        // authorization chain (designated oracle node, pending request,
        // signature verification) before aggregating and relaying anything.
        service
            .submit_oracle_response(oracle_pub, request_id, tx_sign, msg_sign)
            .map_err(|err| RpcException::from(rpc_error_for_service_error(err)))?;

        Ok(json!({}))
    }
}

/// Maps an oracle service rejection to an explicit RPC error.
///
/// Every variant surfaces as a visible error; there is no path on which a
/// rejected submission is treated as accepted.
fn rpc_error_for_service_error(err: OracleServiceError) -> RpcError {
    match err {
        OracleServiceError::Disabled => RpcError::oracle_disabled()
            .with_data("Oracle service is not running; submission rejected"),
        OracleServiceError::NotDesignated(_) => {
            RpcError::oracle_not_designated_node().with_data(err.to_string())
        }
        OracleServiceError::InvalidSignature(_) => {
            RpcError::invalid_signature().with_data(err.to_string())
        }
        OracleServiceError::RequestNotFound => {
            RpcError::oracle_request_not_found().with_data(err.to_string())
        }
        OracleServiceError::RequestFinished => {
            RpcError::oracle_request_finished().with_data(err.to_string())
        }
        other => RpcError::invalid_params().with_data(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc_server_settings::RpcServerConfig;
    use crate::test_support::{find_handler, test_system};
    use neo_cryptography::Base64;
    use neo_system::oracle_service::OracleServiceSettings;
    use std::sync::Arc;

    /// Builds an RPC server whose system has a registered-but-unstarted oracle
    /// service (an empty store has no designated oracles, so `start` refuses
    /// and the service stays disabled — the strongest fail-closed baseline).
    fn server_with_registered_oracle_service() -> RpcServer {
        let system = test_system();
        let settings = OracleServiceSettings {
            network: system.settings().network,
            ..Default::default()
        };
        let service = OracleService::new(settings, system.clone()).expect("oracle service");
        let service = Arc::new(service);
        service.set_self_ref();
        system
            .add_service::<OracleService, _>(Arc::clone(&service))
            .expect("register oracle service");
        RpcServer::new(system, RpcServerConfig::default())
    }

    /// Valid-shaped parameters for the 4-argument wire format. The public
    /// key is the compressed secp256r1 generator point, so it parses as a real
    /// on-curve point (unlike arbitrary test bytes, which `ECPoint::from_bytes`
    /// must reject).
    fn submission_params() -> [Value; 4] {
        let oracle_pub = [
            0x02u8, 0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5, 0x63,
            0xa4, 0x40, 0xf2, 0x77, 0x03, 0x7d, 0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4, 0xa1, 0x39,
            0x45, 0xd8, 0x98, 0xc2, 0x96,
        ];
        [
            Value::String(Base64::encode(oracle_pub)),
            Value::Number(serde_json::Number::from(1u64)),
            Value::String(Base64::encode([0x33u8; 64])),
            Value::String(Base64::encode([0x44u8; 64])),
        ]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_fails_closed_without_service() {
        // No oracle service registered: the method must reject, never accept.
        let system = test_system();
        let server = RpcServer::new(system, RpcServerConfig::default());
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let err = (handler.callback())(&server, &submission_params())
            .expect_err("must reject without oracle service");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::oracle_disabled().code());
        assert!(
            rpc_error.data().unwrap_or_default().contains("not enabled"),
            "rejection must state why the submission was refused, got: {:?}",
            rpc_error.data()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_reaches_service_gate_and_fails_closed() {
        // The full call chain executes (handler -> service registry ->
        // OracleService shell -> engine authorization gate) and the engine's
        // own disabled gate rejects: an unstarted service must never accept a
        // submission.
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let err = (handler.callback())(&server, &submission_params())
            .expect_err("unstarted oracle service must reject submissions");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::oracle_disabled().code());
        // The message is produced by the engine gate, proving the submission
        // reached the oracle service instead of a local shortcut.
        assert!(
            rpc_error.data().unwrap_or_default().contains("not running"),
            "engine disabled gate must be the rejection source, got: {:?}",
            rpc_error.data()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_missing_params() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let err = (handler.callback())(&server, &[]).expect_err("missing params");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_invalid_public_key() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let mut params = submission_params();
        // 32 arbitrary bytes are not a valid secp256r1/r1 point.
        params[0] = Value::String(Base64::encode([0x21u8; 32]));
        let err = (handler.callback())(&server, &params).expect_err("invalid public key");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
        assert!(
            rpc_error.data().unwrap_or_default().contains("public key"),
            "rejection must identify the invalid parameter, got: {:?}",
            rpc_error.data()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_invalid_base64() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let mut params = submission_params();
        params[3] = Value::String("invalid!!!base64".to_string());
        let err = (handler.callback())(&server, &params).expect_err("invalid base64");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_non_numeric_request_id() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let mut params = submission_params();
        params[1] = Value::String("not-a-number".to_string());
        let err = (handler.callback())(&server, &params).expect_err("invalid request id");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_accepts_uncompressed_r1_and_rejects_non_secp256r1_keys() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        // Uncompressed 65-byte valid Secp256r1 point passes ECPoint parsing (C# DecodePoint),
        // failing later at the oracle service running gate rather than invalid_params.
        let mut params = submission_params();
        let uncompressed = ECPoint::from_bytes(&[
            0x04, 0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5, 0x63,
            0xa4, 0x40, 0xf2, 0x77, 0x03, 0x7d, 0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4, 0xa1, 0x39,
            0x45, 0xd8, 0x98, 0xc2, 0x96, 0x4f, 0xe3, 0x42, 0xe2, 0xfe, 0x1a, 0x7f, 0x9b, 0x8e,
            0xe7, 0xeb, 0x4a, 0x7c, 0x0f, 0x9e, 0x16, 0x2b, 0xce, 0x33, 0x57, 0x6b, 0x31, 0x5e,
            0xce, 0xcb, 0xb6, 0x40, 0x68, 0x37, 0xbf, 0x51, 0xf5,
        ])
        .expect("uncompressed generator")
        .encode_point(false)
        .expect("encoded uncompressed");
        params[0] = Value::String(Base64::encode(uncompressed));
        let err = (handler.callback())(&server, &params)
            .expect_err("reaches service gate (unstarted oracle service)");
        assert_eq!(
            RpcError::from(err).code(),
            RpcError::oracle_disabled().code()
        );

        // Compressed Secp256k1 generator (x = 0x79be667e...) is off-curve on Secp256r1.
        let secp256k1_gen = [
            0x02u8, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce,
            0x87, 0x0b, 0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81,
            0x5b, 0x16, 0xf8, 0x17, 0x98,
        ];
        params[0] = Value::String(Base64::encode(secp256k1_gen));
        let err = (handler.callback())(&server, &params).expect_err("secp256k1 key");
        assert_eq!(
            RpcError::from(err).code(),
            RpcError::invalid_params().code()
        );
    }

    #[test]
    fn service_errors_map_to_nep23_rpc_error_codes() {
        assert_eq!(
            rpc_error_for_service_error(OracleServiceError::Disabled).code(),
            RpcError::oracle_disabled().code()
        );
        assert_eq!(
            rpc_error_for_service_error(OracleServiceError::NotDesignated("peer".into())).code(),
            RpcError::oracle_not_designated_node().code()
        );
        assert_eq!(
            rpc_error_for_service_error(OracleServiceError::InvalidSignature("bad".into())).code(),
            RpcError::invalid_signature().code()
        );
        assert_eq!(
            rpc_error_for_service_error(OracleServiceError::RequestNotFound).code(),
            RpcError::oracle_request_not_found().code()
        );
        assert_eq!(
            rpc_error_for_service_error(OracleServiceError::RequestFinished).code(),
            RpcError::oracle_request_finished().code()
        );
    }
}
