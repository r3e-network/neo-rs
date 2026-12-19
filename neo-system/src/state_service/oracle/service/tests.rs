#![allow(dead_code, unused_imports)]
//! Unit tests for the Oracle service runtime.
//!
//! The reference implementation's `service/tests/{dedup,response_tx,mod}.rs`
//! are mirrored here as far as the port abstraction allows:
//!
//! - `dedup.rs` is migrated verbatim (behaviour is identical).
//! - `filter_json.rs` lives with its subject in [`crate::state_service::oracle::filter`].
//! - `mod.rs` exercised `neo_signing::TrustedSignerClient` key-binding
//!   resolution; that crate is deliberately *not* a dependency here, so the
//!   equivalent guarantees (fail closed without a signer, delegate exactly
//!   once with the canonical intent, never fall back) are asserted against the
//!   [`OracleSigner`](crate::state_service::oracle::ports::OracleSigner) port instead.
//! - `response_tx.rs` covered the C# fee math inside `create_response_tx`,
//!   which is owned by the host's
//!   [`ResponseTxBuilder`](crate::state_service::oracle::ports::ResponseTxBuilder) implementation.

use super::{OracleService, OracleServiceSettings};
use crate::state_service::oracle::dedup::{DEDUP_CACHE_TTL, FINISHED_CACHE_TTL};
use crate::state_service::oracle::error::OracleServiceError;
use crate::state_service::oracle::ports::{
    OracleSigner, OracleSnapshot, OracleWallet, ResponseTxBuilder, SignatureVerifier,
    SnapshotFactory, TxRelay,
};
use crate::state_service::oracle::request::OracleRequest;

use async_trait::async_trait;
use neo_cryptography::{Crypto, ECCurve, ECPoint, Hex, Secp256r1Crypto};
use neo_primitives::{OracleResponseCode, UInt160, UInt256};
use neo_protocol::payloads::Transaction;
use neo_protocol::protocol_settings::ProtocolSettings;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const TEST_NETWORK: u32 = 0x74_6e_41;

/// Deterministic secp256r1 point derived from a single-byte private key.
fn sample_point(byte: u8) -> ECPoint {
    let mut private_key = [0u8; 32];
    private_key[31] = byte.max(1);
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).expect("derive test key");
    ECPoint::decode_compressed_with_curve(ECCurve::secp256r1(), &public_key)
        .expect("static test key")
}

fn sample_request(id: u64, url: &str) -> OracleRequest {
    OracleRequest::new(
        UInt256::from([id as u8; 32]),
        100_000_000,
        url.to_string(),
        None,
        UInt160::default(),
        "callback".to_string(),
        Vec::new(),
    )
}

/// Configurable in-memory snapshot standing in for the ledger.
#[derive(Clone, Default)]
struct TestSnapshot {
    height: u32,
    oracles: Vec<ECPoint>,
    requests: BTreeMap<u64, OracleRequest>,
    tx_block_index: Option<u32>,
    settings: ProtocolSettings,
}

impl OracleSnapshot for TestSnapshot {
    fn ledger_height(&self) -> u32 {
        self.height
    }

    fn designated_oracles(&self, _height: u32) -> Result<Vec<ECPoint>, OracleServiceError> {
        Ok(self.oracles.clone())
    }

    fn get_request(&self, request_id: u64) -> Result<Option<OracleRequest>, OracleServiceError> {
        Ok(self.requests.get(&request_id).cloned())
    }

    fn get_requests(&self) -> Result<Vec<(u64, OracleRequest)>, OracleServiceError> {
        Ok(self.requests.iter().map(|(k, v)| (*k, v.clone())).collect())
    }

    fn get_requests_by_url(
        &self,
        url: &str,
    ) -> Result<Vec<(u64, OracleRequest)>, OracleServiceError> {
        Ok(self
            .requests
            .iter()
            .filter(|(_, request)| request.url == url)
            .map(|(k, v)| (*k, v.clone()))
            .collect())
    }

    fn transaction_block_index(
        &self,
        _tx_hash: &UInt256,
    ) -> Result<Option<u32>, OracleServiceError> {
        Ok(self.tx_block_index)
    }

    fn max_valid_until_block_increment(&self) -> u32 {
        24
    }

    fn protocol_settings(&self) -> &ProtocolSettings {
        &self.settings
    }

    fn exec_fee_factor_with_decimals(&self) -> i64 {
        // Raw factor 30 with the full decimals applied
        // (C# `Policy.GetExecFeeFactorWithDecimals`).
        30 * neo_execution::application_engine::FEE_FACTOR
    }

    fn fee_per_byte(&self) -> i64 {
        1000
    }
}

#[derive(Clone, Default)]
struct TestSnapshots {
    snapshot: TestSnapshot,
}

impl SnapshotFactory for TestSnapshots {
    type Snapshot = TestSnapshot;

    fn snapshot(&self) -> TestSnapshot {
        self.snapshot.clone()
    }
}

#[derive(Default)]
struct TestWallet {
    accounts: Vec<(UInt160, ECPoint)>,
}

