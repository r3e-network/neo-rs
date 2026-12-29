use super::header::{
    HEADER_VERIFY_GAS, validate_header_against_previous, verify_header, verify_header_after,
    verify_header_after_with_cache, verify_header_after_with_fee_and_cache,
    verify_header_with_cache, verify_header_witness_against_hash,
};
use super::header_cache::HeaderCache;
use super::rules::MIN_TIMESTAMP_MS;
use crate::{LedgerContract, trimmed_block::TrimmedBlock};
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, Serializable};
use neo_protocol::payloads::Header;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness;
use neo_storage::persistence::StoreCache;
use neo_storage::persistence::providers::memory_store::MemoryStore;
use neo_storage::persistence::store::Store;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::OpCode;
use rayon::prelude::*;
use std::sync::Arc;

const LEDGER_CONTRACT_ID: i32 = -4;

fn sample_witness() -> Witness {
    Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSH1.byte()])
}

fn sample_settings() -> ProtocolSettings {
    let mut settings = ProtocolSettings::default_settings();
    settings.validators_count = 7;
    settings
}

fn insert_trimmed_block(store_cache: &mut StoreCache, header: &Header, block_hash: UInt256) {
    let ledger_witness = Witness::new_with_scripts(
        header.witness.invocation_script().to_vec(),
        header.witness.verification_script().to_vec(),
    );
    let ledger_header = Header::from_parts(
        header.version(),
        *header.prev_hash(),
        *header.merkle_root(),
        header.timestamp(),
        header.nonce(),
        header.index(),
        header.primary_index(),
        *header.next_consensus(),
        ledger_witness,
        None,
    );
    let trimmed = TrimmedBlock::create(ledger_header, Vec::new());
    let mut writer = BinaryWriter::new();
    Serializable::serialize(&trimmed, &mut writer).expect("serialize trimmed block");
    let payload = writer.into_bytes();
    let mut key = Vec::with_capacity(1 + block_hash.to_bytes().len());
    key.push(5); // PREFIX_BLOCK
    key.extend_from_slice(&block_hash.to_bytes());
    store_cache.add(
        StorageKey::new(LEDGER_CONTRACT_ID, key),
        StorageItem::from_bytes(payload),
    );
}

#[test]
fn verify_with_cache_succeeds_for_sequential_header() {
    let mut prev_header = Header::new();
    prev_header.set_version(0);
    prev_header.set_index(0);
    prev_header.set_timestamp(MIN_TIMESTAMP_MS + 1_000);
    prev_header.set_primary_index(0);
    let deterministic_witness =
        Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSHT.byte(), OpCode::RET.byte()]);
    let consensus = deterministic_witness.script_hash();
    prev_header.witness = deterministic_witness.clone();
    prev_header.set_next_consensus(consensus);
    let prev_clone = prev_header.clone();
    let prev_hash = prev_clone.hash();
    let cache = HeaderCache::new();
    cache.add(prev_header.clone());
    let mut header = Header::new();
    header.set_version(0);
    header.set_prev_hash(prev_hash);
    header.set_index(1);
    header.set_timestamp(MIN_TIMESTAMP_MS + 2_000);
    header.set_primary_index(0);
    header.witness = deterministic_witness;
    let settings = sample_settings();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let store_cache = StoreCache::new_from_store(store, false);
    assert!(verify_header_with_cache(
        &header,
        &settings,
        &store_cache,
        &cache
    ));
}

#[test]
fn verify_with_cache_rejects_when_timestamp_not_increasing() {
    let mut prev_header = Header::new();
    prev_header.set_version(0);
    prev_header.set_index(10);
    prev_header.set_timestamp(MIN_TIMESTAMP_MS + 5_000);
    prev_header.set_primary_index(0);
    let prev_witness = sample_witness();
    let consensus = prev_witness.script_hash();
    prev_header.witness = prev_witness;
    prev_header.set_next_consensus(consensus);
    let prev_clone = prev_header.clone();
    let prev_hash = prev_clone.hash();
    let cache = HeaderCache::new();
    cache.add(prev_header.clone());
    let mut header = Header::new();
    header.set_version(0);
    header.set_prev_hash(prev_hash);
    header.set_index(11);
    header.set_timestamp(MIN_TIMESTAMP_MS + 5_000); // not strictly greater
    header.set_primary_index(0);
    header.witness = sample_witness();
    let settings = sample_settings();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let store_cache = StoreCache::new_from_store(store, true);
    assert!(!verify_header_with_cache(
        &header,
        &settings,
        &store_cache,
        &cache
    ));
}

