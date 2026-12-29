use super::*;
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use neo_protocol::get_sign_data;
use neo_system::state_service::{STATE_SERVICE_CATEGORY, StateRoot};
use neo_wallets::KeyPair;

fn keys(n: usize) -> Vec<KeyPair> {
    let mut keys: Vec<_> = (0..n).map(|_| KeyPair::generate().unwrap()).collect();
    keys.sort_by_key(|k| k.get_public_key_point().unwrap());
    keys
}

fn new_round(keys: &[KeyPair], index: u32) -> Round {
    let validators = keys
        .iter()
        .map(|k| k.get_public_key_point().unwrap())
        .collect();
    Round::new(
        StateRoot::new_current(index, UInt256::from([7; 32])),
        validators,
        0,
        Instant::now(),
    )
    .unwrap()
}

fn vote(key: &KeyPair, slot: i32, root: &StateRoot, network: u32) -> Extensible {
    let mut payload = Extensible::new();
    payload.sender =
        Contract::create_signature_contract(key.get_public_key_point().unwrap()).script_hash();
    payload.valid_block_start = root.index;
    payload.valid_block_end = root.index + WINDOW;
    payload.category = STATE_SERVICE_CATEGORY.into();
    payload.data = vec![0];
    payload.data.extend_from_slice(&slot.to_le_bytes());
    payload.data.extend_from_slice(&root.index.to_le_bytes());
    payload.data.push(64);
    let data = get_sign_data(root, network).unwrap();
    let sig = key.sign(&data).unwrap();
    assert!(Crypto::verify_signature(
        &data,
        &sig,
        &key.compressed_public_key()
    ));
    payload.data.extend(sig);
    payload
}

#[test]
fn accepts_one_vote_for_the_exact_local_root_sender_and_network() {
    let keys = keys(4);
    let mut round = new_round(&keys, 77);
    let item = vote(&keys[2], 2, &round.root, 123);
    let accepted = |r: &mut Round, p: &Extensible| r.receive(p, 123).unwrap();
    for offset in [0, 1, 4, 5, 8, 9, 10, 73] {
        let mut invalid = item.clone();
        invalid.data[offset] ^= 0xff;
        assert!(!accepted(&mut round, &invalid));
    }
    for length in [0, 9, 72, 73, 75] {
        let mut invalid = item.clone();
        invalid.data.resize(length, 0);
        assert!(!accepted(&mut round, &invalid));
    }
    let mut other = item.clone();
    other.sender = keys[1].get_script_hash();
    assert!(!accepted(&mut round, &other));
    let mut other = item.clone();
    other.valid_block_end += 1;
    assert!(!accepted(&mut round, &other));
    assert!(!round.receive(&item, 122).unwrap());
    assert!(accepted(&mut round, &item));
    assert!(!accepted(&mut round, &item));
}

#[test]
fn sender_rotates_and_bad_rounds_are_rejected() {
    let keys = keys(4);
    let mut round = new_round(&keys, 8);
    assert!(round.is_sender());
    for _ in 0..3 {
        round.retry_after(Duration::from_secs(1));
        assert!(!round.is_sender());
    }
    round.retry_after(Duration::from_secs(1));
    assert!(round.is_sender());
    let root = StateRoot::new_current(u32::MAX - 99, UInt256::zero());
    let k = keys[0].get_public_key_point().unwrap();
    assert!(Round::new(root, vec![k.clone()], 0, Instant::now()).is_err());
    let root = StateRoot::new_current(15, UInt256::zero());
    assert!(Round::new(root.clone(), vec![k.clone(), k], 0, Instant::now()).is_err());
    assert!(Round::new(root, vec![], 0, Instant::now()).is_err());
}

#[test]
fn stopped_voter_keeps_history_but_withdraws_current_observations() {
    for finished in [false, true] {
        let voter = StateVoter {
            stop: CancellationToken::new(),
            finished: CancellationToken::new(),
            progress: RwLock::new(Progress {
                active: true,
                synchronized: true,
                last_vote: Some(42),
                last_announcement: Some(41),
                last_validated: Some(40),
                pending: 2,
                ..Default::default()
            }),
        };
        assert!(voter.progress().active);
        if finished {
            voter.finished.cancel();
        } else {
            voter.stop.cancel();
        }
        let state = voter.progress();
        assert!(!state.active);
        assert!(!state.synchronized);
        assert_eq!(state.pending, 0);
        assert_eq!(state.last_validated, None);
        assert_eq!(state.last_vote, Some(42));
        assert_eq!(state.last_announcement, Some(41));
    }
}

