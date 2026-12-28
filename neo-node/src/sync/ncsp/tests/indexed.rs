//! Repeatable signed role snapshots without a network or an environment key.
use super::*;
use neo_cryptography::pqc::MlDsa65KeyPair;
use neo_storage::persistence::providers::MemoryStore;
use neo_system::snapshot_history::SnapshotHistory;
use std::path::{Path, PathBuf};

const TIP: u32 = 6;

fn enable_reads(system: &NeoSystem) {
    let reads = system.state_reads();
    reads.set_persistent_store(Arc::new(MemoryStore::new()));
    reads.set_enabled(true);
}

fn rows(store: &dyn Store) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut result = Vec::new();
    store
        .try_snapshot()
        .unwrap()
        .try_visit_logical_entries(&mut |key, value| {
            result.push((key.to_vec(), value.to_vec()));
            Ok(())
        })
        .unwrap();
    result
}

struct Fixture {
    source: Arc<NeoSystem>,
    blocks: Vec<Block>,
    key: MlDsa65KeyPair,
    path: PathBuf,
    _temp: tempfile::TempDir,
}

pub(in crate::sync) fn download_target() -> Arc<NeoSystem> {
    test_system_with_history(make_single_validator_settings().0, false)
}

pub(in crate::sync) fn download_fixture() -> (
    Arc<NeoSystem>,
    Arc<NeoSystem>,
    MlDsa65KeyPair,
    PathBuf,
    tempfile::TempDir,
) {
    let f = Fixture::build(false, None);
    let dest = f.target(false);
    (f.source, dest, f.key, f.path, f._temp)
}

impl Fixture {
    fn new(full: bool, retention: Option<u32>) -> Self {
        isolate_ncsp_trust_env();
        Self::build(full, retention)
    }

    fn build(full: bool, retention: Option<u32>) -> Self {
        let (settings, key, bft) = make_single_validator_settings();
        let source = test_system_with_history(settings.clone(), full);
        seed_genesis_state_validator(&source, &key);
        let (_, tracker, _, _) = attach_stateful_plugins(&source, retention, None);
        tracker
            .bootstrap_native_balances_from_snapshot(source.store_cache().data_cache(), 0)
            .unwrap();
        enable_reads(&source);
        let genesis = source.genesis_block();
        let mut prev = genesis.hash();
        let mut blocks = Vec::new();
        for h in 1..=TIP {
            let time = genesis.header.timestamp() + u64::from(h) * 15_000;
            let mut block = if h % 2 == 0 {
                make_gas_transfer_block(
                    prev,
                    h,
                    time,
                    bft,
                    bft,
                    UInt160::from([0x77; 20]),
                    1_000_000,
                    settings.network,
                    &key,
                )
            } else {
                make_empty_block(prev, h, time, bft)
            };
            block.header.witness = sign_header_witness(&block.header, settings.network, &key);
            prev = block.hash();
            source.persist_block(block.clone()).unwrap();
            blocks.push(block);
        }
        seed_state_validator_and_sign_root(&source, TIP, settings.network, &key);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("signed.ncsp");
        indexed::export_attached(&source, &path, 1).unwrap();
        let fixture = Self {
            source,
            blocks,
            path,
            key: MlDsa65KeyPair::generate().unwrap(),
            _temp: temp,
        };
        fixture.sign(&fixture.path);
        fixture
    }

    fn sign(&self, path: &Path) {
        detached_signature::sign_ncsp_file(path, &path.with_extension("ncsp.sig"), &self.key)
            .unwrap();
    }

    fn restore(&self, target: &Arc<NeoSystem>) -> anyhow::Result<ImportNcspSummary> {
        indexed::import_with_key(
            target,
            &self.path,
            self.key.public_key(),
            None,
            &Default::default(),
        )
    }

