use super::controller::WalletConsensusSigner;
use super::proposal::MempoolCandidateSource;
use super::*;
use neo_consensus::{ConsensusMessageType, ConsensusSigner};
use neo_cryptography::{Crypto, Secp256r1Crypto};
use neo_protocol::ProtocolSettings;
use neo_wallets::{KeyPair, Nep6Wallet};

#[tokio::test(flavor = "multi_thread")]
async fn consensus_signs_with_the_exact_wallet_validator_key() {
    let settings = Arc::new(ProtocolSettings::default());
    let wallet = Arc::new(Nep6Wallet::create(
        Some("consensus-wallet-signing".to_string()),
        None,
        settings,
    ));
    let key_pair = KeyPair::from_private_key(&[0x31; 32]).expect("consensus key");
    let account = key_pair.get_script_hash();
    wallet.create_account(&[0x31; 32]).expect("wallet account");
    let wallet_trait: Arc<dyn Wallet> = wallet;
    let signer = WalletConsensusSigner::new(wallet_trait);
    let context = neo_consensus::ConsensusSignContext {
        block_index: 42,
        view_number: 3,
        message_type: ConsensusMessageType::Commit,
        proposal_digest: Some(UInt256::from([0x42; 32])),
        commit_block_hash: true,
        message_bytes: None,
        unsigned_header: None,
        tx_hashes: Vec::new(),
    };
    let data = [1, 2, 3, 4];

    assert!(signer.can_sign(&account));
    let signature = signer
        .sign(&data, &account, &context)
        .expect("consensus signature");
    let signature: [u8; 64] = signature.try_into().expect("64-byte P-256 signature");
    assert!(
        Secp256r1Crypto::verify_prehash(
            &Crypto::sha256(&data),
            &signature,
            &key_pair.compressed_public_key(),
        )
        .expect("signature verification")
    );
}

#[test]
fn wallet_consensus_signer_watermark_blocks_equivocation_and_survives_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wm_path = dir.path().join("consensus-watermark.jsonl");
    let settings = Arc::new(ProtocolSettings::testnet());
    let network = settings.network;
    let wallet = Arc::new(Nep6Wallet::create(
        Some("wm-consensus-test".to_string()),
        None,
        settings,
    ));
    let key_pair = KeyPair::from_private_key(&[0x55; 32]).expect("key");
    let account = key_pair.get_script_hash();
    wallet.create_account(&[0x55; 32]).expect("create account");
    let wallet_trait: Arc<dyn Wallet> = wallet;

    let guard = Arc::new(neo_keystore::signing::DoubleSignGuard::open(&wm_path).expect("open"));
    let signer = WalletConsensusSigner::with_watermark(Arc::clone(&wallet_trait), network, guard);

    let commit_block_ctx = neo_consensus::ConsensusSignContext {
        block_index: 100,
        view_number: 1,
        message_type: ConsensusMessageType::Commit,
        proposal_digest: Some(UInt256::from([0xaa; 32])),
        commit_block_hash: true,
        message_bytes: None,
        unsigned_header: None,
        tx_hashes: Vec::new(),
    };
    let commit_env_ctx = neo_consensus::ConsensusSignContext {
        commit_block_hash: false,
        ..commit_block_ctx.clone()
    };
    let recovery_ctx = neo_consensus::ConsensusSignContext {
        message_type: ConsensusMessageType::RecoveryMessage,
        commit_block_hash: false,
        ..commit_block_ctx.clone()
    };

    let sig1 = signer
        .sign(b"block-hash-A", &account, &commit_block_ctx)
        .expect("first commit block sign");
    let sig2 = signer
        .sign(b"block-hash-A", &account, &commit_block_ctx)
        .expect("idempotent replay");
    assert_eq!(sig1.len(), 64);
    assert_eq!(sig2.len(), 64);

    assert!(
        signer
            .sign(b"commit-env-A", &account, &commit_env_ctx)
            .is_ok()
    );
    assert!(signer.sign(b"recovery-v1", &account, &recovery_ctx).is_ok());
    assert!(
        signer
            .sign(b"recovery-v2-more-votes", &account, &recovery_ctx)
            .is_ok()
    );

    drop(signer);
    let reopened =
        Arc::new(neo_keystore::signing::DoubleSignGuard::open(&wm_path).expect("reopen"));
    let signer2 = WalletConsensusSigner::with_watermark(wallet_trait, network, reopened);
    let err = signer2
        .sign(b"block-hash-CONFLICT", &account, &commit_block_ctx)
        .expect_err("equivocating commit block must fail closed");
    assert!(err.to_string().contains("double-sign refused"));
}

#[test]
fn consensus_rejects_an_account_missing_from_the_active_wallet() {
    let settings = Arc::new(ProtocolSettings::default());
    let wallet = Arc::new(Nep6Wallet::create(
        Some("consensus-missing-account".to_string()),
        None,
        settings,
    ));
    let wallet_trait: Arc<dyn Wallet> = wallet;
    let signer = WalletConsensusSigner::new(wallet_trait);
    let missing = KeyPair::from_private_key(&[0x32; 32])
        .expect("missing validator key")
        .get_script_hash();
    let context = neo_consensus::ConsensusSignContext {
        block_index: 43,
        view_number: 1,
        message_type: ConsensusMessageType::Commit,
        proposal_digest: Some(UInt256::from([0x43; 32])),
        commit_block_hash: true,
        message_bytes: None,
        unsigned_header: None,
        tx_hashes: Vec::new(),
    };

    assert!(!signer.can_sign(&missing));
    signer
        .sign(&[4, 3, 2, 1], &missing, &context)
        .expect_err("a missing wallet account must fail closed");
}

