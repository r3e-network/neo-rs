use super::*;
use crate::Contract;
use neo_cryptography::{ECC, ECPoint};
use neo_primitives::{CallFlags, TriggerType, Verifiable, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{signer::Signer, transaction::Transaction};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{BinarySerializer, ExecutionEngineLimits, StackItem};
use std::sync::Arc;

#[test]
fn on_nep17_payment_unwraps_binary_serialized_public_key_for_candidate_registration() {
    let mut settings = ProtocolSettings::mainnet();
    settings
        .hardforks
        .insert(neo_protocol::Hardfork::HfEchidna, 0);
    let cache = Arc::new(PersistenceDataCache::new(false));
    let neo = NeoToken::new();
    let gas = GasToken::new();
    let from = UInt160::from([0x11; 20]);
    let pubkey: ECPoint =
        ECC::generate_public_key(&[0x2a; 32], neo_cryptography::ECCurve::Secp256r1)
            .expect("pubkey");
    let candidate_account = Contract::create_signature_contract(pubkey.clone()).script_hash();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(candidate_account, WitnessScope::GLOBAL)]);

    // Fund NeoToken's GAS balance so `onNEP17Payment` can burn the registration price.
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx) as Arc<dyn Verifiable>),
        cache,
        None,
        settings,
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    let gas_context = engine.get_native_storage_context(&gas.hash()).unwrap();
    let account_state =
        crate::native::AccountState::with_balance(BigInt::from(NeoToken::DEFAULT_REGISTER_PRICE));
    let account_bytes = BinarySerializer::serialize_stack_value(
        &account_state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .unwrap();
    engine
        .put_storage_item(
            &gas_context,
            &[crate::native::fungible_token::PREFIX_TOTAL_SUPPLY],
            &encode_bigint(&BigInt::from(NeoToken::DEFAULT_REGISTER_PRICE)),
        )
        .unwrap();
    engine
        .put_storage_item(
            &gas_context,
            &[
                &[crate::native::fungible_token::PREFIX_ACCOUNT][..],
                gas.hash().as_bytes().as_slice(),
            ]
            .concat(),
            &account_bytes,
        )
        .unwrap();
    engine
        .put_storage_item(
            &gas_context,
            &[
                &[crate::native::fungible_token::PREFIX_ACCOUNT][..],
                neo.hash().as_bytes().as_slice(),
            ]
            .concat(),
            &account_bytes,
        )
        .unwrap();
    engine
        .load_script_with_state(vec![0x40], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(gas.hash());
            state.calling_script_hash = Some(gas.hash());
        })
        .expect("load gas caller");

    let serialized_any = BinarySerializer::serialize(
        &StackItem::from_byte_string(pubkey.to_bytes()),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize pubkey Any arg");
    assert_eq!(serialized_any.len(), 35);

    neo.on_nep17_payment(
        &mut engine,
        &[
            from.to_bytes(),
            encode_bigint(&BigInt::from(NeoToken::DEFAULT_REGISTER_PRICE)),
            serialized_any,
        ],
    )
    .expect("Echidna+ BinarySerializer Any candidate registration must succeed");
    let candidates = neo
        .get_candidates_snapshot(engine.snapshot_cache().as_ref())
        .expect("candidates");
    assert!(candidates.iter().any(|(pk, _)| pk == &pubkey));
}

