use super::*;
use crate::config::{SignerKeySection, SignerProviderSection};
use neo_cryptography::Secp256r1Crypto;
use neo_keystore::signing::{IdempotencyInfo, ProtocolContext, SignRequest};
use neo_protocol::ProtocolSettings;
use neo_wallets::{KeyPair, Nep6Wallet};

fn service_section(provider: SignerProviderSection, state_path: &str) -> SignerServiceSection {
    SignerServiceSection {
        enabled: true,
        state_path: state_path.to_string(),
        policy_version: "policy-v1".to_string(),
        request_timeout_ms: 5_000,
        max_fee_units: 100,
        quota_limit_units: 100,
        quota_window_ms: 60_000,
        providers: vec![provider],
        required_purposes: vec![SignPurpose::Transaction],
        required_canonical_encodings: vec![NEO_SIGN_DATA_ENCODING.to_string()],
        required_algorithms: vec![ALGORITHM_ECDSA_P256_SHA256.to_string()],
        required_security_level: Some(SecurityLevel::Software),
    }
}

fn provider_section(public_key: &[u8], account: &str) -> SignerProviderSection {
    SignerProviderSection {
        id: "wallet".to_string(),
        kind: SignerProviderKind::Nep6,
        enabled: true,
        default: true,
        security_level: Some(SecurityLevel::Software),
        purposes: vec![SignPurpose::Transaction],
        canonical_encodings: vec![NEO_SIGN_DATA_ENCODING.to_string()],
        algorithms: vec![ALGORITHM_ECDSA_P256_SHA256.to_string()],
        keys: vec![SignerKeySection {
            key_id: "transaction-key".to_string(),
            version: 2,
            public_key_hex: Hex::encode(public_key),
            account: account.to_string(),
            purposes: vec![SignPurpose::Transaction],
        }],
        endpoint: None,
        remote: None,
        pkcs11: None,
        tss: None,
    }
}

#[test]
fn signer_journal_path_validation_preserves_creatable_files() {
    let root = tempfile::tempdir().unwrap();
    let existing = root.path().join("current.jsonl");
    let pending = root.path().join("new").join("nested").join("next.jsonl");
    std::fs::write(&existing, "").unwrap();
    let key = KeyPair::generate().unwrap();
    let provider = provider_section(&key.public_key(), &key.get_script_hash().to_string());
    let validate = |path: &std::path::Path| {
        validate_service_config(&service_section(provider.clone(), path.to_str().unwrap()))
    };
    validate(&existing).unwrap();
    validate(&pending).unwrap();
    for invalid in [
        root.path().to_owned(),
        existing.join("nested").join("next.jsonl"),
        root.path().join("missing/"),
    ] {
        let error = validate(&invalid).unwrap_err().to_string();
        assert!(error.contains("signer_service.state_path"), "{error}");
    }
    assert!(!root.path().join("new").exists());
    assert!(!root.path().join("missing").exists());
    assert_eq!(std::fs::read(&existing).unwrap(), b"");
}

#[test]
fn signer_journal_path_checks_watermark_without_creating_files() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("signer.jsonl");
    let watermark = root.path().join("signer.jsonl.watermark.jsonl");
    let key = KeyPair::generate().unwrap();
    let provider = provider_section(&key.public_key(), &key.get_script_hash().to_string());
    let config = service_section(provider, state.to_str().unwrap());

    validate_service_config(&config).unwrap();
    assert!(!state.exists() && !watermark.exists());
    std::fs::create_dir(&watermark).unwrap();
    let error = validate_service_config(&config).unwrap_err().to_string();
    assert!(
        error.contains("signer_service.state_path") && error.contains("watermark"),
        "{error}"
    );
    assert!(!state.exists() && watermark.is_dir());

    std::fs::remove_dir(&watermark).unwrap();
    std::fs::write(&watermark, b"").unwrap();
    validate_service_config(&config).unwrap();
    assert!(!state.exists());
    assert_eq!(std::fs::read(&watermark).unwrap(), b"");
}

