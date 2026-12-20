//! Oracle RPC endpoints (`submitoracleresponse`).
//!
//! Mirrors C# `Neo.Plugins.OracleService.RpcServer.SubmitOracleResponse` over
//! a narrow host-installed [`OracleResponseSubmitter`] port so `neo-rpc-server`
//! and `neo-system` stay completely free of `neo-oracle`.

use neo_cryptography::{ECCurve, ECPoint};
use serde_json::{Value, json};

use super::rpc_error::RpcError;
use super::rpc_helpers::{expect_base64_param, invalid_params};
use super::rpc_server::{RpcHandler, RpcServer};

/// Canonical rejection categories returned by [`OracleResponseSubmitter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleSubmissionError {
    /// The oracle service is installed on the node but not currently running.
    Disabled,
    /// Submitting public key is not in the designated oracle node set.
    NotDesignated(String),
    /// Transaction or submission message signature failed verification.
    InvalidSignature(String),
    /// Referenced oracle request ID does not exist.
    RequestNotFound,
    /// Referenced oracle request has already been fulfilled.
    RequestFinished,
    /// Any other domain/validation failure.
    Other(String),
}

/// Host-installed oracle response submission port.
///
/// Installed by the node assembly (`neo-node`) when `OracleService` is active.
/// When absent on [`RpcServer`], `submitoracleresponse` fails closed with
/// `RpcError::oracle_disabled`.
pub trait OracleResponseSubmitter: Send + Sync {
    /// Validates and records a peer oracle node's response signature.
    fn submit_oracle_response(
        &self,
        oracle_pub: ECPoint,
        request_id: u64,
        tx_sign: Vec<u8>,
        msg_sign: Vec<u8>,
    ) -> Result<(), OracleSubmissionError>;
}

/// Oracle RPC service implementation.
#[derive(Debug)]
pub struct RpcServerOracle;

impl RpcServerOracle {
    /// Registers all Oracle RPC handlers (`submitoracleresponse`).
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "submitoracleresponse" => Self::submit_oracle_response,
        ]
    }

    fn submit_oracle_response(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        const METHOD: &str = "submitoracleresponse";
        const PARAM_COUNT: usize = 4;

        let submitter = server.oracle_submitter().ok_or_else(|| {
            RpcError::oracle_disabled()
                .with_data("Oracle service is not enabled on this node")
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

        submitter
            .submit_oracle_response(oracle_pub, request_id, tx_sign, msg_sign)
            .map_err(rpc_error_for_submission_error)?;

        Ok(json!({}))
    }
}

fn rpc_error_for_submission_error(err: OracleSubmissionError) -> RpcError {
    match err {
        OracleSubmissionError::Disabled => RpcError::oracle_disabled()
            .with_data("Oracle service is not running; submission rejected"),
        OracleSubmissionError::NotDesignated(msg) => {
            RpcError::oracle_not_designated_node().with_data(msg)
        }
        OracleSubmissionError::InvalidSignature(msg) => {
            RpcError::invalid_signature().with_data(msg)
        }
        OracleSubmissionError::RequestNotFound => {
            RpcError::oracle_request_not_found().with_data("Oracle request not found")
        }
        OracleSubmissionError::RequestFinished => {
            RpcError::oracle_request_finished().with_data("Oracle request already finished")
        }
        OracleSubmissionError::Other(msg) => RpcError::invalid_params().with_data(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc_server_settings::RpcServerConfig;
    use crate::test_support::{find_handler, test_system};
    use neo_cryptography::Base64;
    use std::sync::Arc;

    struct DisabledStubOracleSubmitter;

    impl OracleResponseSubmitter for DisabledStubOracleSubmitter {
        fn submit_oracle_response(
            &self,
            _oracle_pub: ECPoint,
            _request_id: u64,
            _tx_sign: Vec<u8>,
            _msg_sign: Vec<u8>,
        ) -> Result<(), OracleSubmissionError> {
            Err(OracleSubmissionError::Disabled)
        }
    }

    fn server_with_registered_oracle_service() -> RpcServer {
        let system = test_system();
        let mut server = RpcServer::new(system, RpcServerConfig::default());
        server.set_oracle_submitter(Some(Arc::new(DisabledStubOracleSubmitter)));
        server
    }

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
        let system = test_system();
        let server = RpcServer::new(system, RpcServerConfig::default());
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let err = (handler.callback())(&server, &submission_params())
            .expect_err("must reject without oracle service");
        assert_eq!(err.code(), RpcError::oracle_disabled().code());
        assert!(
            err.data().unwrap_or_default().contains("not enabled"),
            "rejection must state why the submission was refused, got: {:?}",
            err.data()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_reaches_service_gate_and_fails_closed() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let err = (handler.callback())(&server, &submission_params())
            .expect_err("unstarted oracle service must reject submissions");
        assert_eq!(err.code(), RpcError::oracle_disabled().code());
        assert!(
            err.data().unwrap_or_default().contains("not running"),
            "engine disabled gate must be the rejection source, got: {:?}",
            err.data()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_missing_params() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let err = (handler.callback())(&server, &[]).expect_err("missing params");
        assert_eq!(err.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_invalid_public_key() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let mut params = submission_params();
        params[0] = Value::String(Base64::encode([0x21u8; 32]));
        let err = (handler.callback())(&server, &params).expect_err("invalid public key");
        assert_eq!(err.code(), RpcError::invalid_params().code());
        assert!(err.data().unwrap_or_default().contains("public key"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_invalid_base64() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let mut params = submission_params();
        params[3] = Value::String("invalid!!!base64".to_string());
        let err = (handler.callback())(&server, &params).expect_err("invalid base64");
        assert_eq!(err.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_rejects_non_numeric_request_id() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

        let mut params = submission_params();
        params[1] = Value::String("not-a-number".to_string());
        let err = (handler.callback())(&server, &params).expect_err("invalid request id");
        assert_eq!(err.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_oracle_response_accepts_uncompressed_r1_and_rejects_non_secp256r1_keys() {
        let server = server_with_registered_oracle_service();
        let handlers = RpcServerOracle::register_handlers();
        let handler = find_handler(&handlers, "submitoracleresponse");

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
        assert_eq!(err.code(), RpcError::oracle_disabled().code());

        let secp256k1_gen = [
            0x02u8, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce,
            0x87, 0x0b, 0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81,
            0x5b, 0x16, 0xf8, 0x17, 0x98,
        ];
        params[0] = Value::String(Base64::encode(secp256k1_gen));
        let err = (handler.callback())(&server, &params).expect_err("secp256k1 key");
        assert_eq!(err.code(), RpcError::invalid_params().code());
    }

    #[test]
    fn service_errors_map_to_nep23_rpc_error_codes() {
        assert_eq!(
            rpc_error_for_submission_error(OracleSubmissionError::Disabled).code(),
            RpcError::oracle_disabled().code()
        );
        assert_eq!(
            rpc_error_for_submission_error(OracleSubmissionError::NotDesignated("peer".into()))
                .code(),
            RpcError::oracle_not_designated_node().code()
        );
        assert_eq!(
            rpc_error_for_submission_error(OracleSubmissionError::InvalidSignature("bad".into()))
                .code(),
            RpcError::invalid_signature().code()
        );
        assert_eq!(
            rpc_error_for_submission_error(OracleSubmissionError::RequestNotFound).code(),
            RpcError::oracle_request_not_found().code()
        );
        assert_eq!(
            rpc_error_for_submission_error(OracleSubmissionError::RequestFinished).code(),
            RpcError::oracle_request_finished().code()
        );
    }
}