impl OracleWallet for TestWallet {
    fn oracle_accounts(&self, designated_oracles: &[ECPoint]) -> Vec<(UInt160, ECPoint)> {
        self.accounts
            .iter()
            .filter(|&(_, key)| designated_oracles.contains(key))
            .cloned()
            .collect()
    }

    fn oracle_key(&self, _account: &UInt160) -> Option<neo_wallets::KeyPair> {
        None
    }
}

struct TestTxBuilder;

impl ResponseTxBuilder for TestTxBuilder {
    fn build_response_tx(
        &self,
        _snapshot: &dyn OracleSnapshot,
        _request: &OracleRequest,
        _response_id: u64,
        response_code: OracleResponseCode,
        _response_result: Vec<u8>,
        _oracle_nodes: &[ECPoint],
        _network: u32,
        _use_current_height: bool,
    ) -> Result<(Transaction, OracleResponseCode), OracleServiceError> {
        Ok((Transaction::new(), response_code))
    }
}

#[derive(Default)]
struct TestRelay {
    relayed: Mutex<Vec<Transaction>>,
}

impl TxRelay for TestRelay {
    fn relay_transaction(&self, tx: Transaction) -> Result<(), OracleServiceError> {
        self.relayed.lock().expect("relay lock").push(tx);
        Ok(())
    }
}

struct TestVerifier;

impl SignatureVerifier for TestVerifier {
    fn verify(&self, public_key: &ECPoint, message: &[u8], signature: &[u8]) -> bool {
        public_key
            .verify_signature(message, signature)
            .unwrap_or(false)
    }
}

/// Records every signing intent and replays a fixed signature.
struct RecordingSigner {
    calls: Mutex<Vec<RecordedCall>>,
    signature: Vec<u8>,
    call_count: AtomicUsize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCall {
    operation_id: String,
    account: UInt160,
    payload: Vec<u8>,
    protocol: String,
    fields: BTreeMap<String, String>,
}

impl RecordingSigner {
    fn new(signature: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            signature,
            call_count: AtomicUsize::new(0),
        })
    }

    fn recorded(&self) -> Vec<RecordedCall> {
        self.calls.lock().expect("signer lock").clone()
    }
}

#[async_trait]
impl OracleSigner for RecordingSigner {
    async fn sign_payload(
        &self,
        operation_id: String,
        account: UInt160,
        payload: Vec<u8>,
        protocol: &str,
        fields: BTreeMap<String, String>,
    ) -> Result<Vec<u8>, OracleServiceError> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        self.calls.lock().expect("signer lock").push(RecordedCall {
            operation_id,
            account,
            payload,
            protocol: protocol.to_string(),
            fields,
        });
        Ok(self.signature.clone())
    }
}

type TestService = OracleService<
    TestSnapshots,
    TestWallet,
    RecordingSigner,
    TestTxBuilder,
    TestRelay,
    TestVerifier,
>;

fn service(
    settings: OracleServiceSettings,
    snapshot: TestSnapshot,
    relay: Arc<TestRelay>,
) -> TestService {
    OracleService::new(
        settings,
        Arc::new(TestSnapshots { snapshot }),
        Arc::new(TestTxBuilder),
        relay,
        Arc::new(TestVerifier),
    )
    .expect("oracle service")
}

fn test_settings(enable_deduplication: bool) -> OracleServiceSettings {
    OracleServiceSettings {
        network: TEST_NETWORK,
        nodes: Vec::new(),
        enable_deduplication,
        ..Default::default()
    }
}

fn queue_service(request: Option<OracleRequest>, tx_block_index: Option<u32>) -> TestService {
    let mut requests = BTreeMap::new();
    if let Some(request) = request.clone() {
        requests.insert(7, request);
    }
    service(
        test_settings(true),
        TestSnapshot {
            height: 10,
            oracles: vec![sample_point(0x01)],
            requests,
            tx_block_index,
            settings: ProtocolSettings::default(),
        },
        Arc::new(TestRelay::default()),
    )
}

fn oracle_priv_key(byte: u8) -> [u8; 32] {
    let mut key = [0u8; 32];
    key[31] = byte.max(1);
    key
}

fn build_oracle_tx(oracle_nodes: &[ECPoint], valid_until_block: u32, nonce: u32) -> Transaction {
    let threshold = neo_primitives::consensus::required_signatures(oracle_nodes.len());
    let contract = neo_execution::Contract::create_multi_sig_contract(threshold, oracle_nodes);
    let mut tx = Transaction::new();
    tx.set_valid_until_block(valid_until_block);
    tx.set_nonce(nonce);
    tx.set_script(vec![neo_vm::OpCode::RET.byte()]);
    tx.set_signers(vec![neo_protocol::payloads::Signer::new(
        contract.script_hash(),
        neo_primitives::WitnessScope::NONE,
    )]);
    tx.set_witnesses(vec![neo_protocol::witness::Witness::new_with_scripts(
        Vec::new(),
        contract.script,
    )]);
    tx
}

mod part_1;
mod part_2;