#[test]
fn current_assignment_accepts_delayed_roots_only_within_the_same_voting_window() {
    use neo_execution::NativeContract;
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, StackValue};

    let cache = PersistenceDataCache::new(false);
    let keys: Vec<_> = keys(3)
        .iter()
        .map(|k| k.get_public_key_point().unwrap())
        .collect();
    // The middle signer stays designated, but a vote for the old pair
    // cannot participate in the new pair's quorum.
    let before = &keys[..2];
    let after = &keys[1..];
    for (index, set) in [(1u32, before), (5, after)] {
        let key = StorageKey::create_with_bytes(
            RoleManagement::new().id(),
            Role::StateValidator as u8,
            &index.to_be_bytes(),
        );
        let nodes = StackValue::Array(
            set.iter()
                .map(|k| StackValue::ByteString(k.as_bytes().to_vec()))
                .collect(),
        );
        let data =
            BinarySerializer::serialize_stack_value(&nodes, &ExecutionEngineLimits::default())
                .unwrap();
        cache.add(key, StorageItem::from_bytes(data));
    }
    let usable =
        |height, index, set: &[ECPoint]| root_is_current(&cache, height, index, set).unwrap();
    assert!(!usable(0, 0, before));
    assert!(!usable(4, 0, before));
    assert!(usable(4, 3, before));
    assert!(!usable(5, 4, after));
    assert!(usable(5, 5, after));
    assert!(!usable(5, 6, after));
    assert!(!usable(5, 5, &[]));
    assert!(usable(5 + WINDOW - 1, 5, after));
    assert!(!usable(5 + WINDOW, 5, after));
    assert!(!usable(5 + WINDOW + 1, 5, after));
}

