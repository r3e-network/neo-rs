#![allow(dead_code, unused_imports)]

use super::super::runner::{
    LaunchError, ProcessOutput, RunCancellation, WORKER_LAUNCH_POLICY, WorkerHandlePolicy,
    restricted_worker_command,
};
#[cfg(windows)]
use super::super::runner::{WindowsJob, set_job_extended_limits};
use super::super::*;
use super::*;
use crate::ai_agent::{
    AuthorizerMetadata, EvidenceAuthority, ProbeAction, ProbeBudget, ProbeBuild, ProbeContext,
    ProbeTransaction,
};
use crate::containment::{
    ContainmentProperty, FixedProbeContainment, ProbeContainmentEvidence,
};
use crate::{SnapshotEntry, SnapshotInput};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::sync::Notify;

#[tokio::test]
async fn cancellation_and_controller_drop_reap_active_processes() {
    let first_request = request(10);
    let first_bytes = framed(&first_request);
    let (_dir, controller, launcher, _) = setup(
        16,
        [FakeBehavior::Delay(Duration::from_secs(5), first_bytes)],
        Duration::from_secs(3),
    );
    let submission = controller.try_submit(first_request).unwrap();
    launcher.wait_for_calls(1).await;
    submission.cancel();
    let result = submission.wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::Cancelled)
    );
    assert_eq!(launcher.reaped.load(Ordering::SeqCst), 1);

    let second_request = request(11);
    let second_bytes = framed(&second_request);
    let (_dir, controller, launcher, _) = setup(
        16,
        [FakeBehavior::Delay(Duration::from_secs(5), second_bytes)],
        Duration::from_secs(3),
    );
    let submission = controller.try_submit(second_request).unwrap();
    launcher.wait_for_calls(1).await;
    drop(controller);
    let result = submission.wait().await;
    assert_eq!(
        result.verdict,
        ProbeVerdict::Uncertain(ProbeUncertainReason::Cancelled)
    );
    assert_eq!(launcher.reaped.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn worker_concurrency_is_exactly_one() {
    let first = request(12);
    let second = request(13);
    let first_bytes = framed(&first);
    let second_bytes = framed(&second);
    let (_dir, controller, launcher, _) = setup(
        16,
        [
            FakeBehavior::Delay(Duration::from_millis(30), first_bytes.clone()),
            output(first_bytes),
            output(second_bytes.clone()),
            output(second_bytes),
        ],
        Duration::from_secs(1),
    );
    let first = controller.try_submit(first).unwrap();
    let second = controller.try_submit(second).unwrap();
    assert!(matches!(
        first.wait().await.verdict,
        ProbeVerdict::Completed(_)
    ));
    assert!(matches!(
        second.wait().await.verdict,
        ProbeVerdict::Completed(_)
    ));
    assert_eq!(launcher.max_active.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_process_is_never_automatically_retried() {
    let request = request(14);
    let bytes = framed(&request);
    let (_dir, controller, launcher, _) = setup(
        16,
        [
            FakeBehavior::Output {
                bytes: Vec::new(),
                stderr: Vec::new(),
                success: false,
            },
            output(bytes),
        ],
        Duration::from_secs(1),
    );
    let result = controller.try_submit(request).unwrap().wait().await;
    assert!(matches!(result.verdict, ProbeVerdict::Uncertain(_)));
    assert_eq!(launcher.calls.load(Ordering::SeqCst), 1);
}

#[cfg(windows)]
#[test]
fn windows_job_configures_exact_limit_inventory() {
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
        JOB_OBJECT_LIMIT_JOB_TIME, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject,
    };

    let job = WindowsJob::create(
        REQUIRED_MEMORY_LIMIT_BYTES,
        Duration::from_millis(MAX_RUN_TIMEOUT_MS),
    )
    .expect("job object with the restricted limit inventory");
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut returned = 0u32;
    // SAFETY: `info` is initialized for the queried information class and
    // `job.0` is the live owned job handle.
    #[allow(unsafe_code)]
    let queried = unsafe {
        QueryInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            std::ptr::from_mut(&mut info).cast(),
            u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                .unwrap_or(u32::MAX),
            &mut returned,
        )
    };
    assert_eq!(queried, 1, "querying the applied limits must succeed");
    let flags = info.BasicLimitInformation.LimitFlags;
    assert!(flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0);
    assert!(flags & JOB_OBJECT_LIMIT_ACTIVE_PROCESS != 0);
    assert!(flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0);
    assert!(flags & JOB_OBJECT_LIMIT_PROCESS_TIME != 0);
    assert!(flags & JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION != 0);
    assert_eq!(flags & JOB_OBJECT_LIMIT_JOB_TIME, 0);
    assert_eq!(info.BasicLimitInformation.ActiveProcessLimit, 1);
    assert_eq!(
        info.ProcessMemoryLimit,
        REQUIRED_MEMORY_LIMIT_BYTES as usize
    );
    assert_eq!(
        info.BasicLimitInformation.PerProcessUserTimeLimit,
        i64::try_from(MAX_RUN_TIMEOUT_MS * 10_000).unwrap()
    );
}

#[cfg(windows)]
#[test]
fn windows_job_failure_paths_reject_without_panic() {
    // An invalid job handle must be rejected by the limit configuration,
    // never panic and never degrade into an uncontained launch.
    assert!(
        set_job_extended_limits(
            std::ptr::null_mut(),
            REQUIRED_MEMORY_LIMIT_BYTES,
            Duration::from_millis(MAX_RUN_TIMEOUT_MS),
        )
        .is_err()
    );

    let job = WindowsJob::create(
        REQUIRED_MEMORY_LIMIT_BYTES,
        Duration::from_millis(MAX_RUN_TIMEOUT_MS),
    )
    .expect("live job object");
    // An invalid process handle must be rejected by assignment.
    assert!(job.assign_process(std::ptr::null_mut()).is_err());
    // The failure did not poison the job: its limits stay configurable.
    assert!(
        job.configure(
            REQUIRED_MEMORY_LIMIT_BYTES,
            Duration::from_millis(MAX_RUN_TIMEOUT_MS)
        )
        .is_ok()
    );
}

#[cfg(windows)]
#[test]
fn windows_job_governs_helper_process_communication_and_exit() {
    use std::os::windows::io::AsRawHandle;

    let job = WindowsJob::create(
        REQUIRED_MEMORY_LIMIT_BYTES,
        Duration::from_millis(MAX_RUN_TIMEOUT_MS),
    )
    .expect("job object with the restricted limit inventory");
    // Harmless smoke helper: `cmd.exe /c ver` prints the Windows version
    // banner to stdout and exits 0 without touching anything else.
    let child = std::process::Command::new(cmd_exe())
        .args(["/c", "ver"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("harmless helper process");
    job.assign_process(child.as_raw_handle().cast())
        .expect("helper must be governed by the job before it runs");
    let output = child.wait_with_output().expect("helper under job");
    assert!(
        output.status.success(),
        "governed helper must run to completion: {}",
        output.status
    );
    assert!(
        !output.stdout.is_empty(),
        "governed helper must communicate over the stdout pipe"
    );
    // Dropping the job handle after a clean exit must not resurrect or
    // leak anything; the child was already reaped by `wait_with_output`.
    drop(job);
}

#[cfg(windows)]
#[test]
fn windows_job_close_terminates_governed_process_without_orphan() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_BASIC_PROCESS_ID_LIST, JobObjectBasicProcessIdList, QueryInformationJobObject,
    };

    // Interactive `cmd.exe` with a held-open stdin pipe stays alive until
    // the job handle is dropped (the kill-on-close boundary).
    let mut child = std::process::Command::new(cmd_exe())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("harmless helper process");
    let job = WindowsJob::create(
        REQUIRED_MEMORY_LIMIT_BYTES,
        Duration::from_millis(MAX_RUN_TIMEOUT_MS),
    )
    .expect("job object with the restricted limit inventory");
    job.assign_process(child.as_raw_handle().cast())
        .expect("helper must be governed by the job");
    // Prove the process really lives inside the job.
    let mut member_list = JOBOBJECT_BASIC_PROCESS_ID_LIST::default();
    let mut returned = 0u32;
    // SAFETY: `member_list` is initialized for the queried class and the
    // job holds exactly one member.
    #[allow(unsafe_code)]
    let listed = unsafe {
        QueryInformationJobObject(
            job.0,
            JobObjectBasicProcessIdList,
            std::ptr::from_mut(&mut member_list).cast(),
            u32::try_from(std::mem::size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>())
                .unwrap_or(u32::MAX),
            &mut returned,
        )
    };
    assert_eq!(listed, 1, "job member query must succeed");
    assert_eq!(member_list.NumberOfProcessIdsInList, 1);
    assert_eq!(member_list.ProcessIdList[0], child.id() as usize);
    // Hold stdin open so the helper stays alive until job close.
    let _held_stdin = child.stdin.take().expect("held stdin pipe");
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "governed helper must be alive before the job handle is dropped"
    );
    drop(job);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait after job close") {
            // The helper was proven alive with its stdin pipe still held
            // open right before the only intervening action - closing the
            // job handle - so any exit here is the kill-on-close boundary
            // doing the reaping. The exit code Windows assigns to a
            // job-terminated process is not contractual, so it is not
            // asserted.
            assert!(
                status.code().is_some(),
                "job close must reap the governed process without an explicit kill"
            );
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job close must reap the governed process promptly"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn native_startup_gate_stays_closed_without_complete_isolation() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join(if cfg!(windows) {
        "neo-probe.exe"
    } else {
        "neo-probe"
    });
    std::fs::write(&executable, b"worker test fixture").unwrap();
    let section = DiagnosticsSection {
        restricted_probe_enabled: true,
        restricted_probe_worker_path: executable.to_string_lossy().into_owned(),
        ..Default::default()
    };
    assert!(matches!(
        validate_probe_startup(&section, &NativeProbeContainment),
        Err(ProbeStartupError::UnsupportedContainment(_))
    ));
}

