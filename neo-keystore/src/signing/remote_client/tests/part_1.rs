#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::signing::config::{RemoteSignerSection, SignerKeySection};
use crate::signing::{
    AuthenticatedContext, DefaultSignerService, DurableSigningStore, IdempotencyInfo, PolicyLimits,
    ProtocolContext, SIGNING_SCHEMA_VERSION, SecurityLevel, SignPayload, SignPurpose, SignRequest,
    SignerService, SigningKeyBinding, SigningKeyResolver, SigningPolicy, SigningRequestStatus,
    SigningStore,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response as HttpResponse};
use hyper_util::rt::TokioIo;
use neo_cryptography::Hex;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::oneshot;

#[test]
fn sign_response_classification_requires_strict_permanent_rejection_protocol() {
    let rejection = RemoteSignRejection {
        schema_version: REMOTE_SIGNER_PROTOCOL_VERSION,
        request_id: "request-1".to_string(),
        key_ref: KeyRef::new("remote", "validator-1", 2),
        request_digest: [4; 32],
        policy_version: "policy-v1".to_string(),
        service_identity: "signer.prod".to_string(),
        code: "policy_permanent_denial".to_string(),
        message: "permanent denial".to_string(),
        permanent: true,
        attestation_session_id: None,
        session_signature: None,
    };
    let rejection_body = serde_json::to_vec(&rejection).expect("serialize rejection");
    for (status, body) in [
        (StatusCode::INTERNAL_SERVER_ERROR, rejection_body.as_slice()),
        (StatusCode::TOO_MANY_REQUESTS, rejection_body.as_slice()),
        (StatusCode::BAD_GATEWAY, b"gateway failure".as_slice()),
        (StatusCode::BAD_REQUEST, b"{invalid-json".as_slice()),
        (StatusCode::OK, b"{invalid-json".as_slice()),
    ] {
        let error = MtlsRemoteSignerTransport::decode_sign_response(status, body)
            .expect_err("ambiguous response must remain unknown");
        assert_eq!(error.code, SignErrorCode::ResultUnknown);
        assert!(error.retryable);
    }
    let decoded =
        MtlsRemoteSignerTransport::decode_sign_response(StatusCode::BAD_REQUEST, &rejection_body)
            .expect("structured 4xx rejection remains a validation candidate");
    assert_eq!(decoded, RemoteSignDispatchResult::Rejected(rejection));
}

