use super::*;

#[test]
fn chargable_size_matches_csharp_rules() {
    // New record: key + value.
    assert_eq!(chargable_size(&[0x01, 0, 0, 0, 0, b'k'], 10, None), 16);
    // Shrinking: (value - 1) / 4 + 1.
    assert_eq!(chargable_size(&[1, 2], 4, Some(100)), 1);
    assert_eq!(chargable_size(&[1, 2], 5, Some(100)), 2);
    // Empty value.
    assert_eq!(chargable_size(&[1, 2], 0, Some(100)), 0);
    // Growing from an empty record.
    assert_eq!(chargable_size(&[1, 2], 7, Some(0)), 7);
    // Growing: (charged - 1) / 4 + 1 + growth.
    assert_eq!(chargable_size(&[1, 2], 13, Some(5)), 2 + 8);
}

#[test]
fn record_and_valid_till_suffixes_share_contract_and_key() {
    let record = record_suffix(-12, b"abc");
    assert_eq!(&record[..5], &[PREFIX_RECORD, 0xf4, 0xff, 0xff, 0xff]);
    assert_eq!(&record[5..], b"abc");

    let valid_till = valid_till_suffix(0x0102_0304_0506_0708, &record[1..]);
    assert_eq!(valid_till[0], PREFIX_VALID_TILL);
    assert_eq!(
        &valid_till[1..9],
        &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]
    );
    assert_eq!(&valid_till[9..], &record[1..]);
}

#[test]
fn expired_records_are_not_traceable() {
    let mut record = 1_000u64.to_be_bytes().to_vec();
    record.extend_from_slice(b"value");
    assert_eq!(traceable_valid_till(&record, 1_000), Some(1_000));
    assert_eq!(traceable_valid_till(&record, 1_001), None);
    assert_eq!(traceable_valid_till(&record, 999), Some(1_000));
}