#[test]
fn signer_journal_path_preflight_allows_an_existing_distinct_lock() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("signer.jsonl");
    let lock = root.path().join("signer.lock");
    let key = KeyPair::generate().unwrap();
    let provider = provider_section(&key.public_key(), &key.get_script_hash().to_string());
    let validate = |path: &std::path::Path| {
        validate_service_config(&service_section(provider.clone(), path.to_str().unwrap()))
    };
    std::fs::write(&lock, b"running").unwrap();
    validate(&state).unwrap();
    let error = validate(&lock).unwrap_err().to_string();
    assert!(
        error.contains("signer_service.state_path") && error.contains(".lock"),
        "{error}"
    );
    assert!(!state.exists());
    assert_eq!(std::fs::read(&lock).unwrap(), b"running");
}

#[test]
fn signer_journal_path_preflight_checks_lease_paths_without_acquiring_them() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("signer.jsonl");
    let key = KeyPair::generate().unwrap();
    let provider = provider_section(&key.public_key(), &key.get_script_hash().to_string());
    let config = service_section(provider.clone(), state.to_str().unwrap());
    for name in ["signer.jsonl.lease", "signer.jsonl.watermark.jsonl.lease"] {
        let lease = root.path().join(name);
        assert!(
            validate_service_config(&service_section(provider.clone(), lease.to_str().unwrap()))
                .is_err()
        );
        assert!(!lease.exists());
        std::fs::create_dir(&lease).unwrap();
        assert!(validate_service_config(&config).is_err());
        std::fs::remove_dir(lease).unwrap();
    }
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    let store = DurableSigningStore::open(&state).unwrap();
    validate_service_config(&config).unwrap();
    assert!(DurableSigningStore::open(&state).is_err());
    drop(store);
}

fn signing_request(account: &str) -> SignRequest {
    SignRequest {
        schema_version: SIGNING_SCHEMA_VERSION,
        request_id: "startup-transaction-1".to_string(),
        network: 860_833_102,
        purpose: SignPurpose::Transaction,
        key_ref: KeyRef::new("wallet", "transaction-key", 2),
        payload: SignPayload::Canonical {
            encoding: NEO_SIGN_DATA_ENCODING.to_string(),
            bytes: vec![1, 2, 3, 4, 5],
        },
        protocol_context: ProtocolContext {
            schema_version: SIGNING_SCHEMA_VERSION,
            protocol: "neo-n3-transaction".to_string(),
            protocol_version: "1".to_string(),
            fields: BTreeMap::new(),
        },
        policy_version: "policy-v1".to_string(),
        deadline_unix_ms: i64::try_from(unix_millis())
            .unwrap_or(i64::MAX)
            .saturating_add(60_000),
        idempotency: IdempotencyInfo {
            schema_version: SIGNING_SCHEMA_VERSION,
            key: "startup-transaction-idempotency".to_string(),
            replay_nonce: "startup-transaction-nonce".to_string(),
        },
        fee_units: 1,
        quota_units: 1,
        account: Some(account.to_string()),
        targets: BTreeSet::new(),
    }
}

/// A wallet-backed signer runtime whose single provider is `kind` at
/// `security_level`, bound to the same `ActiveSignerBackend` startup would
/// select. The directory is kept alive for as long as the store is open.
struct WalletRuntime {
    _directory: tempfile::TempDir,
    runtime: Arc<NodeSignerRuntime>,
    public_key: Vec<u8>,
    account_hash: String,
}

fn wallet_runtime(
    kind: SignerProviderKind,
    security_level: SecurityLevel,
    hardware_attested: bool,
) -> WalletRuntime {
    let settings = Arc::new(ProtocolSettings::mainnet());
    let wallet = Arc::new(Nep6Wallet::create(
        Some("startup".to_string()),
        None,
        settings,
    ));
    let key_pair = KeyPair::from_private_key(&[0x11; 32]).expect("key");
    let public_key = key_pair.public_key();
    let contract = neo_wallets::Contract::create_signature_contract(
        key_pair.get_public_key_point().expect("public key point"),
    );
    let account = wallet
        .create_account_with_contract(contract, Some(key_pair))
        .expect("account");
    let account_hash = account.script_hash().to_string();
    let provider = NodeWalletProvider::new();
    provider.set_wallet(Some(wallet));
    let directory = tempfile::tempdir().expect("tempdir");
    let mut section = provider_section(&public_key, &account_hash);
    section.kind = kind;
    section.security_level = Some(security_level);
    let mut config = service_section(
        section,
        &directory.path().join("signing.journal").to_string_lossy(),
    );
    config.required_security_level = Some(security_level);
    let runtime = initialize_signer_service(
        Some(&config),
        860_833_102,
        Some(&Arc::new(provider)),
        Some(ActiveSignerBackend {
            kind,
            security_level,
            hardware_attested,
        }),
    )
    .expect("initialize")
    .expect("runtime");
    WalletRuntime {
        _directory: directory,
        runtime,
        public_key,
        account_hash,
    }
}

