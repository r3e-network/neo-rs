use super::*;
use crate::ai_agent::chain_journal::read_records;
use crate::ai_agent::store_files::generation_path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static PATH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "neo-ai-agent-audit-{label}-{}-{}.jsonl",
        std::process::id(),
        PATH_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

fn input(sequence: u64) -> AuditInput {
    AuditInput {
        timestamp_unix_ms: sequence + 1,
        kind: AuditEventKind::DetectionCompleted,
        observed_height: 10,
        evidence_refs: vec!["detector".to_owned()],
        evidence_hashes: vec!["ab".repeat(32)],
        action: None,
        target_hash: None,
        rule_version: None,
        outcome_code: format!("stalled-{sequence}"),
    }
}

fn rotation_options() -> FileAuditLogOptions {
    FileAuditLogOptions {
        rotate_max_bytes: u64::MAX,
        rotate_max_events: 3,
        generations: 2,
        memory_window: 100,
    }
}

/// Verifies every retained file in chronological order: global sequences stay
/// contiguous, every file after the oldest opens with a rotation checkpoint whose
/// carried hash equals the previous file's tail, and every event's self-hash holds.
/// Returns the global event count and the overall tail hash.
fn verify_retained_files(path: &Path, generations: u32) -> (u64, String) {
    let mut files: Vec<PathBuf> = (1..=generations)
        .rev()
        .map(|generation| generation_path(path, generation))
        .filter(|file| file.exists())
        .collect();
    files.push(path.to_path_buf());
    assert!(files.iter().all(|file| file.exists()));
    let mut previous_tail = GENESIS_HASH.to_owned();
    let mut expected_sequence = 0u64;
    for (file_index, file) in files.iter().enumerate() {
        let events = read_records::<AuditEvent>(file).unwrap();
        assert!(!events.is_empty(), "retained files must not be empty");
        for (position, event) in events.iter().enumerate() {
            if file_index > 0 && position == 0 {
                assert_eq!(event.kind, AuditEventKind::RotationCheckpoint);
                assert_eq!(event.previous_hash, previous_tail);
                assert_eq!(
                    event.sequence, expected_sequence,
                    "sequence must stay global across files"
                );
            }
            let anchored = file_index == 0
                && position == 0
                && event.kind == AuditEventKind::RotationCheckpoint;
            if !anchored {
                assert_eq!(event.sequence, expected_sequence);
                assert_eq!(event.previous_hash, previous_tail);
            }
            assert_eq!(AuditEvent::compute_hash(event).unwrap(), event.event_hash);
            expected_sequence = event.sequence + 1;
            previous_tail = event.event_hash.clone();
        }
    }
    (expected_sequence, previous_tail)
}

fn cleanup(path: &Path, generations: u32) {
    let _ = std::fs::remove_file(path);
    for generation in 1..=generations {
        let _ = std::fs::remove_file(generation_path(path, generation));
    }
}

#[tokio::test]
async fn detects_tampering_in_append_only_chain() {
    let log = MemoryAuditLog::default();
    for sequence in 0..2 {
        log.append(AuditInput {
            timestamp_unix_ms: sequence,
            kind: AuditEventKind::DetectionCompleted,
            observed_height: 10,
            evidence_refs: vec!["detector".to_owned()],
            evidence_hashes: vec!["ab".repeat(32)],
            action: None,
            target_hash: None,
            rule_version: None,
            outcome_code: "stalled".to_owned(),
        })
        .await
        .unwrap();
    }
    let mut events = log.snapshot().await.unwrap();
    verify_audit_chain(&events).unwrap();
    events[0].outcome_code = "healthy".to_owned();
    assert_eq!(verify_audit_chain(&events), Err(AuditError::BrokenChain(0)));
}