#[tokio::test]
async fn queue_full_does_not_consume_admission_quota_and_frame_limit_is_enforced() {
    let directory = tempfile::tempdir().unwrap();
    let log = test_log(&directory);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let started = Arc::new(Notify::new());
    let first = request(81);
    let second = request(82);
    let frame_bytes = encode_frame(&first).unwrap().len();

    let mut tight_limit_config = valid_test_config(&directory);
    tight_limit_config.frame_limit_bytes = frame_bytes.saturating_sub(10);
    let tight_capabilities = FixedProbeContainment(ProbeContainmentCapability::trusted_for_test(
        tight_limit_config.profile(),
    ));
    let tight_controller = ProbeController::start_with_launcher(
        tight_limit_config,
        Arc::clone(&log),
        FakeLauncher::new([]),
        matching_context_rechecker(),
        &tight_capabilities,
    )
    .unwrap();
    assert_eq!(
        tight_controller.try_submit(first.clone()).unwrap_err(),
        ProbeSubmitError::Invalid
    );
    drop(tight_controller);

    // Full queue test: queue_capacity = 1, worker blocks on watch channel, second fills queue, third hits Full without consuming cooldown.
    let mut config = valid_test_config(&directory);
    config.queue_capacity = 1;
    let capabilities = FixedProbeContainment(ProbeContainmentCapability::trusted_for_test(
        config.profile(),
    ));
    let launcher = Arc::new(BlockingFakeLauncher {
        started: Arc::clone(&started),
        release: release_rx,
        response: outcome(&first),
    });
    let controller = ProbeController::start_with_launcher(
        config,
        log,
        launcher,
        matching_context_rechecker(),
        &capabilities,
    )
    .unwrap();

    // First item enters the worker and blocks inside `launcher.run`.
    let sub1 = controller.try_submit(first).unwrap();
    started.notified().await;
    // Second item occupies the single queued slot.
    let sub2 = controller.try_submit(request(83)).unwrap();

    // Third item hits Full, so its transaction cooldown must NOT have been recorded.
    assert_eq!(
        controller.try_submit(second.clone()).unwrap_err(),
        ProbeSubmitError::Full
    );

    // Release worker and drain queue; resubmitting `second` must now succeed immediately.
    let _ = release_tx.send(true);
    let _ = sub1.wait().await;
    let _ = sub2.wait().await;
    assert!(controller.try_submit(second).is_ok());
}
