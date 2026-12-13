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

#[tokio::test]
async fn mock_http_ambiguous_dispatches_stay_pending_and_query_without_resigning() {
    for outcome in [
        HttpDispatchOutcome::SignedThen500,
        HttpDispatchOutcome::RateLimited,
        HttpDispatchOutcome::InvalidJson,
        HttpDispatchOutcome::Disconnect,
    ] {
        let (server, transport, shutdown, task) = spawn_mock_http_signer(outcome).await;
        let key_ref = KeyRef::new("remote", "validator-1", 2);
        let provider: Arc<dyn SignerProvider> = Arc::new(
            RemoteSignerProvider::new(
                &plain_provider_config(&server.key_public),
                "policy-v1",
                Arc::new(transport),
                None,
            )
            .expect("HTTP remote provider"),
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
            Arc::new(signing_policy(key_ref.clone(), server.key_public.clone())),
        );
        let request = signing_request(&format!("mock-http-{outcome:?}"), key_ref);
        let context = signing_context();
        let error = service
            .sign(request.clone(), context.clone())
            .await
            .expect_err("ambiguous HTTP dispatch must not become terminal");
        assert_eq!(error.code, SignErrorCode::ResultUnknown);
        assert!(error.retryable);
        assert_eq!(server.sign_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            store
                .load(&request.request_id)
                .await
                .expect("load pending")
                .unwrap()
                .status,
            SigningRequestStatus::Pending
        ));

        let recovered = service
            .recover_operation(&request.request_id, context)
            .await
            .expect("query-only recovery");
        assert!(matches!(recovered, SigningRequestStatus::Succeeded(_)));
        assert_eq!(server.sign_calls.load(Ordering::SeqCst), 1);
        assert_eq!(server.query_calls.load(Ordering::SeqCst), 1);
        let _ = shutdown.send(());
        task.await.expect("mock signer task");
    }
}

#[tokio::test]
async fn mock_http_authenticated_permanent_rejection_is_terminal() {
    let (server, transport, shutdown, task) =
        spawn_mock_http_signer(HttpDispatchOutcome::PermanentRejection).await;
    let key_ref = KeyRef::new("remote", "validator-1", 2);
    let provider: Arc<dyn SignerProvider> = Arc::new(
        RemoteSignerProvider::new(
            &plain_provider_config(&server.key_public),
            "policy-v1",
            Arc::new(transport),
            None,
        )
        .expect("HTTP remote provider"),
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
        Arc::new(signing_policy(key_ref.clone(), server.key_public.clone())),
    );
    let request = signing_request("mock-http-permanent-rejection", key_ref);
    let error = service
        .sign(request.clone(), signing_context())
        .await
        .expect_err("authenticated permanent rejection must fail");
    assert_eq!(error.code, SignErrorCode::ProviderFailure);
    assert!(!error.retryable);
    assert!(matches!(
        store
            .load(&request.request_id)
            .await
            .expect("load failed operation")
            .unwrap()
            .status,
        SigningRequestStatus::Failed(_)
    ));
    assert_eq!(server.sign_calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.query_calls.load(Ordering::SeqCst), 0);
    let _ = shutdown.send(());
    task.await.expect("mock signer task");
}

#[test]
fn transport_config_rejects_missing_mtls_and_plaintext() {
    let key_public = Secp256r1Crypto::derive_public_key(&[0x31; 32]).expect("key public");
    let mut missing_mtls = provider_config(&key_public);
    missing_mtls.remote = None;
    let error = validate_remote_provider_config(&missing_mtls)
        .expect_err("missing mTLS configuration must fail");
    assert!(error.to_string().contains("mTLS configuration"));

    let mut plaintext = provider_config(&key_public);
    plaintext.endpoint = Some("http://signer.example".to_string());
    let error =
        validate_remote_provider_config(&plaintext).expect_err("plaintext endpoint must fail");
    assert!(error.to_string().contains("credential-free HTTPS"));
}

#[tokio::test]
async fn attestation_rejects_replayed_stale_challenge_and_tampered_quote_fields() {
    for fault in [
        EvidenceFault::ReplayedChallenge,
        EvidenceFault::Stale,
        EvidenceFault::Measurement,
        EvidenceFault::EvidenceBytes,
    ] {
        let error = provider(fault)
            .key_info(&KeyRef::new("remote", "validator-1", 2))
            .await
            .expect_err("invalid evidence must fail");
        assert_eq!(error.code, SignErrorCode::VerificationFailed);
    }
}

#[tokio::test]
async fn attestation_rejects_real_response_delay_beyond_challenge_age() {
    let error = provider(EvidenceFault::Delayed)
        .key_info(&KeyRef::new("remote", "validator-1", 2))
        .await
        .expect_err("delayed evidence must exceed the challenge age");
    assert_eq!(error.code, SignErrorCode::VerificationFailed);
}

#[tokio::test]
async fn attestation_rejects_evidence_issued_beyond_clock_skew() {
    let error = provider(EvidenceFault::Future)
        .key_info(&KeyRef::new("remote", "validator-1", 2))
        .await
        .expect_err("future evidence beyond configured clock skew must fail");
    assert_eq!(error.code, SignErrorCode::VerificationFailed);
}

