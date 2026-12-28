//! Unit tests for the NeoFS archive block sync.

use super::{decode_block_object, index_objects, validate_config};
use crate::config::NeoFsSyncSection;
use neo_neofs::grpc::{NeoFsObject, SearchResultItem};
use neo_neofs::{ContainerId, ObjectId};
use neo_primitives::codec::{BinaryWriter, Serializable};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::block::Block;

/// The SDK container vector (shared with the crate's identifier tests).
const CONTAINER_ID: &str = "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc";

fn settings_with(addresses: &[&str], container_id: &str) -> NeoFsSyncSection {
    NeoFsSyncSection {
        addresses: addresses.iter().map(|a| (*a).to_string()).collect(),
        container_id: container_id.to_string(),
        ..NeoFsSyncSection::default()
    }
}

#[test]
fn default_section_is_rejected_for_missing_addresses() {
    let error = validate_config(&NeoFsSyncSection::default())
        .expect_err("the default section must not be usable");
    assert!(error.to_string().contains("addresses"), "{error}");
}

#[test]
fn empty_container_id_is_rejected() {
    let settings = settings_with(&["grpc://node1.frostfs.info:8080"], "");
    let error = validate_config(&settings).expect_err("a missing container must be rejected");
    assert!(error.to_string().contains("container_id"), "{error}");
}

#[test]
fn invalid_container_id_is_rejected_with_sdk_wording() {
    let settings = settings_with(&["grpc://node1.frostfs.info:8080"], "0notbase58");
    let error = validate_config(&settings).expect_err("a non-base58 container must be rejected");
    assert!(error.to_string().contains("decode base58:"), "{error}");
}

#[test]
fn wrong_length_container_id_is_rejected() {
    // Valid base58, 31 bytes (30 leading `1`s + `2`): SDK length error.
    let settings = settings_with(
        &["grpc://node1.frostfs.info:8080"],
        "1111111111111111111111111111112",
    );
    let error = validate_config(&settings).expect_err("a wrong-length container must be rejected");
    assert!(error.to_string().contains("invalid length 31"), "{error}");
}

#[test]
fn zero_workers_is_rejected() {
    let settings = NeoFsSyncSection {
        workers: 0,
        ..settings_with(&["grpc://node1.frostfs.info:8080"], CONTAINER_ID)
    };
    let error = validate_config(&settings).expect_err("a zero worker count must be rejected");
    assert!(error.to_string().contains("workers"), "{error}");
}

#[test]
fn valid_section_parses_the_container_id() {
    let settings = settings_with(&["grpc://node1.frostfs.info:8080"], CONTAINER_ID);
    let container = validate_config(&settings).expect("a complete section must validate");
    assert_eq!(container.to_base58(), CONTAINER_ID);
    assert_eq!(settings.block_attribute, "Block");
    assert_eq!(settings.workers, 8);
    assert_eq!(settings.search_page_size, 1000);
    assert_eq!(settings.stop_at, 0);
}

#[test]
fn section_deserializes_from_toml_and_rejects_unknown_fields() {
    let section: NeoFsSyncSection = toml::from_str(
        "enabled = true\n\
         addresses = [\"grpc://node1.frostfs.info:8080\"]\n\
         container_id = \"C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc\"\n\
         block_attribute = \"Block\"\n\
         workers = 4\n\
         search_page_size = 500\n\
         stop_at = 1000000\n",
    )
    .expect("a complete section must deserialize");
    assert!(section.enabled);
    assert_eq!(section.workers, 4);
    assert_eq!(section.search_page_size, 500);
    assert_eq!(section.stop_at, 1_000_000);

    let error = toml::from_str::<NeoFsSyncSection>("bogus_field = 1\n")
        .expect_err("unknown fields must be rejected");
    assert!(error.to_string().contains("unknown field"), "{error}");
}

fn search_row(attribute: &str) -> SearchResultItem {
    SearchResultItem {
        id: ObjectId::from_raw(&[0xAA; 32]).expect("32-byte id"),
        attributes: vec![attribute.to_string()],
    }
}

#[test]
fn index_objects_skips_stale_and_unparsable_rows() {
    let page = vec![
        search_row("40"),        // stale: below the start height
        search_row("41"),        // kept
        search_row("not-a-num"), // unparsable attribute: skipped
        search_row("45"),        // above stop_at = 44: skipped
    ];
    let targets = index_objects(page, 41, 44);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].0, 41);
}

