#![allow(dead_code, unused_imports)]

use super::super::DurableSigningStore;
use super::super::error::{SignErrorCode, SignResult};
use super::super::memory_store::InMemorySigningStore;
use super::super::policy::{PolicyLimits, SigningPolicy};
use super::super::service::{
    AuthorizedSignRequest, DefaultSignerService, ProviderOperationStatus, SignerProvider,
    SignerProviderRegistry, SignerService, SigningDeadlineRegistry, TrustedSignerClient,
};
use super::super::store::{AuditOutcome, SigningRequestStatus, SigningStore};
use super::super::types::{
    ALGORITHM_ECDSA_P256_SHA256, AuthenticatedContext, FrozenSignIntent, IdempotencyInfo, KeyInfo,
    KeyRef, ProtocolContext, ProviderCapabilities, ProviderOutcomeProvenance, ProviderSignature,
    SIGNING_SCHEMA_VERSION, SecurityLevel, SignPayload, SignPurpose, SignRequest,
    SigningKeyBinding, SigningKeyResolver,
};
use super::super::*;
use super::*;
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use neo_cryptography::{Crypto, CryptoResult, Secp256r1Crypto};
use neo_primitives::time_provider::TimeSource;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Barrier;

#[test]
fn provider_reported_result_unknown_remains_pending_without_redispatch() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let key_pair = test_key_pair();
        let provider = Arc::new(ResultUnknownProvider {
            key_info: key_info(&key_pair),
            calls: AtomicUsize::new(0),
        });
        let store = Arc::new(InMemorySigningStore::default());
        let provider_trait: Arc<dyn SignerProvider> = provider.clone();
        let store_trait: Arc<dyn SigningStore> = store.clone();
        let service = DefaultSignerService::with_clock(
            provider_trait,
            store_trait,
            Arc::new(allow_policy(10)),
            Arc::new(FixedClock(1_000)),
        );
        let original = request("provider-unknown");
        let error = service
            .sign(original.clone(), context())
            .await
            .expect_err("post-dispatch uncertainty must be surfaced");
        assert_eq!(error.code, SignErrorCode::ResultUnknown);
        assert!(error.retryable);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        let digest = original.binding_digest(&context()).expect("request digest");
        assert_eq!(
            store
                .status("provider-unknown", "test-provider", digest)
                .await
                .expect("pending status"),
            SigningRequestStatus::Pending
        );
        let retry = service
            .sign(original, context())
            .await
            .expect_err("unknown result must not be dispatched again");
        assert_eq!(retry.code, SignErrorCode::RequestInProgress);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn timeout_after_provider_dispatch_remains_result_unknown() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let barrier = Arc::new(Barrier::new(2));
        let (service, provider, store) = service(allow_policy(10), Some(barrier));
        let mut timed = request("provider-timeout");
        timed.deadline_unix_ms = 1_001;
        let error = service
            .sign(timed.clone(), context())
            .await
            .expect_err("provider timeout must be unknown");
        assert_eq!(error.code, SignErrorCode::ResultUnknown);
        assert!(error.retryable);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        let retry = service
            .sign(timed.clone(), context())
            .await
            .expect_err("unknown result must remain pending");
        assert_eq!(retry.code, SignErrorCode::RequestInProgress);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        let provider_trait: Arc<dyn SignerProvider> = provider.clone();
        let store_trait: Arc<dyn SigningStore> = store;
        let restarted = DefaultSignerService::with_clock(
            provider_trait,
            store_trait,
            Arc::new(allow_policy(10)),
            Arc::new(FixedClock(3_000)),
        );
        let recovered = restarted
            .recover_operation(&timed.request_id, context())
            .await
            .expect("restart recovery queries the original expired request");
        assert!(matches!(recovered, SigningRequestStatus::Succeeded(_)));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider.query_calls.load(Ordering::SeqCst), 1);

        let persisted = restarted
            .recover_operation(&timed.request_id, context())
            .await
            .expect("persisted recovery result");
        assert!(matches!(persisted, SigningRequestStatus::Succeeded(_)));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider.query_calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn durable_resume_uses_historical_binding_after_expiry_and_query_timeout() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let directory = tempfile::tempdir().expect("temporary signing directory");
        let path = directory.path().join("resume-signing.jsonl");
        let key_pair = test_key_pair();
        let initial_provider = Arc::new(ResultUnknownProvider {
            key_info: key_info(&key_pair),
            calls: AtomicUsize::new(0),
        });
        let intent = frozen_intent();
        let operation_id = "durable-expired-operation";
        let original_digest;

        {
            let store = Arc::new(DurableSigningStore::open(&path).expect("open durable store"));
            let service = DefaultSignerService::with_clock(
                initial_provider.clone(),
                store.clone(),
                Arc::new(allow_policy(10)),
                Arc::new(FixedClock(1_000)),
            );
            let error = service
                .resume_or_start(
                    operation_id,
                    intent.clone(),
                    context(),
                    Duration::from_millis(1),
                )
                .await
                .expect_err("lost provider response must remain pending");
            assert_eq!(error.code, SignErrorCode::ResultUnknown);
            assert_eq!(initial_provider.calls.load(Ordering::SeqCst), 1);
            let persisted = store
                .load(operation_id)
                .await
                .expect("load original operation")
                .expect("durable pending operation");
            assert_eq!(persisted.request.deadline_unix_ms, 1_001);
            assert_eq!(persisted.key_info.key_ref, key_ref());
            original_digest = persisted.request_digest;
        }

        let recovered_signature = ProviderSignature {
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            signature: key_pair
                .sign(&[1, 2, 3, 4])
                .expect("historical provider signature"),
        };
        let recovery_provider = Arc::new(RecoveryQueryProvider {
            key_info: key_info(&key_pair),
            recovered_signature,
            hang_first_query: true,
            sign_calls: AtomicUsize::new(0),
            query_calls: AtomicUsize::new(0),
            queries: Mutex::new(Vec::new()),
        });
        let store = Arc::new(DurableSigningStore::open(&path).expect("reopen durable store"));
        let mut changed_policy = allow_policy(10);
        changed_policy.key_resolver = SigningKeyResolver::new([SigningKeyBinding {
            account: "account-a".to_string(),
            purpose: SignPurpose::Transaction,
            key_ref: KeyRef::new("new-default-provider", "rotated-key", 9),
            public_key: TestSigningKey::from_private_key(&[2u8; 32])
                .expect("rotated key")
                .public_key(),
        }])
        .expect("rotated active key binding");
        let restarted = DefaultSignerService::with_clock(
            recovery_provider.clone(),
            store.clone(),
            Arc::new(changed_policy),
            Arc::new(FixedClock(3_000)),
        );

        let timeout = restarted
            .resume_or_start(
                operation_id,
                intent.clone(),
                context(),
                Duration::from_millis(1),
            )
            .await
            .expect_err("bounded provider query must time out");
        assert_eq!(timeout.code, SignErrorCode::ResultUnknown);
        assert!(timeout.retryable);
        assert!(matches!(
            store
                .load(operation_id)
                .await
                .expect("load after query timeout")
                .expect("operation remains durable")
                .status,
            SigningRequestStatus::Pending
        ));

        let recovered = restarted
            .resume_or_start(
                operation_id,
                intent.clone(),
                context(),
                Duration::from_millis(100),
            )
            .await
            .expect("expired operation must query its historical provider binding");
        assert_eq!(recovered.key_ref, key_ref());
        assert_eq!(recovered.request_digest, original_digest);
        assert_eq!(initial_provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(recovery_provider.sign_calls.load(Ordering::SeqCst), 0);
        assert_eq!(recovery_provider.query_calls.load(Ordering::SeqCst), 2);
        {
            let queries = recovery_provider
                .queries
                .lock()
                .expect("recovery query lock");
            assert!(queries.iter().all(|(request_id, queried_key, digest)| {
                request_id == operation_id
                    && queried_key == &key_ref()
                    && digest == &original_digest
            }));
        }

        let mut changed_intent = intent;
        changed_intent.key_ref = KeyRef::new("new-default-provider", "rotated-key", 9);
        let conflict = restarted
            .resume_or_start(
                operation_id,
                changed_intent,
                context(),
                Duration::from_millis(100),
            )
            .await
            .expect_err("changed intent must not reuse a recovered operation");
        assert_eq!(conflict.code, SignErrorCode::IdempotencyConflict);
        assert_eq!(initial_provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(recovery_provider.sign_calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn concurrent_quota_reservations_are_atomic() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let barrier = Arc::new(Barrier::new(2));
        let (service, provider, _) = service(allow_policy(2), Some(barrier));
        let mut tasks = Vec::new();
        for id in ["quota-1", "quota-2", "quota-3"] {
            let service = service.clone();
            let request = request(id);
            tasks.push(tokio::spawn(async move {
                service.sign(request, context()).await
            }));
        }
        let mut successes = 0;
        let mut limit_errors = 0;
        for task in tasks {
            match task.await.expect("task join") {
                Ok(_) => successes += 1,
                Err(error) if error.code == SignErrorCode::LimitExceeded => limit_errors += 1,
                Err(error) => panic!("unexpected error: {error:?}"),
            }
        }
        assert_eq!(successes, 2);
        assert_eq!(limit_errors, 1);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn signer_service_recovery_defaults_fail_closed() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let service = RecoveryUnavailableService;
        let recover = service
            .recover(request("unsupported-recovery"), context())
            .await
            .expect_err("recovery must not invent operation state");
        assert_eq!(recover.code, SignErrorCode::CapabilityUnavailable);

        let recover_operation = service
            .recover_operation("unsupported-recovery", context())
            .await
            .expect_err("operation recovery must require a durable implementation");
        assert_eq!(recover_operation.code, SignErrorCode::CapabilityUnavailable);
    });
}