async fn assert_signs_through_policy(runtime: &NodeSignerRuntime, key: &WalletRuntime) {
    let response = runtime
        .trusted_client(RPC_SIGNING_PRINCIPAL, "node-local-test", "sign:transaction")
        .expect("trusted client")
        .sign(signing_request(&key.account_hash))
        .await
        .expect("authorized signature");
    assert_eq!(response.signature.len(), 64);
    assert!(
        Secp256r1Crypto::verify(
            &[1, 2, 3, 4, 5],
            response
                .signature
                .as_slice()
                .try_into()
                .expect("64-byte signature"),
            &key.public_key,
        )
        .expect("verification")
    );
}

#[tokio::test]
async fn local_wallet_runtime_signs_through_policy_and_durable_store() {
    let key = wallet_runtime(SignerProviderKind::Nep6, SecurityLevel::Software, false);
    assert_signs_through_policy(&key.runtime, &key).await;
}

#[tokio::test]
async fn hardware_tee_signs_through_the_wallet_when_the_tee_is_attested() {
    let key = wallet_runtime(
        SignerProviderKind::HardwareTee,
        SecurityLevel::HardwareTee,
        true,
    );
    assert_signs_through_policy(&key.runtime, &key).await;
}

#[test]
fn hardware_tee_never_falls_back_to_a_different_security_boundary() {
    let mut provider = provider_section(&[2; 33], &UInt160::zero().to_string());
    provider.kind = SignerProviderKind::HardwareTee;
    provider.security_level = Some(SecurityLevel::HardwareTee);
    let directory = tempfile::tempdir().expect("tempdir");
    let mut config = service_section(
        provider,
        &directory.path().join("journal").to_string_lossy(),
    );
    config.required_purposes.clear();
    config.required_security_level = None;
    let refused = |config: &SignerServiceSection, backend: Option<ActiveSignerBackend>| {
        initialize_signer_service(Some(config), 860_833_102, None, backend)
            .expect_err("unavailable attested hardware must fail")
            .to_string()
    };
    let host_sealed = ActiveSignerBackend {
        kind: SignerProviderKind::HostSealedTee,
        security_level: SecurityLevel::HostSealed,
        hardware_attested: false,
    };
    let unattested = ActiveSignerBackend {
        kind: SignerProviderKind::HardwareTee,
        security_level: SecurityLevel::HardwareTee,
        hardware_attested: false,
    };
    let software = ActiveSignerBackend {
        kind: SignerProviderKind::Nep6,
        security_level: SecurityLevel::Software,
        hardware_attested: false,
    };
    for backend in [None, Some(host_sealed), Some(unattested), Some(software)] {
        let error = refused(&config, backend);
        assert!(error.contains("refusing to substitute"), "{error}");
    }

    // An attested enclave still refuses a provider that declares a lower
    // level than the boundary it would actually run in.
    config.providers[0].security_level = Some(SecurityLevel::HostSealed);
    config.required_security_level = Some(SecurityLevel::HostSealed);
    let error = refused(
        &config,
        Some(ActiveSignerBackend {
            kind: SignerProviderKind::HardwareTee,
            security_level: SecurityLevel::HardwareTee,
            hardware_attested: true,
        }),
    );
    assert!(error.contains("refusing to substitute"), "{error}");
}

#[test]
fn disabled_signer_service_has_no_runtime_side_effects() {
    let config = SignerServiceSection::default();
    let runtime = initialize_signer_service(Some(&config), 1, None, None).expect("disabled");
    assert!(runtime.is_none());
}