    fn target(&self, full: bool) -> Arc<NeoSystem> {
        test_system_with_history(self.source.settings().clone(), full)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_matches_all_indexes_and_continues_after_restore() {
    let f = Fixture::new(true, None);
    for full in [true, false] {
        let target = f.target(full);
        let (logs, tracker, _, _) = attach_stateful_plugins(&target, None, None);
        enable_reads(&target);
        let summary = f.restore(&target).unwrap();
        assert_eq!(summary.final_height, TIP);
        assert!(summary.tip_witness_verified);
        assert_live_root_indices(&target, TIP);
        let history =
            SnapshotHistory::read_bound(&target.store_cache(), target.settings().network, TIP)
                .unwrap()
                .unwrap();
        assert_eq!(history.version, 4);
        assert_eq!(history.full_state, full);
        assert_eq!(history.compact_through, None);
        let facts = history.application_logs.unwrap();
        assert_eq!(facts.verified_from, Some(1));
        assert_eq!(facts.block_logs, Some(TIP.into()));
        assert_eq!(facts.transaction_logs, Some((TIP / 2).into()));
        assert!(history.tokens_tracker.unwrap().nep17);
        let reads = history.state_reads.unwrap();
        assert!(reads.persistent);
        let coverage = reads.coverage.unwrap();
        assert_eq!(coverage.continuous_from, 1);
        assert_eq!(coverage.covered_blocks, u64::from(TIP));
        assert_eq!(coverage.ranges, 1);
        assert_eq!(
            rows(tracker.store().as_ref()),
            rows(
                f.source
                    .get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
                    .unwrap()
                    .unwrap()
                    .store()
                    .as_ref()
            )
        );
        for b in &f.blocks {
            assert!(logs.get_block_log(&b.hash()).is_some());
            for tx in &b.transactions {
                assert!(logs.get_transaction_log(&tx.hash()).is_some());
            }
            assert!(target.state_reads().get_block(b.index()).is_some());
        }
        assert_eq!(
            reconcile_balance(&target, UInt160::from([0x77; 20])),
            reconcile_balance(&f.source, UInt160::from([0x77; 20]))
        );
        assert!(f.restore(&target).is_err());
        let (settings, key, bft) = make_single_validator_settings();
        let last = f.blocks.last().unwrap();
        let mut next =
            make_empty_block(last.hash(), TIP + 1, last.header.timestamp() + 15_000, bft);
        next.header.witness = sign_header_witness(&next.header, settings.network, &key);
        target.persist_block(next.clone()).unwrap();
        assert_eq!(target.current_block_index(), TIP + 1);
        assert!(logs.get_block_log(&next.hash()).is_some());
        assert!(target.state_reads().get_block(TIP + 1).is_some());
        assert!(
            SnapshotHistory::read_bound(&target.store_cache(), settings.network, TIP + 1)
                .unwrap()
                .is_some()
        );
        target.shutdown().await.unwrap();
    }
    let bare = f.target(false);
    f.restore(&bare).unwrap();
    let history = SnapshotHistory::read(&bare.store_cache()).unwrap().unwrap();
    assert!(
        history.application_logs.is_none()
            && history.tokens_tracker.is_none()
            && history.state_reads.is_none()
    );
    bare.shutdown().await.unwrap();
    f.source.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_and_role_mismatches_leave_the_original_store_intact() {
    let f = Fixture::new(false, Some(3));
    let untouched = f.target(false);
    let initial = rows(untouched.store().as_ref());
    let other = MlDsa65KeyPair::generate().unwrap();
    assert!(
        indexed::import_with_key(
            &untouched,
            &f.path,
            other.public_key(),
            None,
            &Default::default()
        )
        .is_err()
    );
    assert!(
        import_local(&untouched, &f.path, &Default::default())
            .unwrap_err()
            .to_string()
            .contains("--trust-ncsp-indexes")
    );
    attach_stateful_plugins(&untouched, None, None);
    assert!(
        f.restore(&untouched)
            .unwrap_err()
            .to_string()
            .contains("ApplicationLogs configuration")
    );
    assert_eq!(rows(untouched.store().as_ref()), initial);
    let archive = f.target(true);
    assert!(
        f.restore(&archive)
            .unwrap_err()
            .to_string()
            .contains("complete archive")
    );
    let mut other_chain = f.source.settings().clone();
    other_chain.network += 1;
    let other_chain = make_test_system(other_chain);
    assert!(
        f.restore(&other_chain)
            .unwrap_err()
            .to_string()
            .contains("network or genesis")
    );
    let target = f.target(false);
    let (logs, _, _, _) = attach_stateful_plugins(&target, Some(3), None);
    f.restore(&target).unwrap();
    let history = SnapshotHistory::read(&target.store_cache())
        .unwrap()
        .unwrap();
    assert_eq!(
        history.application_logs.unwrap().verified_from,
        Some(TIP - 2)
    );
    for b in &f.blocks {
        assert_eq!(
            logs.get_block_log(&b.hash()).is_some(),
            b.index() >= TIP - 2
        );
    }
    for sys in [target, untouched, archive, other_chain, f.source] {
        sys.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_signed_stream_never_leaves_partial_indexes_and_can_be_retried() {
    let f = Fixture::new(false, None);
    let data = std::fs::read(&f.path).unwrap();
    let target = f.target(false);
    let (logs, tracker, _, _) = attach_stateful_plugins(&target, None, None);
    enable_reads(&target);
    for case in ["truncated", "trailing", "row-count"] {
        let mut bad = data.clone();
        match case {
            "truncated" => {
                bad.pop();
            }
            "trailing" => bad.push(0),
            _ => bad[12] ^= 1,
        }
        std::fs::write(&f.path, &bad).unwrap();
        f.sign(&f.path);
        f.restore(&target).expect_err(case);
        assert_eq!(target.current_block_index(), 0, "{case}");
        assert!(
            SnapshotHistory::read(&target.store_cache())
                .unwrap()
                .is_none()
        );
        assert!(!has_incomplete_ncsp_import(&target.store()));
        assert!(
            logs.get_block_log(&f.blocks.last().unwrap().hash())
                .is_none()
        );
        assert!(
            tracker
                .try_persisted_checkpoint()
                .unwrap()
                .is_none_or(|c| c.height == 0)
        );
        assert!(target.state_reads().get_block(TIP).is_none());
    }
    std::fs::write(&f.path, data).unwrap();
    f.sign(&f.path);
    f.restore(&target).unwrap();
    assert_eq!(target.current_block_index(), TIP);
    target.shutdown().await.unwrap();
    f.source.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_rejects_a_missing_historical_state_root_without_replacing_the_last_package() {
    let f = Fixture::new(true, None);
    let before = std::fs::read(&f.path).unwrap();
    let mut raw = vec![0xf0];
    raw.extend_from_slice(&2u32.to_be_bytes());
    let mut cache = neo_storage::persistence::StoreCache::new_from_store(f.source.store(), false);
    cache.delete(neo_storage::StorageKey::new(i32::MIN, raw));
    cache.try_commit().unwrap();
    drop(cache);
    assert!(
        indexed::export_attached(&f.source, &f.path, 1).is_err(),
        "missing non-tip archive root"
    );
    assert_eq!(std::fs::read(&f.path).unwrap(), before);
    f.source.shutdown().await.unwrap();
}

fn change_raw(store: &dyn Store, key: Vec<u8>, value: Option<Vec<u8>>) {
    let mut view = store.try_snapshot().unwrap();
    let s = Arc::get_mut(&mut view).unwrap();
    if let Some(value) = value {
        s.put(key, value).unwrap();
    } else {
        s.delete(key).unwrap();
    }
    s.try_commit().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_references_and_inconsistent_signed_roots_are_not_archives() {
    use neo_mpt::{Node, node_key};
    use neo_primitives::codec::{MemoryReader, Serializable};
    use neo_system::state_service::record_schema as schema;
    let f = Fixture::new(true, None);
    let store = f.source.store();
    let root = read_state_root_record(&f.source.store_cache(), 2)
        .unwrap()
        .unwrap();
    let node_key = |hash: &UInt256| schema::trie_node_key(&node_key(hash)).to_array();
    let key = node_key(&root.root_hash);
    let value = store.snapshot().try_get_bytes(&key).unwrap();
    let node = Node::deserialize(&mut MemoryReader::new(&value)).unwrap();
    let child = node
        .children()
        .iter()
        .flatten()
        .next()
        .or_else(|| node.next())
        .unwrap();
    let child_key = node_key(&child.try_hash().unwrap());
    let child_value = store.snapshot().try_get_bytes(&child_key).unwrap();
    let before = std::fs::read(&f.path).unwrap();
    for (key, value) in [(key, value), (child_key, child_value)] {
        change_raw(store.as_ref(), key.clone(), None);
        let err = indexed::export_attached(&f.source, &f.path, 1).unwrap_err();
        assert!(
            format!("{err:#}").contains("missing referenced archive trie node"),
            "{err:#}"
        );
        let mut trailing = value.clone();
        trailing.push(0);
        change_raw(store.as_ref(), key.clone(), Some(trailing));
        assert!(indexed::export_attached(&f.source, &f.path, 1).is_err());
        change_raw(store.as_ref(), key, Some(value));
    }
    let validated = schema::validated_state_root_record_key(TIP).to_array();
    let wrong = store.snapshot().try_get_bytes(&validated).unwrap();
    change_raw(
        store.as_ref(),
        schema::validated_state_root_record_key(2).to_array(),
        Some(wrong),
    );
    let err = indexed::export_attached(&f.source, &f.path, 1).unwrap_err();
    assert!(
        format!("{err:#}").contains("inconsistent signed archive root at 2"),
        "{err:#}"
    );
    assert_eq!(std::fs::read(&f.path).unwrap(), before);
    f.source.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_historical_receipt_is_detected_even_with_an_aligned_tip() {
    let f = Fixture::new(false, None);
    let logs = f
        .source
        .get_service::<neo_rpc_server::application_logs::ApplicationLogsService>()
        .unwrap()
        .unwrap();
    let mut key = vec![0x41];
    key.extend_from_slice(f.blocks[1].transactions[0].hash().as_ref());
    change_raw(logs.store().as_ref(), key, None);
    let err = indexed::export_attached(&f.source, &f.path, 1).unwrap_err();
    assert!(
        format!("{err:#}").contains("incomplete NCSP receipts at 2"),
        "{err:#}"
    );
    let target = f.target(false);
    attach_stateful_plugins(&target, None, None);
    f.restore(&target).unwrap();
    assert_eq!(target.current_block_index(), TIP);
    target.shutdown().await.unwrap();
    f.source.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_reexport_keeps_exactly_one_predecessor_and_does_not_upgrade_coverage() {
    isolate_ncsp_trust_env();
    let (mut settings, key, bft) = make_single_validator_settings();
    settings.max_traceable_blocks = 3;
    let src = make_test_system(settings.clone());
    seed_genesis_state_validator(&src, &key);
    let genesis = src.genesis_block();
    let mut prev = genesis.hash();
    let mut predecessor = UInt256::zero();
    for h in 1..=TIP {
        let mut b = make_empty_block(
            prev,
            h,
            genesis.header.timestamp() + 15_000 * u64::from(h),
            bft,
        );
        b.header.witness = sign_header_witness(&b.header, settings.network, &key);
        prev = b.hash();
        if h == TIP - 3 {
            predecessor = prev;
        }
        src.persist_block(b).unwrap();
    }
    seed_state_validator_and_sign_root(&src, TIP, settings.network, &key);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cutoff.ncsp");
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: TIP,
            tip_height: TIP,
            traceable_window: None,
            zstd_level: 1,
            token_holder_hints: Vec::new(),
        },
        &path,
    )
    .unwrap();
    let middle = test_system_with_history(settings.clone(), true);
    let info = import_ncsp_file(&middle, &path).unwrap();
    assert_eq!(info.traceable_window_start, TIP - 2);
    let out = dir.path().join("window.ncsp");
    indexed::export_attached(&middle, &out, 1).unwrap();
    let operator = MlDsa65KeyPair::generate().unwrap();
    detached_signature::sign_ncsp_file(&out, &out.with_extension("ncsp.sig"), &operator).unwrap();
    let target = make_test_system(settings);
    indexed::import_with_key(
        &target,
        &out,
        operator.public_key(),
        None,
        &Default::default(),
    )
    .unwrap();
    let cache = target.store_cache();
    let ck = SnapshotHistory::read(&cache).unwrap().unwrap();
    assert_eq!(ck.ledger_from, TIP - 2);
    assert!(!ck.full_state);
    assert_eq!(ck.compact_through, Some(TIP));
    let ledger = LedgerContract::new();
    assert_eq!(
        ledger.get_block_hash_by_index(&cache, TIP - 3).unwrap(),
        Some(predecessor)
    );
    assert!(
        ledger
            .get_trimmed_block(&cache, &predecessor)
            .unwrap()
            .is_none()
    );
    drop(cache);
    let mut stale = neo_storage::persistence::StoreCache::new_from_store(middle.store(), false);
    ledger.stage_block_hash_index(stale.data_cache(), TIP - 3, &UInt256::zero());
    stale.try_commit().unwrap();
    let err = indexed::export_attached(&middle, &out, 1).unwrap_err();
    assert!(format!("{err:#}").contains("predecessor"), "{err:#}");
    for node in [src, middle, target] {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logical_id_is_independent_of_ncsp_compression_and_pinned_on_inspection() {
    let fixture = Fixture::new(true, None);
    let compressed = fixture.path.with_file_name("second.ncsp");
    let capture = fixture.path.with_file_name("state.ncsi");
    indexed::export_attached(&fixture.source, &compressed, 12).unwrap();
    fixture.sign(&compressed);
    let inspect =
        |path: &Path, expected: Option<&str>, input: Option<&Path>, stream: Option<&Path>| {
            indexed::inspect(
                path,
                &path.with_extension("ncsp.sig"),
                fixture.key.public_key(),
                &crate::cli::InspectPins {
                    expect_id: expected.map(str::to_owned),
                    ..Default::default()
                },
                input,
                stream,
                &Default::default(),
            )
        };
    let one = inspect(&fixture.path, None, Some(&capture), None).unwrap();
    assert!(one.get("target").is_none());
    let target = crate::cli::InspectTarget {
        role: Some(crate::config::NodeRole::Exchange),
        network: Some(
            if fixture.source.settings().network == neo_primitives::constants::MAINNET_MAGIC {
                "testnet"
            } else {
                "mainnet"
            }
            .into(),
        ),
        ..Default::default()
    };
    let rejected = capture.with_extension("wrong-chain.ncsr");
    let err = indexed::inspect(
        &fixture.path,
        &fixture.path.with_extension("ncsp.sig"),
        fixture.key.public_key(),
        &Default::default(),
        None,
        Some(&rejected),
        &target,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("wrong network or genesis"),
        "{err:#}"
    );
    assert!(!rejected.exists());
    let id = one["snapshot_id"].as_str().unwrap();
    let second = inspect(&compressed, Some(id), None, None).unwrap();
    assert_ne!(one["package_sha256"], second["package_sha256"]);
    assert_eq!(one["sections"], second["sections"]);
    assert_eq!(one["contract_state"], second["contract_state"]);
    assert_eq!(one["checks"]["proof_verified"], false);
    assert_eq!(one["checks"]["execution_replayed"], false);
    assert_eq!(one["checks"]["ledger_checked"], false);
    assert_eq!(one["checks"]["state_root_verified"], false);
    assert_eq!(one["history"]["application_logs"]["transaction_logs"], 3);
    assert_eq!(
        one["history"]["state_reads"]["coverage"],
        serde_json::json!({
            "continuous_from":1,"covered_blocks":TIP,"ranges":1
        })
    );
    let input = std::fs::read(&capture).unwrap();
    assert_eq!(&input[..8], b"NCSI\x01\0\0\0");
    assert!(inspect(&fixture.path, None, Some(&capture), None).is_err());
    assert_eq!(std::fs::read(&capture).unwrap(), input);
    let missing = capture.with_extension("bad");
    assert!(inspect(&fixture.path, Some(&"a".repeat(64)), Some(&missing), None).is_err());
    assert!(!missing.exists());
    let stream = capture.with_extension("ncsr");
    assert!(inspect(&fixture.path, None, Some(&missing), Some(&stream)).is_err());
    assert!(!missing.exists() && !stream.exists());
    let wrong = "a".repeat(64);
    let err = inspect(&fixture.path, Some(&wrong), None, Some(&stream)).unwrap_err();
    assert!(err.to_string().contains("snapshot ID mismatch"), "{err:#}");
    assert!(!stream.exists());
    let streamed = inspect(&compressed, Some(id), None, Some(&stream)).unwrap();
    assert_eq!(second, streamed);
    let streamed_rows = std::fs::read(&stream).unwrap();
    assert_eq!(&streamed_rows[..4], b"NCSR");
    assert_eq!(&streamed_rows[4..], &input[4..]);
    assert!(inspect(&fixture.path, None, None, Some(&capture)).is_err());
    assert_eq!(std::fs::read(&capture).unwrap(), input);
    let target = fixture.target(false);
    // Both files have valid signatures, roots and the same logical ID. A pin
    // still names only the exact file that the operator inspected.
    let pin =
        crate::config::parse_ncsp_package_sha256(one["package_sha256"].as_str().unwrap()).unwrap();
    // A byte pin must reject a recompressed version of identical contents
    // before attempting to stage an output file, even on a private chain.
    let mut pins = crate::cli::InspectPins {
        expect_id: Some(id.to_owned()),
        expect_sha256: Some(pin),
        ..Default::default()
    };
    let pinned = |path: &Path, pins: &crate::cli::InspectPins, stream: Option<&Path>| {
        indexed::inspect(
            path,
            &path.with_extension("ncsp.sig"),
            fixture.key.public_key(),
            pins,
            None,
            stream,
            &Default::default(),
        )
    };
    assert_eq!(pinned(&fixture.path, &pins, None).unwrap(), one);
    let unstaged = capture.with_file_name("not-a-dir").join("unstaged.ncsr");
    let err = pinned(&compressed, &pins, Some(&unstaged)).unwrap_err();
    assert!(err.to_string().contains("SHA-256"), "{err:#}");
    assert!(!unstaged.parent().unwrap().exists());
    pins.expect_id = Some("aa".repeat(32));
    let err = pinned(&fixture.path, &pins, None).unwrap_err();
    assert!(err.to_string().contains("snapshot ID"), "{err:#}");
    let (logs, tracker, _, _) = attach_stateful_plugins(&target, None, None);
    enable_reads(&target);
    let genesis = target.genesis_block();
    logs.commit_external_batch(
        logs.encode_block_logs(&genesis, &[]).unwrap(),
        (0, genesis.hash()),
    )
    .unwrap();
    tracker
        .commit_external_deltas_with_tip(Default::default(), 0, Some(genesis.hash()))
        .unwrap();
    target
        .state_reads()
        .commit_range_batch(0, 0, vec![])
        .unwrap();
    let before = || {
        [
            rows(target.store().as_ref()),
            rows(logs.store().as_ref()),
            rows(tracker.store().as_ref()),
            rows(target.state_reads().persistent_store().unwrap().as_ref()),
        ]
    };
    let original = before();
    let restore = |path: &Path| {
        indexed::import_with_key(
            &target,
            path,
            fixture.key.public_key(),
            None,
            &crate::config::FastSyncSection {
                trust_indexes: true,
                package_sha256: Some(pin),
                ..Default::default()
            },
        )
    };
    let err = restore(&compressed).unwrap_err();
    assert!(err.to_string().contains("package SHA-256"), "{err:#}");
    assert_eq!(before(), original);
    assert!(!has_incomplete_ncsp_import(&target.store()));
    restore(&fixture.path).unwrap();
    let source = SnapshotHistory::read(&target.store_cache())
        .unwrap()
        .unwrap()
        .source
        .unwrap();
    assert_eq!(source.snapshot_id, id);
    assert_eq!(source.package_sha256, one["package_sha256"]);
    assert_eq!(source.operator_key_sha256, one["operator_key_sha256"]);
    assert_eq!(
        source.contract_state_sha256,
        one["contract_state"]["sha256"]
    );
    assert_eq!(source.contract_state_rows, one["contract_state"]["rows"]);
    target.shutdown().await.unwrap();
    fixture.source.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_replay_matches_plugin_digests_without_matching_archive_metadata() {
    use neo_system::snapshot_history::SnapshotIndex::{ApplicationLogs, StateReads, TokensTracker};
    let f = Fixture::new(true, None);
    // Execute the same blocks from genesis with a second operator and no
    // historical trie. No source database or imported index is shared.
    let (_, validator, _) = make_single_validator_settings();
    let replay = f.target(false);
    seed_genesis_state_validator(&replay, &validator);
    let (_, tracker, _, _) = attach_stateful_plugins(&replay, None, None);
    tracker
        .bootstrap_native_balances_from_snapshot(replay.store_cache().data_cache(), 0)
        .unwrap();
    enable_reads(&replay);
    for block in &f.blocks {
        replay.persist_block(block.clone()).unwrap();
    }
    let other = f.path.with_file_name("replayed.ncsp");
    indexed::export_attached(&replay, &other, 6).unwrap();
    let authority = MlDsa65KeyPair::generate().unwrap();
    let sig = other.with_extension("ncsp.sig");
    detached_signature::sign_ncsp_file(&other, &sig, &authority).unwrap();
    let reference = indexed::inspect(
        &other,
        &sig,
        authority.public_key(),
        &Default::default(),
        None,
        None,
        &Default::default(),
    )
    .unwrap();
    let mut pins = crate::cli::InspectPins::default();
    for (index, slot) in [(StateReads, 3), (ApplicationLogs, 1), (TokensTracker, 2)] {
        let entry = &reference["sections"][slot];
        assert!(entry["rows"].as_u64().unwrap() > 0);
        pins.expect_index
            .push((index, entry["sha256"].as_str().unwrap().to_owned()));
    }
    let check = |pins: &crate::cli::InspectPins, dest: Option<&Path>| {
        indexed::inspect(
            &f.path,
            &f.path.with_extension("ncsp.sig"),
            f.key.public_key(),
            pins,
            None,
            dest,
            &Default::default(),
        )
    };
    let got = check(&pins, None).unwrap();
    assert_ne!(got["snapshot_id"], reference["snapshot_id"]);
    assert_ne!(got["operator_key_sha256"], reference["operator_key_sha256"]);
    assert_eq!(
        got["history"]["block_hash"],
        reference["history"]["block_hash"]
    );
    assert_eq!(
        got["history"]["state_root"],
        reference["history"]["state_root"]
    );
    assert_eq!(got["contract_state"], reference["contract_state"]);
    assert_eq!(got["checks"]["execution_replayed"], false);
    assert_eq!(got["checks"]["proof_verified"], false);
    assert_eq!(
        got["checks"]["indexes_matched"],
        serde_json::json!(["application_logs", "tokens_tracker", "state_reads"])
    );
    let path = other.with_extension("ncsr");
    for i in 0..3 {
        let mut wrong = pins.clone();
        wrong.expect_index[i].1 = "f0".repeat(32);
        let err = check(&wrong, Some(&path)).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err:#}");
        assert!(!path.exists());
    }
    pins.expect_index.push(pins.expect_index[0].clone());
    assert!(
        check(&pins, None)
            .unwrap_err()
            .to_string()
            .contains("duplicate")
    );
    // Source digests remain visible when the receiver disabled every plugin.
    let bare = f.target(false);
    f.restore(&bare).unwrap();
    let installed = SnapshotHistory::read_bound(&bare.store_cache(), bare.settings().network, TIP)
        .unwrap()
        .unwrap();
    assert!(
        installed.application_logs.is_none()
            && installed.tokens_tracker.is_none()
            && installed.state_reads.is_none()
    );
    let mut record = serde_json::to_value(&installed).unwrap();
    let expected = &record["source"]["indexes"];
    for (i, name) in ["application_logs", "tokens_tracker", "state_reads"]
        .iter()
        .enumerate()
    {
        for field in ["rows", "sha256"] {
            assert_eq!(expected[*name][field], reference["sections"][i + 1][field]);
        }
    }
    let pruned = other.with_file_name("bare.ncsp");
    indexed::export_attached(&bare, &pruned, 1).unwrap();
    f.sign(&pruned);
    let inspect_bare = |pins: &crate::cli::InspectPins| {
        indexed::inspect(
            &pruned,
            &pruned.with_extension("ncsp.sig"),
            f.key.public_key(),
            pins,
            None,
            None,
            &Default::default(),
        )
    };
    let empty = inspect_bare(&Default::default()).unwrap();
    let missing = crate::cli::InspectPins {
        expect_index: vec![(
            ApplicationLogs,
            empty["sections"][1]["sha256"].as_str().unwrap().to_owned(),
        )],
        ..Default::default()
    };
    assert!(
        inspect_bare(&missing)
            .unwrap_err()
            .to_string()
            .contains("missing ApplicationLogs")
    );

    // A checkpoint installed by an older node has no source index digests.
    record["source"].as_object_mut().unwrap().remove("indexes");
    let previous: SnapshotHistory = serde_json::from_value(record).unwrap();
    assert!(previous.source.unwrap().indexes.is_none());
    for node in [bare, replay, f.source] {
        node.shutdown().await.unwrap();
    }
}