#[cfg(all(feature = "tee", not(feature = "tee-sgx")))]
#[tokio::test(flavor = "multi_thread")]
async fn tee_ordered_candidates_fail_closed_against_local_view() {
    // Both the privacy-mode path and the diagnostics TEE path produce
    // candidates from the TEE ordered hash table strictly intersected
    // with the bounded local-only isolation view. A hash the TEE ordered
    // but the local pool never verified must never become a candidate.
    let system =
        neo_system::NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let pool = system.mempool();

    let temp = tempfile::tempdir().expect("temp dir");
    let runtime = crate::keystore::tee_integration::TeeRuntime::with_privacy(
        temp.path().to_path_buf(),
        "fcfs",
        1000,
        crate::keystore::tee_integration::PrivacyEncryption::TeeSealedKey,
    )
    .expect("privacy runtime");

    let tx_hash = [9u8; 32];
    runtime
        .mempool
        .add_transaction(
            tx_hash,
            b"consensus-privacy-candidates".to_vec(),
            1_000,
            0,
            [7u8; 20],
        )
        .expect("add encrypted entry");
    let summary = runtime.mempool.resolve_pending();
    assert_eq!(summary.resolved, 1);
    assert_eq!(summary.rejected, 0);
    // The TEE now has the hash ordered...
    assert_eq!(runtime.mempool.get_ordered_hashes(10), vec![tx_hash]);

    // ...but the local isolation view never verified it, so the
    // intersection is empty and no candidate is produced.
    let candidates = MempoolCandidateSource::tee_ordered_candidates(
        &runtime,
        &pool,
        system.tx_firewall(),
        system.current_block_index(),
        10,
    );
    assert!(
        candidates.is_empty(),
        "TEE-ordered hashes must fail closed against the local isolation view"
    );

    runtime.shutdown().expect("runtime shutdown");
    system.shutdown().await.expect("system shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn load_validators_and_compute_next_consensus_respect_committee_boundary() {
    use neo_execution::native::helpers::NativeHelpers;

    let settings = ProtocolSettings::testnet();
    let system = neo_system::NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let committee_count = settings.committee_members_count();
    assert!(committee_count > 1);

    let validators = load_validators(&system);
    assert!(!validators.is_empty());

    let expected_bft = NativeHelpers::get_bft_address(&validators);
    // Non-refresh height keeps the current validator BFT address.
    assert_eq!(
        compute_next_consensus(&system, 1, &validators),
        expected_bft
    );
    // Refresh height computes via compute_next_block_validators_snapshot cleanly.
    assert_eq!(
        compute_next_consensus(&system, committee_count as u32, &validators),
        expected_bft
    );

    system.shutdown().await.expect("system shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn verification_context_rejects_duplicate_oracle_response_transaction() {
    use neo_execution::ledger::TransactionVerificationContext;
    use neo_protocol::payloads::{
        OracleResponse, OracleResponseCode, Signer, TransactionAttribute, WitnessScope,
    };
    use neo_protocol::witness::Witness;

    let settings = ProtocolSettings::testnet();
    let system = neo_system::NeoSystem::new(settings, None, None).expect("neo system");
    let store_cache = system.store_cache();
    let snapshot = store_cache.data_cache();

    let mut verification_context = TransactionVerificationContext::new();
    let signer_account = neo_primitives::UInt160::from([0x11; 20]);

    let make_oracle_tx = |nonce: u32| {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_script(vec![0x40]); // RET
        tx.set_signers(vec![Signer::new(signer_account, WitnessScope::NONE)]);
        tx.set_attributes(vec![TransactionAttribute::OracleResponse(
            OracleResponse::new(77, OracleResponseCode::Success, vec![1, 2, 3]),
        )]);
        tx.set_witnesses(vec![Witness::new()]);
        tx
    };

    let tx1 = make_oracle_tx(1);
    let tx2 = make_oracle_tx(2);
    assert!(verification_context.check_transaction(&tx1, &[], snapshot));
    verification_context.add_transaction(&tx1);
    assert!(
        !verification_context.check_transaction(&tx2, &[], snapshot),
        "duplicate OracleResponse id inside the same block must be rejected even if already verified"
    );

    system.shutdown().await.expect("system shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn consensus_extensible_screen_and_prev_timestamp_ordering() {
    use neo_consensus::{
        ChangeViewMessage, ChangeViewReason, ConsensusMessageType, ConsensusPayload,
        ConsensusService,
    };
    use neo_primitives::UnhandledExceptionPolicy;
    use neo_protocol::payloads::extensible::Extensible as ExtensiblePayload;
    use neo_protocol::witness::Witness;
    use tokio::sync::mpsc;

    let settings = ProtocolSettings::testnet();
    let system = neo_system::NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let wallet: Arc<dyn Wallet> = Arc::new(Nep6Wallet::create(
        Some("consensus-extensible-test".to_string()),
        None,
        Arc::new(settings.clone()),
    ));
    let mut actor = ConsensusActor::new(
        system.clone(),
        DbftSettings {
            recovery_logs: String::new(),
            ignore_recovery_logs: true,
            auto_start: false,
            network: settings.network,
            max_block_size: settings.max_block_size,
            max_block_system_fee: 900_000_000_000,
            exception_policy: UnhandledExceptionPolicy::Continue,
            role: None,
            remote_signer: None,
        },
        wallet,
    );

    let validators = load_validators(&system);
    let validator_infos: Vec<neo_consensus::ValidatorInfo> = validators
        .iter()
        .enumerate()
        .map(|(idx, pk)| neo_consensus::ValidatorInfo {
            index: idx as u8,
            public_key: pk.clone(),
            script_hash: neo_execution::Contract::create_signature_contract(pk.clone())
                .script_hash(),
        })
        .collect();
    let (ev_tx, _ev_rx) = mpsc::channel(16);
    let mut service = ConsensusService::new(
        settings.network,
        validator_infos.clone(),
        Some(0),
        Vec::new(),
        ev_tx,
    );

    // Calling set_prev_timestamp after start() preserves prev_timestamp.
    service.start(1, 20_000, UInt256::zero(), 0).expect("start");
    service.set_prev_timestamp(12_345);
    assert_eq!(service.context().prev_timestamp, 12_345);

    actor.validator_infos = validator_infos.clone();
    actor.service = Some(service);
    actor.current_block_index = Some(1);

    // Build an unsigned-looking consensus ChangeView payload wrapped in ExtensiblePayload
    // with mismatched sender; if screened before service.process_message, service state is untouched.
    let cv = ChangeViewMessage::new(1, 0, 1, 25_000, ChangeViewReason::Timeout);
    let cp = ConsensusPayload::new(
        settings.network,
        1,
        1,
        0,
        ConsensusMessageType::ChangeView,
        cv.serialize(),
    );
    let dummy_sig = vec![0x11; 64];
    let mut invocation = Vec::with_capacity(2 + 64);
    invocation.push(0x0c); // PUSHDATA1
    invocation.push(64);
    invocation.extend_from_slice(&dummy_sig);

    let mut wrong_sender_payload = ExtensiblePayload::new();
    wrong_sender_payload.category = "dBFT".to_string();
    wrong_sender_payload.valid_block_start = 0;
    wrong_sender_payload.valid_block_end = 1;
    wrong_sender_payload.sender = validator_infos[0].script_hash; // validator_index is 1, sender is 0 -> mismatch
    wrong_sender_payload.data = cp.to_message_bytes();
    wrong_sender_payload.witness = Witness::new_with_scripts(invocation.clone(), Vec::new());
    actor.on_extensible_payload(wrong_sender_payload);
    assert!(
        actor
            .service
            .as_ref()
            .unwrap()
            .context()
            .change_views
            .is_empty(),
        "mismatched ExtensiblePayload sender must be screened out before service.process_message"
    );

    let mut bad_window_payload = ExtensiblePayload::new();
    bad_window_payload.category = "dBFT".to_string();
    bad_window_payload.valid_block_start = 1; // must be 0
    bad_window_payload.valid_block_end = 1;
    bad_window_payload.sender = validator_infos[1].script_hash;
    bad_window_payload.data = cp.to_message_bytes();
    bad_window_payload.witness = Witness::new_with_scripts(invocation, Vec::new());
    actor.on_extensible_payload(bad_window_payload);
    assert!(
        actor
            .service
            .as_ref()
            .unwrap()
            .context()
            .change_views
            .is_empty(),
        "non-zero valid_block_start must be screened out"
    );

    system.shutdown().await.expect("system shutdown");
}

#[test]
fn hardware_wallet_account_without_exportable_keypair_can_sign_consensus() {
    use neo_consensus::{ConsensusMessageType, ConsensusSignContext, ConsensusSigner};
    use neo_primitives::UInt160;
    use neo_wallets::external_key::{AccountIndex, ExternalKeyAccount, SigningBackend};
    use neo_wallets::{KeyPair, Version, WalletAccount, WalletError, WalletResult};

    #[derive(Clone)]
    struct StubBackend(KeyPair);
    impl SigningBackend for StubBackend {
        fn kind(&self) -> &'static str {
            "HSM"
        }
        fn sign_data(&self, data: &[u8]) -> WalletResult<Vec<u8>> {
            self.0.sign(data)
        }
        fn is_locked(&self) -> bool {
            false
        }
        fn lock(&self) {}
        fn unlock(&self, _password: &str) -> WalletResult<bool> {
            Ok(true)
        }
        fn verify_password(&self, _password: &str) -> WalletResult<bool> {
            Ok(true)
        }
    }

    struct StubExternalWallet {
        version: Version,
        accounts: AccountIndex<StubBackend>,
        backend: StubBackend,
        script_hash: UInt160,
    }

    impl Wallet for StubExternalWallet {
        fn name(&self) -> &str {
            "stub-external"
        }
        fn path(&self) -> Option<&str> {
            None
        }
        fn version(&self) -> &Version {
            &self.version
        }
        fn contains(&self, script_hash: &UInt160) -> bool {
            *script_hash == self.script_hash
        }
        fn create_account(&self, _private_key: &[u8]) -> WalletResult<Arc<dyn WalletAccount>> {
            Err(WalletError::Other("unsupported".to_string()))
        }
        fn create_account_with_contract(
            &self,
            _contract: Contract,
            _key_pair: Option<KeyPair>,
        ) -> WalletResult<Arc<dyn WalletAccount>> {
            Err(WalletError::Other("unsupported".to_string()))
        }
        fn create_account_watch_only(
            &self,
            _script_hash: UInt160,
        ) -> WalletResult<Arc<dyn WalletAccount>> {
            Err(WalletError::Other("unsupported".to_string()))
        }
        fn delete_account(&self, _script_hash: &UInt160) -> WalletResult<bool> {
            Ok(false)
        }
        fn get_account(&self, script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
            self.accounts.get_account(script_hash)
        }
        fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
            self.accounts.get_accounts()
        }
        fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
            self.accounts.get_default_account()
        }
        fn set_default_account(&self, _script_hash: &UInt160) -> WalletResult<()> {
            Ok(())
        }
        fn import_wif(&self, _wif: &str) -> WalletResult<Arc<dyn WalletAccount>> {
            Err(WalletError::Other("unsupported".to_string()))
        }
        fn import_nep2(
            &self,
            _nep2_key: &str,
            _password: &str,
        ) -> WalletResult<Arc<dyn WalletAccount>> {
            Err(WalletError::Other("unsupported".to_string()))
        }
        fn export(&self, _path: &str, _password: &str) -> WalletResult<()> {
            Ok(())
        }
        fn change_password(&self, _old_password: &str, _new_password: &str) -> WalletResult<bool> {
            Ok(false)
        }
        fn sign(&self, data: &[u8], script_hash: &UInt160) -> WalletResult<Vec<u8>> {
            if *script_hash != self.script_hash {
                return Err(WalletError::AccountNotFound(*script_hash));
            }
            self.backend.sign_data(data)
        }
        fn unlock(&self, _password: &str) -> WalletResult<bool> {
            Ok(true)
        }
        fn lock(&self) {}
        fn verify_password(&self, _password: &str) -> WalletResult<bool> {
            Ok(true)
        }
        fn save(&self) -> WalletResult<()> {
            Ok(())
        }
    }

    let settings = Arc::new(ProtocolSettings::testnet());
    let key_pair = KeyPair::generate().expect("generate key");
    let pubkey = key_pair.get_public_key_point().expect("pubkey");
    let contract = Contract::create_signature_contract(pubkey.clone());
    let script_hash = contract.script_hash();
    let backend = StubBackend(key_pair);
    let account = ExternalKeyAccount::new(
        backend.clone(),
        Arc::clone(&settings),
        Some("hw-validator".to_string()),
        &pubkey.to_bytes(),
        script_hash.to_array(),
    )
    .expect("create external key account");
    assert!(account.has_key());
    assert!(!account.is_locked());
    assert!(
        account.get_key().is_none(),
        "hardware/TEE account must not expose raw software KeyPair"
    );

    let mut map = HashMap::new();
    map.insert(script_hash, Arc::new(account));
    let accounts = AccountIndex::new(map, script_hash);
    let wallet: Arc<dyn Wallet> = Arc::new(StubExternalWallet {
        version: Version::nep6(),
        accounts,
        backend,
        script_hash,
    });

    assert_eq!(find_signing_key(&wallet, &[pubkey]), Some(0));

    let signer = controller::WalletConsensusSigner::new(wallet);
    assert!(signer.can_sign(&script_hash));
    let ctx = ConsensusSignContext {
        block_index: 1,
        view_number: 0,
        message_type: ConsensusMessageType::PrepareRequest,
        proposal_digest: None,
        commit_block_hash: false,
        message_bytes: None,
        unsigned_header: None,
        tx_hashes: Vec::new(),
    };
    let sig = signer
        .sign(b"consensus-payload", &script_hash, &ctx)
        .expect("WalletConsensusSigner must sign via Wallet::sign without KeyPair");
    assert_eq!(sig.len(), 64);
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_proposal_fires_change_view_once_with_block_rejected_by_policy_on_chain_tx() {
    use super::recovery::apply_proposal_verdict;
    use neo_consensus::{
        ChangeViewReason, ConsensusEvent, ConsensusMessageType, ConsensusService,
        ConsensusSignContext, ConsensusSigner, ProposalTransactionCheck,
        ProposalTransactionVerdict, RejectionCause, evaluate_proposal_transaction,
    };
    use neo_execution::native::NativeHelpers;
    use neo_primitives::{UInt160, UnhandledExceptionPolicy};
    use tokio::sync::mpsc;

    let settings = ProtocolSettings::testnet();
    let system = neo_system::NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let genesis_hash = system.block_hash_at(0).expect("genesis hash");
    let genesis_block = system
        .ledger_context()
        .get_block(&genesis_hash)
        .expect("genesis block");

    let wallet: Arc<dyn Wallet> = Arc::new(Nep6Wallet::create(
        Some("consensus-reject-once".to_string()),
        None,
        Arc::new(settings.clone()),
    ));
    let mut actor = ConsensusActor::new(
        system.clone(),
        DbftSettings {
            recovery_logs: String::new(),
            ignore_recovery_logs: true,
            auto_start: false,
            network: settings.network,
            max_block_size: settings.max_block_size,
            max_block_system_fee: 900_000_000_000,
            exception_policy: UnhandledExceptionPolicy::Continue,
            role: None,
            remote_signer: None,
        },
        wallet,
    );

    let validators = load_validators(&system);
    let validator_infos: Vec<neo_consensus::ValidatorInfo> = validators
        .iter()
        .enumerate()
        .map(|(idx, pk)| neo_consensus::ValidatorInfo {
            index: idx as u8,
            public_key: pk.clone(),
            script_hash: NativeHelpers::get_bft_address(std::slice::from_ref(pk)),
        })
        .collect();
    let (ev_tx, mut ev_rx) = mpsc::channel(16);
    let mut service = ConsensusService::new(
        settings.network,
        validator_infos,
        Some(1),
        Vec::new(),
        ev_tx,
    );
    struct DummySigner;
    impl ConsensusSigner for DummySigner {
        fn sign(
            &self,
            _data: &[u8],
            _account: &UInt160,
            _context: &ConsensusSignContext,
        ) -> neo_consensus::ConsensusResult<Vec<u8>> {
            Ok(vec![0x55; 64])
        }
        fn can_sign(&self, _account: &UInt160) -> bool {
            true
        }
    }
    service.set_signer(Some(Arc::new(DummySigner)));
    service
        .start(
            1,
            genesis_block.header.timestamp() + 15_000,
            genesis_hash,
            0,
        )
        .expect("start");

    // Seed an on-chain/invalid proposal scenario directly through apply_proposal_verdict + guard:
    let bad_hash = UInt256::from([0xAB; 32]);
    let mut on_chain_check = ProposalTransactionCheck::verified(10);
    on_chain_check.already_on_chain = true;
    let verdict = evaluate_proposal_transaction(
        &on_chain_check,
        &neo_consensus::ProposalLimits::new(512, 1024 * 1024, 900_000_000_000),
    );
    assert_eq!(
        verdict,
        ProposalTransactionVerdict::Reject {
            reason: ChangeViewReason::BlockRejectedByPolicy,
            cause: RejectionCause::AlreadyOnChain,
        }
    );

    // Calling apply_proposal_verdict for AlreadyOnChain emits BlockRejectedByPolicy
    // and does NOT record `bad_hash` in `rejected_hashes`.
    assert!(apply_proposal_verdict(
        &mut service,
        &bad_hash,
        verdict,
        100
    ));
    assert!(
        service.context().rejected_tx_validators.is_empty(),
        "AlreadyOnChain must not pollute rejected_tx_validators"
    );
    let mut cv_count = 0usize;
    while let Ok(ev) = ev_rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = ev
            && payload.message_type == ConsensusMessageType::ChangeView
        {
            cv_count += 1;
        }
    }
    assert_eq!(cv_count, 1);

    // Simulate prepare_request received with an oversized empty limit or repeated try_prepare_response:
    // once `proposal_rejected` is set, repeated `try_prepare_response` calls are no-ops until reset.
    actor.service = Some(service);
    actor.my_index = Some(1);
    actor.proposal_rejected = true;
    // Mark prepare_request_received = true, transactions_available = false on service context.
    // Even if `try_prepare_response` runs repeatedly, no additional ChangeView is emitted.
    actor.try_prepare_response(200);
    actor.try_prepare_response(300);
    let mut extra_cv = 0usize;
    while let Ok(ev) = ev_rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = ev
            && payload.message_type == ConsensusMessageType::ChangeView
        {
            extra_cv += 1;
        }
    }
    assert_eq!(extra_cv, 0);

    actor.reset_round_state();
    assert!(!actor.proposal_rejected);
}