#[tokio::test]
async fn state_root_shadow_canary_fails_closed_before_consuming_watermark() {
    let settings = Arc::new(ProtocolSettings::mainnet());
    let wallet = Arc::new(Nep6Wallet::create(
        Some("canary-test".to_string()),
        None,
        settings,
    ));
    let key_pair = KeyPair::from_private_key(&[0x22; 32]).expect("key");
    let public_key = key_pair.public_key();
    let contract = neo_wallets::Contract::create_signature_contract(
        key_pair.get_public_key_point().expect("public key point"),
    );
    let account = wallet
        .create_account_with_contract(contract, Some(key_pair))
        .expect("account");
    let account_hash = account.script_hash().to_string();

    let dir = tempfile::tempdir().expect("tempdir");
    let wm_path = dir.path().join("watermark.jsonl");
    let watermark = Arc::new(DoubleSignGuard::open(&wm_path).expect("watermark"));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
    });
    let canary = Arc::new(
        crate::ops::shadow_canary::ShadowCanaryGuard::new(format!("http://{addr}/"))
            .expect("canary"),
    );

    let mut section = provider_section(&public_key, &account_hash);
    section.purposes = vec![SignPurpose::StateRoot];
    section.keys[0].purposes = vec![SignPurpose::StateRoot];
    let provider = Arc::new(GuardedSignerProvider::new(
        WalletSignerProvider::new(wallet, &section).expect("provider"),
        Some(Arc::clone(&watermark)),
        Some(canary),
    ));
    let key_binding = SigningKeyBinding {
        account: account_hash.clone(),
        purpose: SignPurpose::StateRoot,
        key_ref: KeyRef::new("wallet", "transaction-key", 2),
        public_key: public_key.clone(),
    };
    let key_resolver = Arc::new(SigningKeyResolver::new([key_binding]).expect("resolver"));
    let mut policy = SigningPolicy {
        version: "policy-v1".to_string(),
        key_resolver: (*key_resolver).clone(),
        limits: PolicyLimits {
            max_fee_units: 100,
            quota_limit_units: 100,
            quota_window_ms: 60_000,
        },
        ..SigningPolicy::default()
    };
    policy
        .principals
        .allow
        .insert(STATE_SIGNING_PRINCIPAL.to_string());
    policy.tenants.allow.insert(NODE_SIGNING_TENANT.to_string());
    policy.networks.allow.insert(860_833_102);
    policy.security_levels.allow.insert(SecurityLevel::Software);
    policy.purposes.allow.insert(SignPurpose::StateRoot);
    let key_ref = KeyRef::new("wallet", "transaction-key", 2);
    policy.keys.allow.insert(key_ref.selector());
    policy.accounts.allow.insert(account_hash.clone());
    policy
        .authorizations
        .allow
        .insert(SigningPolicy::authorization_selector(
            STATE_SIGNING_PRINCIPAL,
            NODE_SIGNING_TENANT,
            &key_ref,
            860_833_102,
            &SignPurpose::StateRoot,
            &SignPurpose::StateRoot.required_scope(),
        ));
    let mut registry = SignerProviderRegistry::new();
    registry.register(provider).expect("register");
    let store: Arc<dyn SigningStore> =
        Arc::new(DurableSigningStore::open(dir.path().join("store.jsonl")).expect("store"));
    let service: Arc<dyn SignerService> = Arc::new(DefaultSignerService::with_registry(
        Arc::new(registry),
        store,
        Arc::new(policy),
    ));
    let client = TrustedSignerClient::new(
        service,
        "wallet".to_string(),
        "policy-v1".to_string(),
        Duration::from_secs(5),
        AuthenticatedContext {
            schema_version: SIGNING_SCHEMA_VERSION,
            principal: STATE_SIGNING_PRINCIPAL.to_string(),
            tenant: NODE_SIGNING_TENANT.to_string(),
            authentication_method: "node-local-state-service".to_string(),
            scopes: BTreeSet::from([SignPurpose::StateRoot.required_scope()]),
            claims: BTreeMap::new(),
        },
        key_resolver,
    )
    .expect("client");

    // Missing StateRoot coordinates must fail closed without bypassing the canary.
    let mut req_missing = signing_request(&account_hash);
    req_missing.request_id = "sr-missing".to_string();
    req_missing.purpose = SignPurpose::StateRoot;
    req_missing.idempotency.key = "sr-missing-k".to_string();
    req_missing.idempotency.replay_nonce = "sr-missing-n".to_string();
    let err_missing = client
        .sign(req_missing)
        .await
        .expect_err("must fail closed");
    assert_eq!(err_missing.code, SignErrorCode::InvalidRequest);
    assert!(err_missing.message.contains("root_index"));

    // Transient canary failure must refuse signing WITHOUT consuming the watermark slot.
    let mut req_fail = signing_request(&account_hash);
    req_fail.request_id = "sr-fail".to_string();
    req_fail.purpose = SignPurpose::StateRoot;
    req_fail.idempotency.key = "sr-fail-k".to_string();
    req_fail.idempotency.replay_nonce = "sr-fail-n".to_string();
    req_fail
        .protocol_context
        .fields
        .insert("root_index".to_string(), "12".to_string());
    req_fail.protocol_context.fields.insert(
        "root_hash".to_string(),
        neo_primitives::UInt256::zero().to_string(),
    );
    let err_fail = client.sign(req_fail).await.expect_err("502 must deny");
    assert_eq!(err_fail.code, SignErrorCode::PolicyDenied);
    srv.await.expect("join mock canary");

    // Confirm watermark ledger remained completely empty after failed canary check.
    let contents = std::fs::read_to_string(&wm_path).unwrap_or_default();
    assert!(contents.is_empty(), "watermark must stay empty: {contents}");
}