#[test]
fn vote_emits_vote_notification_before_gas_transfer() {
    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfEchidna, 0);
    let cache = Arc::new(PersistenceDataCache::new(false));
    let genesis = crate::genesis::create_genesis_block(&settings);

    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&cache),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    let neo = NeoToken::new();
    let gas = GasToken::new();
    let bft = crate::native::NativeHelpers::get_bft_address(&settings.standby_validators());
    let voter_pk =
        ECC::generate_public_key(&[0x41; 32], neo_cryptography::ECCurve::Secp256r1).expect("voter");
    let voter = Contract::create_signature_contract(voter_pk).script_hash();
    let cand_pk =
        ECC::generate_public_key(&[0x42; 32], neo_cryptography::ECCurve::Secp256r1).expect("cand");
    let cand_acct = Contract::create_signature_contract(cand_pk.clone()).script_hash();

    let mut tx = Transaction::new();
    tx.set_signers(vec![
        Signer::new(bft, WitnessScope::GLOBAL),
        Signer::new(cand_acct, WitnessScope::GLOBAL),
    ]);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&cache),
        Some(genesis.clone()),
        settings.clone(),
        200_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![0x40], CallFlags::ALL, None)
        .expect("script");
    let null_data =
        BinarySerializer::serialize(&StackItem::null(), engine.execution_limits()).unwrap();
    engine
        .call_native_contract(
            gas.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                cand_acct.to_bytes(),
                encode_bigint(&BigInt::from(NeoToken::DEFAULT_REGISTER_PRICE)),
                null_data.clone(),
            ],
        )
        .expect("fund cand");
    assert_eq!(
        engine
            .call_native_contract(neo.hash(), "registerCandidate", &[cand_pk.to_bytes()])
            .expect("register"),
        vec![1]
    );
    assert_eq!(
        engine
            .call_native_contract(
                neo.hash(),
                "transfer",
                &[
                    bft.to_bytes(),
                    voter.to_bytes(),
                    encode_bigint(&BigInt::from(1000)),
                    null_data,
                ],
            )
            .expect("seed voter"),
        vec![1]
    );
    assert_eq!(engine.execute_allow_fault(), neo_vm::VmState::HALT);

    let mut block2 = genesis;
    block2.header.set_index(2);
    block2
        .header
        .set_timestamp(block2.header.timestamp() + 15_000);
    let mut tx2 = Transaction::new();
    tx2.set_signers(vec![Signer::new(voter, WitnessScope::GLOBAL)]);
    let mut engine2 = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx2)),
        Arc::clone(&cache),
        Some(block2),
        settings,
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine2");
    engine2
        .load_script(vec![0x40], CallFlags::ALL, None)
        .expect("script");
    assert!(
        neo.get_account_state(engine2.snapshot_cache().as_ref(), &voter)
            .unwrap()
            .is_some(),
        "voter account state missing before vote"
    );
    assert!(
        neo.get_candidate_state(engine2.snapshot_cache().as_ref(), &cand_pk)
            .unwrap()
            .is_some_and(|c| c.registered),
        "candidate state missing/unregistered before vote"
    );
    assert!(
        engine2.check_witness_hash(&voter).unwrap(),
        "voter witness missing before vote"
    );
    assert_eq!(
        engine2
            .call_native_contract(neo.hash(), "vote", &[voter.to_bytes(), cand_pk.to_bytes()],)
            .expect("vote"),
        vec![1]
    );
    // C# v3.11.2 NeoToken.VoteInternal emits Vote before minting accrued GAS.
    let names: Vec<(&str, UInt160)> = engine2
        .notifications()
        .iter()
        .map(|n| (n.event_name.as_ref(), n.script_hash))
        .collect();
    assert_eq!(names, vec![("Vote", neo.hash()), ("Transfer", gas.hash())]);
}

#[test]
fn vote_respects_native_arg_null_mask_over_empty_or_zero_bytestring() {
    let neo = NeoToken::new();
    let account = UInt160::from([0x61; 20]);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(account, WitnessScope::GLOBAL)]);
    let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(tx_arc),
        snapshot,
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");

    let mut vm = neo_vm::ExecutionEngine::new(None);
    let account_item = neo_vm::StackItem::from_byte_string(account.as_byte_slice().as_slice());

    // Non-null empty or [0x00] `voteTo` must fail ECPoint decode on the real CallNative path.
    for bad in [
        neo_vm::StackItem::from_byte_string(Vec::new()),
        neo_vm::StackItem::from_byte_string(vec![0x00]),
    ] {
        assert!(
            neo.try_invoke_stack_items_with_vm(
                &mut engine,
                &mut vm,
                "vote",
                &[account_item.clone(), bad],
                true,
            )
            .expect("vote must dispatch via StackItem")
            .is_err()
        );
    }

    // StackItem::Null clears vote cleanly without ECPoint decode failure
    // (`false` since account has zero balance in empty snapshot).
    let res = neo
        .try_invoke_stack_items_with_vm(
            &mut engine,
            &mut vm,
            "vote",
            &[account_item, neo_vm::StackItem::Null],
            true,
        )
        .expect("vote must dispatch via StackItem")
        .expect("null voteTo");
    assert_eq!(res, neo_vm::StackItem::Boolean(false));
}

#[test]
fn get_all_candidates_iterator_reads_live_state_on_next() {
    let neo = NeoToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::clone(&snapshot),
        None,
        ProtocolSettings::default(),
        10_0000_0000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![0x40], CallFlags::ALL, None)
        .expect("script");

    let cand_pk = ECPoint::from_bytes_with_curve(
        neo_cryptography::ECCurve::Secp256r1,
        &neo_cryptography::Secp256r1Crypto::derive_public_key(&[0x19u8; 32]).unwrap(),
    )
    .unwrap();
    let cand_key = StorageKey::new(
        neo.id(),
        [
            vec![NeoToken::PREFIX_CANDIDATE],
            cand_pk.as_bytes().to_vec(),
        ]
        .concat(),
    );
    let initial = CandidateState {
        registered: true,
        votes: BigInt::from(100),
    };
    snapshot.add(
        cand_key.clone(),
        StorageItem::from_bytes(
            crate::native::helpers::serialize_stack_value_native(&initial.to_stack_value())
                .unwrap(),
        ),
    );

    let iter_bytes = neo
        .invoke(&mut engine, "getAllCandidates", &[])
        .expect("getAllCandidates");
    let iter_id = u32::from_le_bytes(iter_bytes.try_into().unwrap());

    // Mutate registered candidate's vote count AFTER getAllCandidates() returned, BEFORE first next().
    let updated = CandidateState {
        registered: true,
        votes: BigInt::from(777),
    };
    snapshot.update(
        cand_key,
        StorageItem::from_bytes(
            crate::native::helpers::serialize_stack_value_native(&updated.to_stack_value())
                .unwrap(),
        ),
    );

    assert!(engine.iterator_next_internal(iter_id).unwrap());
    let val = engine.iterator_value_internal(iter_id).unwrap();
    let neo_vm::StackItem::Struct(fields) = val else {
        panic!("expected Struct entry from getAllCandidates");
    };
    assert_eq!(fields.items().len(), 2);
    assert_eq!(fields.items()[1].as_int().unwrap(), BigInt::from(777));
}

