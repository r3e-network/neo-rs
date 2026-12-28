use super::options::ExportNcspV3Report;
use crate::sync::ncsp::format::ImportLayout;
use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
use neo_system::NeoSystem;

pub(in crate::sync::ncsp) fn record(system: &NeoSystem) -> SyncProgress {
    let progress = SyncProgress::recording();
    system
        .add_service::<SyncProgress, _>(progress.clone())
        .unwrap();
    progress
}

pub(in crate::sync::ncsp) fn check(
    progress: &SyncProgress,
    report: &ExportNcspV3Report,
    headers: u64,
) {
    let events = progress.events();
    assert_eq!(events.first().unwrap().phase, Phase::VerifyingSignature);
    assert_eq!(events.last().unwrap().phase, Phase::Flushing);
    assert!(events.iter().all(|event| event.kind == SyncKind::NcspV3));
    let mut phases = events.iter().map(|event| event.phase);
    for expected in [
        Phase::CheckingReferences,
        Phase::Extracting,
        Phase::CheckingLedger,
        Phase::VerifyingState,
        Phase::RestoringState,
        Phase::BuildingTrie,
        Phase::RestoringLedger,
        Phase::Flushing,
    ] {
        assert!(
            phases.any(|phase| phase == expected),
            "missing {expected:?}"
        );
    }
    let rows = report.cutoff_state_entries
        + report.cutoff_ledger_records
        + headers
        + report.token_holder_hints
        + report.tail_blocks;
    let measurements = |phase, unit, total| {
        events
            .iter()
            .filter(|event| event.phase == phase && event.unit == Some(unit))
            .map(|event| {
                assert_eq!(event.target_height, Some(report.tip_height));
                assert_eq!(event.total, Some(total));
                event.done
            })
            .collect::<Vec<_>>()
    };
    let decoded = measurements(Phase::Extracting, Unit::Rows, rows);
    assert_eq!(decoded.first(), Some(&0));
    assert_eq!(decoded.last(), Some(&rows));
    assert!(decoded.is_sorted());
    assert!(decoded.iter().any(|&done| done > 0 && done < rows));
    let tip = u64::from(report.tip_height);
    let replay = measurements(Phase::Replaying, Unit::Blocks, tip);
    if report.tail_blocks == 0 {
        assert!(replay.is_empty());
    } else {
        assert!(
            events
                .iter()
                .any(|event| event.phase == Phase::RestoringTokens)
        );
        assert_eq!(replay, [u64::from(report.cutoff_height), tip]);
        let replayed = events
            .iter()
            .rposition(|event| event.phase == Phase::Replaying)
            .unwrap();
        assert!(
            events[replayed + 1..]
                .iter()
                .any(|event| event.phase == Phase::VerifyingState)
        );
    }
}

#[tokio::test]
async fn published_v2_reuses_the_signature_stage_and_download_counters() {
    let system = NeoSystem::new(neo_protocol::ProtocolSettings::default(), None, None).unwrap();
    let progress = record(&system);
    progress.begin(SyncKind::FastSync, Phase::Resolving);
    progress.target_height(ImportLayout::CUTOFF_HEIGHT);
    progress.kind(SyncKind::NcspV2);
    let bytes = ImportLayout::CUTOFF_BYTES;
    progress.update(Phase::Downloading, Unit::Bytes, bytes, Some(bytes));
    progress.phase(Phase::VerifyingSignature);
    let before = progress.events().len();
    // Fail on open, before accessing any key, RPC or persistent store.
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing.ncsp");
    assert!(
        super::import_downloaded_ncsp(&system, &missing, ImportLayout::Mainnet15929943).is_err()
    );
    assert_eq!(progress.events().len(), before);
    let event = progress.snapshot().unwrap();
    assert_eq!(event.kind, SyncKind::NcspV2);
    assert_eq!(event.phase, Phase::VerifyingSignature);
    assert_eq!(event.target_height, Some(ImportLayout::CUTOFF_HEIGHT));
    assert_eq!(
        serde_json::to_value(event).unwrap()["download"]["done"],
        bytes
    );

    // A caller reaching the importer without first fetching the detached
    // signature must still identify the package without losing the download.
    progress.begin(SyncKind::FastSync, Phase::Resolving);
    progress.update(Phase::Downloading, Unit::Bytes, bytes, Some(bytes));
    assert!(
        super::import_downloaded_ncsp(&system, &missing, ImportLayout::Mainnet15929943).is_err()
    );
    let event = progress.snapshot().unwrap();
    assert_eq!(event.kind, SyncKind::NcspV2);
    assert_eq!(event.phase, Phase::VerifyingSignature);
    assert_eq!(
        serde_json::to_value(event).unwrap()["download"]["done"],
        bytes
    );
    system.shutdown().await.unwrap();
}