#[tokio::test]
async fn guarded_remote_provider_blocks_equivocation_across_reopen() {
    use neo_keystore::signing::ProviderOutcomeProvenance;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubRemoteProvider {
        public_key: Vec<u8>,
        sig: Vec<u8>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl SignerProvider for StubRemoteProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                provider: "remote-stub".to_string(),
                purposes: BTreeSet::from([SignPurpose::Consensus, SignPurpose::StateRoot]),
                canonical_encodings: BTreeSet::from([NEO_SIGN_DATA_ENCODING.to_string()]),
                algorithms: BTreeSet::from([ALGORITHM_ECDSA_P256_SHA256.to_string()]),
                security_level: SecurityLevel::Software,
                outcome_provenance: ProviderOutcomeProvenance::DeterministicLocal,
            }
        }

        async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
            Ok(KeyInfo {
                schema_version: SIGNING_SCHEMA_VERSION,
                key_ref: key_ref.clone(),
                algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
                public_key: self.public_key.clone(),
                security_level: SecurityLevel::Software,
                enabled: true,
                attributes: BTreeMap::new(),
            })
        }

        async fn sign_authorized(
            &self,
            _request: &AuthorizedSignRequest,
        ) -> SignResult<ProviderSignature> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ProviderSignature {
                algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
                signature: self.sig.clone(),
            })
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let wm_path = dir.path().join("remote.watermark.jsonl");
    let key_pair = KeyPair::from_private_key(&[0x33; 32]).expect("key");
    let public_key = key_pair.public_key();
    let contract = neo_wallets::Contract::create_signature_contract(
        key_pair.get_public_key_point().expect("pt"),
    );
    let account_hash = contract.script_hash().to_string();
    let key_ref = KeyRef::new("remote-stub", "k", 1);
    let binding = SigningKeyBinding {
        account: account_hash.clone(),
        purpose: SignPurpose::StateRoot,
        key_ref: key_ref.clone(),
        public_key: public_key.clone(),
    };
    let resolver = Arc::new(SigningKeyResolver::new([binding]).expect("resolver"));
    let mut policy = SigningPolicy {
        version: "policy-v1".to_string(),
        key_resolver: (*resolver).clone(),
        limits: PolicyLimits {
            max_fee_units: 100,
            quota_limit_units: 100,
            quota_window_ms: 60_000,
        },
        ..SigningPolicy::default()
    };
    policy
        .principals
        .allow
        .insert(STATE_SIGNING_PRINCIPAL.to_string());
    policy.tenants.allow.insert(NODE_SIGNING_TENANT.to_string());
    policy.networks.allow.insert(860_833_102);
    policy.security_levels.allow.insert(SecurityLevel::Software);
    policy.purposes.allow.insert(SignPurpose::StateRoot);
    policy.keys.allow.insert(key_ref.selector());
    policy.accounts.allow.insert(account_hash.clone());
    policy
        .authorizations
        .allow
        .insert(SigningPolicy::authorization_selector(
            STATE_SIGNING_PRINCIPAL,
            NODE_SIGNING_TENANT,
            &key_ref,
            860_833_102,
            &SignPurpose::StateRoot,
            &SignPurpose::StateRoot.required_scope(),
        ));

    let make_client = |wm: Arc<DoubleSignGuard>, payload: &[u8]| {
        let sig = key_pair.sign(payload).expect("sign");
        let stub = Arc::new(GuardedSignerProvider::new(
            StubRemoteProvider {
                public_key: public_key.clone(),
                sig,
                calls: AtomicUsize::new(0),
            },
            Some(wm),
            None,
        ));
        let mut reg = SignerProviderRegistry::new();
        reg.register(Arc::clone(&stub) as Arc<dyn SignerProvider>)
            .expect("register");
        let store: Arc<dyn SigningStore> = Arc::new(
            DurableSigningStore::open(dir.path().join(format!("store-{}.jsonl", payload[0])))
                .expect("store"),
        );
        let svc: Arc<dyn SignerService> = Arc::new(DefaultSignerService::with_registry(
            Arc::new(reg),
            store,
            Arc::new(policy.clone()),
        ));
        let client = TrustedSignerClient::new(
            svc,
            "remote-stub".to_string(),
            "policy-v1".to_string(),
            Duration::from_secs(5),
            AuthenticatedContext {
                schema_version: SIGNING_SCHEMA_VERSION,
                principal: STATE_SIGNING_PRINCIPAL.to_string(),
                tenant: NODE_SIGNING_TENANT.to_string(),
                authentication_method: "node-local-state-service".to_string(),
                scopes: BTreeSet::from([SignPurpose::StateRoot.required_scope()]),
                claims: BTreeMap::new(),
            },
            Arc::clone(&resolver),
        )
        .expect("client");
        (client, stub)
    };

    let make_sr_req = |id: &str, bytes: Vec<u8>| {
        let mut req = signing_request(&account_hash);
        req.request_id = id.to_string();
        req.purpose = SignPurpose::StateRoot;
        req.key_ref = key_ref.clone();
        req.payload = SignPayload::Canonical {
            encoding: NEO_SIGN_DATA_ENCODING.to_string(),
            bytes,
        };
        req.idempotency.key = format!("{id}-k");
        req.idempotency.replay_nonce = format!("{id}-n");
        req.protocol_context
            .fields
            .insert("root_index".to_string(), "42".to_string());
        req
    };

    let wm1 = Arc::new(DoubleSignGuard::open(&wm_path).expect("open wm1"));
    let (client1, stub1) = make_client(wm1, &[1, 2, 3]);
    client1
        .sign(make_sr_req("sr-1", vec![1, 2, 3]))
        .await
        .expect("first remote signature succeeds");
    assert_eq!(stub1.inner.calls.load(Ordering::SeqCst), 1);

    // Reopen watermark ledger to simulate process restart, then attempt conflicting root at height 42.
    drop(client1);
    assert!(DoubleSignGuard::open(&wm_path).is_err());
    drop(stub1);
    let wm2 = Arc::new(DoubleSignGuard::open(&wm_path).expect("reopen wm2"));
    let (client2, stub2) = make_client(wm2, &[9, 9, 9]);
    let err = client2
        .sign(make_sr_req("sr-2", vec![9, 9, 9]))
        .await
        .expect_err("conflicting remote StateRoot must be blocked by watermark guard");
    assert_eq!(err.code, SignErrorCode::PolicyDenied);
    assert_eq!(
        stub2.inner.calls.load(Ordering::SeqCst),
        0,
        "remote backend must never be called on watermark violation"
    );
}