#[test]
fn index_objects_caps_the_range_at_stop_at() {
    let page = vec![search_row("41"), search_row("42"), search_row("43")];
    let targets = index_objects(page, 41, 42);
    assert_eq!(targets.len(), 2);
    assert_eq!(targets.iter().map(|(index, _)| *index).max(), Some(42));
}

#[test]
fn index_objects_without_stop_at_keeps_everything_above_the_tip() {
    let page = vec![search_row("100"), search_row("9999999")];
    let targets = index_objects(page, 100, 0);
    assert_eq!(targets.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn neofs_progress_advances_only_for_applied_objects_and_preserves_an_unknown_tip() {
    use super::{apply_downloaded_block, start_archive_progress};
    use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};

    let validator = neo_wallets::KeyPair::generate().unwrap();
    let key = validator.get_public_key_point().unwrap();
    let consensus =
        neo_execution::Contract::create_multi_sig_contract(1, std::slice::from_ref(&key))
            .script_hash();
    let mut settings = neo_protocol::ProtocolSettings::testnet();
    settings.standby_committee = vec![key];
    settings.validators_count = 1;
    let system = neo_system::NeoSystem::new(settings, None, None).unwrap();
    let recorder = SyncProgress::recording();
    system
        .add_service::<SyncProgress, _>(recorder.clone())
        .unwrap();
    // An empty address list fails before any dial.
    assert!(
        super::run_neofs_block_sync(
            &system,
            &settings_with(&[], CONTAINER_ID),
            system.settings().network
        )
        .await
        .is_err()
    );
    assert_eq!(recorder.snapshot().unwrap().phase, Phase::Resolving);
    let mut progress = start_archive_progress(&system, 0);
    progress.downloading();

    let block = crate::sync::import_acc::signed_empty_block(
        &validator,
        system.settings().network,
        consensus,
        1,
        system.genesis_block().hash(),
    );
    let mut writer = BinaryWriter::new();
    block.serialize(&mut writer).unwrap();
    let bytes = writer.into_bytes();
    let object = || NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload: bytes.clone(),
    };
    apply_downloaded_block(&system, &mut progress, 1, object())
        .await
        .unwrap();
    assert!(
        apply_downloaded_block(&system, &mut progress, 2, object())
            .await
            .is_err()
    );
    drop(progress);
    let events = recorder.events();
    assert!(events.iter().all(|event| {
        event.kind == SyncKind::Neofs
            && event.total.is_none()
            && event.target_height.is_none()
            && event.done <= 1
    }));
    assert!(events.iter().any(|event| {
        event.phase == Phase::Replaying && event.unit == Some(Unit::Blocks) && event.done == 1
    }));
    assert_eq!(system.current_block_index(), 1);
    drop(start_archive_progress(&system, 4));
    let resumed = recorder.events();
    let event = resumed.last().unwrap();
    assert_eq!(event.phase, Phase::Resolving);
    assert_eq!(event.done, 1);
    assert_eq!(event.total, Some(4));
    assert_eq!(event.target_height, Some(4));
    drop(start_archive_progress(&system, 0));
    let fresh = recorder.events();
    let event = fresh.last().unwrap();
    assert_eq!(event.done, 1);
    assert_eq!(event.total, None);
    assert_eq!(event.target_height, None);
    system.shutdown().await.unwrap();
}

fn serialized_block(index: u32, prev_hash: [u8; 32]) -> Vec<u8> {
    let mut block = Block::new();
    block.header.set_index(index);
    block
        .header
        .set_prev_hash(UInt256::from_bytes(&prev_hash).expect("32-byte hash"));
    block.header.set_merkle_root(UInt256::default());
    block.header.set_next_consensus(UInt160::default());
    let mut writer = BinaryWriter::new();
    block.serialize(&mut writer).expect("serialize test block");
    writer.into_bytes()
}

#[test]
fn decodes_a_serialized_block_payload() {
    let object = NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload: serialized_block(17, [0x11; 32]),
    };
    let decoded = decode_block_object(&object).expect("a serialized block must decode");
    assert_eq!(decoded.index(), 17);
    assert_eq!(
        *decoded.prev_hash(),
        UInt256::from_bytes(&[0x11; 32]).expect("32-byte hash")
    );
}

#[test]
fn decodes_a_block_payload_with_transactions() {
    let object = NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload: serialized_block(0, [0x00; 32]),
    };
    let decoded = decode_block_object(&object).expect("a serialized block must decode");
    assert_eq!(decoded.index(), 0);
    assert!(decoded.transactions.is_empty());
}