const TRUE_WITNESS_SCRIPT: [u8; 2] = [OpCode::PUSHT.byte(), OpCode::RET.byte()];

/// A header that follows `prev` and whose witness is accepted by the script
/// hash every header of this chain announces as its next consensus.
fn linked_header(prev: &mut Header) -> Header {
    let mut header = Header::new();
    header.set_version(0);
    header.set_prev_hash(prev.hash());
    header.set_index(prev.index() + 1);
    header.set_timestamp(prev.timestamp() + 1_000);
    header.set_primary_index(0);
    header.witness = Witness::new_with_scripts(Vec::new(), TRUE_WITNESS_SCRIPT.to_vec());
    header.set_next_consensus(header.witness.script_hash());
    header
}

fn chain_root() -> Header {
    let mut root = Header::new();
    root.set_version(0);
    root.set_index(30);
    root.set_timestamp(MIN_TIMESTAMP_MS + 30_000);
    root.set_primary_index(0);
    root.witness = Witness::new_with_scripts(Vec::new(), TRUE_WITNESS_SCRIPT.to_vec());
    root.set_next_consensus(root.witness.script_hash());
    root
}

fn empty_store_cache() -> StoreCache {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    StoreCache::new_from_store(store, false)
}

#[test]
fn verify_header_after_matches_the_cache_path() {
    let mut root = chain_root();
    let first = linked_header(&mut root);
    let cache = HeaderCache::new();
    cache.add(root.clone());
    let settings = sample_settings();
    let store_cache = empty_store_cache();

    assert!(verify_header_after(&root, &first, &settings, &store_cache));
    assert!(verify_header_with_cache(
        &first,
        &settings,
        &store_cache,
        &cache
    ));

    // A header that skips its predecessor is rejected for the same reason on
    // both paths, whether or not its own witness would be accepted.
    let mut skipped = first.clone();
    skipped.set_index(first.index() + 1);
    assert!(!verify_header_after(
        &root,
        &skipped,
        &settings,
        &store_cache
    ));
    assert!(!verify_header_with_cache(
        &skipped,
        &settings,
        &store_cache,
        &cache
    ));
}

#[test]
fn verify_header_after_checks_the_header_itself() {
    let mut root = chain_root();
    let mut header = linked_header(&mut root);
    header.set_primary_index(7);
    let settings = sample_settings();

    // The primary index is checked before the link to the predecessor, so a
    // caller that verifies a run without the cache gets the same verdict.
    assert!(!verify_header_after(
        &root,
        &header,
        &settings,
        &empty_store_cache()
    ));
}

#[test]
fn verify_header_after_verifies_a_run_from_shared_references() {
    let mut root = chain_root();
    let mut run: Vec<Header> = Vec::new();
    for _ in 0..24 {
        let header = linked_header(run.last_mut().unwrap_or(&mut root));
        run.push(header);
    }
    let settings = sample_settings();
    let store_cache = empty_store_cache();

    // Each thread sees the run, the settings and the store through shared
    // references only.
    let verdicts: Vec<bool> = run
        .par_iter()
        .enumerate()
        .map(|(position, header)| {
            let previous = match position {
                0 => &root,
                other => &run[other - 1],
            };
            verify_header_after(previous, header, &settings, &store_cache)
        })
        .collect();
    assert_eq!(verdicts, vec![true; run.len()]);

    // Every header still fails against a predecessor it does not follow.
    assert!(!verify_header_after(
        &root,
        &run[1],
        &settings,
        &store_cache
    ));
}