#[cfg(feature = "tss")]
#[test]
fn remote_tss_provider_fails_closed_on_misconfiguration() {
    use neo_keystore::signing::{RemoteTssSection, TssPartyEndpointSection};

    let base_provider = || {
        let mut p = provider_section(&[2; 33], &UInt160::zero().to_string());
        p.id = "tss-quorum".to_string();
        p.kind = SignerProviderKind::RemoteTss;
        p.security_level = Some(SecurityLevel::Software);
        p.tss = Some(RemoteTssSection {
            threshold: 2,
            share_count: 3,
            party_endpoints: vec![
                TssPartyEndpointSection {
                    party_index: 1,
                    endpoint: "https://p1.example/".to_string(),
                },
                TssPartyEndpointSection {
                    party_index: 2,
                    endpoint: "https://p2.example/".to_string(),
                },
            ],
            ca_certificate_path: "nonexistent-ca.pem".to_string(),
            client_certificate_path: "nonexistent-client.pem".to_string(),
            client_private_key_path: "nonexistent-key.pem".to_string(),
            normalize_low_s: true,
        });
        p
    };

    // 1. Overclaiming HardwareTee without per-party attestation must fail closed.
    let mut bad_level = base_provider();
    bad_level.security_level = Some(SecurityLevel::HardwareTee);
    assert!(
        build_remote_tss_provider(&bad_level, 860_833_102)
            .unwrap_err()
            .to_string()
            .contains("software")
    );

    // 2. Non-HTTPS party endpoint must fail closed.
    let mut bad_scheme = base_provider();
    bad_scheme.tss.as_mut().unwrap().party_endpoints[0].endpoint = "http://p1.example/".to_string();
    assert!(
        build_remote_tss_provider(&bad_scheme, 860_833_102)
            .unwrap_err()
            .to_string()
            .contains("HTTPS")
    );

    // 3. Duplicate party_index must fail closed.
    let mut dup_party = base_provider();
    dup_party.tss.as_mut().unwrap().party_endpoints[1].party_index = 1;
    assert!(
        build_remote_tss_provider(&dup_party, 860_833_102)
            .unwrap_err()
            .to_string()
            .contains("duplicate")
    );

    // 4. Multiple key entries must fail closed.
    let mut two_keys = base_provider();
    two_keys.keys.push(two_keys.keys[0].clone());
    assert!(
        build_remote_tss_provider(&two_keys, 860_833_102)
            .unwrap_err()
            .to_string()
            .contains("exactly one")
    );

    // 5. Missing mTLS files must fail closed (never fall back to unpinned TLS).
    assert!(build_remote_tss_provider(&base_provider(), 860_833_102).is_err());

    // 6. Default `RemoteTssSection::normalize_low_s` is `true` for Neo N3 canonical signatures.
    assert!(RemoteTssSection::default().normalize_low_s);
}