#[test]
fn rejects_a_garbage_payload() {
    let object = NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload: vec![0xFF; 8],
    };
    let error = decode_block_object(&object).expect_err("garbage must not decode");
    assert!(
        error.to_string().contains("not a serialized block"),
        "{error}"
    );
}

#[test]
fn container_ids_round_trip_through_the_section() {
    let settings = settings_with(&["grpc://node1.frostfs.info:8080"], CONTAINER_ID);
    let container = validate_config(&settings).expect("valid section");
    let reparsed = ContainerId::from_base58(&container.to_base58()).expect("canonical base58 form");
    assert_eq!(container, reparsed);
}

#[test]
fn index_objects_deduplicates_repeated_block_heights() {
    let id1 = ObjectId::from_raw(&[1u8; 32]).expect("id1");
    let id2 = ObjectId::from_raw(&[2u8; 32]).expect("id2");
    let id3 = ObjectId::from_raw(&[3u8; 32]).expect("id3");
    let page = vec![
        SearchResultItem {
            id: id2,
            attributes: vec!["5".to_string()],
        },
        SearchResultItem {
            id: id1,
            attributes: vec!["5".to_string()],
        },
        SearchResultItem {
            id: id3,
            attributes: vec!["6".to_string()],
        },
    ];
    let targets = index_objects(page, 5, 10);
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].0, 5);
    assert_eq!(targets[1].0, 6);
}

#[test]
fn snapshot_chunk_indexer_orders_and_rejects_gaps_or_duplicates() {
    let id0 = ObjectId::from_raw(&[10u8; 32]).expect("id0");
    let id1 = ObjectId::from_raw(&[11u8; 32]).expect("id1");
    let id_dup = ObjectId::from_raw(&[12u8; 32]).expect("id_dup");
    let ordered = super::index_snapshot_chunk_objects(
        vec![
            SearchResultItem {
                id: id1,
                attributes: vec!["1".to_string()],
            },
            SearchResultItem {
                id: id0,
                attributes: vec!["0".to_string()],
            },
        ],
        2,
    )
    .expect("ordered chunks");
    assert_eq!(ordered[0].0, 0);
    assert_eq!(ordered[1].0, 1);

    assert!(
        super::index_snapshot_chunk_objects(
            vec![SearchResultItem {
                id: id0,
                attributes: vec!["0".to_string()],
            }],
            2,
        )
        .is_err()
    );
    assert!(
        super::index_snapshot_chunk_objects(
            vec![
                SearchResultItem {
                    id: id0,
                    attributes: vec!["0".to_string()],
                },
                SearchResultItem {
                    id: id_dup,
                    attributes: vec!["0".to_string()],
                },
            ],
            1,
        )
        .is_err()
    );
}

#[test]
fn decode_and_validate_manifest_object_checks_root_anchor() {
    use neo_system::state_service::snapshot_manifest::{
        SNAPSHOT_MANIFEST_VERSION, StateSnapshotChunkRef, StateSnapshotManifest,
    };

    let root = UInt256::from_bytes(&[0x42; 32]).expect("root");
    let manifest = StateSnapshotManifest {
        version: SNAPSHOT_MANIFEST_VERSION,
        network_magic: 860_833_102,
        root_index: 9,
        root_hash: root,
        total_entries: 0,
        chunks: vec![StateSnapshotChunkRef {
            chunk_index: 0,
            origin: Vec::new(),
            last_key: None,
            entry_count: 0,
            byte_len: 10,
            sha256: [0u8; 32],
            is_complete_tail: true,
        }],
    };
    let obj = NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload: serde_json::to_vec(&manifest).expect("json"),
    };
    let parsed = super::decode_and_validate_manifest_object(&obj, 860_833_102, 9, root)
        .expect("valid manifest object");
    assert_eq!(parsed.root_index, 9);
    assert!(super::decode_and_validate_manifest_object(&obj, 860_833_102, 10, root).is_err());
}

