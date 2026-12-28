use super::*;
use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};

fn record(system: &NeoSystem) -> SyncProgress {
    let progress = SyncProgress::recording();
    system
        .add_service::<SyncProgress, _>(progress.clone())
        .unwrap();
    progress
}

#[tokio::test]
async fn acc_progress_attributes_a_broken_zip_header_to_extraction() {
    let system = memory_system();
    let progress = record(&system);
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("partial.acc.zip");
    std::fs::write(&file, b"PK\x03\x04").unwrap();
    assert!(import_acc_file_until(&system, &file, None, None).is_err());
    let event = progress.snapshot().unwrap();
    assert_eq!(event.kind, SyncKind::Acc);
    assert_eq!(event.phase, Phase::Extracting);
    assert_eq!(event.unit, None);
}

#[tokio::test]
async fn acc_progress_never_counts_a_missing_payload_or_a_declared_gap() {
    for start in [1u32, 2] {
        let system = memory_system();
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("partial.acc");
        std::fs::write(&file, [start.to_le_bytes(), 8u32.to_le_bytes()].concat()).unwrap();
        let progress = record(&system);
        assert!(
            import_acc_file_with_options(&system, &file, None, None, Some(test_policy(0, 3)))
                .is_err()
        );
        let events = progress.events();
        assert!(events.iter().any(|event| {
            event.kind == SyncKind::Acc
                && event.phase == Phase::Replaying
                && event.unit == Some(Unit::Blocks)
                && event.total == Some(u64::from(start + 7))
        }));
        assert!(
            events
                .iter()
                .all(|event| event.done == 0 && event.phase != Phase::Flushing)
        );
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acc_progress_uses_committed_heights_for_raw_and_resumed_zip_replay() {
    let root = tempfile::tempdir().unwrap();
    let node = TestNode::open(root.path());
    let raw = root.path().join("chain.acc");
    write_empty_archive(&raw, &node, 10);
    // Use a neutral suffix to exercise ZIP detection by content.
    let compressed = root.path().join("archive.bin");
    let mut writer = zip::ZipWriter::new(File::create(&compressed).unwrap());
    writer
        .start_file("chain.acc", zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(&std::fs::read(&raw).unwrap()).unwrap();
    drop(writer.finish().unwrap());

    let progress = record(&node.system);
    for (file, from, to) in [(&raw, 0u32, 3), (&compressed, 3, 8), (&raw, 8, 8)] {
        let offset = progress.events().len();
        let report = node.import(file, Some(to), test_policy(2, 100)).unwrap();
        assert_eq!(report.final_height, to);
        let all = progress.events();
        let events = &all[offset..];
        assert!(events.iter().all(|event| event.kind == SyncKind::Acc));
        assert_eq!(
            events.iter().any(|event| event.phase == Phase::Extracting),
            file == &compressed
        );
        let heights: Vec<_> = events
            .iter()
            .filter(|event| event.phase == Phase::Replaying && event.unit == Some(Unit::Blocks))
            .map(|event| {
                assert_eq!(event.total, Some(u64::from(to)));
                assert_eq!(event.target_height, Some(to));
                event.done
            })
            .collect();
        assert_eq!(heights.first(), Some(&u64::from(from)));
        assert_eq!(heights.last(), Some(&u64::from(to)));
        assert!(heights.is_sorted());
        if from < to {
            assert!(heights.contains(&u64::from(from + 2)));
            assert_eq!(events.last().unwrap().phase, Phase::Flushing);
        } else {
            assert!(!events.iter().any(|event| event.phase == Phase::Flushing));
        }
    }
    node.close().await;
}
