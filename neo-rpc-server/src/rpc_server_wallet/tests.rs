#![allow(dead_code, unused_imports)]

use super::prepared::{PreparedTransaction, authorization_json};
use super::signing::signature_contract_pubkey;
use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use crate::test_support::{
    build_signed_transaction_custom, find_handler, mint_gas, persist_transaction_record,
    test_system,
};
use neo_cryptography::{Base64, ECPoint, Secp256r1Crypto};
use neo_execution::helper::Helper as ContractHelper;
use neo_execution::native::LedgerContract;
use neo_keystore::signing::{
    AuthenticatedContext, KeyRef, SignRequest, SignerService, SigningKeyBinding, SigningKeyResolver,
};
use neo_primitives::UInt256;
use neo_primitives::VerifyResult;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::witness::Witness;
use neo_storage::{StorageItem, StorageKey};
use neo_wallets::SignatureAddOutcome;
use num_bigint::BigInt;
use std::fs;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::{Handle, Runtime};

mod part_1;
mod part_2;
mod part_3;
mod part_4;

/// Synthetic passphrase for wallet round-trip tests, composed at runtime so
/// no credential-shaped literal appears in source. The value is arbitrary and
/// never used outside these tests.
pub(super) fn test_passphrase() -> &'static str {
    static PASSPHRASE: OnceLock<String> = OnceLock::new();
    PASSPHRASE
        .get_or_init(|| format!("{}-{}", "wallet", "fixture"))
        .as_str()
}

/// Asserts that a failure surfaced through the R-10 sanitized internal error
/// envelope: the generic JSON-RPC message plus a correlation reference, and no
/// trace of the underlying `leaked_detail` in anything the client can read.
pub(super) fn assert_sanitized_internal_error(
    error: &crate::rpc_error::RpcError,
    leaked_detail: &str,
) {
    assert_eq!(error.code(), RpcError::internal_server_error().code());
    let data = error.data().expect("correlation reference payload");
    let reference = data
        .strip_prefix("Internal error. Reference: ")
        .unwrap_or_else(|| panic!("unexpected sanitized payload: {data}"));
    assert!(
        reference.len() >= 8 && reference.chars().all(|c| c.is_ascii_hexdigit()),
        "correlation reference must be an opaque hex token: {reference}"
    );
    assert!(
        !error.to_string().contains(leaked_detail),
        "internal detail leaked to the client: {error}"
    );
}

pub(super) struct RecordingSignerService {
    pub(super) private_key: [u8; 32],
    pub(super) expected_key_ref: KeyRef,
    pub(super) requests: Mutex<Vec<(SignRequest, AuthenticatedContext)>>,
    pub(super) resume_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl SignerService for RecordingSignerService {
    async fn sign(
        &self,
        request: SignRequest,
        context: AuthenticatedContext,
    ) -> neo_keystore::signing::SignResult<SignResponse> {
        let request_digest = request.binding_digest(&context)?;
        self.requests
            .lock()
            .expect("recording signer lock")
            .push((request.clone(), context));
        if request.key_ref != self.expected_key_ref {
            return Err(neo_keystore::signing::SignError::new(
                neo_keystore::signing::SignErrorCode::KeyNotFound,
                "RPC signer key version is not registered",
            ));
        }
        let signed_digest = request.payload.signing_digest();
        let bytes = request.payload.canonical_bytes().ok_or_else(|| {
            neo_keystore::signing::SignError::new(
                neo_keystore::signing::SignErrorCode::InvalidRequest,
                "test RPC signer requires canonical bytes",
            )
        })?;
        let key_pair = KeyPair::from_private_key(&self.private_key).map_err(|error| {
            neo_keystore::signing::SignError::new(
                neo_keystore::signing::SignErrorCode::ProviderFailure,
                error.to_string(),
            )
        })?;
        let signature = key_pair.sign(bytes).map_err(|error| {
            neo_keystore::signing::SignError::new(
                neo_keystore::signing::SignErrorCode::ProviderFailure,
                error.to_string(),
            )
        })?;
        Ok(SignResponse {
            schema_version: SIGNING_SCHEMA_VERSION,
            request_id: request.request_id,
            key_ref: request.key_ref,
            algorithm: neo_keystore::signing::ALGORITHM_ECDSA_P256_SHA256.to_string(),
            signature,
            signed_digest,
            request_digest,
            policy_version: request.policy_version,
            completed_at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time")
                .as_millis()
                .min(i64::MAX as u128) as i64,
            idempotent_replay: false,
        })
    }

    async fn resume_or_start(
        &self,
        operation_id: &str,
        frozen_intent: FrozenSignIntent,
        context: AuthenticatedContext,
        request_timeout: Duration,
    ) -> neo_keystore::signing::SignResult<SignResponse> {
        self.resume_calls.fetch_add(1, Ordering::SeqCst);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| {
                neo_keystore::signing::SignError::new(
                    neo_keystore::signing::SignErrorCode::ProviderFailure,
                    error.to_string(),
                )
            })?
            .as_millis()
            .min(i64::MAX as u128) as i64;
        let timeout = request_timeout.as_millis().min(i64::MAX as u128) as i64;
        self.sign(
            frozen_intent.into_request(operation_id, now.saturating_add(timeout))?,
            context,
        )
        .await
    }
}

