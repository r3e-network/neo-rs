#![allow(dead_code, unused_imports)]

use super::super::runner::{
    LaunchError, ProcessOutput, RunCancellation, WORKER_LAUNCH_POLICY, WorkerHandlePolicy,
    restricted_worker_command,
};
#[cfg(windows)]
use super::super::runner::{WindowsJob, set_job_extended_limits};
use super::super::*;
use super::*;
use crate::probe::ai_agent::{
    AuthorizerMetadata, EvidenceAuthority, ProbeAction, ProbeBudget, ProbeBuild, ProbeContext,
    ProbeTransaction,
};
use crate::probe::containment::{
    ContainmentProperty, FixedProbeContainment, ProbeContainmentEvidence,
};
use crate::probe::{SnapshotEntry, SnapshotInput};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::sync::Notify;

#[test]
fn unsupported_capability_rejects_startup_without_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let config = valid_test_config(&directory);
    let evidence = ProbeContainmentEvidence {
        profile: config.profile(),
        proven: Vec::new(),
        missing: vec![ContainmentProperty::NetworkIsolation],
        mechanism: "unsupported-test-provider",
    };
    let capabilities = FixedProbeContainment(ProbeContainmentCapability::Unsupported(evidence));
    let result = ProbeController::start_with_launcher(
        config,
        test_log(&directory),
        FakeLauncher::new([]),
        matching_context_rechecker(),
        &capabilities,
    );
    assert!(matches!(
        result,
        Err(ProbeStartupError::UnsupportedContainment(_))
    ));
}

#[tokio::test]
async fn trusted_complete_capability_can_start_controller() {
    let directory = tempfile::tempdir().unwrap();
    let config = valid_test_config(&directory);
    let capabilities = FixedProbeContainment(ProbeContainmentCapability::trusted_for_test(
        config.profile(),
    ));
    let controller = ProbeController::start_with_launcher(
        config,
        test_log(&directory),
        FakeLauncher::new([]),
        matching_context_rechecker(),
        &capabilities,
    )
    .expect("trusted capability should open the startup gate");
    drop(controller);
}

#[test]
fn mismatched_capability_profile_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let config = valid_test_config(&directory);
    let mut wrong = config.profile();
    wrong.memory_limit_bytes -= 1;
    let capabilities = FixedProbeContainment(ProbeContainmentCapability::trusted_for_test(wrong));
    let result = ProbeController::start_with_launcher(
        config,
        test_log(&directory),
        FakeLauncher::new([]),
        matching_context_rechecker(),
        &capabilities,
    );
    assert!(matches!(
        result,
        Err(ProbeStartupError::CapabilityProfileMismatch)
    ));
}

#[test]
fn bad_worker_paths_and_url_syntax_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    for path in [
        PathBuf::from("neo-probe"),
        PathBuf::from("https://example.invalid/neo-probe.exe"),
        directory.path().join("arbitrary-worker.exe"),
    ] {
        let mut config = valid_test_config(&directory);
        config.executable = path;
        assert!(matches!(
            config.validate(),
            Err(ProbeStartupError::InvalidWorkerPath(_))
        ));
    }
}

#[test]
fn budget_boundaries_reject_out_of_range_values() {
    let directory = tempfile::tempdir().unwrap();
    let mut cases = Vec::new();
    let mut config = valid_test_config(&directory);
    config.queue_capacity = MAX_QUEUE_CAPACITY + 1;
    cases.push(config);
    let mut config = valid_test_config(&directory);
    config.concurrency = 2;
    cases.push(config);
    let mut config = valid_test_config(&directory);
    config.replay_timeout = Duration::from_millis(MAX_RUN_TIMEOUT_MS + 1);
    cases.push(config);
    let mut config = valid_test_config(&directory);
    config.suite_timeout = Duration::from_millis(MAX_SUITE_TIMEOUT_MS + 1);
    cases.push(config);
    let mut config = valid_test_config(&directory);
    config.memory_limit_bytes = REQUIRED_MEMORY_LIMIT_BYTES - 1;
    cases.push(config);
    let mut config = valid_test_config(&directory);
    config.frame_limit_bytes = MAX_FRAME_BYTES + 1;
    cases.push(config);
    assert!(cases.into_iter().all(|config| config.validate().is_err()));
}

#[test]
fn admission_enforces_six_per_minute_globally() {
    let mut admission = ProbeAdmissionState::default();
    for id in 20..26 {
        assert_eq!(admission.admit(&request(id).job, 10_000), Ok(()));
    }
    assert_eq!(
        admission.admit(&request(26).job, 10_000),
        Err(ProbeAdmissionError::GlobalRateLimited)
    );
    assert_eq!(admission.admit(&request(26).job, 70_000), Ok(()));
}

#[test]
fn admission_enforces_per_transaction_cooldown_without_consuming_global_budget() {
    let mut admission = ProbeAdmissionState::default();
    let job = request(27).job;
    assert_eq!(admission.admit(&job, 10_000), Ok(()));
    assert_eq!(
        admission.admit(&job, 69_999),
        Err(ProbeAdmissionError::TransactionCooldown)
    );
    assert_eq!(admission.admitted_at.len(), 1);
    assert_eq!(admission.admit(&job, 70_000), Ok(()));
}

#[test]
fn execution_context_requires_exact_height_and_tip_hash() {
    let job = request(28).job;
    assert!(probe_context_matches(&job, 30, &"ab".repeat(32)));
    assert!(!probe_context_matches(&job, 31, &"ab".repeat(32)));
    assert!(!probe_context_matches(&job, 30, &"ac".repeat(32)));
}