#[tokio::test]
async fn ambiguous_remote_dispatch_stays_pending_and_recovers_without_resigning() {
    for outcome in [
        DispatchOutcome::Http500,
        DispatchOutcome::Http429,
        DispatchOutcome::InvalidJson,
        DispatchOutcome::Disconnect,
    ] {
        let transport = Arc::new(StatefulRemoteTransport::new(outcome));
        let key_ref = KeyRef::new("remote", "validator-1", 2);
        let provider: Arc<dyn SignerProvider> = Arc::new(
            RemoteSignerProvider::new(
                &plain_provider_config(&transport.key_public),
                "policy-v1",
                transport.clone(),
                None,
            )
            .expect("plain remote provider"),
        );
        let directory = tempfile::tempdir().expect("temporary signing store");
        let store = Arc::new(
            DurableSigningStore::open(directory.path().join("signing.journal"))
                .expect("durable signing store"),
        );
        let store_trait: Arc<dyn SigningStore> = store.clone();
        let service = DefaultSignerService::new(
            provider,
            store_trait,
            Arc::new(signing_policy(
                key_ref.clone(),
                transport.key_public.clone(),
            )),
        );
        let request = signing_request(&format!("ambiguous-{outcome:?}"), key_ref);
        let context = signing_context();
        let error = service
            .sign(request.clone(), context.clone())
            .await
            .expect_err("ambiguous dispatch must not become terminal");
        assert_eq!(error.code, SignErrorCode::ResultUnknown);
        assert!(error.retryable);
        assert_eq!(transport.sign_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            store
                .load(&request.request_id)
                .await
                .expect("load pending")
                .unwrap()
                .status,
            SigningRequestStatus::Pending
        ));

        let retry = service
            .sign(request.clone(), context.clone())
            .await
            .expect_err("pending operation must not be re-signed");
        assert_eq!(retry.code, SignErrorCode::RequestInProgress);
        assert_eq!(transport.sign_calls.load(Ordering::SeqCst), 1);

        drop(service);
        drop(store);
        let reopened_store = Arc::new(
            DurableSigningStore::open(directory.path().join("signing.journal"))
                .expect("reopen durable signing store"),
        );
        let reopened_store_trait: Arc<dyn SigningStore> = reopened_store.clone();
        let restarted_provider: Arc<dyn SignerProvider> = Arc::new(
            RemoteSignerProvider::new(
                &plain_provider_config(&transport.key_public),
                "policy-v1",
                transport.clone(),
                None,
            )
            .expect("restarted plain remote provider"),
        );
        let restarted = DefaultSignerService::new(
            restarted_provider,
            reopened_store_trait,
            Arc::new(signing_policy(
                request.key_ref.clone(),
                transport.key_public.clone(),
            )),
        );
        let recovered = restarted
            .recover_operation(&request.request_id, context.clone())
            .await
            .expect("restart performs query-only recovery");
        assert!(matches!(recovered, SigningRequestStatus::Succeeded(_)));
        assert_eq!(transport.sign_calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.query_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            reopened_store
                .load(&request.request_id)
                .await
                .expect("load success")
                .unwrap()
                .status,
            SigningRequestStatus::Succeeded(_)
        ));

        let persisted = restarted
            .recover_operation(&request.request_id, context)
            .await
            .expect("persisted recovered result");
        assert!(matches!(persisted, SigningRequestStatus::Succeeded(_)));
        assert_eq!(transport.sign_calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.query_calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn remote_unverified_signature_material_stays_pending_then_recovers_by_query() {
    for outcome in [
        DispatchOutcome::InvalidSignatureThenValid,
        DispatchOutcome::EmptySignatureThenValid,
        DispatchOutcome::AlgorithmMismatchThenValid,
    ] {
        let transport = Arc::new(StatefulRemoteTransport::new(outcome));
        let key_ref = KeyRef::new("remote", "validator-1", 2);
        let provider: Arc<dyn SignerProvider> = Arc::new(
            RemoteSignerProvider::new(
                &plain_provider_config(&transport.key_public),
                "policy-v1",
                transport.clone(),
                None,
            )
            .expect("plain remote provider"),
        );
        let directory = tempfile::tempdir().expect("temporary signing store");
        let store = Arc::new(
            DurableSigningStore::open(directory.path().join("signing.journal"))
                .expect("durable signing store"),
        );
        let store_trait: Arc<dyn SigningStore> = store.clone();
        let service = DefaultSignerService::new(
            provider,
            store_trait,
            Arc::new(signing_policy(
                key_ref.clone(),
                transport.key_public.clone(),
            )),
        );
        let request = signing_request(&format!("unverified-{outcome:?}"), key_ref);
        let context = signing_context();

        let error = service
            .sign(request.clone(), context.clone())
            .await
            .expect_err("unverified remote material must be outcome-unknown");
        assert_eq!(error.code, SignErrorCode::ResultUnknown);
        assert!(error.retryable);
        assert!(matches!(
            store
                .load(&request.request_id)
                .await
                .expect("load pending operation")
                .unwrap()
                .status,
            SigningRequestStatus::Pending
        ));

        let recovered = service
            .recover_operation(&request.request_id, context)
            .await
            .expect("query returns the valid signature for the original request");
        assert!(matches!(recovered, SigningRequestStatus::Succeeded(_)));
        assert_eq!(transport.sign_calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.query_calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn repeated_invalid_remote_query_stays_pending_without_resigning() {
    let transport = Arc::new(StatefulRemoteTransport::new(
        DispatchOutcome::InvalidSignatureAlways,
    ));
    let key_ref = KeyRef::new("remote", "validator-1", 2);
    let provider: Arc<dyn SignerProvider> = Arc::new(
        RemoteSignerProvider::new(
            &plain_provider_config(&transport.key_public),
            "policy-v1",
            transport.clone(),
            None,
        )
        .expect("plain remote provider"),
    );
    let directory = tempfile::tempdir().expect("temporary signing store");
    let store = Arc::new(
        DurableSigningStore::open(directory.path().join("signing.journal"))
            .expect("durable signing store"),
    );
    let store_trait: Arc<dyn SigningStore> = store.clone();
    let service = DefaultSignerService::new(
        provider,
        store_trait,
        Arc::new(signing_policy(
            key_ref.clone(),
            transport.key_public.clone(),
        )),
    );
    let request = signing_request("repeated-invalid-query", key_ref);
    let context = signing_context();

    let error = service
        .sign(request.clone(), context.clone())
        .await
        .expect_err("invalid remote signature must remain unknown");
    assert_eq!(error.code, SignErrorCode::ResultUnknown);
    for _ in 0..2 {
        let recovered = service
            .recover_operation(&request.request_id, context.clone())
            .await
            .expect("invalid query material is not terminal");
        assert!(matches!(recovered, SigningRequestStatus::Pending));
    }
    let retry = service
        .sign(request.clone(), context)
        .await
        .expect_err("pending request must never be signed again");
    assert_eq!(retry.code, SignErrorCode::RequestInProgress);
    assert!(matches!(
        store
            .load(&request.request_id)
            .await
            .expect("load pending operation")
            .unwrap()
            .status,
        SigningRequestStatus::Pending
    ));
    assert_eq!(transport.sign_calls.load(Ordering::SeqCst), 1);
    assert_eq!(transport.query_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn only_authenticated_request_bound_permanent_rejection_becomes_failed() {
    for (outcome, expected_code, expected_failed) in [
        (
            DispatchOutcome::AuthenticatedRejection,
            SignErrorCode::ProviderFailure,
            true,
        ),
        (
            DispatchOutcome::TamperedRejection,
            SignErrorCode::ResultUnknown,
            false,
        ),
        (
            DispatchOutcome::UnknownRejectionCode,
            SignErrorCode::ResultUnknown,
            false,
        ),
    ] {
        let transport = Arc::new(StatefulRemoteTransport::new(outcome));
        let key_ref = KeyRef::new("remote", "validator-1", 2);
        let provider: Arc<dyn SignerProvider> = Arc::new(
            RemoteSignerProvider::new(
                &plain_provider_config(&transport.key_public),
                "policy-v1",
                transport.clone(),
                None,
            )
            .expect("plain remote provider"),
        );
        let directory = tempfile::tempdir().expect("temporary signing store");
        let store = Arc::new(
            DurableSigningStore::open(directory.path().join("signing.journal"))
                .expect("durable signing store"),
        );
        let store_trait: Arc<dyn SigningStore> = store.clone();
        let service = DefaultSignerService::new(
            provider,
            store_trait,
            Arc::new(signing_policy(
                key_ref.clone(),
                transport.key_public.clone(),
            )),
        );
        let request = signing_request(&format!("rejection-{outcome:?}"), key_ref);
        let context = signing_context();
        let error = service
            .sign(request.clone(), context.clone())
            .await
            .expect_err("rejection must not sign");
        assert_eq!(error.code, expected_code);
        assert_eq!(error.retryable, !expected_failed);
        let persisted = store
            .load(&request.request_id)
            .await
            .expect("load rejection")
            .expect("persisted rejection operation");
        assert_eq!(
            matches!(persisted.status, SigningRequestStatus::Failed(_)),
            expected_failed
        );
        if expected_failed {
            assert!(matches!(
                service
                    .recover_operation(&request.request_id, context)
                    .await
                    .expect("persisted terminal rejection"),
                SigningRequestStatus::Failed(_)
            ));
        } else {
            assert!(matches!(persisted.status, SigningRequestStatus::Pending));
        }
        assert_eq!(transport.sign_calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.query_calls.load(Ordering::SeqCst), 0);
    }
}