#[tokio::test]
async fn rejects_zero_and_non_hex_evidence_hashes() {
    let log = MemoryAuditLog::default();
    for invalid_hash in ["00".repeat(32), "zz".repeat(32)] {
        let result = log
            .append(AuditInput {
                timestamp_unix_ms: 1,
                kind: AuditEventKind::DetectionCompleted,
                observed_height: 10,
                evidence_refs: vec!["detector".to_owned()],
                evidence_hashes: vec![invalid_hash],
                action: None,
                target_hash: None,
                rule_version: None,
                outcome_code: "stalled".to_owned(),
            })
            .await;
        assert_eq!(result, Err(AuditError::InvalidInput));
    }
}

#[tokio::test]
async fn file_log_rotates_and_keeps_the_hash_chain_continuous_across_files() {
    let path = path("rotate-chain");
    let options = rotation_options();
    {
        let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
        for sequence in 0..12 {
            log.append(input(sequence)).await.unwrap();
        }
    }
    assert!(path.exists());
    assert!(generation_path(&path, 1).exists());
    assert!(generation_path(&path, 2).exists());
    assert!(!generation_path(&path, 3).exists());
    let (total, tail) = verify_retained_files(&path, 2);
    // Reopen: verification across all retained generations passes and appends
    // continue the global chain exactly where it left off.
    let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
    let event = log.append(input(99)).await.unwrap();
    assert_eq!(event.sequence, total);
    assert_eq!(event.previous_hash, tail);
    drop(log);
    let (total_after, _) = verify_retained_files(&path, 2);
    assert_eq!(total_after, total + 1);
    cleanup(&path, 2);
}

#[tokio::test]
async fn file_log_rotates_on_the_byte_threshold() {
    let path = path("rotate-bytes");
    let options = FileAuditLogOptions {
        rotate_max_bytes: 1,
        rotate_max_events: u64::MAX,
        generations: 2,
        memory_window: 100,
    };
    {
        let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
        for sequence in 0..3 {
            log.append(input(sequence)).await.unwrap();
        }
    }
    assert!(generation_path(&path, 1).exists());
    assert!(generation_path(&path, 2).exists());
    verify_retained_files(&path, 2);
    // Reopen still verifies the byte-threshold rotation layout.
    assert!(FileAuditLog::open_with_options(&path, options.clone()).is_ok());
    cleanup(&path, 2);
}

#[tokio::test]
async fn file_log_fails_closed_when_a_retained_generation_is_tampered() {
    let path = path("rotate-tamper");
    let options = rotation_options();
    {
        let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
        for sequence in 0..12 {
            log.append(input(sequence)).await.unwrap();
        }
    }
    // Corrupt an event inside the previous generation: its own hash breaks.
    let archive = generation_path(&path, 2);
    let mut events = read_records::<AuditEvent>(&archive).unwrap();
    events[0].outcome_code = "healthy".to_owned();
    let mut buffer = Vec::new();
    for event in &events {
        serde_json::to_writer(&mut buffer, event).unwrap();
        buffer.push(b'\n');
    }
    std::fs::write(&archive, buffer).unwrap();
    assert!(matches!(
        FileAuditLog::open_with_options(&path, options.clone()),
        Err(AuditError::BrokenChain(_))
    ));
    cleanup(&path, 2);
}

#[tokio::test]
async fn file_log_fails_closed_when_the_cross_file_checkpoint_link_is_broken() {
    let path = path("rotate-link");
    let options = rotation_options();
    {
        let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
        for sequence in 0..12 {
            log.append(input(sequence)).await.unwrap();
        }
    }
    // Truncate the previous generation: its new tail no longer matches the
    // checkpoint that opens the next file.
    let archive = generation_path(&path, 2);
    let mut events = read_records::<AuditEvent>(&archive).unwrap();
    events.pop();
    let mut buffer = Vec::new();
    for event in &events {
        serde_json::to_writer(&mut buffer, event).unwrap();
        buffer.push(b'\n');
    }
    std::fs::write(&archive, buffer).unwrap();
    assert!(matches!(
        FileAuditLog::open_with_options(&path, options.clone()),
        Err(AuditError::BrokenChain(_))
    ));
    cleanup(&path, 2);
}