#[test]
fn find_rejects_options_above_u8_and_put_get_enforce_size_bounds_and_empty_value() {
    use crate::contract_state::{ContractState, NefFile};
    use crate::genesis::create_genesis_block;
    use crate::manifest::ContractManifest;
    use neo_primitives::codec::{BinaryWriter, Serializable};
    use neo_primitives::{CallFlags, TriggerType};
    use neo_protocol::{
        ProtocolSettings,
        payloads::{Block, Header},
    };
    use std::sync::Arc;

    let mut settings = ProtocolSettings::mainnet();
    settings.hardforks.insert(Hardfork::HfHuyao, 0);
    let cache = Arc::new(PersistenceDataCache::new(false));
    let genesis = create_genesis_block(&settings);

    let mut on_persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&cache),
        Some(genesis.clone()),
        settings.clone(),
        10_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist");
    on_persist.native_on_persist().expect("native on persist");

    let mut post_persist = ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        Arc::clone(&cache),
        Some(genesis),
        settings.clone(),
        10_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("post persist");
    post_persist
        .native_post_persist()
        .expect("native post persist");

    let caller = UInt160::from([0x22; 20]);
    let contract = ContractState::new(
        1,
        caller,
        NefFile::new(String::new(), vec![0x40]),
        ContractManifest::new("caller".to_string()),
    );
    let mut writer = BinaryWriter::new();
    contract.serialize(&mut writer).expect("serialize contract");
    cache.add(
        StorageKey::new(
            ContractManagement::new().id(),
            ContractManagement::contract_storage_key(&caller),
        ),
        StorageItem::from_bytes(writer.into_bytes()),
    );

    let mut block = Block::new();
    block.header = Header::new();
    block.header.set_index(1);
    block.header.set_timestamp(100);

    let mut engine = ApplicationEngine::new(
        TriggerType::APPLICATION,
        None,
        cache,
        Some(block),
        settings,
        10_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script_with_state(vec![0x40], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(caller);
            state.calling_script_hash = Some(caller);
        })
        .expect("load caller context");

    let temp = TemporaryStorage::new();
    // 256 truncates to 0u8 if unchecked — must fault.
    assert!(
        engine
            .call_native_contract(
                temp.hash(),
                "find",
                &[b"p".to_vec(), BigInt::from(256u32).to_signed_bytes_le()],
            )
            .is_err()
    );
    // Conflicting FindOptions combinations (`ValuesOnly | RemovePrefix`, `KeysOnly | DeserializeValues`) must fault identically to Storage.Find / C#.
    for bad_opts in [0x06i32, 0x0e, 0x09, 0x19] {
        assert!(
            engine
                .call_native_contract(
                    temp.hash(),
                    "find",
                    &[b"p".to_vec(), BigInt::from(bad_opts).to_signed_bytes_le(),],
                )
                .is_err(),
            "expected TemporaryStorage.find to reject options {bad_opts:#x}"
        );
    }
    // Key > 64 bytes and Value > 65535 bytes must fault.
    assert!(
        engine
            .call_native_contract(
                temp.hash(),
                "put",
                &[
                    vec![b'k'; MAX_STORAGE_KEY_SIZE + 1],
                    b"v".to_vec(),
                    encode_u64(500),
                ],
            )
            .is_err()
    );
    assert!(
        engine
            .call_native_contract(
                temp.hash(),
                "put",
                &[
                    b"ok".to_vec(),
                    vec![b'v'; MAX_STORAGE_VALUE_SIZE + 1],
                    encode_u64(500),
                ],
            )
            .is_err()
    );
    // Existing empty value returns ByteString([]), whereas missing key returns Null.
    engine
        .call_native_contract(
            temp.hash(),
            "put",
            &[b"empty".to_vec(), Vec::new(), encode_u64(500)],
        )
        .expect("put empty value");
    let got_empty = temp
        .try_invoke_stack_items(
            &mut engine,
            "get",
            &[StackItem::from_byte_string(b"empty".as_slice())],
            true,
        )
        .expect("get must use direct StackItem dispatch")
        .expect("get empty value");
    assert!(!got_empty.is_null());
    assert!(got_empty.as_bytes().expect("bytes").is_empty());

    let got_missing = temp
        .try_invoke_stack_items(
            &mut engine,
            "get",
            &[StackItem::from_byte_string(b"missing".as_slice())],
            true,
        )
        .expect("get must use direct StackItem dispatch")
        .expect("get missing key");
    assert!(got_missing.is_null());
}