#[test]
fn command_policy_clears_environment_and_accepts_no_arguments() {
    let command = restricted_worker_command(Path::new("neo-probe.exe"));
    assert!(WORKER_LAUNCH_POLICY.empty_environment);
    assert_eq!(WORKER_LAUNCH_POLICY.argument_count, 0);
    assert_eq!(command.as_std().get_args().count(), 0);
}

#[test]
fn command_policy_inherits_only_protocol_stdio_handles() {
    assert_eq!(
        WORKER_LAUNCH_POLICY.handle_policy,
        WorkerHandlePolicy::ProtocolStdioOnly
    );
}

#[tokio::test]
async fn changed_context_rejects_before_action_store_admission_or_process_launch() {
    let request = request(29);
    let directory = tempfile::tempdir().unwrap();
    let log = test_log(&directory);
    let launcher = FakeLauncher::new([]);
    let config = valid_test_config(&directory);
    let capabilities = FixedProbeContainment(ProbeContainmentCapability::trusted_for_test(
        config.profile(),
    ));
    let controller = ProbeController::start_with_launcher(
        config,
        log.clone(),
        launcher.clone(),
        Arc::new(FixedContextRechecker {
            height: 31,
            tip_hash: "ab".repeat(32),
        }),
        &capabilities,
    )
    .unwrap();
    let operation_id = request.job.operation_id.clone();
    let result = controller.try_submit(request).unwrap().wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::ContextChanged)
    );
    assert!(log.query(&operation_id).unwrap().is_none());
    assert_eq!(launcher.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn queue_full_rejects_without_blocking_producer() {
    let first_request = request(1);
    let bytes = framed(&first_request);
    let (_dir, controller, launcher, _log) = setup(
        1,
        [
            FakeBehavior::Delay(Duration::from_secs(5), bytes.clone()),
            output(bytes),
        ],
        Duration::from_secs(3),
    );
    let first = controller.try_submit(first_request).unwrap();
    launcher.wait_for_calls(1).await;
    let second = controller.try_submit(request(2)).unwrap();
    assert_eq!(
        controller.try_submit(request(3)).unwrap_err(),
        ProbeSubmitError::Full
    );
    first.cancel();
    second.cancel();
}

#[tokio::test]
async fn successful_double_replay_completes_action_store() {
    let request = request(4);
    let bytes = framed(&request);
    let (_dir, controller, launcher, log) = setup(
        16,
        [output(bytes.clone()), output(bytes)],
        Duration::from_secs(1),
    );
    let result = controller.try_submit(request.clone()).unwrap().wait().await;
    assert_eq!(result.operation_id, request.job.operation_id);
    assert_eq!(result.run_id, request.job.run_id);
    assert!(matches!(result.verdict, ProbeVerdict::Completed(_)));
    assert_eq!(launcher.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        log.query(&result.operation_id).unwrap().unwrap().state,
        crate::probe::ai_agent::ActionState::Completed
    );
}

#[tokio::test]
async fn complete_replay_mismatch_is_uncertain() {
    let request = request(5);
    let first = framed(&request);
    let mut changed = outcome(&request);
    changed
        .observations
        .insert("different".to_owned(), json!(true));
    let second = encode_frame(&changed).unwrap();
    let (_dir, controller, _, _) =
        setup(16, [output(first), output(second)], Duration::from_secs(1));
    let result = controller.try_submit(request).unwrap().wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::ReplayMismatch)
    );
}

#[tokio::test]
async fn replay_timeout_is_uncertain_and_reaped() {
    let request = request(6);
    let bytes = framed(&request);
    let (_dir, controller, launcher, _) = setup(
        16,
        [FakeBehavior::Delay(Duration::from_secs(1), bytes)],
        Duration::from_millis(20),
    );
    let result = controller.try_submit(request).unwrap().wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::DeadlineExceeded)
    );
    assert_eq!(launcher.reaped.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn crash_is_uncertain() {
    let request = request(7);
    let operation_id = request.job.operation_id.clone();
    let (_dir, controller, _, log) = setup(
        16,
        [FakeBehavior::Output {
            bytes: Vec::new(),
            stderr: b"worker crashed".to_vec(),
            success: false,
        }],
        Duration::from_secs(1),
    );
    let result = controller.try_submit(request).unwrap().wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::ProcessFailed)
    );
    assert_eq!(
        log.query(&operation_id).unwrap().unwrap().state,
        crate::probe::ai_agent::ActionState::Uncertain
    );
}

#[tokio::test]
async fn oom_indicator_is_uncertain_without_retry() {
    let request = request(15);
    let (_dir, controller, launcher, _) = setup(
        16,
        [FakeBehavior::Output {
            bytes: Vec::new(),
            stderr: b"fatal: out of memory".to_vec(),
            success: false,
        }],
        Duration::from_secs(1),
    );
    let result = controller.try_submit(request).unwrap().wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::OutOfMemory)
    );
    assert_eq!(launcher.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn malformed_output_is_uncertain() {
    let request = request(8);
    let (_dir, controller, _, _) = setup(
        16,
        [output(b"not-a-frame".to_vec())],
        Duration::from_secs(1),
    );
    let result = controller.try_submit(request).unwrap().wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::Protocol)
    );
}

#[tokio::test]
async fn binding_mismatch_is_uncertain() {
    let request = request(9);
    let mut wrong = outcome(&request);
    wrong.run_id = RunId::new("wrong-run").unwrap();
    let bytes = encode_frame(&wrong).unwrap();
    let (_dir, controller, _, _) = setup(
        16,
        [output(bytes.clone()), output(bytes)],
        Duration::from_secs(1),
    );
    let result = controller.try_submit(request).unwrap().wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::BindingMismatch)
    );
}
