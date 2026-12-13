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
fn registry_rejects_duplicate_names_and_never_falls_back() {
    let key_pair = test_key_pair();
    let recovered_signature = ProviderSignature {
        algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
        signature: key_pair
            .sign(&[1, 2, 3, 4])
            .expect("precomputed provider result"),
    };
    let provider = Arc::new(MockProvider {
        key_info: key_info(&key_pair),
        key_pair,
        recovered_signature,
        calls: AtomicUsize::new(0),
        query_calls: AtomicUsize::new(0),
        barrier: None,
    });
    let mut registry = SignerProviderRegistry::new();
    registry
        .register(provider.clone())
        .expect("first registration");
    let duplicate = registry
        .register(provider)
        .expect_err("duplicate provider must fail");
    assert_eq!(duplicate.code, SignErrorCode::InvalidRequest);

    let missing = registry
        .provider_for(&KeyRef::new("other-provider", "validator-1", 7))
        .err()
        .expect("unknown provider must not fall back");
    assert_eq!(missing.code, SignErrorCode::CapabilityUnavailable);
}

#[test]
fn authorization_defaults_to_deny_and_explicit_policy_allows() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (denied_service, denied_provider, denied_store) =
            service(SigningPolicy::default(), None);
        let error = denied_service
            .sign(request("denied"), context())
            .await
            .expect_err("default policy must deny");
        assert_eq!(error.code, SignErrorCode::PolicyDenied);
        assert_eq!(denied_provider.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            denied_store.audits().last().unwrap().outcome,
            AuditOutcome::Denied
        );

        let (allowed_service, allowed_provider, _) = service(allow_policy(10), None);
        let response = allowed_service
            .sign(request("allowed"), context())
            .await
            .expect("explicit policy authorizes");
        assert!(!response.signature.is_empty());
        assert_eq!(allowed_provider.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn purpose_scope_must_be_exact_and_joint_authorization_must_match() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (wrong_scope_service, wrong_scope_provider, _) = service(allow_policy(10), None);
        let mut wrong_scope = context();
        wrong_scope.scopes = BTreeSet::from(["sign:consensus".to_string()]);
        let error = wrong_scope_service
            .sign(request("wrong-scope"), wrong_scope)
            .await
            .expect_err("a different purpose scope must be rejected");
        assert_eq!(error.code, SignErrorCode::PolicyDenied);
        assert_eq!(wrong_scope_provider.calls.load(Ordering::SeqCst), 0);

        let (extra_scope_service, extra_scope_provider, _) = service(allow_policy(10), None);
        let mut extra_scope = context();
        extra_scope.scopes.insert("sign:consensus".to_string());
        let error = extra_scope_service
            .sign(request("extra-scope"), extra_scope)
            .await
            .expect_err("additional scopes must not broaden signing authority");
        assert_eq!(error.code, SignErrorCode::PolicyDenied);
        assert_eq!(extra_scope_provider.calls.load(Ordering::SeqCst), 0);

        let mut joint_policy = allow_policy(10);
        joint_policy
            .principals
            .allow
            .insert("service-b".to_string());
        let (joint_service, joint_provider, _) = service(joint_policy, None);
        let mut joint_context = context();
        joint_context.principal = "service-b".to_string();
        let error = joint_service
            .sign(request("joint-mismatch"), joint_context)
            .await
            .expect_err("individually allowed dimensions must not bypass the joint tuple");
        assert_eq!(error.code, SignErrorCode::PolicyDenied);
        assert_eq!(joint_provider.calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn deny_list_takes_priority_over_allow_list() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let mut policy = allow_policy(10);
        policy.principals.deny.insert("service-a".to_string());
        let (service, provider, _) = service(policy, None);
        let error = service
            .sign(request("deny-priority"), context())
            .await
            .expect_err("deny must win");
        assert_eq!(error.code, SignErrorCode::PolicyDenied);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn same_request_id_and_digest_returns_cached_response() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (service, provider, _) = service(allow_policy(10), None);
        let first = service
            .sign(request("same"), context())
            .await
            .expect("first signing");
        let second = service
            .sign(request("same"), context())
            .await
            .expect("idempotent replay");
        assert_eq!(first.signature, second.signature);
        assert!(!first.idempotent_replay);
        assert!(second.idempotent_replay);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn same_operation_with_changed_deadline_is_rejected() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (service, provider, _) = service(allow_policy(10), None);
        service
            .sign(request("deadline-conflict"), context())
            .await
            .expect("first signing");
        let mut retry = request("deadline-conflict");
        retry.deadline_unix_ms = 9_000;
        let error = service
            .sign(retry, context())
            .await
            .expect_err("changed deadline must conflict with the first authorization");
        assert_eq!(error.code, SignErrorCode::IdempotencyConflict);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn expired_operation_cannot_be_extended_by_rebuilding_the_request() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (service, provider, store) = service(allow_policy(10), None);
        service
            .sign(request("expired-rebuild"), context())
            .await
            .expect("first signing");

        let provider_trait: Arc<dyn SignerProvider> = provider.clone();
        let store_trait: Arc<dyn SigningStore> = store;
        let expired_service = DefaultSignerService::with_clock(
            provider_trait,
            store_trait,
            Arc::new(allow_policy(10)),
            Arc::new(FixedClock(3_000)),
        );
        let expired = expired_service
            .sign(request("expired-rebuild"), context())
            .await
            .expect_err("the original stable deadline must expire");
        assert_eq!(expired.code, SignErrorCode::DeadlineExceeded);

        let mut refreshed = request("expired-rebuild");
        refreshed.deadline_unix_ms = 4_000;
        let conflict = expired_service
            .sign(refreshed, context())
            .await
            .expect_err("a rebuilt request must not extend the old authorization");
        assert_eq!(conflict.code, SignErrorCode::IdempotencyConflict);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn deadline_registry_reuses_the_first_deadline_across_clones() {
    let registry = SigningDeadlineRegistry::default();
    let first = registry
        .resolve("stable-operation", 1_000, Duration::from_millis(500))
        .expect("first deadline");
    let retry = registry
        .clone()
        .resolve("stable-operation", 9_000, Duration::from_millis(500))
        .expect("stable retry deadline");
    assert_eq!(first, 1_500);
    assert_eq!(retry, first);
}

#[test]
fn trusted_client_clones_reuse_the_first_operation_deadline() {
    let (service, _, _) = service(allow_policy(10), None);
    let signer_service: Arc<dyn SignerService> = service;
    let client = TrustedSignerClient::new(
        signer_service,
        "test-provider",
        "policy-v1",
        Duration::from_millis(500),
        context(),
        Arc::new(test_key_resolver()),
    )
    .expect("trusted client");
    let first = client
        .deadline_for("service-operation", 1_000)
        .expect("first deadline");
    let retry = client
        .clone()
        .deadline_for("service-operation", 9_000)
        .expect("retry deadline");
    assert_eq!(first, 1_500);
    assert_eq!(retry, first);
}

#[test]
fn same_request_id_with_different_digest_is_rejected() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (service, provider, _) = service(allow_policy(10), None);
        service
            .sign(request("conflict"), context())
            .await
            .expect("first signing");
        let mut changed = request("conflict");
        changed.payload = SignPayload::Canonical {
            encoding: "neo-n3-unsigned-transaction-v1".to_string(),
            bytes: vec![9, 9, 9],
        };
        let error = service
            .sign(changed, context())
            .await
            .expect_err("different digest must conflict");
        assert_eq!(error.code, SignErrorCode::IdempotencyConflict);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn expired_request_is_rejected_before_provider_access() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (service, provider, _) = service(allow_policy(10), None);
        let mut expired = request("expired");
        expired.deadline_unix_ms = 1_000;
        let error = service
            .sign(expired, context())
            .await
            .expect_err("expired request");
        assert_eq!(error.code, SignErrorCode::DeadlineExceeded);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn invalid_provider_signature_is_independently_rejected() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let key_pair = test_key_pair();
        let provider: Arc<dyn SignerProvider> = Arc::new(InvalidSignatureProvider {
            key_info: key_info(&key_pair),
        });
        let store = Arc::new(InMemorySigningStore::default());
        let store_trait: Arc<dyn SigningStore> = store.clone();
        let service = DefaultSignerService::with_clock(
            provider,
            store_trait,
            Arc::new(allow_policy(10)),
            Arc::new(FixedClock(1_000)),
        );
        let error = service
            .sign(request("invalid-signature"), context())
            .await
            .expect_err("invalid provider signature must fail verification");
        assert_eq!(error.code, SignErrorCode::VerificationFailed);
        assert!(matches!(
            store
                .load("invalid-signature")
                .await
                .expect("load deterministic failure")
                .unwrap()
                .status,
            SigningRequestStatus::Failed(_)
        ));
    });
}