#[tokio::test]
async fn file_log_snapshot_returns_the_bounded_memory_window() {
    let path = path("window");
    let options = FileAuditLogOptions {
        rotate_max_bytes: u64::MAX,
        rotate_max_events: u64::MAX,
        generations: 2,
        memory_window: 5,
    };
    {
        let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
        for sequence in 0..12 {
            log.append(input(sequence)).await.unwrap();
        }
        let snapshot = log.snapshot().await.unwrap();
        assert_eq!(snapshot.len(), 5);
        assert_eq!(snapshot[0].sequence, 7);
        assert_eq!(snapshot[4].sequence, 11);
    }
    // The window survives reopen: only the most recent events are retained.
    let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
    let snapshot = log.snapshot().await.unwrap();
    assert_eq!(snapshot.len(), 5);
    assert_eq!(snapshot[0].sequence, 7);
    assert_eq!(snapshot[4].sequence, 11);
    drop(log);
    cleanup(&path, 2);
}

#[tokio::test]
async fn file_log_recovers_when_rotation_was_interrupted_before_the_checkpoint() {
    let path = path("rotate-recovery");
    let options = rotation_options();
    {
        let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
        for sequence in 0..12 {
            log.append(input(sequence)).await.unwrap();
        }
    }
    // Simulate a crash between the rename and the new-file creation.
    std::fs::remove_file(&path).unwrap();
    let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
    let active = read_records::<AuditEvent>(&path).unwrap();
    assert_eq!(active[0].kind, AuditEventKind::RotationCheckpoint);
    let previous = read_records::<AuditEvent>(&generation_path(&path, 1)).unwrap();
    assert_eq!(active[0].previous_hash, previous.last().unwrap().event_hash);
    // Appends continue the global sequence after the recovered checkpoint.
    let event = log.append(input(50)).await.unwrap();
    assert_eq!(event.sequence, active[0].sequence + 1);
    assert_eq!(event.previous_hash, active[0].event_hash);
    drop(log);
    verify_retained_files(&path, 2);
    // The empty-active-file variant of the same interruption also recovers.
    std::fs::write(&path, b"").unwrap();
    assert!(FileAuditLog::open_with_options(&path, options.clone()).is_ok());
    cleanup(&path, 2);
}

#[tokio::test]
async fn snapshot_after_rotation_recovery_and_verify_files() {
    let path = path("verify-files");
    let options = rotation_options();
    {
        let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
        for sequence in 0..12 {
            log.append(input(sequence)).await.unwrap();
        }
        let snap = log.snapshot().await.unwrap();
        verify_audit_tail_chain(&snap)
            .expect("live snapshot chain must remain valid across rotation");
    }
    assert!(verify_audit_log_files(&path).unwrap() >= 3);

    // Interrupted rotation recovery must also include the checkpoint in snapshot().
    std::fs::remove_file(&path).unwrap();
    let log = FileAuditLog::open_with_options(&path, options.clone()).unwrap();
    let snap = log.snapshot().await.unwrap();
    verify_audit_tail_chain(&snap).expect("recovered snapshot chain must include checkpoint");
    drop(log);

    // Tampering with a retained generation must fail read-only verification.
    let archive = generation_path(&path, 1);
    let mut events = read_records::<AuditEvent>(&archive).unwrap();
    events[0].outcome_code.push_str("-tampered");
    let mut body = String::new();
    for ev in &events {
        body.push_str(&serde_json::to_string(ev).unwrap());
        body.push('\n');
    }
    std::fs::write(&archive, body).unwrap();
    assert!(matches!(
        verify_audit_log_files(&path),
        Err(AuditError::BrokenChain(_))
    ));
    cleanup(&path, 2);
}