#[test]
fn put_overwriting_expired_record_with_valid_till_eq_timestamp_matches_fresh_fee() {
    use crate::contract_state::NefFile;
    use crate::manifest::ContractManifest;
    use neo_primitives::{CallFlags, TriggerType};
    use neo_protocol::{ProtocolSettings, payloads::Transaction};
    use neo_vm::OpCode;
    use std::sync::Arc;

    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfHuyao, 0);
    let cache = Arc::new(PersistenceDataCache::new(false));
    let genesis = crate::genesis::create_genesis_block(&settings);
    let temp = TemporaryStorage::new();
    let contract_hash = UInt160::from_bytes(&[0x44; 20]).expect("hash");

    let mut on_persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&cache),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist");
    on_persist.native_on_persist().expect("native on persist");

    let mut post_persist = ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        Arc::clone(&cache),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("post persist");
    post_persist
        .native_post_persist()
        .expect("native post persist");

    let caller = contract_hash;
    let contract = crate::ContractState::new(
        1,
        caller,
        NefFile::new(String::new(), vec![OpCode::RET.byte()]),
        ContractManifest::new("TempFee".to_string()),
    );
    let mut writer = neo_primitives::codec::BinaryWriter::new();
    neo_primitives::codec::Serializable::serialize(&contract, &mut writer)
        .expect("serialize contract");
    cache.add(
        neo_storage::StorageKey::new(
            crate::native::contract_management::ContractManagement::new().id(),
            crate::native::contract_management::ContractManagement::contract_storage_key(&caller),
        ),
        neo_storage::StorageItem::from_bytes(writer.into_bytes()),
    );
    let cs = contract;
    let deployed_hash = cs.hash;
    let _ = contract_hash;

    // First put at t0=0 with valid_till=10 (so it is expired by t1=100).
    let mut block1 = crate::genesis::create_genesis_block(&settings);
    block1.header.set_index(1);
    block1.header.set_timestamp(100);

    // Fresh write of "fresh" at t1=100 with valid_till=100.
    let mut fresh_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(Transaction::new())),
        Arc::clone(&cache),
        Some(block1.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("fresh engine");
    let cs_arc = Arc::new(cs.clone());
    fresh_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(cs_arc.hash);
            state.native_calling_script_hash = Some(cs_arc.hash);
            state.contract = Some(Arc::clone(&cs_arc));
        })
        .expect("load caller");
    let fee_before_fresh = fresh_engine.fee_consumed();
    fresh_engine
        .call_native_contract(
            temp.hash(),
            "put",
            &[b"key_a".to_vec(), b"value!".to_vec(), encode_u64(100)],
        )
        .expect("fresh put");
    let fresh_cost = fresh_engine.fee_consumed() - fee_before_fresh;

    // Now write "key_b" at t0=0 (valid_till=10 -> expired by t1=100), without PostPersist cleanup.
    let mut block0 = crate::genesis::create_genesis_block(&settings);
    block0.header.set_timestamp(0);
    let mut old_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(Transaction::new())),
        Arc::clone(&cache),
        Some(block0),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("old engine");
    let cs_arc2 = Arc::new(cs.clone());
    old_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(cs_arc2.hash);
            state.native_calling_script_hash = Some(cs_arc2.hash);
            state.contract = Some(Arc::clone(&cs_arc2));
        })
        .expect("load caller");
    old_engine
        .call_native_contract(
            temp.hash(),
            "put",
            &[b"key_b".to_vec(), b"value!".to_vec(), encode_u64(10)],
        )
        .expect("seed expired put");

    // Overwrite "key_b" at t1=100 with valid_till=100: must match fresh_cost!
    let mut overwrite_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(Transaction::new())),
        Arc::clone(&cache),
        Some(block1.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("overwrite engine");
    let cs_arc3 = Arc::new(cs.clone());
    overwrite_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(cs_arc3.hash);
            state.native_calling_script_hash = Some(cs_arc3.hash);
            state.contract = Some(Arc::clone(&cs_arc3));
        })
        .expect("load caller");
    let fee_before_overwrite = overwrite_engine.fee_consumed();
    overwrite_engine
        .call_native_contract(
            temp.hash(),
            "put",
            &[b"key_b".to_vec(), b"value!".to_vec(), encode_u64(100)],
        )
        .expect("overwrite expired put");
    let overwrite_cost = overwrite_engine.fee_consumed() - fee_before_overwrite;
    let _ = deployed_hash;
    assert_eq!(overwrite_cost, fresh_cost);

    // Verify find() evaluates lazily on first next(): create iterator BEFORE put(),
    // then mutate storage and advance iterator.
    use crate::iterators::iterator::StorageIterator as _;
    let mut lazy_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(Transaction::new())),
        Arc::clone(&cache),
        Some(block1.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("lazy engine with timestamp");
    let cs_arc4 = Arc::new(cs);
    lazy_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(cs_arc4.hash);
            state.native_calling_script_hash = Some(cs_arc4.hash);
            state.contract = Some(Arc::clone(&cs_arc4));
        })
        .expect("load caller");
    let find_res = lazy_engine
        .call_native_contract(
            temp.hash(),
            "find",
            &[b"lazy_".to_vec(), vec![FindOptions::KeysOnly.bits()]],
        )
        .expect("find returns iterator");
    let iter_id = u32::from_le_bytes(find_res.try_into().expect("u32 iter id"));
    lazy_engine
        .call_native_contract(
            temp.hash(),
            "put",
            &[b"lazy_after".to_vec(), b"v1".to_vec(), encode_u64(200)],
        )
        .expect("put after find");
    let mut iter = lazy_engine
        .take_storage_iterator(iter_id)
        .expect("registered iterator");
    assert!(
        iter.next(),
        "lazy find must observe writes before first next()"
    );
    assert_eq!(iter.value(), StackItem::from_byte_string(b"lazy_after"));
    let _ = &mut lazy_engine;
}

