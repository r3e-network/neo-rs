#![allow(dead_code, unused_imports)]
use super::DurableSigningStore;
use super::error::{SignErrorCode, SignResult};
use super::memory_store::InMemorySigningStore;
use super::policy::{PolicyLimits, SigningPolicy};
use super::service::{
    AuthorizedSignRequest, DefaultSignerService, ProviderOperationStatus, SignerProvider,
    SignerProviderRegistry, SignerService, SigningDeadlineRegistry, TrustedSignerClient,
};
use super::store::{AuditOutcome, SigningRequestStatus, SigningStore};
use super::types::{
    ALGORITHM_ECDSA_P256_SHA256, AuthenticatedContext, FrozenSignIntent, IdempotencyInfo, KeyInfo,
    KeyRef, ProtocolContext, ProviderCapabilities, ProviderOutcomeProvenance, ProviderSignature,
    SIGNING_SCHEMA_VERSION, SecurityLevel, SignPayload, SignPurpose, SignRequest,
    SigningKeyBinding, SigningKeyResolver,
};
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

// Test-only key material; canonical payloads are hashed exactly once before real P-256 signing.
#[derive(Debug)]
struct TestSigningKey {
    private_key: [u8; 32],
    public_key: Vec<u8>,
}

impl TestSigningKey {
    fn from_private_key(private_key: &[u8; 32]) -> CryptoResult<Self> {
        Ok(Self {
            private_key: *private_key,
            public_key: Secp256r1Crypto::derive_public_key(private_key)?,
        })
    }

    fn public_key(&self) -> Vec<u8> {
        self.public_key.clone()
    }

    fn sign(&self, bytes: &[u8]) -> CryptoResult<Vec<u8>> {
        Secp256r1Crypto::sign_prehash(&Crypto::sha256(bytes), &self.private_key)
            .map(|signature| signature.to_vec())
    }
}

#[derive(Debug)]
struct FixedClock(i64);

impl TimeSource for FixedClock {
    fn utc_now(&self) -> DateTime<Utc> {
        Utc.timestamp_millis_opt(self.0)
            .single()
            .expect("valid time")
    }
}

#[derive(Debug)]
struct MockProvider {
    key_info: KeyInfo,
    key_pair: TestSigningKey,
    recovered_signature: ProviderSignature,
    calls: AtomicUsize,
    query_calls: AtomicUsize,
    barrier: Option<Arc<Barrier>>,
}

#[async_trait]
impl SignerProvider for MockProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            provider: "test-provider".to_string(),
            purposes: BTreeSet::from([SignPurpose::Transaction]),
            canonical_encodings: BTreeSet::from(["neo-n3-unsigned-transaction-v1".to_string()]),
            algorithms: BTreeSet::from([ALGORITHM_ECDSA_P256_SHA256.to_string()]),
            security_level: SecurityLevel::Hsm,
            outcome_provenance: ProviderOutcomeProvenance::DeterministicLocal,
        }
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        if key_ref == &self.key_info.key_ref {
            Ok(self.key_info.clone())
        } else {
            Err(super::SignError::new(
                SignErrorCode::KeyNotFound,
                "test key not found",
            ))
        }
    }

    async fn sign_authorized(
        &self,
        request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        let bytes = request.payload().canonical_bytes().ok_or_else(|| {
            super::SignError::new(
                SignErrorCode::InvalidRequest,
                "test provider requires canonical bytes",
            )
        })?;
        Ok(ProviderSignature {
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            signature: self.key_pair.sign(bytes).map_err(|error| {
                super::SignError::new(SignErrorCode::ProviderFailure, error.to_string())
            })?,
        })
    }

    async fn query_authorized(
        &self,
        _request: &AuthorizedSignRequest,
    ) -> SignResult<super::service::ProviderOperationStatus> {
        self.query_calls.fetch_add(1, Ordering::SeqCst);
        Ok(super::service::ProviderOperationStatus::Succeeded(
            self.recovered_signature.clone(),
        ))
    }
}

struct InvalidSignatureProvider {
    key_info: KeyInfo,
}

struct ResultUnknownProvider {
    key_info: KeyInfo,
    calls: AtomicUsize,
}

struct RecoveryQueryProvider {
    key_info: KeyInfo,
    recovered_signature: ProviderSignature,
    hang_first_query: bool,
    sign_calls: AtomicUsize,
    query_calls: AtomicUsize,
    queries: Mutex<Vec<(String, KeyRef, [u8; 32])>>,
}