#[cfg(any(feature = "full", feature = "mdbx"))]
#[tokio::test]
async fn neofs_snapshot_progress_counts_only_verified_rows_before_flush() {
    use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
    use crate::sync::snapshot_bundle::export_snapshot_bundle;
    use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore};
    use neo_storage::persistence::{Store, StoreCache, providers::MemoryStore};
    use neo_storage::types::{StorageItem, StorageKey};
    use neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state;
    use std::sync::Arc;

    let src: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut cache = StoreCache::new_from_snapshot(src.snapshot());
    for i in 0..3u8 {
        cache
            .try_add(
                StorageKey::new(7, vec![i]),
                StorageItem::from_bytes(vec![i]),
            )
            .unwrap();
    }
    cache.try_commit().unwrap();
    let (root, _) = rebuild_mpt_from_plain_state(&src, 9, true).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (manifest, _) =
        export_snapshot_bundle(&src, dir.path(), 860_833_102, 9, root.root_hash, 2).unwrap();
    let manifest = Arc::new(manifest);
    enum Case {
        Durable,
        Incomplete,
        MissingTail,
        FlushFailed,
    }
    let db = tempfile::tempdir().unwrap();
    for case in [
        Case::Durable,
        Case::Incomplete,
        Case::MissingTail,
        Case::FlushFailed,
    ] {
        let store: Arc<dyn Store> = match case {
            Case::Durable => {
                let mut config = MdbxConfig::default();
                config.storage.path = db.path().to_owned();
                Arc::new(MdbxStore::open(&config).unwrap())
            }
            Case::Incomplete | Case::MissingTail | Case::FlushFailed => {
                Arc::new(MemoryStore::new())
            }
        };
        let progress = SyncProgress::recording();
        let attempt = progress.attempt();
        progress.begin(SyncKind::NeofsSnapshot, Phase::Resolving);
        progress.target_height(9);
        let count = if matches!(case, Case::MissingTail) {
            1
        } else {
            2
        };
        let chunks = futures::stream::iter((0..count).map(|idx| {
            let mut payload =
                std::fs::read(dir.path().join(format!("chunk_{idx:06}.bin"))).unwrap();
            if matches!(case, Case::Incomplete) && idx == 1 {
                payload.pop();
            }
            (
                idx,
                Ok(NeoFsObject {
                    object_id: None,
                    signature: None,
                    header: None,
                    payload,
                }),
            )
        }));
        let result = super::apply_snapshot_chunks(&store, &manifest, chunks, &progress).await;
        if result.is_ok() {
            attempt.complete();
        } else {
            drop(attempt);
        }
        let last = progress.snapshot().unwrap();
        assert_eq!(last.target_height, Some(9));
        let events = progress.events();
        let rows: Vec<_> = events
            .iter()
            .filter(|event| event.unit == Some(Unit::Rows))
            .map(|event| (event.done, event.total))
            .collect();
        if matches!(case, Case::Durable) {
            assert_eq!(result.unwrap(), 3);
            assert_eq!(last.phase, Phase::Completed);
            assert_eq!(events[events.len() - 2].phase, Phase::Flushing);
        } else {
            let error = result.unwrap_err().to_string();
            assert_eq!(serde_json::to_value(&last).unwrap()["state"], "failed");
            assert!(events.iter().all(|event| event.phase != Phase::Completed));
            if matches!(case, Case::Incomplete | Case::MissingTail) {
                let reason = if matches!(case, Case::Incomplete) {
                    "chunk 1 failed verification"
                } else {
                    "incomplete snapshot stream"
                };
                assert!(error.contains(reason), "{error}");
                assert_eq!(last.phase, Phase::RestoringState);
                // The terminal failure repeats the last accepted count.
                assert_eq!(rows, [(0, Some(3)), (2, Some(3)), (2, Some(3))]);
                continue;
            }
            assert!(error.contains("failed to flush store durably"), "{error}");
            assert_eq!(last.phase, Phase::Flushing);
        }
        assert_eq!(rows, [(0, Some(3)), (2, Some(3)), (3, Some(3))]);
    }
}

#[test]
fn decode_block_object_rejects_trailing_bytes() {
    let block = neo_protocol::payloads::Block::default();
    let mut writer = BinaryWriter::new();
    block.serialize(&mut writer).expect("serialize test block");
    let mut payload = writer.into_bytes();
    let valid_obj = NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload: payload.clone(),
    };
    assert!(super::decode_block_object(&valid_obj).is_ok());

    payload.push(0x00);
    let trailing_obj = NeoFsObject {
        object_id: None,
        signature: None,
        header: None,
        payload,
    };
    let err = super::decode_block_object(&trailing_obj).expect_err("trailing bytes must fail");
    assert!(err.to_string().contains("trailing bytes"), "err: {err}");
}
