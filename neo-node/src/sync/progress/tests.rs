use super::*;

#[test]
fn resuming_a_download_only_times_new_bytes_and_clears_stale_estimates() {
    let start = Instant::now();
    let mut live = Live::new(77, start);
    let send = |s: &mut Live, t, done, total| {
        let now = start + Duration::from_secs(t);
        s.set(now, Phase::Downloading, Some(Unit::Bytes), done, total);
        s.sample(now)
    };
    let initial = send(&mut live, 0, 500, Some(1000));
    assert_eq!(initial.percent, Some(50.0));
    assert!(initial.rate_per_second.is_none());
    let at = send(&mut live, 5, 600, Some(1000));
    assert_eq!((at.rate_per_second, at.eta_seconds), (Some(20.0), Some(20)));
    let text = at.to_string();
    for s in ["Downloading", "60.00%", "20 B/s", "ETA 20s"] {
        assert!(text.contains(s), "{text}");
    }
    let stalled = live.sample(start + Duration::from_secs(21));
    assert!(stalled.eta_seconds.is_none() && stalled.rate_per_second.is_none());
    assert!(
        live.sample(start + Duration::from_secs(19))
            .unchanged_seconds
            .is_none()
    );
    assert_eq!(
        live.sample(start + Duration::from_secs(20))
            .unchanged_seconds,
        Some(15)
    );
    assert_eq!(stalled.unchanged_seconds, Some(16));
    assert!(stalled.to_string().contains("unchanged for 16s"));
    let mut resumed = Live::new(77, start);
    send(&mut resumed, 0, 400, Some(1000));
    send(&mut resumed, 2, 500, Some(1000));
    let first = send(&mut resumed, 50, 600, Some(1000));
    assert!(first.unchanged_seconds.is_none() && first.eta_seconds.is_none());
    let next = send(&mut resumed, 52, 650, Some(1000));
    assert_eq!(
        (next.rate_per_second, next.eta_seconds),
        (Some(25.0), Some(14))
    );
    let reset = send(&mut live, 22, 0, Some(1000));
    assert!(reset.rate_per_second.is_none());
    assert_eq!(
        send(&mut live, 24, 100, Some(1000)).rate_per_second,
        Some(50.0)
    );
    for missing in [Some(0), Some(10), None] {
        let event = send(&mut live, 25, 101, missing);
        assert!(event.percent.is_none() && event.total.is_none() && event.eta_seconds.is_none());
        assert!(!event.to_string().contains('%'));
    }
    let almost = send(&mut live, 26, u64::MAX - 1, Some(u64::MAX));
    assert_eq!(almost.percent, Some(99.99));
    assert_eq!(
        send(&mut live, 27, u64::MAX, Some(u64::MAX)).percent,
        Some(100.0)
    );
}

#[test]
fn downloaded_bytes_do_not_mean_installed_and_failures_keep_the_phase() {
    let p = SyncProgress::recording();
    assert!(p.snapshot().is_none());
    let guard = p.attempt();
    p.begin(SyncKind::FastSync, Phase::Resolving);
    p.target_height(42);
    p.update(Phase::Downloading, Unit::Bytes, 2048, Some(2048));
    p.kind(SyncKind::NcspV4);
    p.phase(Phase::CheckingReferences);
    let checking = p.snapshot().unwrap();
    assert_eq!(checking.state, State::Running);
    assert_eq!(checking.download.unwrap().done, 2048);
    assert_eq!(checking.target_height, Some(42));
    assert!(checking.percent.is_none());
    p.update(Phase::RestoringLogs, Unit::Rows, 5, Some(9));
    drop(guard);
    let last = p.snapshot().unwrap();
    assert_eq!(last.state, State::Failed);
    assert_eq!(last.kind, SyncKind::NcspV4);
    assert_eq!(last.phase, Phase::RestoringLogs);
    assert_eq!(last.done, 5);
    assert!(last.rate_per_second.is_none() && last.eta_seconds.is_none());
    assert!(last.to_string().contains("failed"));
    p.begin(SyncKind::FastSync, Phase::Resolving);
    assert!(p.snapshot().unwrap().download.is_none());
    p.attempt().complete();
    let finished = p.snapshot().unwrap();
    assert_eq!(finished.state, State::Completed);
    assert!(finished.target_height.is_none());
}

#[test]
fn peer_progress_needs_peers_before_indicating_following() {
    let p = SyncProgress::recording();
    p.peers(10, 10, 0, Some(0));
    assert_eq!(p.snapshot().unwrap().phase, Phase::Connecting);
    p.peers(10, 12, 20, Some(3));
    let catching = p.snapshot().unwrap();
    assert_eq!(catching.kind, SyncKind::P2p);
    assert_eq!(catching.phase, Phase::CatchingUp);
    assert_eq!(catching.percent, Some(50.0));
    assert_eq!(catching.target_height, Some(20));
    assert!(catching.to_string().contains("~20"));
    p.peers(11, 23, 0, None);
    assert_eq!(p.snapshot().unwrap().target_height, Some(23));
    p.peers(23, 23, 23, Some(1));
    let following = p.snapshot().unwrap();
    assert_eq!(following.phase, Phase::Following);
    assert!(following.total.is_none() && following.percent.is_none());
    // A quiet chain and a stalled download have different meanings.
    let monitor = p.0.as_ref().unwrap();
    let mut live = monitor.live.lock();
    let later = live.changed + Duration::from_secs(90);
    assert!(live.sample(later).unchanged_seconds.is_none());
    live.event.updated_at_unix = 42;
    drop(live);
    assert_eq!(p.snapshot().unwrap().updated_at_unix, 42);
    p.peers(23, 23, 0, None);
    assert_eq!(p.snapshot().unwrap().phase, Phase::Connecting);
}