#[test]
fn find_under_verification_trigger_succeeds_until_next_observes_an_entry() {
    use crate::contract_state::NefFile;
    use crate::manifest::ContractManifest;
    use neo_primitives::{CallFlags, TriggerType};
    use neo_protocol::{ProtocolSettings, payloads::Transaction};
    use neo_vm::OpCode;
    use std::sync::Arc;

    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfHuyao, 0);
    let cache = Arc::new(PersistenceDataCache::new(false));
    let genesis = crate::genesis::create_genesis_block(&settings);
    let mut on_persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&cache),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist");
    on_persist.native_on_persist().expect("native on persist");
    let mut post_persist = ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        Arc::clone(&cache),
        Some(genesis),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("post persist");
    post_persist
        .native_post_persist()
        .expect("native post persist");
    let temp = TemporaryStorage::new();
    let caller = UInt160::from_bytes(&[0x45; 20]).expect("hash");
    let cs = crate::ContractState::new(
        77,
        caller,
        NefFile::new(String::new(), vec![OpCode::RET.byte()]),
        ContractManifest::new("TempVerify".to_string()),
    );
    let mut writer = neo_primitives::codec::BinaryWriter::new();
    neo_primitives::codec::Serializable::serialize(&cs, &mut writer).expect("serialize contract");
    cache.add(
        neo_storage::StorageKey::new(
            crate::native::contract_management::ContractManagement::new().id(),
            crate::native::contract_management::ContractManagement::contract_storage_key(&caller),
        ),
        neo_storage::StorageItem::from_bytes(writer.into_bytes()),
    );

    let mut block1 = crate::genesis::create_genesis_block(&settings);
    block1.header.set_index(1);
    block1.header.set_timestamp(100);
    let mut seed_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(Transaction::new())),
        Arc::clone(&cache),
        Some(block1),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("seed engine");
    let cs_arc = Arc::new(cs.clone());
    seed_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(cs_arc.hash);
            state.native_calling_script_hash = Some(cs_arc.hash);
            state.contract = Some(Arc::clone(&cs_arc));
        })
        .expect("load caller");
    seed_engine
        .call_native_contract(
            temp.hash(),
            "put",
            &[b"existing_1".to_vec(), b"v1".to_vec(), encode_u64(500)],
        )
        .expect("seed item");
    seed_engine.execute().expect("commit seed put");

    // Under TriggerType::Verification (persisting_block: None):
    let mut verify_engine = ApplicationEngine::new(
        TriggerType::Verification,
        Some(Arc::new(Transaction::new())),
        Arc::clone(&cache),
        None,
        settings,
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("verify engine");
    let cs_arc2 = Arc::new(cs);
    verify_engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::READ_STATES;
            state.script_hash = Some(cs_arc2.hash);
            state.native_calling_script_hash = Some(cs_arc2.hash);
            state.contract = Some(Arc::clone(&cs_arc2));
        })
        .expect("load verify caller");

    // 1) Empty range: find() succeeds AND advancing returns false cleanly.
    let empty_res = verify_engine
        .call_native_contract(
            temp.hash(),
            "find",
            &[b"missing_".to_vec(), vec![FindOptions::KeysOnly.bits()]],
        )
        .expect("find on empty prefix under verification must succeed");
    let empty_id = u32::from_le_bytes(empty_res.try_into().expect("u32 iter id"));
    assert!(
        !verify_engine
            .iterator_next_internal(empty_id)
            .expect("empty verification iterator next must return false")
    );

    // 2) Non-empty range: find() succeeds lazily; advancing faults due to missing persisting block.
    let hit_res = verify_engine
        .call_native_contract(
            temp.hash(),
            "find",
            &[b"existing_".to_vec(), vec![FindOptions::KeysOnly.bits()]],
        )
        .expect("find on non-empty prefix under verification must not fault before next()");
    let hit_id = u32::from_le_bytes(hit_res.try_into().expect("u32 iter id"));
    let err = verify_engine
        .iterator_next_internal(hit_id)
        .expect_err("next() on matching temporary storage record under verification must fail");
    assert!(
        err.contains("persisting block"),
        "unexpected verification iterator error: {err}"
    );
}