#[cfg(not(feature = "tss"))]
#[test]
fn remote_tss_provider_refuses_fallback_without_tss_feature() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut p = provider_section(&[2; 33], &UInt160::zero().to_string());
    p.kind = SignerProviderKind::RemoteTss;
    let mut cfg = service_section(p, &dir.path().join("journal").to_string_lossy());
    cfg.required_security_level = Some(SecurityLevel::Software);
    let err = initialize_signer_service(Some(&cfg), 860_833_102, None, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("remote_tss") && err.contains("tss"));
}

#[test]
fn watermark_slot_for_consensus_phases_preserves_liveness() {
    let make_fields = |phase: &str| {
        BTreeMap::from([
            ("block_height".to_string(), "100".to_string()),
            ("view_number".to_string(), "0".to_string()),
            ("phase".to_string(), phase.to_string()),
        ])
    };

    for locked in [
        "prepare_request",
        "prepare_response",
        "commit_block",
        "commit_envelope",
    ] {
        assert!(
            watermark_slot_for_fields(860_833_102, &SignPurpose::Consensus, &make_fields(locked))
                .is_some(),
            "phase '{locked}' must be locked by double-sign watermark"
        );
    }
    for unlocked in ["change_view", "recovery_request", "recovery_message"] {
        assert!(
            watermark_slot_for_fields(860_833_102, &SignPurpose::Consensus, &make_fields(unlocked))
                .is_none(),
            "phase '{unlocked}' must NOT be locked (preserves dBFT liveness)"
        );
    }
}