#[test]
fn failed_sample_clears_cursors_and_a_validated_idle_root_is_ready() {
    let mut state = Progress::default();
    state.observe(true, Some(42), Some(41), 1);
    assert!(state.active);
    state.unavailable(true);
    assert!(state.signing_error);
    assert!(!state.active && !state.synchronized);
    assert_eq!(state.pending, 0);
    assert_eq!(state.local_root, None);
    assert_eq!(state.last_validated, None);
    state.observe(true, Some(42), Some(41), 1);
    assert!(!state.active, "a retry is still pending");
    state.observe(true, Some(42), Some(42), 0);
    assert!(state.active && !state.signing_error);
    state.observe(true, None, Some(42), 0);
    assert!(!state.active, "no current root after handover");
    state.observe(false, None, Some(42), 0);
    assert!(!state.active);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_account_tracks_wallet_lock_and_replacement_at_the_same_height() {
    use neo_protocol::ProtocolSettings;
    use neo_wallets::{Nep6Wallet, Wallet};

    let mut settings = ProtocolSettings::default();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let key = KeyPair::generate().unwrap();
    let account = key.get_script_hash();
    let available = || account_available(&system, &account);
    assert!(!available());
    let make_wallet = || {
        let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
        wallet.create_account(key.private_key()).unwrap();
        wallet
    };
    let wallet = make_wallet();
    system.context().notify_wallet_changed(Some(wallet.clone()));
    assert!(available());
    wallet.lock();
    assert!(!available());
    let other = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
    other
        .create_account(KeyPair::generate().unwrap().private_key())
        .unwrap();
    system.context().notify_wallet_changed(Some(other));
    assert!(!available());
    system.context().notify_wallet_changed(Some(make_wallet()));
    assert!(available());
    system.context().notify_wallet_changed(None);
    assert!(!available());
    system.shutdown().await.unwrap();
}

// The vote timer stays under test control. A call that reaches the
// provider would be a failure, so there is no signing key in the client.
fn observer_client() -> TrustedSignerClient {
    use neo_keystore::signing::{
        AuthenticatedContext, FrozenSignIntent, SIGNING_SCHEMA_VERSION, SignRequest, SignResponse,
        SignResult, SignerService, SigningKeyResolver,
    };
    struct NoSigning;
    #[async_trait::async_trait]
    impl SignerService for NoSigning {
        async fn sign(&self, _: SignRequest, _: AuthenticatedContext) -> SignResult<SignResponse> {
            panic!("unexpected signing request")
        }
        async fn resume_or_start(
            &self,
            _: &str,
            _: FrozenSignIntent,
            _: AuthenticatedContext,
            _: Duration,
        ) -> SignResult<SignResponse> {
            panic!("unexpected state signing operation")
        }
    }
    TrustedSignerClient::new(
        Arc::new(NoSigning),
        "test-provider",
        "test-policy",
        Duration::from_secs(1),
        AuthenticatedContext {
            schema_version: SIGNING_SCHEMA_VERSION,
            principal: "state-voter-test".into(),
            tenant: "test".into(),
            authentication_method: "test".into(),
            scopes: Default::default(),
            claims: Default::default(),
        },
        Arc::new(SigningKeyResolver::default()),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_voter_pauses_and_resumes_at_the_same_height() {
    use crate::{
        config::{NodeConfig, NodeRole},
        ops::role::RoleMonitor,
    };
    use neo_execution::NativeContract;
    use neo_protocol::{
        Hardfork, ProtocolSettings, contract_scripts,
        payloads::{Block, Header},
    };
    use neo_storage::{StorageItem, StorageKey};
    use neo_system::state_service::{
        StateServiceSettings, test_support::serialize_role_public_keys,
    };
    use neo_wallets::{MultiSigWitnessBuilder, Nep6Wallet, Wallet};

    let keys = keys(2);
    let points: Vec<_> = keys
        .iter()
        .map(|k| k.get_public_key_point().unwrap())
        .collect();
    let settings = ProtocolSettings {
        network: 0x0123_4411,
        validators_count: 1,
        standby_committee: vec![points[0].clone()],
        ..ProtocolSettings::default_settings()
    };
    let state = StateServiceSettings {
        network: settings.network,
        full_state: false,
        path: String::new(),
        auto_verify: true,
        max_find_result_items: 100,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
    };
    let system =
        NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state)).unwrap();
    let genesis = system.genesis_block();
    let mut block = Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(genesis.hash());
    block
        .header
        .set_timestamp(genesis.header.timestamp() + u64::from(settings.milliseconds_per_block));
    block
        .header
        .set_version(u32::from(settings.is_hardfork_enabled(Hardfork::HfIara, 1)));
    block
        .header
        .set_next_consensus(*genesis.header.next_consensus());
    block.rebuild_merkle_root();
    let contract =
        contract_scripts::Contract::create_multi_sig_contract(1, &settings.standby_committee);
    let mut witness = MultiSigWitnessBuilder::from_contract(&contract).unwrap();
    let data = get_sign_data(&block.header, settings.network).unwrap();
    assert!(witness.sign_with(&keys[0], &data).unwrap());
    block.header.witness = witness.build_witness().unwrap();
    system.persist_block(block).unwrap();
    assert_eq!(system.current_block_index(), 1);

    // State validators attest H. A different assignment at H+1 must
    // not remove a valid round until the ledger itself has advanced.
    {
        let mut store = system.context().store_snapshot_cache();
        for (index, validators) in [(1u32, &points[..]), (2, &points[1..])] {
            let key = StorageKey::create_with_bytes(
                RoleManagement::new().id(),
                Role::StateValidator as u8,
                &index.to_be_bytes(),
            );
            store.add(
                key,
                StorageItem::from_bytes(serialize_role_public_keys(validators)),
            );
        }
        store.commit();
    }
    let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
    wallet.create_account(keys[0].private_key()).unwrap();
    system.context().notify_wallet_changed(Some(wallet.clone()));
    let client = observer_client();
    let verifier = Arc::new(StateServiceVerification::new(
        system.store(),
        settings.clone(),
        client.clone(),
    ));
    verifier.on_wallet_changed(Some(wallet));
    system
        .add_service::<StateServiceVerification, _>(verifier.clone())
        .unwrap();
    let control = Arc::new(StateVoter {
        stop: CancellationToken::new(),
        finished: CancellationToken::new(),
        progress: RwLock::default(),
    });
    system
        .add_service::<StateVoter, _>(control.clone())
        .unwrap();
    let signer = Signer {
        system: system.clone(),
        control: control.clone(),
        verifier,
        client,
        key: points[0].clone(),
        account: keys[0].get_script_hash(),
    };
    let monitor = RoleMonitor::install(
        &system,
        &NodeConfig {
            role: Some(NodeRole::StateValidator),
            role_public_key: Some(neo_cryptography::Hex::encode(points[0].as_bytes())),
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let sample = || {
        monitor.update(&system, None, None);
        monitor.status()
    };
    let mut rounds = BTreeMap::new();
    signer.advance(&mut rounds).await.unwrap();
    let round = rounds.get_mut(&1).unwrap();
    let root = round.root.clone();
    let peer = vote(&keys[1], 1, &root, settings.network);
    assert!(round.receive(&peer, settings.network).unwrap());
    signer.check(&root).unwrap();
    assert!(sample().ready);

    // Health and Web must stop offering the previous sample even before
    // the role timer or the voter wakes. No restart or block is needed.
    use crate::ops::health::{HealthState, HealthThresholds, readiness};
    let health = tokio::sync::RwLock::new(HealthState {
        role: Some(monitor.clone()),
        height_sampled_at: Some(std::time::Instant::now()),
        current_height: 1,
        header_height: 1,
        ..Default::default()
    });
    let check = || readiness(&health, HealthThresholds::with_max_header_lag(5), false);
    assert_eq!(check().await.0, 200);
    system.context().enable_fast_sync_mode();
    assert!(!monitor.status().ready);
    assert_eq!(check().await.0, 503);
    system.context().disable_fast_sync_mode();
    assert_eq!(check().await.0, 200);

    let cache = system.context().header_cache();
    let mut header = Header::new();
    header.set_index(2);
    cache.reset_to_tip(Some(header));
    assert_eq!(system.context().observed_header_height(), 2);
    assert_eq!(system.current_block_index(), 1);
    let (code, body) = check().await;
    assert_eq!(code, 503);
    let status = &body["role_status"];
    assert_eq!(status["state"], "synchronizing");
    assert_eq!(status["service_active"], false);
    assert_eq!(status["worker_running"], true);
    assert_eq!(status["required_signatures"], 2);
    assert_eq!(status["voting"]["pending"], 1);
    assert_eq!(status["voting"]["active"], false);
    assert_eq!(status["voting"]["synchronized"], false);
    assert!(status["voting"]["local_root"].is_null());
    assert_eq!(status["designated"], true);
    #[cfg(feature = "admin")]
    assert_eq!(
        serde_json::to_value(monitor.live_status().0).unwrap(),
        *status
    );
    assert!(
        !sample().ready,
        "the previous voter tick cannot authorize a new role observation"
    );
    let error = signer.sign(&root, "state-root", &root).await.unwrap_err();
    assert!(error.is::<TipChanged>());
    round.next = Instant::now();
    signer.advance(&mut rounds).await.unwrap();
    let paused = control.progress();
    assert!(!paused.active && !paused.synchronized && !paused.signing_error);
    assert_eq!((paused.local_root, paused.pending), (None, 1));
    assert!(!sample().ready);

    header = Header::new();
    header.set_index(1);
    cache.reset_to_tip(Some(header));
    assert_eq!(system.context().observed_header_height(), 1);
    rounds.get_mut(&1).unwrap().next = Instant::now() + Duration::from_secs(60);
    signer.advance(&mut rounds).await.unwrap();
    signer.check(&root).unwrap();
    assert!(sample().ready);
    assert_eq!(check().await.0, 200);
    let resumed = control.progress();
    assert!(resumed.active && resumed.synchronized && !resumed.signing_error);
    assert_eq!((resumed.local_root, resumed.pending), (Some(1), 1));
    assert!(
        !rounds
            .get_mut(&1)
            .unwrap()
            .receive(&peer, settings.network)
            .unwrap(),
        "the peer's vote must survive a transient header lead"
    );

    // Persisting a validated (witnessed) 0xf4 root at height 1 must not break
    // advance() when reading the unsigned local 0xf0 root.
    {
        let mut store = system.context().store_snapshot_cache();
        let mut key_bytes = Vec::with_capacity(5);
        key_bytes.push(0xf4);
        key_bytes.extend_from_slice(&1u32.to_be_bytes());
        let key = StorageKey::from_slice(i32::MIN, &key_bytes);
        let mut value = Vec::with_capacity(36);
        value.extend_from_slice(root.root_hash.as_ref());
        value.push(0); // version
        value.push(1); // Some(witness)
        value.push(0); // empty invocation script
        value.push(0); // empty verification script
        store.add(key, StorageItem::from_bytes(value));
        store.commit();
    }
    rounds.clear();
    signer.advance(&mut rounds).await.unwrap();
    assert!(rounds.contains_key(&1));
    assert_eq!(rounds[&1].root.witness, None);
    system.shutdown().await.unwrap();
}