#[test]
fn verify_uses_persisted_state_when_cache_empty() {
    let mut prev_header = Header::new();
    prev_header.set_version(0);
    prev_header.set_index(20);
    prev_header.set_timestamp(MIN_TIMESTAMP_MS + 7_500);
    prev_header.set_primary_index(0);
    let prev_witness = sample_witness();
    let consensus = prev_witness.script_hash();
    prev_header.witness = prev_witness;
    prev_header.set_next_consensus(consensus);
    let prev_clone = prev_header.clone();
    let prev_hash = prev_clone.hash();
    let mut header = Header::new();
    header.set_version(0);
    header.set_prev_hash(prev_hash);
    header.set_index(21);
    header.set_timestamp(MIN_TIMESTAMP_MS + 8_000);
    header.set_primary_index(0);
    header.witness = sample_witness();
    let settings = sample_settings();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut store_cache = StoreCache::new_from_store(store, false);
    insert_trimmed_block(&mut store_cache, &prev_header, prev_hash);
    let ledger = LedgerContract::new();
    let prev_trimmed = ledger
        .get_trimmed_block(&store_cache, &prev_hash)
        .expect("trimmed block lookup")
        .expect("trimmed block should exist");
    let validation = validate_header_against_previous(
        &header,
        &settings,
        prev_trimmed.index(),
        &prev_trimmed.hash(),
        prev_trimmed.header.timestamp(),
    );
    assert!(
        validation.is_ok(),
        "validation failed: {:?}",
        validation.err()
    );
    let verified = verify_header_witness_against_hash(
        &header,
        &settings,
        store_cache.data_cache(),
        prev_trimmed.header.next_consensus(),
        &header.witness,
        HEADER_VERIFY_GAS,
    );
    assert!(verified);
    assert!(verify_header(&header, &settings, &store_cache));
}

/// Prints where the time of one consensus-node header witness goes.
///
/// `cargo test --release -p neo-ledger --lib bench_header_witness -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_header_witness_verification() {
    use super::resolver::LedgerWitnessHashResolver;
    use crate::composition::standard_native_services;
    use crate::helper::Helper;
    use neo_cryptography::{Crypto, ECCurve, ECPoint, Secp256r1Crypto};
    use neo_primitives::UInt160;
    use std::time::Instant;

    fn time(label: &str, iterations: usize, mut operation: impl FnMut()) {
        let started = Instant::now();
        for _ in 0..iterations {
            operation();
        }
        let micros = started.elapsed().as_secs_f64() / iterations as f64 * 1e6;
        println!("{label}: {micros:.1} us");
    }

    const KEYS: usize = 7;
    let mut pairs: Vec<([u8; 32], Vec<u8>)> = (0..KEYS)
        .map(|_| {
            let private_key = Secp256r1Crypto::generate_private_key();
            let public_key =
                Secp256r1Crypto::derive_public_key(&private_key).expect("derive public key");
            (*private_key, public_key)
        })
        .collect();
    pairs.sort_by(|left, right| left.1.cmp(&right.1));
    let public_keys: Vec<Vec<u8>> = pairs.iter().map(|(_, key)| key.clone()).collect();
    let verification_script = Helper::multi_sig_redeem_script(1, &public_keys);
    let consensus = UInt160::from_script(&verification_script);
    let settings = sample_settings();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let store_cache = StoreCache::new_from_store(store, false);

    let build_header = |signer: usize| {
        let mut header = Header::new();
        header.set_version(0);
        header.set_index(1);
        header.set_timestamp(MIN_TIMESTAMP_MS + 2_000);
        header.set_primary_index(0);
        header.set_next_consensus(consensus);
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&settings.network.to_le_bytes());
        sign_data.extend_from_slice(&header.hash().to_bytes());
        let signature =
            Secp256r1Crypto::sign_prehash(&Crypto::sha256(&sign_data), &pairs[signer].0)
                .expect("sign header");
        let mut invocation = Vec::with_capacity(66);
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(64);
        invocation.extend_from_slice(&signature);
        header.witness = Witness::new_with_scripts(invocation, verification_script.clone());
        header
    };

    let headers: Vec<Header> = (0..KEYS).map(build_header).collect();
    for (slot, header) in headers.iter().enumerate() {
        assert!(
            verify_header_witness_against_hash(
                header,
                &settings,
                store_cache.data_cache(),
                &consensus,
                &header.witness,
                HEADER_VERIFY_GAS,
            ),
            "header signed by key slot {slot} must verify through the engine"
        );
    }

    let digest = Crypto::sha256(b"bench");
    let signature = [7u8; 64];
    time("ecdsa verify (random signature)", 2_000, || {
        let _ = Secp256r1Crypto::verify_prehash(&digest, &signature, &public_keys[0]);
    });
    time("public key decode", 20_000, || {
        let _ = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &public_keys[0]);
    });
    time("multisig script parse", 20_000, || {
        let _ = Helper::parse_multi_sig_contract_full(&verification_script);
    });
    time("witness script hash", 20_000, || {
        let _ = headers[0].witness.script_hash();
    });
    time("native registry + engine services", 20_000, || {
        let _ = standard_native_services(Arc::new(LedgerWitnessHashResolver));
    });
    for (slot, header) in headers.iter().enumerate() {
        time(
            &format!("engine path, signer at key slot {slot}"),
            500,
            || {
                let _ = verify_header_witness_against_hash(
                    header,
                    &settings,
                    store_cache.data_cache(),
                    &consensus,
                    &header.witness,
                    HEADER_VERIFY_GAS,
                );
            },
        );
    }
}