#[cfg(feature = "tee")]
#[test]
fn verify_measurement_claims_derives_identity_and_saturates_svn() {
    use neo_keystore::signing::{AttestationExpectations, KeyRef};
    use neo_keystore::tee::providers::{SecurityTier, TeeBackend, TeeMeasurement};

    let binding = [0xab; 32];
    let mut report_data = binding.to_vec();
    report_data.extend_from_slice(&[0u8; 32]);
    let base_expected = |signer: Option<Vec<u8>>, product_id: u16| AttestationExpectations {
        challenge: [1u8; 32],
        challenge_issued_at_unix_ms: 1,
        max_challenge_age_ms: 10_000,
        max_clock_skew_ms: 1_000,
        max_session_age_ms: 60_000,
        service_identity: "svc".to_string(),
        policy_version: "v1".to_string(),
        key_ref: KeyRef {
            schema_version: 1,
            provider: "tee".to_string(),
            key_id: "k".to_string(),
            version: 1,
        },
        measurement: vec![0x11; 32],
        signer_measurement: signer,
        product_id,
        minimum_security_version: 5,
    };
    let make_measurement =
        |backend: TeeBackend, tier: SecurityTier, key: &str, val: &[u8], prod: Option<&str>| {
            let mut secondary = BTreeMap::new();
            if !key.is_empty() {
                secondary.insert(key.to_string(), val.to_vec());
            }
            let mut claims = BTreeMap::new();
            if let Some(p) = prod {
                claims.insert("isv_prod_id".to_string(), p.to_string());
            }
            TeeMeasurement {
                backend,
                security_tier: tier,
                report_data: report_data.clone(),
                primary_measurement: vec![0x11; 32],
                secondary_measurements: secondary,
                debug: false,
                svn: Some(u64::from(u16::MAX) + 1),
                crypto_chain_verified: true,
                timestamp_secs: None,
                raw_evidence: None,
                aux_blob: None,
                platform_claims: claims,
            }
        };

    // IntelSgx derives mrsigner + isv_prod_id and saturates svn.
    let sgx = make_measurement(
        TeeBackend::IntelSgx,
        SecurityTier::HardwareEnclave,
        "mrsigner",
        &[0x22; 32],
        Some("7"),
    );
    let ok = verify_measurement_claims(&sgx, &base_expected(Some(vec![0x22; 32]), 7), binding)
        .expect("valid sgx");
    assert_eq!(ok.signer_measurement, vec![0x22; 32]);
    assert_eq!(ok.product_id, 7);
    assert_eq!(ok.security_version, u16::MAX);
    assert!(
        verify_measurement_claims(&sgx, &base_expected(Some(vec![0x33; 32]), 7), binding).is_err()
    );
    assert!(
        verify_measurement_claims(&sgx, &base_expected(Some(vec![0x22; 32]), 8), binding).is_err()
    );
    let sgx_no_prod = make_measurement(
        TeeBackend::IntelSgx,
        SecurityTier::HardwareEnclave,
        "mrsigner",
        &[0x22; 32],
        None,
    );
    assert!(
        verify_measurement_claims(
            &sgx_no_prod,
            &base_expected(Some(vec![0x22; 32]), 0),
            binding
        )
        .is_err()
    );

    // IntelTdx derives mr_signer_seam and product_id = 0.
    let tdx = make_measurement(
        TeeBackend::IntelTdx,
        SecurityTier::HardwareConfidentialVm,
        "mr_signer_seam",
        &[0x44; 48],
        None,
    );
    let ok_tdx = verify_measurement_claims(&tdx, &base_expected(Some(vec![0x44; 48]), 0), binding)
        .expect("valid tdx");
    assert_eq!(ok_tdx.product_id, 0);
    assert_eq!(ok_tdx.signer_measurement, vec![0x44; 48]);

    // AmdSevSnp derives author_key_digest and product_id = 0.
    let snp = make_measurement(
        TeeBackend::AmdSevSnp,
        SecurityTier::HardwareConfidentialVm,
        "author_key_digest",
        &[0x55; 48],
        None,
    );
    let ok_snp = verify_measurement_claims(&snp, &base_expected(Some(vec![0x55; 48]), 0), binding)
        .expect("valid snp");
    assert_eq!(ok_snp.product_id, 0);
    assert_eq!(ok_snp.signer_measurement, vec![0x55; 48]);

    // AwsNitro has no signer measurement and fails closed when one is pinned.
    let nitro = make_measurement(
        TeeBackend::AwsNitro,
        SecurityTier::HardwareEnclave,
        "",
        &[],
        None,
    );
    assert!(
        verify_measurement_claims(&nitro, &base_expected(Some(vec![0x66; 32]), 0), binding)
            .is_err()
    );
    let ok_nitro = verify_measurement_claims(&nitro, &base_expected(None, 0), binding)
        .expect("nitro without signer pin");
    assert!(ok_nitro.signer_measurement.is_empty());
}