#[async_trait]
impl SignerProvider for RecoveryQueryProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            provider: self.key_info.key_ref.provider.clone(),
            purposes: BTreeSet::from([SignPurpose::Transaction]),
            canonical_encodings: BTreeSet::from(["neo-n3-unsigned-transaction-v1".to_string()]),
            algorithms: BTreeSet::from([ALGORITHM_ECDSA_P256_SHA256.to_string()]),
            security_level: self.key_info.security_level,
            outcome_provenance: ProviderOutcomeProvenance::DeterministicLocal,
        }
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        if key_ref == &self.key_info.key_ref {
            Ok(self.key_info.clone())
        } else {
            Err(super::SignError::new(
                SignErrorCode::KeyNotFound,
                "historical test key not found",
            ))
        }
    }

    async fn sign_authorized(
        &self,
        _request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        self.sign_calls.fetch_add(1, Ordering::SeqCst);
        Err(super::SignError::new(
            SignErrorCode::ProviderFailure,
            "recovery provider must never re-dispatch signing",
        ))
    }

    async fn query_authorized(
        &self,
        request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderOperationStatus> {
        let call_index = self.query_calls.fetch_add(1, Ordering::SeqCst);
        self.queries.lock().expect("recovery query lock").push((
            request.request_id().to_string(),
            request.key_ref().clone(),
            *request.request_digest(),
        ));
        if self.hang_first_query && call_index == 0 {
            std::future::pending::<()>().await;
        }
        Ok(ProviderOperationStatus::Succeeded(
            self.recovered_signature.clone(),
        ))
    }
}

#[async_trait]
impl SignerProvider for ResultUnknownProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            provider: "test-provider".to_string(),
            purposes: BTreeSet::from([SignPurpose::Transaction]),
            canonical_encodings: BTreeSet::from(["neo-n3-unsigned-transaction-v1".to_string()]),
            algorithms: BTreeSet::from([ALGORITHM_ECDSA_P256_SHA256.to_string()]),
            security_level: SecurityLevel::Hsm,
            outcome_provenance: ProviderOutcomeProvenance::DeterministicLocal,
        }
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        if key_ref == &self.key_info.key_ref {
            Ok(self.key_info.clone())
        } else {
            Err(super::SignError::new(
                SignErrorCode::KeyNotFound,
                "test key not found",
            ))
        }
    }

    async fn sign_authorized(
        &self,
        _request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(
            super::SignError::new(SignErrorCode::ResultUnknown, "response lost after dispatch")
                .retryable(true),
        )
    }
}

#[async_trait]
impl SignerProvider for InvalidSignatureProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            provider: "test-provider".to_string(),
            purposes: BTreeSet::from([SignPurpose::Transaction]),
            canonical_encodings: BTreeSet::from(["neo-n3-unsigned-transaction-v1".to_string()]),
            algorithms: BTreeSet::from([ALGORITHM_ECDSA_P256_SHA256.to_string()]),
            security_level: SecurityLevel::Hsm,
            outcome_provenance: ProviderOutcomeProvenance::DeterministicLocal,
        }
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        if key_ref == &self.key_info.key_ref {
            Ok(self.key_info.clone())
        } else {
            Err(super::SignError::new(
                SignErrorCode::KeyNotFound,
                "test key not found",
            ))
        }
    }

    async fn sign_authorized(
        &self,
        _request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        Ok(ProviderSignature {
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            signature: vec![0; 64],
        })
    }
}

fn key_ref() -> KeyRef {
    KeyRef::new("test-provider", "validator-1", 7)
}

fn test_key_pair() -> TestSigningKey {
    TestSigningKey::from_private_key(&[1u8; 32]).expect("valid test key")
}

fn key_info(key_pair: &TestSigningKey) -> KeyInfo {
    KeyInfo {
        schema_version: SIGNING_SCHEMA_VERSION,
        key_ref: key_ref(),
        algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
        public_key: key_pair.public_key(),
        security_level: SecurityLevel::Hsm,
        enabled: true,
        attributes: BTreeMap::new(),
    }
}

fn context() -> AuthenticatedContext {
    AuthenticatedContext {
        schema_version: SIGNING_SCHEMA_VERSION,
        principal: "service-a".to_string(),
        tenant: "tenant-a".to_string(),
        authentication_method: "mtls".to_string(),
        scopes: BTreeSet::from(["sign:transaction".to_string()]),
        claims: BTreeMap::new(),
    }
}

