use super::*;
use crate::config::{NodeConfig, NodeRole};
use crate::consensus::DbftRound;
use neo_protocol::ProtocolSettings;
use neo_system::NeoSystem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;

#[test]
fn named_roles_monitor_even_when_recovery_is_disabled() {
    let settings = ProtocolSettings::testnet();
    for (suffix, enabled) in [
        ("", true),
        ("\nauto_recover=false", false),
        ("\nauto_recover=true", true),
    ] {
        let toml = format!("[dbft]\nenabled=true\nauto_start=true{suffix}");
        let config = NodeConfig::parse_deployment(&toml, None, Some(NodeRole::Consensus)).unwrap();
        let role = config
            .dbft_settings(&settings)
            .unwrap()
            .unwrap()
            .role
            .unwrap();
        assert_eq!(role.auto_recover, enabled);
    }
    for role in [None, Some(NodeRole::Rpc)] {
        let config =
            NodeConfig::parse_deployment("[dbft]\nenabled=false\nauto_recover=true", None, role)
                .unwrap();
        assert!(config.dbft_settings(&settings).is_err());
    }
}

#[test]
fn stale_heartbeat_invalidates_observations_before_bounded_cancellation() {
    let t = Instant::now();
    let watch = Watchdog::new(true, 1);
    assert_eq!(watch.snapshot(t).state, "stopped");
    watch.begin(t, false);
    assert!(!watch.can_report_round(t));
    assert_eq!(watch.snapshot(t).state, "starting");
    watch.heartbeat(40, true, t);
    assert!(watch.can_report_round(t + HEARTBEAT_FRESH));
    let stale = t + HEARTBEAT_FRESH + Duration::from_millis(1);
    assert!(!watch.can_report_round(stale));
    assert_eq!(watch.snapshot(stale).state, "unresponsive");
    assert!(!watch.begin_cancellation(t + UNRESPONSIVE_AFTER - Duration::from_millis(1)));
    let deadline = t + UNRESPONSIVE_AFTER;
    assert!(watch.begin_cancellation(deadline));
    assert!(!watch.begin_cancellation(deadline));
    watch.heartbeat(41, true, deadline);
    assert!(!watch.can_report_round(deadline));
    assert_eq!(watch.snapshot(deadline).height, Some(40));
    watch.begin(deadline, true);
    assert_eq!(watch.snapshot(deadline).restarts, 1);
    assert!(watch.begin_cancellation(deadline + UNRESPONSIVE_AFTER));
}

#[test]
fn unknown_peer_count_is_neither_disconnect_nor_permission_to_recover() {
    let watch = Watchdog::new(true, 3);
    let t = Instant::now();
    watch.begin(t, false);
    let sample = |seconds, count| {
        let now = t + Duration::from_secs(seconds);
        watch.heartbeat(3, true, now);
        watch.sample_peers(count, now)
    };
    assert!(!sample(0, Some(0)));
    assert_eq!(watch.snapshot(t).state, "disconnected");
    assert!(!sample(4, None));
    assert_eq!(watch.snapshot(t + Duration::from_secs(4)).state, "healthy");
    assert!(!sample(5, Some(2)));
    assert!(!sample(9, Some(0)));
    assert!(sample(10, Some(0)));
    assert!(!sample(39, Some(1)));
    assert!(sample(40, Some(1)));
    assert!(!watch.recovery_due(t + Duration::from_secs(40), 0));
    assert!(!sample(41, Some(3)));
    let later = t + Duration::from_secs(48);
    watch.heartbeat(3, true, later);
    assert!(!watch.recovery_due(later, 0));
    assert!(!sample(50, None));
    assert!(!watch.recovery_due(t + Duration::from_secs(50), 0));
    assert_eq!(watch.snapshot(later).restarts, 0);
}