pub(super) fn transaction_key_resolver(account: UInt160) -> Arc<SigningKeyResolver> {
    transaction_key_resolver_for(account, KeyRef::new("rpc-hsm", "rpc-key-v2", 2))
}

pub(super) fn transaction_key_resolver_for(
    account: UInt160,
    key_ref: KeyRef,
) -> Arc<SigningKeyResolver> {
    let key_pair = KeyPair::from_private_key(&[0x11u8; 32]).expect("test keypair");
    Arc::new(
        SigningKeyResolver::new([SigningKeyBinding {
            account: account.to_string(),
            purpose: SignPurpose::Transaction,
            key_ref,
            public_key: key_pair.public_key(),
        }])
        .expect("transaction key resolver"),
    )
}

pub(super) fn temp_wallet_path() -> String {
    static NEXT_PATH_ID: AtomicU64 = AtomicU64::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("timestamp")
        .as_nanos();
    let path_id = NEXT_PATH_ID.fetch_add(1, Ordering::Relaxed);
    // Keep fixtures under CWD so openwallet path jail (audit A08) accepts them.
    // The counter prevents same-clock-tick collisions between parallel tests.
    let dir = std::env::current_dir()
        .expect("cwd")
        .join("target")
        .join("rpc-wallet-tests");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("rpc_wallet_{nanos}_{path_id}.json"))
        .to_string_lossy()
        .to_string()
}

#[allow(clippy::unused_async)]
pub(super) async fn create_wallet_file(password: &str) -> (String, KeyPair, String) {
    let settings = Arc::new(ProtocolSettings::default());
    let path = temp_wallet_path();
    let wallet = Nep6Wallet::create(
        Some("rpc-wallet".to_string()),
        Some(path.clone()),
        settings.clone(),
    );
    let keypair = KeyPair::from_private_key(&[0x11u8; 32]).expect("keypair");
    let nep2 = keypair
        .to_nep2(password, settings.address_version)
        .expect("nep2");
    wallet.unlock(password).expect("unlock wallet");
    wallet.import_nep2(&nep2, password).expect("import nep2");
    wallet.save().expect("persist wallet");
    let address = WalletHelper::to_address(&keypair.get_script_hash(), settings.address_version);
    (path, keypair, address)
}

pub(super) fn make_authenticated_server() -> RpcServer {
    make_authenticated_server_with_max_fee(RpcServerConfig::default().max_fee)
}

pub(super) fn authenticated_config() -> RpcServerConfig {
    RpcServerConfig {
        rpc_user: "user".to_string(),
        rpc_pass: "pass".to_string().into(),
        ..Default::default()
    }
}

pub(super) fn authenticated_config_with_max_fee(max_fee: i64) -> RpcServerConfig {
    RpcServerConfig {
        max_fee,
        ..authenticated_config()
    }
}

pub(super) fn make_authenticated_server_with_max_fee(max_fee: i64) -> RpcServer {
    let system = if Handle::try_current().is_ok() {
        test_system()
    } else {
        let rt = Runtime::new().expect("runtime");
        let system = rt.block_on(async { test_system() });
        drop(rt);
        system
    };
    let config = authenticated_config_with_max_fee(max_fee);
    RpcServer::new(system, config)
}

pub(super) fn unsigned_wallet_transaction(
    server: &RpcServer,
    signer: UInt160,
    network_fee: i64,
    script: Vec<u8>,
) -> Transaction {
    let snapshot = server.system().store_cache();
    let current_height = LedgerContract::new()
        .current_index(&snapshot)
        .expect("current height");
    let mut tx = Transaction::new();
    tx.set_nonce(0x0102_0304);
    tx.set_system_fee(0);
    tx.set_network_fee(network_fee);
    tx.set_valid_until_block(
        current_height.saturating_add(
            server
                .system()
                .max_valid_until_block_increment()
                .expect("max valid until"),
        ),
    );
    tx.set_signers(vec![Signer::new(signer, WitnessScope::GLOBAL)]);
    tx.set_script(script);
    tx
}

pub(super) fn seed_ledger_current_index(
    store: &mut neo_storage::persistence::StoreCache,
    index: u32,
) {
    const PREFIX_CURRENT_BLOCK: u8 = 0x0c;
    let mut bytes = UInt256::zero().to_bytes().clone();
    bytes.extend_from_slice(&index.to_le_bytes());
    store.add(
        StorageKey::new(LedgerContract::ID, vec![PREFIX_CURRENT_BLOCK]),
        StorageItem::from_bytes(bytes),
    );
}