#[test]
fn backup_proposal_conflict_check_detects_later_or_missing_proposed_hash() {
    use neo_protocol::payloads::{
        Signer, Transaction, conflicts::Conflicts, transaction_attribute::TransactionAttribute,
    };

    let target_tx = Transaction::new();
    let target_hash = target_tx.hash();

    let mut conflicting_tx = Transaction::new();
    conflicting_tx.set_attributes(vec![TransactionAttribute::Conflicts(Conflicts {
        hash: target_hash,
    })]);
    let signer = Signer::new(
        neo_primitives::UInt160::from([0x11; 20]),
        neo_primitives::WitnessScope::CALLED_BY_ENTRY,
    );
    conflicting_tx.set_signers(vec![signer]);

    // When `proposed_hashes` is `[conflicting_tx, target_tx]` and `target_tx` has not been
    // added to `existing` yet (either later in the batch or missing from mempool),
    // `conflicts_with_context` must still detect the conflict against `proposed_hashes`.
    let proposed_hashes: std::collections::HashSet<neo_primitives::UInt256> =
        [conflicting_tx.hash(), target_hash].into_iter().collect();
    assert!(
        super::policy::conflicts_with_context(
            &conflicting_tx,
            &proposed_hashes,
            &std::collections::HashMap::new()
        ),
        "conflict against a later or missing proposed hash must be detected"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn primary_prepare_request_broadcasts_inv_for_proposed_transactions() {
    use neo_consensus::ConsensusEvent;
    use neo_consensus::messages::PrepareRequestMessage;
    use neo_p2p::p2p::ProtocolMessage;
    use neo_p2p::p2p::local_node::BroadcastEvent;
    use neo_p2p::p2p::messages::NetworkMessage;
    use neo_p2p::p2p::payloads::InventoryType;
    use neo_primitives::UnhandledExceptionPolicy;

    let settings = ProtocolSettings::testnet();
    let system = neo_system::NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let local_node = system
        .local_node_handle()
        .local_node_state()
        .await
        .expect("local node state");
    let mut ln_cfg = local_node.config();
    ln_cfg.broadcast_history_limit = 64;
    local_node.apply_channels_config(&ln_cfg);

    let wallet: Arc<dyn Wallet> = Arc::new(Nep6Wallet::create(
        Some("consensus-inv-broadcast".to_string()),
        None,
        Arc::new(settings.clone()),
    ));
    let mut actor = ConsensusActor::new(
        system.clone(),
        DbftSettings {
            recovery_logs: String::new(),
            ignore_recovery_logs: true,
            auto_start: false,
            network: settings.network,
            max_block_size: settings.max_block_size,
            max_block_system_fee: 2_000_000_000,
            exception_policy: UnhandledExceptionPolicy::Continue,
            role: None,
            remote_signer: None,
        },
        wallet,
    );

    let validators = load_validators(&system);
    let proposed_tx = UInt256::from([0x7E; 32]);
    actor.validators = validators;
    actor.my_index = Some(0);

    let msg =
        PrepareRequestMessage::new(1, 0, 0, 0, UInt256::zero(), 15_000, 99, vec![proposed_tx]);
    let payload = neo_consensus::ConsensusPayload {
        network: settings.network,
        block_index: 1,
        validator_index: 0,
        view_number: 0,
        message_type: ConsensusMessageType::PrepareRequest,
        data: msg.serialize(),
        witness: vec![0x42; 64],
        commit_persistence: None,
    };

    actor.broadcast_consensus_message(payload).await;

    let history = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let items = local_node.broadcast_history();
            if items.len() >= 2 {
                break items;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("LocalNode must record Extensible + Inv(TX) broadcasts");

    let has_tx_inv = history.iter().any(|event| {
        let BroadcastEvent::Direct(raw) = event else {
            return false;
        };
        matches!(
            NetworkMessage::from_bytes_with_handshake(raw, true),
            Ok(NetworkMessage {
                payload: ProtocolMessage::Inv(inv),
                ..
            }) if inv.inventory_type == InventoryType::Transaction
                && inv.hashes == vec![proposed_tx]
        )
    });
    assert!(
        has_tx_inv,
        "PrepareRequest broadcast must announce proposed transaction hashes via Inv(Transaction)"
    );
}

fn idle_consensus_actor(settings: &ProtocolSettings, dir: &tempfile::TempDir) -> ConsensusActor {
    let system = neo_system::NeoSystem::new(settings.clone(), None, None).expect("neo system");
    idle_actor_on(system, dir)
}

pub(super) fn idle_actor_on(
    system: Arc<neo_system::NeoSystem>,
    dir: &tempfile::TempDir,
) -> ConsensusActor {
    use neo_primitives::UnhandledExceptionPolicy;
    let settings = system.settings().clone();
    let wallet: Arc<dyn Wallet> = Arc::new(Nep6Wallet::create(
        Some("consensus-event-fence".to_string()),
        None,
        Arc::new(settings.clone()),
    ));
    ConsensusActor::new(
        system,
        DbftSettings {
            recovery_logs: dir.path().join("recovery").display().to_string(),
            ignore_recovery_logs: true,
            auto_start: false,
            network: settings.network,
            max_block_size: settings.max_block_size,
            max_block_system_fee: 2_000_000_000,
            exception_policy: UnhandledExceptionPolicy::Continue,
            role: None,
            remote_signer: None,
        },
        wallet,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn primary_proposes_between_watchdog_ticks() {
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;
    let dir = tempfile::tempdir().expect("flight recorder directory");
    let mut actor = idle_consensus_actor(&ProtocolSettings::default(), &dir);
    let validators = ProtocolSettings::testnet()
        .standby_validators()
        .into_iter()
        .enumerate()
        .map(|(index, key)| ValidatorInfo {
            index: index as u8,
            script_hash: NativeHelpers::get_bft_address(std::slice::from_ref(&key)),
            public_key: key,
        })
        .collect();
    // Observe the real actor's transaction request without signing or relaying.
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut service =
        ConsensusService::new(actor.settings.network, validators, Some(1), vec![], tx);
    let start = ConsensusActor::current_time_ms();
    service.set_expected_block_time(125);
    service.start(1, start, UInt256::zero(), 0).expect("start");
    assert!(service.context().is_primary());
    assert_eq!(service.context().get_timeout(), 125);
    actor.service = Some(service);
    actor.current_block_index = Some(1);
    let cancel = CancellationToken::new();
    let run = actor.run(cancel.clone(), false);
    let check = async {
        let event = tokio::time::timeout(Duration::from_millis(850), rx.recv()).await;
        let elapsed = ConsensusActor::current_time_ms().saturating_sub(start);
        cancel.cancel();
        eprintln!("primary request after {elapsed} ms");
        assert!(matches!(
            event,
            Ok(Some(neo_consensus::ConsensusEvent::RequestTransactions {
                block_index: 1,
                ..
            }))
        ));
        assert!(elapsed > 125, "proposal woke too early");
    };
    tokio::join!(run, check);
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_view_changed_and_request_transactions_events_do_not_corrupt_active_round() {
    use neo_consensus::{ConsensusContext, ConsensusEvent};
    let dir = tempfile::tempdir().expect("flight recorder directory");
    let settings = ProtocolSettings::default();
    let mut actor = idle_consensus_actor(&settings, &dir);

    let view_changes = || {
        crate::ops::metrics::telemetry()
            .export_prometheus()
            .lines()
            .find_map(|line| line.strip_prefix("neo_consensus_view_changes_total "))
            .expect("view changes metric")
            .parse::<u64>()
            .expect("counter")
    };
    let before = view_changes();
    let service_at = |view| {
        let mut context = ConsensusContext::new(10, Vec::new(), None, None);
        context.view_number = view;
        let (tx, _) = tokio::sync::mpsc::channel(1);
        ConsensusService::with_context(settings.network, context, Vec::new(), tx)
    };
    actor.current_block_index = Some(10);
    actor.current_view = 2;
    actor.service = Some(service_at(2));
    actor.sync_view_from_service();
    actor.proposal_rejected = true;
    actor
        .proposal_transactions
        .insert(UInt256::from([0x11; 32]), Transaction::new());

    // Stale ViewChanged from earlier block and earlier view must be ignored.
    actor
        .on_service_event(ConsensusEvent::ViewChanged {
            block_index: 9,
            old_view: 2,
            new_view: 3,
        })
        .await;
    actor
        .on_service_event(ConsensusEvent::ViewChanged {
            block_index: 10,
            old_view: 0,
            new_view: 1,
        })
        .await;
    assert_eq!(actor.current_view, 2);
    assert!(actor.proposal_rejected);
    assert_eq!(actor.proposal_transactions.len(), 1);
    assert_eq!(view_changes(), before);
    assert_eq!(actor.flight_recorder.len(), 0);

    // Stale RequestTransactions from block 9 must be ignored.
    actor
        .on_service_event(ConsensusEvent::RequestTransactions {
            block_index: 9,
            max_count: 10,
        })
        .await;

    // A newer ViewChanged for the active block advances current_view and clears round state.
    actor.service = Some(service_at(3));
    actor
        .on_service_event(ConsensusEvent::ViewChanged {
            block_index: 10,
            old_view: 2,
            new_view: 3,
        })
        .await;
    assert_eq!(actor.current_view, 3);
    assert!(!actor.proposal_rejected);
    assert!(actor.proposal_transactions.is_empty());
    actor.sync_view_from_service();
    assert_eq!(view_changes(), before + 1);

    // The timer and inbound relay paths observe the transition before the queued event.
    actor.service = Some(service_at(4));
    actor.sync_view_from_service();
    assert_eq!(actor.current_view, 4);
    actor.proposal_rejected = true;
    actor
        .on_service_event(ConsensusEvent::ViewChanged {
            block_index: 10,
            old_view: 3,
            new_view: 4,
        })
        .await;
    assert!(
        actor.proposal_rejected,
        "duplicate event must preserve the new view"
    );
    assert_eq!(view_changes(), before + 2);
    assert_eq!(actor.flight_recorder.len(), 2);

    // A ChangeView payload stamped with old view 0 (target view 1) must still pass
    // the view fence when current_view == 1, and only be dropped once current_view > 1.
    let cv_for_view1 = neo_consensus::ConsensusPayload::new(
        settings.network,
        10,
        0,
        0,
        neo_consensus::ConsensusMessageType::ChangeView,
        vec![0x01, 0x02],
    );
    actor.current_view = 1;
    assert!(!actor.should_drop_broadcast_message(&cv_for_view1));
    actor
        .on_service_event(ConsensusEvent::BroadcastMessage(cv_for_view1.clone()))
        .await;
    actor.current_view = 2;
    assert!(actor.should_drop_broadcast_message(&cv_for_view1));
    actor
        .on_service_event(ConsensusEvent::BroadcastMessage(cv_for_view1))
        .await;
}

#[test]
fn candidate_block_template_invalidates_on_height_revision_cap_and_rejected() {
    let h1 = UInt256::from([0x11; 32]);
    let h2 = UInt256::from([0x22; 32]);
    let rejected = HashSet::from([h1]);
    let tpl = CandidateBlockTemplate {
        block_index: 100,
        prev_hash: h1,
        verified_revision: 7,
        quarantine_revision: 3,
        firewall_revision: 2,
        max_count: 50,
        rejected_hashes: rejected.clone(),
        hashes: vec![h2],
        transactions: HashMap::new(),
    };
    let round = (100, h1);
    assert!(tpl.matches(round, 7, 3, 2, 50, &rejected));
    assert!(!tpl.matches((101, h1), 7, 3, 2, 50, &rejected));
    assert!(!tpl.matches((100, h2), 7, 3, 2, 50, &rejected));
    assert!(!tpl.matches(round, 8, 3, 2, 50, &rejected));
    assert!(!tpl.matches(round, 7, 4, 2, 50, &rejected));
    assert!(!tpl.matches(round, 7, 3, 3, 50, &rejected));
    assert!(!tpl.matches(round, 7, 3, 2, 51, &rejected));
    assert!(!tpl.matches(round, 7, 3, 2, 50, &HashSet::new()));
}

#[test]
fn accept_recovery_context_filters_stale_and_future_heights() {
    use super::recovery::accept_recovery_context;
    use neo_consensus::ConsensusContext;

    let settings = ProtocolSettings::testnet();
    let make_ctx = |height: u32| {
        let mut ctx = ConsensusContext::new(settings.network, Vec::new(), None, None);
        ctx.block_index = height;
        ctx
    };

    // Stale height from previously finalized block (normal on every new block).
    assert!(accept_recovery_context(Some(make_ctx(100)), 101).is_none());
    // Exact height matches and resumes.
    let resumed = accept_recovery_context(Some(make_ctx(100)), 100);
    assert_eq!(resumed.map(|c| c.block_index), Some(100));
    // Future height is ignored.
    assert!(accept_recovery_context(Some(make_ctx(100)), 99).is_none());
    // None stays None.
    assert!(accept_recovery_context(None, 100).is_none());
}

#[test]
fn consensus_controller_start_and_empty_wallet_change_do_not_panic_without_tokio_runtime() {
    use super::controller::DbftConsensusController;
    use neo_system::events::handlers::WalletChangedHandler;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let system = rt.block_on(async {
        neo_system::NeoSystem::new(ProtocolSettings::testnet(), None, None).expect("neo system")
    });
    let settings = DbftSettings {
        recovery_logs: String::new(),
        ignore_recovery_logs: true,
        auto_start: true,
        network: ProtocolSettings::testnet().network,
        max_block_size: 262_144,
        max_block_system_fee: 900_000_000_000,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::Ignore,
        role: None,
        remote_signer: None,
    };
    let wallet = Arc::new(Nep6Wallet::create(
        Some("shutdown-guard-test".to_string()),
        None,
        Arc::new(ProtocolSettings::testnet()),
    ));
    let signer: Arc<dyn ConsensusSigner> = Arc::new(WalletConsensusSigner::new(wallet));
    let controller = DbftConsensusController::new_with_signer(system.clone(), settings, signer);

    // Run on a bare OS thread with no active Tokio runtime (mimicking Drop / shutdown).
    let handle = std::thread::spawn(move || {
        controller.wallet_provider_wallet_changed_handler(None);
        assert!(!controller.is_running());
        assert!(!controller.start());
        assert!(!controller.is_running());
    });
    handle
        .join()
        .expect("controller must not panic outside Tokio runtime");
    rt.block_on(async {
        system.shutdown().await.expect("system shutdown");
    });
}

#[test]
fn initial_sync_peer_shortage_only_applies_to_the_sampled_tip() {
    let pending = DbftRound::InitialSyncPeers {
        committed: 50,
        observed: 1,
        minimum: 2,
    };
    assert!(!pending.matches_committed_height(49));
    assert!(pending.matches_committed_height(50));
    assert!(!pending.matches_committed_height(51));
    assert!(DbftRound::Standby(51).matches_committed_height(50));
    assert!(!DbftRound::Standby(0).matches_committed_height(u32::MAX));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_initial_sync_peer_shortage_tracks_the_live_controller() {
    use crate::config::{NodeConfig, NodeRole};
    use crate::ops::role::RoleMonitor;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    let settings = ProtocolSettings {
        network: 42,
        validators_count: 4,
        standby_committee: (1..=4)
            .map(|n| {
                KeyPair::from_private_key(&[n; 32])
                    .unwrap()
                    .get_public_key_point()
                    .unwrap()
            })
            .collect(),
        seed_list: Vec::new(),
        ..Default::default()
    };
    let mut config = NodeConfig::parse_deployment(
        "[dbft]\nenabled=true\nauto_start=true\nmin_sync_peers=2",
        None,
        Some(NodeRole::Candidate),
    )
    .unwrap();
    config.role_public_key = Some(neo_cryptography::Hex::encode(
        settings.standby_committee[0].as_bytes(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut dbft = config.dbft_settings(&settings).unwrap().unwrap();
    dbft.recovery_logs = dir.path().join("recovery").display().to_string();
    let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
    wallet.create_account(&[1; 32]).unwrap();
    let system = neo_system::NeoSystem::new(settings, None, None).unwrap();
    let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
    let controller = Arc::new(DbftConsensusController::new_with_signer(
        system.clone(),
        dbft,
        Arc::new(WalletConsensusSigner::new(wallet)),
    ));
    system
        .add_service::<DbftConsensusController, _>(controller.clone())
        .unwrap();
    let local = system.local_node_state().await.unwrap();
    let first = SocketAddr::from((Ipv4Addr::LOCALHOST, 12001));
    let second = SocketAddr::from((Ipv4Addr::LOCALHOST, 12002));
    local.add_peer(first, None, 0, 0, 0);
    assert!(controller.start());
    monitor.update(&system, None, None);

    // Reconcile without resampling the election, as health does between ticks.
    // A spawned actor may still be waiting for the first peer table response.
    let observe = || {
        let mut status = monitor.status();
        monitor.reconcile_round(&mut status);
        serde_json::to_value(status).unwrap()
    };
    let wait = |state: &'static str, peers: Option<u64>| {
        let observe = &observe;
        async move {
            tokio::time::timeout(Duration::from_secs(6), async {
                loop {
                    let live = observe();
                    if live["state"] == state && live["initial_sync_peers"].as_u64() == peers {
                        assert_eq!(live["min_sync_peers"].as_u64(), peers.map(|_| 2));
                        if peers.is_none() {
                            assert!(live.get("initial_sync_peers").is_none());
                            assert!(live.get("min_sync_peers").is_none());
                        }
                        return live;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("expected {state} with peers {peers:?}, got {}", observe()))
        }
    };
    let pending = wait("waiting_for_round", Some(1)).await;
    assert_eq!(pending["validator_for_next_block"], true);
    assert_eq!(pending["dbft_running"], true);
    assert_eq!(pending["ready"], false);
    assert!(pending["signing_height"].is_null());
    monitor.update(&system, None, None);
    assert_eq!(serde_json::to_value(monitor.status()).unwrap(), pending);

    // Enough peers, but one is ahead. This still blocks initial sync for a
    // different reason, so the cached shortage must no longer be reported.
    local.add_peer(second, None, 0, 0, 1);
    wait("waiting_for_round", None).await;
    assert!(local.remove_peer(&second));
    local.add_peer(second, None, 0, 0, 0);
    let admitted = wait("validating", None).await;
    assert_eq!(admitted["signing_height"], 1);
    assert!(local.remove_peer(&second));
    assert_eq!(observe()["ready"], true);

    assert!(controller.stop_async(Duration::from_secs(2)).await);
    wait("stopped", None).await;
    assert!(local.remove_peer(&first));
    assert!(controller.start());
    wait("waiting_for_round", Some(0)).await;
    assert!(controller.stop_async(Duration::from_secs(2)).await);
    wait("stopped", None).await;
    system.shutdown().await.unwrap();
}