#[test]
fn stalled_validator_staggers_and_limits_requests_across_actor_restarts() {
    let watch = Watchdog::new(true, 2);
    let t = Instant::now();
    watch.begin(t, false);
    watch.set_block_time(Duration::from_secs(15));
    let sample = |seconds, h, validating| {
        let now = t + Duration::from_secs(seconds);
        watch.heartbeat(h, validating, now);
        assert!(!watch.sample_peers(Some(2), now));
        assert!(!watch.begin_cancellation(now));
        watch.recovery_due(now, 3)
    };
    assert!(!sample(0, 40, true));
    assert!(!sample(44, 40, true));
    assert_eq!(watch.snapshot(t + Duration::from_secs(44)).state, "healthy");
    assert!(!sample(45, 40, true));
    assert_eq!(watch.snapshot(t + Duration::from_secs(45)).state, "stalled");
    assert!(!sample(47, 40, true));
    assert!(sample(48, 40, true));
    watch.request_queued();
    assert!(!sample(107, 40, true));
    assert!(sample(108, 40, true)); // queue failure still consumes an attempt
    watch.begin(t + Duration::from_secs(115), true);
    assert!(!sample(116, 40, true));
    assert!(sample(168, 40, true));
    assert!(!sample(400, 40, true));
    assert_eq!(
        watch
            .snapshot(t + Duration::from_secs(400))
            .recovery_requests,
        1
    );
    assert!(!sample(401, 41, false));
    assert!(!sample(600, 41, false));
    assert_eq!(
        watch.snapshot(t + Duration::from_secs(600)).state,
        "healthy"
    );
    assert!(!sample(601, 42, true));
    assert!(sample(649, 42, true));
}

#[test]
fn disabled_recovery_and_single_member_never_send_peer_traffic() {
    for (enabled, minimum) in [(false, 1), (true, 0)] {
        let watch = Watchdog::new(enabled, minimum);
        let t = Instant::now();
        watch.begin(t, false);
        watch.set_block_time(Duration::from_millis(100));
        for i in [0, 5, 29, 30, 31, 120] {
            let now = t + Duration::from_secs(i);
            watch.heartbeat(43, true, now);
            assert!(!watch.sample_peers(Some(usize::from(i > 30)), now));
            assert!(!watch.recovery_due(now, 0));
            assert!(watch.can_report_round(now));
        }
        if !enabled {
            assert!(!watch.begin_cancellation(t + Duration::from_secs(200)));
        }
    }
}