#[test]
fn attestation_rejects_challenge_issued_beyond_clock_skew() {
    let key_ref = KeyRef::new("remote", "validator-1", 2);
    let expected = AttestationExpectations {
        challenge: [7; 32],
        challenge_issued_at_unix_ms: 1_011,
        max_challenge_age_ms: 1_000,
        max_clock_skew_ms: 10,
        max_session_age_ms: 10_000,
        service_identity: "signer.prod".to_string(),
        policy_version: "policy-v1".to_string(),
        key_ref: key_ref.clone(),
        measurement: vec![0x11; 32],
        signer_measurement: Some(vec![0x22; 32]),
        product_id: 7,
        minimum_security_version: 5,
    };
    let evidence = AttestationEvidence {
        schema_version: REMOTE_SIGNER_PROTOCOL_VERSION,
        challenge: expected.challenge,
        session_id: "session-1".to_string(),
        session_public_key: vec![2; 33],
        service_identity: expected.service_identity.clone(),
        policy_version: expected.policy_version.clone(),
        key_ref,
        issued_at_unix_ms: 1_000,
        expires_at_unix_ms: 2_000,
        measurement: expected.measurement.clone(),
        signer_measurement: expected.signer_measurement.clone().unwrap(),
        product_id: expected.product_id,
        security_version: expected.minimum_security_version,
        debug: false,
        evidence: vec![1],
    };
    let error = RemoteSignerProvider::validate_evidence_fields(&evidence, &expected, 1_000)
        .expect_err("future challenge beyond configured clock skew must fail");
    assert_eq!(error.code, SignErrorCode::VerificationFailed);
}

#[tokio::test]
async fn attestation_rejects_debug_low_svn_expiry_and_binding_mismatches() {
    for fault in [
        EvidenceFault::Debug,
        EvidenceFault::LowSvn,
        EvidenceFault::Expired,
        EvidenceFault::Session,
        EvidenceFault::Key,
        EvidenceFault::Policy,
    ] {
        let error = provider(fault)
            .key_info(&KeyRef::new("remote", "validator-1", 2))
            .await
            .expect_err("invalid evidence must fail");
        assert_eq!(error.code, SignErrorCode::VerificationFailed);
    }
}

#[tokio::test]
async fn attestation_rejects_tcb_collateral_and_revocation_failures() {
    for fault in [
        EvidenceFault::Tcb,
        EvidenceFault::Collateral,
        EvidenceFault::Revoked,
    ] {
        let error = provider(fault)
            .key_info(&KeyRef::new("remote", "validator-1", 2))
            .await
            .expect_err("unacceptable verified platform claim must fail");
        assert_eq!(error.code, SignErrorCode::VerificationFailed);
    }
}

#[tokio::test]
async fn attested_response_rejects_session_mismatch_and_query_is_available() {
    let provider = provider(EvidenceFault::None);
    let key_ref = KeyRef::new("remote", "validator-1", 2);
    provider.key_info(&key_ref).await.expect("attested key");
    let request = RemoteSignRequest {
        schema_version: REMOTE_SIGNER_PROTOCOL_VERSION,
        request_id: "request-1".to_string(),
        key_ref: key_ref.clone(),
        network: 1,
        purpose: SignPurpose::Transaction,
        payload: crate::signing::SignPayload::Digest {
            algorithm: crate::signing::DigestAlgorithm::Sha256,
            digest: [3; 32],
        },
        request_digest: [4; 32],
        policy_version: "policy-v1".to_string(),
        attestation_session_id: Some("session-1".to_string()),
    };
    let response = provider.transport.sign(&request).await.expect("response");
    let RemoteSignDispatchResult::Succeeded(response) = response else {
        panic!("mock must return a signing response");
    };
    let session = provider.sessions.read().get(&key_ref).cloned().unwrap();
    let error = provider
        .validate_response(&request, &response, Some(&session))
        .expect_err("session mismatch must fail");
    assert_eq!(error.code, SignErrorCode::VerificationFailed);

    let mut wrong_session_key = response;
    wrong_session_key.attestation_session_id = Some(session.session_id.clone());
    let error = provider
        .validate_response(&request, &wrong_session_key, Some(&session))
        .expect_err("response not authenticated by the attested session key must fail");
    assert_eq!(error.code, SignErrorCode::Unauthenticated);

    assert_eq!(
        provider
            .query_unknown("request-1", [4; 32], &key_ref)
            .await
            .expect("query"),
        RemoteOperationStatus::Pending
    );
}

#[test]
fn remote_tee_rejects_clock_skew_above_strict_limit() {
    let key_public = Secp256r1Crypto::derive_public_key(&[0x31; 32]).expect("key public");
    let transport: Arc<dyn RemoteSignerTransport> = Arc::new(MockTransport {
        fault: EvidenceFault::None,
        key_public: key_public.clone(),
        session_public: key_public.clone(),
    });
    let mut config = provider_config(&key_public);
    config
        .remote
        .as_mut()
        .and_then(|remote| remote.attestation.as_mut())
        .expect("attestation policy")
        .max_clock_skew_ms = MAX_ATTESTATION_CLOCK_SKEW_MS + 1;
    let error = RemoteSignerProvider::new(
        &config,
        "policy-v1",
        transport,
        Some(Arc::new(MockVerifier {
            fault: EvidenceFault::None,
        })),
    )
    .expect_err("unbounded clock skew must refuse startup");
    assert!(error.to_string().contains("clock skew no greater"));
}

#[test]
fn remote_tee_never_falls_back_without_a_real_verifier() {
    let key_public = Secp256r1Crypto::derive_public_key(&[0x31; 32]).expect("key public");
    let transport: Arc<dyn RemoteSignerTransport> = Arc::new(MockTransport {
        fault: EvidenceFault::None,
        key_public: key_public.clone(),
        session_public: key_public.clone(),
    });
    let error =
        RemoteSignerProvider::new(&provider_config(&key_public), "policy-v1", transport, None)
            .expect_err("missing verifier must refuse startup");
    assert!(error.to_string().contains("refusing to substitute"));
}