#[test]
fn header_multisig_witness_fast_path_checks_signature_hash_and_gas_budget() {
    use crate::helper::Helper;
    use neo_cryptography::{Crypto, ECCurve, ECPoint, Secp256r1Crypto};
    use neo_primitives::UInt160;

    const KEYS: usize = 4;
    let mut pairs: Vec<([u8; 32], ECPoint, Vec<u8>)> = (0..KEYS)
        .map(|_| {
            let private_key = Secp256r1Crypto::generate_private_key();
            let public_key =
                Secp256r1Crypto::derive_public_key(&private_key).expect("derive public key");
            let point = ECPoint::decode(&public_key, ECCurve::Secp256r1).expect("ecpoint");
            (*private_key, point, public_key)
        })
        .collect();
    pairs.sort_by(|left, right| left.1.cmp(&right.1));
    let public_keys: Vec<Vec<u8>> = pairs.iter().map(|(_, _, key)| key.clone()).collect();
    let verification_script = Helper::multi_sig_redeem_script(3, &public_keys);
    let consensus = UInt160::from_script(&verification_script);
    let settings = sample_settings();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let store_cache = StoreCache::new_from_store(store, false);

    let mut header = Header::new();
    header.set_version(0);
    header.set_index(1);
    header.set_timestamp(MIN_TIMESTAMP_MS + 2_000);
    header.set_primary_index(0);
    header.set_next_consensus(consensus);

    let mut sign_data = Vec::with_capacity(36);
    sign_data.extend_from_slice(&settings.network.to_le_bytes());
    sign_data.extend_from_slice(&header.hash().to_bytes());
    let digest = Crypto::sha256(&sign_data);

    let mut invocation = Vec::new();
    for slot in [1, 2, 3] {
        let sig = Secp256r1Crypto::sign_prehash(&digest, &pairs[slot].0).expect("sign header");
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(64);
        invocation.extend_from_slice(&sig);
    }
    header.witness = Witness::new_with_scripts(invocation, verification_script);

    assert!(verify_header_witness_against_hash(
        &header,
        &settings,
        store_cache.data_cache(),
        &consensus,
        &header.witness,
        HEADER_VERIFY_GAS,
    ));
    // Insufficient gas budget must fail just like the VM path.
    assert!(!verify_header_witness_against_hash(
        &header,
        &settings,
        store_cache.data_cache(),
        &consensus,
        &header.witness,
        1,
    ));
    // Mismatched target script hash must fail.
    assert!(!verify_header_witness_against_hash(
        &header,
        &settings,
        store_cache.data_cache(),
        &UInt160::zero(),
        &header.witness,
        HEADER_VERIFY_GAS,
    ));
    // Corrupted signature must fail.
    let mut bad_witness = header.witness.clone();
    let mut bad_inv = bad_witness.invocation_script().to_vec();
    bad_inv[10] ^= 0xff;
    bad_witness = Witness::new_with_scripts(bad_inv, bad_witness.verification_script().to_vec());
    assert!(!verify_header_witness_against_hash(
        &header,
        &settings,
        store_cache.data_cache(),
        &consensus,
        &bad_witness,
        HEADER_VERIFY_GAS,
    ));

    // Native contract target must reject a non-empty verification script even if
    // the script hash happens to match.
    let services = crate::composition::default_native_services();
    let native_hash = services
        .registry
        .all_hashes()
        .into_iter()
        .next()
        .expect("native hash");
    assert!(!verify_header_witness_against_hash(
        &header,
        &settings,
        store_cache.data_cache(),
        &native_hash,
        &header.witness,
        HEADER_VERIFY_GAS,
    ));
}