#[test]
fn restart_delays_and_limit_use_a_rolling_window() {
    let watch = Watchdog::new(true, 1);
    let t = Instant::now();
    watch.begin(t, false);
    for i in 0..3 {
        let now = t + Duration::from_secs(i * 10);
        let delay = watch.state.lock().backoff(now).unwrap();
        assert_eq!(delay, Duration::from_secs(2 << i));
        let status = watch.snapshot(now);
        assert_eq!(status.state, "backoff");
        assert_eq!(status.retry_in_ms, Some(millis(delay)));
        watch.begin(now + delay, true);
    }
    assert!(
        watch
            .state
            .lock()
            .backoff(t + RESTART_WINDOW + Duration::from_secs(1))
            .is_none()
    );
    assert!(watch.exhausted());
    assert_eq!(watch.snapshot(t + RESTART_WINDOW).restarts, 3);
    // The oldest entry drops at exactly the window boundary.
    assert_eq!(
        watch
            .state
            .lock()
            .backoff(t + RESTART_WINDOW + Duration::from_secs(2)),
        Some(Duration::from_secs(8))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joined_worker_restarts_once_then_stays_stopped_after_operator_cancel() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).unwrap();
    let watch = Watchdog::new(true, 0);
    let cancel = CancellationToken::new();
    let round = Mutex::new(DbftRound::Waiting);
    let starts = Arc::new(AtomicUsize::new(0));
    let ended = Arc::new(AtomicUsize::new(0));
    let run = |child: CancellationToken| {
        let generation = starts.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            ended.load(Ordering::SeqCst),
            generation,
            "the earlier worker still owns the signer"
        );
        let ended = Arc::clone(&ended);
        let stop = cancel.clone();
        async move {
            if generation == 1 {
                stop.cancel();
                child.cancelled().await;
            }
            ended.fetch_add(1, Ordering::SeqCst);
        }
    };
    tokio::time::timeout(
        Duration::from_secs(8),
        watch.supervise(&system, &round, cancel.clone(), run),
    )
    .await
    .unwrap();
    assert_eq!(ended.load(Ordering::SeqCst), 2);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    let status = watch.snapshot(Instant::now());
    assert_eq!(status.state, "stopped");
    assert_eq!(status.restarts, 1);
    assert_eq!(status.last_action, Some("restart_actor"));
    system.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn repeated_worker_exits_leave_supervision_exhausted_past_the_restart_window() {
    let mut settings = ProtocolSettings::default();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).unwrap();
    let watch = Arc::new(Watchdog::new(true, 0));
    let cancel = CancellationToken::new();
    let round = Arc::new(Mutex::new(DbftRound::Waiting));
    let starts = Mutex::new(Vec::new());
    let ended = Arc::new(AtomicUsize::new(0));
    let run = |child: CancellationToken| {
        let mut starts = starts.lock();
        assert_eq!(
            ended.load(Ordering::SeqCst),
            starts.len(),
            "overlapping workers"
        );
        assert!(matches!(*round.lock(), DbftRound::Waiting));
        starts.push(tokio::time::Instant::now());
        let round = Arc::clone(&round);
        let watch = Arc::clone(&watch);
        let ended = Arc::clone(&ended);
        async move {
            *round.lock() = DbftRound::Validating {
                height: 1,
                sample: None,
            };
            watch.heartbeat(0, true, Instant::now());
            tokio::task::yield_now().await;
            // Return normally without a stop request, as on a closed event stream.
            if !child.is_cancelled() {
                ended.fetch_add(1, Ordering::SeqCst);
            }
        }
    };
    tokio::time::timeout(
        Duration::from_secs(20),
        watch.supervise(&system, &round, cancel.clone(), run),
    )
    .await
    .expect("exhaustion must terminate the supervisor without operator cancellation");
    assert!(!cancel.is_cancelled());
    assert!(matches!(*round.lock(), DbftRound::Waiting));
    assert!(watch.exhausted());
    assert!(!watch.can_report_round(Instant::now()));

    // Advance the scheduler and query the separate monotonic watchdog clock.
    // Expiring the oldest restart does not schedule a fourth replacement.
    let elapsed = RESTART_WINDOW + Duration::from_secs(1);
    tokio::time::advance(elapsed).await;
    let status = watch.snapshot(Instant::now() + elapsed);
    assert_eq!(status.state, "exhausted");
    assert_eq!(status.retry_in_ms, None);
    assert_eq!(status.restarts, 3);
    assert_eq!(ended.load(Ordering::SeqCst), 4);
    let starts = starts.into_inner();
    assert_eq!(starts.len(), 4);
    for (pair, seconds) in starts.windows(2).zip([2, 4, 8]) {
        assert!(pair[1] - pair[0] >= Duration::from_secs(seconds));
    }
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_owner_still_blocks_replacement_until_joined() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).unwrap();
    let watch = Arc::new(Watchdog::new(true, 0));
    let cancel = CancellationToken::new();
    let round = Mutex::new(DbftRound::Waiting);
    let starts = AtomicUsize::new(0);
    let run = |child: CancellationToken| {
        assert_eq!(starts.fetch_add(1, Ordering::SeqCst), 0);
        let watch = Arc::clone(&watch);
        let cancel = cancel.clone();
        async move {
            watch.heartbeat(42, true, Instant::now() - UNRESPONSIVE_AFTER);
            child.cancelled().await;
            assert_eq!(watch.snapshot(Instant::now()).state, "unresponsive");
            tokio::task::yield_now().await;
            cancel.cancel();
        }
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        watch.supervise(&system, &round, cancel.clone(), run),
    )
    .await
    .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        watch.snapshot(Instant::now()).last_action,
        Some("stop_unresponsive")
    );
    assert_eq!(watch.snapshot(Instant::now()).state, "stopped");
    system.shutdown().await.unwrap();
}