fn request(id: &str) -> SignRequest {
    SignRequest {
        schema_version: SIGNING_SCHEMA_VERSION,
        request_id: id.to_string(),
        network: 860_833_102,
        purpose: SignPurpose::Transaction,
        key_ref: key_ref(),
        payload: SignPayload::Canonical {
            encoding: "neo-n3-unsigned-transaction-v1".to_string(),
            bytes: vec![1, 2, 3, 4],
        },
        protocol_context: ProtocolContext {
            schema_version: SIGNING_SCHEMA_VERSION,
            protocol: "neo-n3-transaction".to_string(),
            protocol_version: "1".to_string(),
            fields: BTreeMap::from([("chain_id".to_string(), "mainnet".to_string())]),
        },
        policy_version: "policy-v1".to_string(),
        deadline_unix_ms: 2_000,
        idempotency: IdempotencyInfo {
            schema_version: SIGNING_SCHEMA_VERSION,
            key: format!("idem-{id}"),
            replay_nonce: format!("nonce-{id}"),
        },
        fee_units: 10,
        quota_units: 1,
        account: Some("account-a".to_string()),
        targets: BTreeSet::from(["contract-a".to_string()]),
    }
}

fn frozen_intent() -> FrozenSignIntent {
    let request = request("intent-template");
    FrozenSignIntent {
        schema_version: request.schema_version,
        network: request.network,
        purpose: request.purpose,
        key_ref: request.key_ref,
        payload: request.payload,
        protocol_context: request.protocol_context,
        policy_version: request.policy_version,
        fee_units: request.fee_units,
        quota_units: request.quota_units,
        account: request.account,
        targets: request.targets,
    }
}

fn test_key_resolver() -> SigningKeyResolver {
    SigningKeyResolver::new([SigningKeyBinding {
        account: "account-a".to_string(),
        purpose: SignPurpose::Transaction,
        key_ref: key_ref(),
        public_key: test_key_pair().public_key(),
    }])
    .expect("valid test key binding")
}

fn allow_policy(quota_limit: u64) -> SigningPolicy {
    let mut policy = SigningPolicy {
        version: "policy-v1".to_string(),
        key_resolver: test_key_resolver(),
        limits: PolicyLimits {
            max_fee_units: 100,
            quota_limit_units: quota_limit,
            quota_window_ms: 10_000,
        },
        ..SigningPolicy::default()
    };
    policy.principals.allow.insert("service-a".to_string());
    policy.tenants.allow.insert("tenant-a".to_string());
    policy.keys.allow.insert(key_ref().selector());
    policy.networks.allow.insert(860_833_102);
    policy.purposes.allow.insert(SignPurpose::Transaction);
    policy
        .authorizations
        .allow
        .insert(SigningPolicy::authorization_selector(
            "service-a",
            "tenant-a",
            &key_ref(),
            860_833_102,
            &SignPurpose::Transaction,
            "sign:transaction",
        ));
    policy.security_levels.allow.insert(SecurityLevel::Hsm);
    policy.accounts.allow.insert("account-a".to_string());
    policy.targets.allow.insert("contract-a".to_string());
    policy
}

fn service(
    policy: SigningPolicy,
    barrier: Option<Arc<Barrier>>,
) -> (
    Arc<DefaultSignerService>,
    Arc<MockProvider>,
    Arc<InMemorySigningStore>,
) {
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
        barrier,
    });
    let store = Arc::new(InMemorySigningStore::default());
    let provider_trait: Arc<dyn SignerProvider> = provider.clone();
    let store_trait: Arc<dyn SigningStore> = store.clone();
    let service = Arc::new(DefaultSignerService::with_clock(
        provider_trait,
        store_trait,
        Arc::new(policy),
        Arc::new(FixedClock(1_000)),
    ));
    (service, provider, store)
}

struct RecoveryUnavailableService;

#[async_trait]
impl SignerService for RecoveryUnavailableService {
    async fn sign(
        &self,
        _request: SignRequest,
        _context: AuthenticatedContext,
    ) -> SignResult<super::types::SignResponse> {
        Err(super::SignError::new(
            SignErrorCode::CapabilityUnavailable,
            "dummy service does not sign",
        ))
    }

    async fn resume_or_start(
        &self,
        _operation_id: &str,
        _frozen_intent: FrozenSignIntent,
        _context: AuthenticatedContext,
        _request_timeout: Duration,
    ) -> SignResult<super::types::SignResponse> {
        Err(super::SignError::new(
            SignErrorCode::CapabilityUnavailable,
            "dummy service does not resume",
        ))
    }
}

mod part_1;
mod part_2;