#[tokio::test]
async fn rejects_rotation_checkpoint_input_and_detects_payload() {
    let log = MemoryAuditLog::default();
    let mut bad = input(0);
    bad.kind = AuditEventKind::RotationCheckpoint;
    assert_eq!(log.append(bad).await.unwrap_err(), AuditError::InvalidInput);

    let mut cp = AuditEvent::rotation_checkpoint(5, &"cd".repeat(32)).unwrap();
    assert!(!cp.carries_payload());
    cp.observed_height = 1;
    assert!(cp.carries_payload());
    cp.observed_height = 0;
    cp.action = Some("tighten_rpc_shield".to_owned());
    assert!(cp.carries_payload());
    cp.action = None;
    cp.outcome_code = "spoofed".to_owned();
    assert!(cp.carries_payload());

    let mut seq0 = AuditEvent::rotation_checkpoint(0, GENESIS_HASH).unwrap();
    seq0.set_hash(seq0.compute_hash().unwrap());
    assert_eq!(
        verify_audit_chain(std::slice::from_ref(&seq0)),
        Err(AuditError::BrokenChain(0))
    );
    assert_eq!(
        verify_audit_tail_chain(std::slice::from_ref(&seq0)),
        Err(AuditError::BrokenChain(0))
    );

    let mut ev0 = AuditEvent::from_input(input(0), 0, GENESIS_HASH.to_owned()).unwrap();
    ev0.set_hash(ev0.compute_hash().unwrap());
    let mut bad_cp = AuditEvent::rotation_checkpoint(1, &ev0.event_hash).unwrap();
    bad_cp.observed_height = 7;
    bad_cp.set_hash(bad_cp.compute_hash().unwrap());
    assert_eq!(
        verify_audit_chain(&[ev0.clone(), bad_cp.clone()]),
        Err(AuditError::BrokenChain(1))
    );
    assert_eq!(
        verify_audit_tail_chain(&[ev0, bad_cp.clone()]),
        Err(AuditError::BrokenChain(1))
    );
    assert_eq!(
        verify_audit_tail_chain(std::slice::from_ref(&bad_cp)),
        Err(AuditError::BrokenChain(1))
    );

    let mut max0 = AuditEvent::from_input(input(0), u64::MAX, GENESIS_HASH.to_owned()).unwrap();
    max0.set_hash(max0.compute_hash().unwrap());
    let mut max1 = AuditEvent::from_input(input(1), u64::MAX, max0.event_hash.clone()).unwrap();
    max1.set_hash(max1.compute_hash().unwrap());
    assert_eq!(
        verify_audit_tail_chain(&[max0, max1]),
        Err(AuditError::BrokenChain(u64::MAX))
    );
}

#[test]
fn verify_audit_tail_chain_validates_first_anchor_and_max_seq() {
    let mut only_max = AuditEvent::from_input(input(0), u64::MAX, GENESIS_HASH.to_owned()).unwrap();
    only_max.set_hash(only_max.compute_hash().unwrap());
    assert_eq!(
        verify_audit_tail_chain(std::slice::from_ref(&only_max)),
        Err(AuditError::BrokenChain(u64::MAX))
    );

    let mut bad_genesis = AuditEvent::from_input(input(0), 0, "a".repeat(64)).unwrap();
    bad_genesis.set_hash(bad_genesis.compute_hash().unwrap());
    assert_eq!(
        verify_audit_tail_chain(std::slice::from_ref(&bad_genesis)),
        Err(AuditError::BrokenChain(0))
    );

    for bad_prev in ["bad".to_owned(), GENESIS_HASH.to_owned(), "A".repeat(64)] {
        let mut ev = AuditEvent::from_input(input(1), 1, bad_prev).unwrap();
        ev.set_hash(ev.compute_hash().unwrap());
        assert_eq!(
            verify_audit_tail_chain(std::slice::from_ref(&ev)),
            Err(AuditError::BrokenChain(1))
        );
    }

    let mut prev_max = AuditEvent::from_input(input(0), u64::MAX - 1, "b".repeat(64)).unwrap();
    prev_max.set_hash(prev_max.compute_hash().unwrap());
    let mut next_max =
        AuditEvent::from_input(input(1), u64::MAX, prev_max.event_hash.clone()).unwrap();
    next_max.set_hash(next_max.compute_hash().unwrap());
    assert_eq!(
        verify_audit_tail_chain(&[prev_max, next_max]),
        Err(AuditError::BrokenChain(u64::MAX))
    );
}