#[test]
fn header_witness_fee_params_uses_verify_height_at_faun_boundary() {
    use crate::ledger::header_witness_fee_params;
    use crate::{LedgerContract, NativeContract, PolicyContract};
    use neo_protocol::Hardfork;
    use neo_storage::{StorageItem, StorageKey};

    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfFaun, 10);

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut store_cache = StoreCache::new_from_store(store, false);

    // Current block index = 9 (HF_Faun - 1); Policy OnPersist for HF_Faun has not run yet,
    // so Prefix_ExecFeeFactor holds the unscaled pre-Faun value (30).
    // C# Header.Verify runs ApplicationEngine.Create(Verification) with persistingIndex = 10,
    // which reads GetExecPicoFeeFactor = 30 (NOT 30 * 10_000).
    let current_block_key = StorageKey::new(LedgerContract::new().id(), vec![12u8]);
    let mut current_block_val = Vec::with_capacity(36);
    current_block_val.extend_from_slice(&[0u8; 32]);
    current_block_val.extend_from_slice(&9u32.to_le_bytes());
    store_cache.add(
        current_block_key,
        StorageItem::from_bytes(current_block_val),
    );

    let exec_fee_key = StorageKey::new(PolicyContract::new().id(), vec![18u8]);
    store_cache.add(exec_fee_key, StorageItem::from_bytes(vec![30u8]));

    let (height, exec_fee_factor) =
        header_witness_fee_params(store_cache.data_cache(), &settings).expect("fee params");
    assert_eq!(height, 9);
    assert_eq!(exec_fee_factor, 30);
}

#[test]
fn header_witness_fee_params_fails_closed_when_genesis_exists_without_pointer() {
    use crate::LedgerContract;
    use crate::ledger::header_witness_fee_params;
    use neo_storage::{StorageItem, StorageKey};

    let settings = ProtocolSettings::default();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut store_cache = StoreCache::new_from_store(store, false);
    let genesis_hash_key = StorageKey::new(LedgerContract::ID, {
        let mut suffix = vec![9u8];
        suffix.extend_from_slice(&0u32.to_be_bytes());
        suffix
    });
    store_cache.add(
        genesis_hash_key,
        StorageItem::from_bytes(UInt256::zero().to_bytes()),
    );

    let err = header_witness_fee_params(store_cache.data_cache(), &settings)
        .expect_err("missing pointer after genesis must fail closed");
    assert!(
        err.to_string().contains("current-block pointer"),
        "unexpected error: {err}"
    );
}

