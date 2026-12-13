use super::*;
use crate::config::{SignerKeySection, SignerProviderSection};
use neo_cryptography::Secp256r1Crypto;
use neo_protocol::ProtocolSettings;
use neo_wallets::signing::{IdempotencyInfo, ProtocolContext, SignRequest};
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
    }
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
