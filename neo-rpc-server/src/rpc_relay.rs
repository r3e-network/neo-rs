use crate::rpc_error::RpcError;
use crate::rpc_exception::RpcException;
use crate::rpc_helpers::{block_on_rpc, internal_error};
use crate::rpc_server::RpcServer;
use neo_execution::ledger::RelayReply;
use neo_p2p::p2p::{VerifyResult, ports::RelayOutcome};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::oneshot;

const RELAY_RESULT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn map_relay_result(result: RelayOutcome) -> Result<Value, RpcException> {
    match result.result {
        VerifyResult::Succeed => Ok(json!({ "hash": result.hash.to_string() })),
        // C# `RpcServer.Node.cs:87-109`: every non-Succeed branch attaches
        // `reason.ToString()` via `.WithData(...)`.
        VerifyResult::AlreadyExists => Err(RpcException::from(
            RpcError::already_exists().with_data("AlreadyExists"),
        )),
        VerifyResult::AlreadyInPool => Err(RpcException::from(
            RpcError::already_in_pool().with_data("AlreadyInPool"),
        )),
        VerifyResult::OutOfMemory => Err(RpcException::from(
            RpcError::mempool_cap_reached().with_data("OutOfMemory"),
        )),
        VerifyResult::InvalidScript => Err(RpcException::from(
            RpcError::invalid_script().with_data("InvalidScript"),
        )),
        VerifyResult::InvalidAttribute => Err(RpcException::from(
            RpcError::invalid_attribute().with_data("InvalidAttribute"),
        )),
        VerifyResult::InvalidSignature => Err(RpcException::from(
            RpcError::invalid_signature().with_data("InvalidSignature"),
        )),
        VerifyResult::OverSize => Err(RpcException::from(
            RpcError::invalid_size().with_data("OverSize"),
        )),
        VerifyResult::Expired => Err(RpcException::from(
            RpcError::expired_transaction().with_data("Expired"),
        )),
        // C# `RpcServer.Node.cs:102-103`: both `Expired` and `NotYetValid` map
        // to `RpcError.ExpiredTransaction` (-510), carrying `"NotYetValid"` in data.
        VerifyResult::NotYetValid => Err(RpcException::from(
            RpcError::expired_transaction().with_data("NotYetValid"),
        )),
        VerifyResult::InsufficientFunds => Err(RpcException::from(
            RpcError::insufficient_funds().with_data("InsufficientFunds"),
        )),
        VerifyResult::PolicyFail => Err(RpcException::from(
            RpcError::policy_failed().with_data("PolicyFail"),
        )),
        VerifyResult::UnableToVerify => Err(RpcException::from(
            RpcError::verification_failed().with_data("UnableToVerify"),
        )),
        VerifyResult::Invalid => Err(RpcException::from(
            RpcError::verification_failed().with_data("Invalid"),
        )),
        VerifyResult::HasConflicts => Err(RpcException::from(
            RpcError::verification_failed().with_data("HasConflicts"),
        )),
        VerifyResult::Unknown => Err(RpcException::from(
            RpcError::verification_failed().with_data("Unknown"),
        )),
        // The node could not process the inventory for a local reason. The
        // inventory was not judged, so this is an internal error rather than a
        // verification failure attributed to the caller's payload.
        VerifyResult::LocalFailure => Err(internal_error(
            "local failure while processing inventory; the inventory was not judged".to_string(),
        )),
    }
}

pub(super) fn with_relay_responder<F>(
    _server: &RpcServer,
    send: F,
) -> Result<RelayOutcome, RpcException>
where
    F: FnOnce(RelayReply) -> Result<(), RpcException>,
{
    with_relay_responder_timeout(RELAY_RESULT_TIMEOUT, send)
}

fn with_relay_responder_timeout<F>(timeout: Duration, send: F) -> Result<RelayOutcome, RpcException>
where
    F: FnOnce(RelayReply) -> Result<(), RpcException>,
{
    let (tx, rx) = oneshot::channel::<RelayOutcome>();
    send(RelayReply::Oneshot(tx))?;
    match block_on_rpc(
        async move { Ok::<_, RpcException>(tokio::time::timeout(timeout, rx).await) },
    ) {
        Ok(Ok(Ok(outcome))) => Ok(outcome),
        Ok(Ok(Err(_))) => Err(internal_error("relay result channel closed")),
        Ok(Err(_)) => Err(internal_error("relay result timed out")),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_p2p::p2p::InventoryType;
    use neo_primitives::UInt256;

    #[test]
    fn all_verify_result_errors_include_csharp_reason_data() {
        let cases = [
            (VerifyResult::AlreadyExists, -501, "AlreadyExists"),
            (VerifyResult::AlreadyInPool, -503, "AlreadyInPool"),
            (VerifyResult::OutOfMemory, -502, "OutOfMemory"),
            (VerifyResult::InvalidScript, -506, "InvalidScript"),
            (VerifyResult::InvalidAttribute, -507, "InvalidAttribute"),
            (VerifyResult::InvalidSignature, -508, "InvalidSignature"),
            (VerifyResult::OverSize, -509, "OverSize"),
            (VerifyResult::Expired, -510, "Expired"),
            (VerifyResult::NotYetValid, -510, "NotYetValid"),
            (VerifyResult::InsufficientFunds, -511, "InsufficientFunds"),
            (VerifyResult::PolicyFail, -505, "PolicyFail"),
            (VerifyResult::UnableToVerify, -500, "UnableToVerify"),
            (VerifyResult::Invalid, -500, "Invalid"),
            (VerifyResult::HasConflicts, -500, "HasConflicts"),
            (VerifyResult::Unknown, -500, "Unknown"),
        ];
        for (result, expected_code, expected_data) in cases {
            let outcome = RelayOutcome {
                inventory_type: InventoryType::Transaction,
                hash: UInt256::zero(),
                block_index: None,
                result,
            };
            let err = map_relay_result(outcome).expect_err("expected error");
            assert_eq!(err.code(), expected_code, "code mismatch for {result:?}");
            assert_eq!(
                err.data(),
                Some(expected_data),
                "data mismatch for {result:?}"
            );
        }
    }

    #[test]
    fn not_yet_valid_maps_to_expired_transaction_error_code_minus_510() {
        let outcome = RelayOutcome {
            inventory_type: InventoryType::Transaction,
            hash: UInt256::zero(),
            block_index: None,
            result: VerifyResult::NotYetValid,
        };
        let err = map_relay_result(outcome).expect_err("NotYetValid error");
        assert_eq!(err.code(), RpcError::expired_transaction().code());
        assert_eq!(err.code(), -510);
        assert_eq!(err.data(), Some("NotYetValid"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_relay_responder_timeout_returns_error() {
        let err = tokio::task::block_in_place(|| {
            with_relay_responder_timeout(Duration::from_millis(20), |reply| {
                assert!(matches!(reply, RelayReply::Oneshot(_)));
                Ok(())
            })
        })
        .expect_err("timed out");
        assert_eq!(err.code(), -32603);
        let data = err.data().expect("internal error reference");
        assert!(
            data.starts_with("Internal error. Reference: "),
            "got: {data}"
        );
    }
}