#[test]
fn find_iterator_observes_mid_iteration_put_mutation() {
    use crate::application_engine::ApplicationEngine;
    use crate::contract_state::{ContractState, NefFile};
    use crate::genesis::create_genesis_block;
    use crate::manifest::ContractManifest;
    use neo_primitives::{CallFlags, TriggerType};
    use neo_protocol::{
        ProtocolSettings,
        payloads::{Block, Header},
    };
    use neo_vm::{OpCode, StackItem};
    use std::sync::Arc;

    let mut settings = ProtocolSettings::mainnet();
    settings.hardforks.insert(Hardfork::HfHuyao, 0);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = create_genesis_block(&settings);
    let policy = PolicyContract::new();
    let temp = TemporaryStorage::new();

    let mut on_persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        10_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist");
    on_persist.native_on_persist().expect("native on persist");

    let mut post_persist = ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis),
        settings.clone(),
        10_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("post persist");
    post_persist
        .native_post_persist()
        .expect("native post persist");

    let caller_hash = UInt160::from([0x55; 20]);
    let caller_contract = ContractState::new(
        10,
        caller_hash,
        NefFile::new(String::new(), vec![OpCode::RET.byte()]),
        ContractManifest::new("caller".to_string()),
    );
    snapshot.add(
        StorageKey::new(
            ContractManagement::new().id(),
            ContractManagement::contract_storage_key(&caller_hash),
        ),
        StorageItem::from_bytes(
            neo_primitives::codec::SerializableExtensions::to_array(&caller_contract).unwrap(),
        ),
    );
    snapshot.update(
        StorageKey::new(policy.id(), vec![24u8]),
        StorageItem::from_bytes(encode_u64(100_000)),
    );

    let mut block = Block::new();
    block.header = Header::new();
    block.header.set_index(1);
    block.header.set_timestamp(1_000);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        Some(block),
        settings,
        20_0000_0000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(caller_hash);
            state.calling_script_hash = Some(caller_hash);
        })
        .unwrap();

    temp.invoke(
        &mut engine,
        "put",
        &[b"k1".to_vec(), b"v1".to_vec(), encode_u64(5_000)],
    )
    .expect("put k1");
    temp.invoke(
        &mut engine,
        "put",
        &[b"k2".to_vec(), b"v2".to_vec(), encode_u64(5_000)],
    )
    .expect("put k2");

    let iter_bytes = temp
        .invoke(
            &mut engine,
            "find",
            &[b"k".to_vec(), vec![FindOptions::ValuesOnly.bits()]],
        )
        .expect("find");
    let iter_id = u32::from_le_bytes(iter_bytes.try_into().unwrap());

    assert!(engine.iterator_next_internal(iter_id).unwrap());
    assert_eq!(
        engine.iterator_value_internal(iter_id).unwrap(),
        StackItem::from_byte_string(b"v1".to_vec())
    );

    // Mutate k2 after the first next() before advancing to k2.
    temp.invoke(
        &mut engine,
        "put",
        &[b"k2".to_vec(), b"updated_v2".to_vec(), encode_u64(6_000)],
    )
    .expect("update k2");

    assert!(engine.iterator_next_internal(iter_id).unwrap());
    assert_eq!(
        engine.iterator_value_internal(iter_id).unwrap(),
        StackItem::from_byte_string(b"updated_v2".to_vec())
    );
}

#[test]
fn encode_u64_matches_bigint_signed_le_bytes() {
    for value in [
        0u64,
        1,
        127,
        128,
        255,
        256,
        0x7fff,
        0x8000,
        u32::MAX as u64,
        u32::MAX as u64 + 1,
        i64::MAX as u64,
        i64::MAX as u64 + 1,
        u64::MAX,
    ] {
        assert_eq!(
            encode_u64(value),
            BigInt::from(value).to_signed_bytes_le(),
            "value={value}"
        );
    }
}