#[test]
fn gorgon_committee_refresh_records_candidate_state_reads_on_neo_account_mutation() {
    use neo_protocol::payloads::Block;
    use neo_storage::state_reads::{BlockStateReadsCollector, composite_storage_key};
    use std::collections::HashMap;

    let mut settings = ProtocolSettings::mainnet();
    settings
        .hardforks
        .insert(neo_protocol::Hardfork::HfGorgon, 0);
    let committee_pk = settings.standby_committee[0].clone();
    let neo = NeoToken::new();
    let gas = GasToken::new();

    // Seed base storage with genesis committee cache, candidate entry, and GAS total supply.
    let seed_cache = Arc::new(PersistenceDataCache::new(false));
    {
        let genesis = Block::new();
        let mut init_engine = ApplicationEngine::new(
            TriggerType::OnPersist,
            None,
            Arc::clone(&seed_cache),
            Some(genesis),
            settings.clone(),
            i64::MAX,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("init engine");
        neo.initialize(&mut init_engine).expect("neo initialize");
        gas.initialize(&mut init_engine).expect("gas initialize");
        let cand_key = StorageKey::new(
            neo.id(),
            [
                vec![NeoToken::PREFIX_CANDIDATE],
                committee_pk.as_bytes().to_vec(),
            ]
            .concat(),
        );
        let cand_state = CandidateState {
            registered: true,
            votes: BigInt::from(100),
        };
        init_engine.snapshot_cache().add(
            cand_key,
            StorageItem::from_bytes(
                crate::native::helpers::serialize_stack_value_native(&cand_state.to_stack_value())
                    .expect("serialize candidate"),
            ),
        );
    }
    let seeded: Arc<HashMap<StorageKey, StorageItem>> = Arc::new(
        seed_cache
            .get_change_set()
            .into_iter()
            .filter_map(|k| seed_cache.try_get(&k).map(|item| (k, item)))
            .collect(),
    );

    let expected_cand_composite = composite_storage_key(&StorageKey::new(
        neo.id(),
        [
            vec![NeoToken::PREFIX_CANDIDATE],
            committee_pk.as_bytes().to_vec(),
        ]
        .concat(),
    ));

    let run_post_persist = |mutate_neo_account: bool| -> Vec<(Vec<u8>, Vec<u8>)> {
        let store_map = Arc::clone(&seeded);
        let block_cache = Arc::new(PersistenceDataCache::new_with_store(
            false,
            Some(Arc::new(move |key: &StorageKey| {
                store_map.get(key).cloned()
            })),
            None,
        ));
        let collector = Arc::new(BlockStateReadsCollector::new());
        block_cache.set_state_reads_collector(Some(Arc::clone(&collector)));
        if mutate_neo_account {
            // Simulate a non-voter NEO transfer writing PREFIX_ACCOUNT in the same block.
            let acct_key = StorageKey::new(
                neo.id(),
                [
                    vec![crate::native::fungible_token::PREFIX_ACCOUNT],
                    vec![0xAB; 20],
                ]
                .concat(),
            );
            block_cache.add(acct_key, StorageItem::from_bytes(vec![0x01]));
        }
        let mut block = Block::new();
        block
            .header
            .set_index(settings.committee_members_count() as u32);
        let mut engine = ApplicationEngine::new(
            TriggerType::PostPersist,
            None,
            block_cache,
            Some(block),
            settings.clone(),
            i64::MAX,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("post_persist engine");
        neo.post_persist(&mut engine).expect("neo post_persist");
        collector.drain_sorted()
    };

    let without_mutation = run_post_persist(false);
    assert!(
        !without_mutation
            .iter()
            .any(|(k, _)| k == &expected_cand_composite),
        "empty/non-NEO block under HF_Gorgon must suspend PREFIX_CANDIDATE state reads"
    );

    let with_account_mutation = run_post_persist(true);
    assert!(
        with_account_mutation
            .iter()
            .any(|(k, _)| k == &expected_cand_composite),
        "block with PREFIX_ACCOUNT write under HF_Gorgon must emit PREFIX_CANDIDATE state reads"
    );
}