#[test]
fn verify_header_after_with_cache_validates_v1_headers_after_next_consensus_change() {
    use crate::ledger::header_witness_fee_params;

    // Distinct valid strict verification scripts so `LAST_V1_SCRIPT_CACHE` cannot
    // mask missing `HeaderCache` resolution from other tests in this process.
    let committee1_script = vec![
        OpCode::PUSH2.byte(),
        OpCode::DROP.byte(),
        OpCode::PUSHT.byte(),
        OpCode::RET.byte(),
    ];
    let committee2_script = vec![
        OpCode::PUSH3.byte(),
        OpCode::DROP.byte(),
        OpCode::PUSHT.byte(),
        OpCode::RET.byte(),
    ];
    let committee1_witness = Witness::new_with_scripts(Vec::new(), committee1_script);
    let committee2_witness = Witness::new_with_scripts(Vec::new(), committee2_script);
    let committee1_hash = committee1_witness.script_hash();
    let committee2_hash = committee2_witness.script_hash();
    assert_ne!(committee1_hash, committee2_hash);

    let settings = sample_settings();
    // Empty store: none of the headers are persisted yet (headers-first sync).
    let store_cache = empty_store_cache();
    let (fee_height, exec_fee_factor) =
        header_witness_fee_params(store_cache.data_cache(), &settings).expect("fee params");

    // h40 (v0) announces committee1.
    let mut h40 = Header::new();
    h40.set_version(0);
    h40.set_index(40);
    h40.set_timestamp(MIN_TIMESTAMP_MS + 40_000);
    h40.set_primary_index(0);
    h40.set_next_consensus(committee1_hash);
    h40.witness = committee1_witness.clone();

    // h41 (v1, first v1 header after v0) carries committee1 script and switches NextConsensus to committee2.
    let mut h41 = Header::new();
    h41.set_version(1);
    h41.set_prev_hash(h40.hash());
    h41.set_index(41);
    h41.set_timestamp(MIN_TIMESTAMP_MS + 41_000);
    h41.set_primary_index(0);
    h41.set_next_consensus(committee2_hash);
    h41.witness = committee1_witness;

    // h42 (v1) follows the NextConsensus change (h40 != h41), so it MUST carry committee2's script.
    let mut h42 = Header::new();
    h42.set_version(1);
    h42.set_prev_hash(h41.hash());
    h42.set_index(42);
    h42.set_timestamp(MIN_TIMESTAMP_MS + 42_000);
    h42.set_primary_index(0);
    h42.set_next_consensus(committee2_hash);
    h42.witness = committee2_witness;

    // h43 (v1) omits its verification script; its immediate predecessor h42 carries committee2's script.
    let mut h43 = Header::new();
    h43.set_version(1);
    h43.set_prev_hash(h42.hash());
    h43.set_index(43);
    h43.set_timestamp(MIN_TIMESTAMP_MS + 43_000);
    h43.set_primary_index(0);
    h43.set_next_consensus(committee2_hash);
    h43.witness = Witness::new_with_scripts(Vec::new(), Vec::new());

    // h44 (v1) also omits its verification script; resolving committee2's script requires walking
    // backward through `HeaderCache` from h43 -> h42 because nothing is persisted in `store_cache`.
    let mut h44 = Header::new();
    h44.set_version(1);
    h44.set_prev_hash(h43.hash());
    h44.set_index(44);
    h44.set_timestamp(MIN_TIMESTAMP_MS + 44_000);
    h44.set_primary_index(0);
    h44.set_next_consensus(committee2_hash);
    h44.witness = Witness::new_with_scripts(Vec::new(), Vec::new());

    let cache = HeaderCache::new();
    assert!(cache.add(h40.clone()));
    assert!(cache.add(h41.clone()));

    // Without HeaderCache, verifying h42 cannot see h40 (prev_prev) to detect the NextConsensus
    // change and mistakenly rejects the required verification script.
    assert!(!verify_header_after(&h41, &h42, &settings, &store_cache));
    assert!(verify_header_after_with_cache(
        &h41,
        &h42,
        &settings,
        &store_cache,
        Some(&cache),
    ));
    assert!(verify_header_after_with_fee_and_cache(
        &h41,
        &h42,
        &settings,
        &store_cache,
        Some(&cache),
        fee_height,
        exec_fee_factor,
    ));

    // Add h42 (script-carrying) and h43 (scriptless) to HeaderCache only (still unpersisted).
    assert!(cache.add(h42.clone()));
    assert!(cache.add(h43.clone()));

    // Without HeaderCache, verifying h44 cannot walk back from scriptless h43 to h42.
    assert!(!verify_header_after(&h43, &h44, &settings, &store_cache));
    assert!(verify_header_after_with_cache(
        &h43,
        &h44,
        &settings,
        &store_cache,
        Some(&cache),
    ));
    assert!(verify_header_after_with_fee_and_cache(
        &h43,
        &h44,
        &settings,
        &store_cache,
        Some(&cache),
        fee_height,
        exec_fee_factor,
    ));

    // Verify all four v1 headers (h41..=h44) in one parallel batch with only h40 in cache.
    let fresh_cache = HeaderCache::new();
    assert!(fresh_cache.add(h40.clone()));
    let batch = vec![h41.clone(), h42.clone(), h43.clone(), h44.clone()];
    let results = super::verify_header_batch_parallel(
        Some(&h40),
        &batch,
        &settings,
        &store_cache,
        Some(&fresh_cache),
        fee_height,
        exec_fee_factor,
    );
    assert_eq!(results, vec![true, true, true, true]);

    // A tampered h43 (unexpected non-empty verification script) must stop the batch at index 2.
    let mut bad_h43 = h43.clone();
    bad_h43.witness = Witness::new_with_scripts(Vec::new(), vec![0x11]);
    let bad_batch = vec![h41, h42, bad_h43, h44];
    let bad_results = super::verify_header_batch_parallel(
        Some(&h40),
        &bad_batch,
        &settings,
        &store_cache,
        Some(&fresh_cache),
        fee_height,
        exec_fee_factor,
    );
    assert_eq!(bad_results, vec![true, true, false, false]);
}

#[test]
fn test_forged_headers_short_circuit() {
    let settings = ProtocolSettings::default_settings();
    let store_cache = StoreCache::new(Arc::new(MemoryStore::new()));
    let (fee_height, exec_fee_factor) =
        super::header_witness_fee_params(store_cache.data_cache(), &settings).unwrap();
    let genesis = neo_protocol::payloads::Header::default();
    let mut forged = neo_protocol::payloads::Header::default();
    forged.set_index(1);
    forged.set_timestamp(1);
    let mut next = neo_protocol::payloads::Header::default();
    next.set_index(2);
    next.set_timestamp(2);
    let results = super::verify_header_batch_parallel(
        Some(&genesis),
        &[forged, next],
        &settings,
        &store_cache,
        None,
        fee_height,
        exec_fee_factor,
    );
    assert_eq!(results, vec![false, false]);
}
