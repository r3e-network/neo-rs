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
        let scan: Vec<_> = events
            .iter()
            .filter(|event| event.phase == Phase::ScanningPrefix)
            .map(|event| {
                assert_eq!(event.unit, Some(Unit::Blocks));
                assert_eq!(event.total, Some(3));
                assert_eq!(event.target_height, Some(8));
                event.done
            })
            .collect();
        if file == &compressed {
            assert_eq!(scan.first(), Some(&0));
            assert_eq!(scan.last(), Some(&3));
        } else {
            assert!(scan.is_empty());
        }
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

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acc_progress_counts_genesis_and_only_the_overlapping_archive_window() {
    let root = tempfile::tempdir().unwrap();
    let node = TestNode::open(root.path());
    let acc = root.path().join("window.acc");
    let mut blocks = vec![node.system.genesis_block().as_ref().clone()];
    blocks.extend(signed_empty_chain(
        &node.validator,
        node.network,
        node.consensus,
        11,
        node.tip_hash(),
    ));
    let progress = record(&node.system);
    for (start, from, to, skipped) in [(0, 0, 4, 1), (3, 4, 11, 2)] {
        write_archive(&acc, start, &blocks[start as usize..]);
        let offset = progress.events().len();
        let report = node.import(&acc, Some(to), test_policy(0, 100)).unwrap();
        assert_eq!((report.skipped, report.final_height), (skipped, to));
        let all = progress.events();
        let events = &all[offset..];
        let end = events
            .iter()
            .rposition(|e| e.phase == Phase::ScanningPrefix)
            .unwrap();
        assert_eq!(
            (events[end].done, events[end].total),
            (skipped, Some(skipped))
        );
        let resumed = &events[end + 1];
        assert_eq!(resumed.phase, Phase::Replaying);
        assert_eq!((resumed.done, resumed.total), (from, Some(u64::from(to))));
    }

    // A valid index seeks straight past heights 10 and 11. This fixture's
    // first unpersisted payload is deliberately not a decodable block.
    let (_temp, indexed, _) = write_acc_and_index();
    let offset = progress.events().len();
    let err = node
        .import(&indexed, None, test_policy(0, 100))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("deserialize block payload at item 2")
    );
    assert!(
        progress.events()[offset..]
            .iter()
            .all(|e| e.phase != Phase::ScanningPrefix)
    );

    // The archive ends before the tip. A short final record must retain
    // both successful skips even though no reporting interval elapsed.
    write_archive(&acc, 3, &blocks[3..5]);
    let mut partial = std::fs::read(&acc).unwrap();
    partial[4..8].copy_from_slice(&3u32.to_le_bytes());
    std::fs::write(&acc, partial).unwrap();
    for cap in [0, 2] {
        let err = node.import(&acc, None, test_policy(cap, 100)).unwrap_err();
        assert!(err.to_string().contains("read block size at item 2"));
        let last = progress.snapshot().unwrap();
        assert_eq!(last.phase, Phase::ScanningPrefix);
        assert_eq!((last.done, last.total), (2, Some(3)));
        assert_eq!(node.system.current_block_index(), 11);
    }
    node.close().await;
}

#[tokio::test]
async fn acc_progress_truncated_zip_prefix_fails_during_scan_in_both_replay_modes() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("short.zip");
    let mut zip = zip::ZipWriter::new(File::create(&file).unwrap());
    zip.start_file("short.acc", zip::write::SimpleFileOptions::default())
        .unwrap();
    // Two records from genesis, but only one byte of its declared payload.
    zip.write_all(&[0u32.to_le_bytes(), 2u32.to_le_bytes(), 3u32.to_le_bytes()].concat())
        .unwrap();
    zip.write_all(&[1]).unwrap();
    drop(zip.finish().unwrap());
    for cap in [0, 2] {
        let system = memory_system();
        let progress = record(&system);
        let attempt = progress.attempt();
        let err =
            import_acc_file_with_options(&system, &file, None, None, Some(test_policy(cap, 100)))
                .unwrap_err();
        drop(attempt);
        assert!(err.to_string().contains("skip block payload at item 0"));
        let last = progress.snapshot().unwrap();
        assert_eq!(last.phase, Phase::ScanningPrefix);
        assert_eq!((last.done, last.total), (0, Some(1)));
        assert_eq!(serde_json::to_value(last).unwrap()["state"], "failed");
        assert_eq!(system.current_block_index(), 0);
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acc_progress_rejects_a_truncated_final_raw_prefix_payload() {
    let root = tempfile::tempdir().unwrap();
    let node = TestNode::open(root.path());
    let file = root.path().join("prefix.acc");
    write_empty_archive(&file, &node, 3);
    let progress = record(&node.system);
    let initial = node.import(&file, None, test_policy(2, 100)).unwrap();
    assert_eq!(initial.final_height, 3);
    // An intact final skip lands exactly on EOF and must remain valid.
    let intact = node.import(&file, None, test_policy(0, 100)).unwrap();
    assert_eq!((intact.skipped, intact.imported), (3, 0));
    let before = (node.chain_dump(), node.logs_dump());

    let len = file.metadata().unwrap().len();
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(len - 1)
        .unwrap();
    // An already reached limit must still stop before touching any record.
    let stopped = node.import(&file, Some(3), test_policy(2, 100)).unwrap();
    assert_eq!((stopped.skipped, stopped.imported), (0, 0));
    let observations = [0, 2].map(|cap| {
        let outcome = match node.import(&file, None, test_policy(cap, 100)) {
            Ok(report) => format!(
                "accepted {} skips at H{}",
                report.skipped, report.final_height
            ),
            Err(err) => format!("{err:#}"),
        };
        let event = progress.snapshot().unwrap();
        (outcome, event.phase, event.done, event.total)
    });
    let after = (node.chain_dump(), node.logs_dump());
    node.close().await;
    assert!(
        observations
            .iter()
            .all(|(outcome, ..)| outcome.contains("skip block payload at item 2")),
        "serial and batched outcomes: {observations:?}"
    );
    for (_, phase, done, total) in observations {
        assert_eq!((phase, done, total), (Phase::ScanningPrefix, 2, Some(3)));
    }
    assert_eq!(before, after);
}

#[test]
fn raw_prefix_skip_preserves_position_across_buffers_and_at_exact_eof() {
    use std::io::{BufReader, ErrorKind};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("payload");
    std::fs::write(&path, b"abcdefghijk").unwrap();
    let mut stream = AccByteStream::File(BufReader::with_capacity(4, File::open(path).unwrap()));
    let mut byte = [0];
    stream.read_exact(&mut byte).unwrap();
    stream.skip_bytes(0).unwrap();
    stream.skip_bytes(3).unwrap(); // End of first buffer.
    stream.skip_bytes(5).unwrap(); // Cross a boundary, leaving the next byte intact.
    stream.read_exact(&mut byte).unwrap();
    assert_eq!(byte, *b"j");

    stream.seek_start(3).unwrap();
    assert_eq!(
        stream.skip_bytes(u64::MAX).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    stream.skip_bytes(8).unwrap();
    stream.skip_bytes(0).unwrap();
    assert_eq!(
        stream.skip_bytes(1).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
}
