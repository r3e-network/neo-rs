use super::helpers::PersistCompletedHarness;
use neo_primitives::UInt256;
use std::sync::Arc;

// Validator 1 proposes at 50_000. Simulate a different clock/arrival time
// for the backups, independent of the primary and the next round start.
fn parent_round(received: u64) -> PersistCompletedHarness {
    let mut cluster = PersistCompletedHarness::new(0x4E454F, 4);
    for (i, service) in cluster.services.iter_mut().enumerate() {
        let local_time = if i == 1 { 50_000 } else { received };
        service.set_clock(Some(Arc::new(move || local_time)));
        service.set_expected_block_time(3_000);
    }
    cluster
        .persist_completed_all(0, UInt256::zero(), 46_999)
        .expect("first height");
    cluster.fire_initial_timers().expect("initial timers");
    cluster
}

fn finish_parent(mut cluster: PersistCompletedHarness) -> (PersistCompletedHarness, UInt256) {
    cluster.drive_until_idle(200).expect("drive consensus");
    let parent = cluster
        .take_events()
        .into_iter()
        .find_map(|event| match event {
            crate::ConsensusEvent::BlockCommitted { block_hash, .. } => Some(block_hash),
            _ => None,
        })
        .expect("parent must reach quorum");
    (cluster, parent)
}

fn committed_parent(received: u64) -> (PersistCompletedHarness, UInt256) {
    finish_parent(parent_round(received))
}

#[test]
fn primary_timer_aligns_to_committed_parent_without_changing_backup_timers() {
    let (mut cluster, parent) = committed_parent(50_095);
    cluster
        .persist_completed_all(1, parent, 50_215)
        .expect("next height");
    for (i, service) in cluster.services.iter().enumerate() {
        assert_eq!(service.context().view_start_time, 50_215);
        assert_eq!(
            service.context().get_timeout(),
            if i == 2 { 2_785 } else { 6_000 }
        );
        assert_eq!(service.primary_deadline_ms(), (i == 2).then_some(53_001));
    }
    let (mut services, mut receivers) = cluster.into_parts();
    let primary = &mut services[2];
    for t in [52_999, 53_000] {
        primary.on_timer_tick(t).expect("tick");
        assert!(receivers[2].try_recv().is_err());
    }
    primary.on_timer_tick(53_001).expect("tick");
    assert_eq!(primary.primary_deadline_ms(), None);
    assert!(matches!(
        receivers[2].try_recv(),
        Ok(crate::ConsensusEvent::RequestTransactions { block_index: 2, .. })
    ));
    primary.on_timer_tick(53_002).expect("tick");
    assert!(receivers[2].try_recv().is_err());
}

#[test]
fn primary_timer_clamps_credit_and_uses_the_new_policy_interval() {
    for (now, expected) in [
        (50_090, 2_000),
        (50_095, 1_905),
        (50_215, 1_785),
        (51_999, 1),
        (52_000, 0),
        (52_001, 0),
    ] {
        let (mut cluster, parent) = committed_parent(50_095);
        let primary = &mut cluster.services[2];
        primary.set_expected_block_time(2_000);
        primary.start(2, now, parent, 1).expect("start");
        assert_eq!(primary.context().get_timeout(), expected, "time {now}");
        assert_eq!(primary.context().version, 1);
        assert_eq!(primary.primary_deadline_ms(), Some(now + expected + 1));
    }
}

#[test]
fn primary_timer_caps_network_credit_and_does_not_carry_interval_debt() {
    // Header timestamp is 50_000. Limit peer influence to 5% of the
    // current interval, at most 150 ms. A future timestamp earns no credit.
    for (arrival, interval, credit) in [
        (49_900, 3_000, 0),
        (50_000, 3_000, 0),
        (50_149, 3_000, 149),
        (50_150, 3_000, 150),
        (50_151, 3_000, 150),
        (50_700, 3_000, 150),
        (50_150, 1_000, 50),
        (50_700, 15_000, 150),
    ] {
        let (mut cluster, parent) = committed_parent(arrival);
        let primary = &mut cluster.services[2];
        primary.set_expected_block_time(interval);
        primary.start(2, arrival + 100, parent, 0).expect("start");
        assert_eq!(
            primary.primary_deadline_ms(),
            Some(arrival + interval - credit + 1)
        );
    }
}

#[test]
fn persisted_parent_can_win_the_race_with_local_assembly() {
    for (recorded_time, expected) in [(50_000, 53_001), (49_999, 53_216), (0, 53_216)] {
        let mut cluster = parent_round(50_095);
        cluster.drive_once().expect("deliver proposal");
        // A peer persists the same block before validator 2 collects a quorum.
        cluster.set_offline(2);
        let (mut cluster, parent) = finish_parent(cluster);
        let service = &mut cluster.services[2];
        assert_eq!(service.context().state, crate::ConsensusState::Backup);
        assert_eq!(service.context().proposed_block_hash, Some(parent));
        assert!(!service.context().has_enough_commits());
        service
            .start_from_persisted(2, 50_215, parent, recorded_time, 0)
            .expect("start");
        assert_eq!(service.context().prev_timestamp, recorded_time);
        assert_eq!(service.primary_deadline_ms(), Some(expected));
    }
}

#[test]
fn persisted_parent_does_not_credit_replayed_proposals_or_other_views() {
    for replay in [true, false] {
        let mut cluster = parent_round(50_095);
        cluster.services[2].is_recovering = replay;
        cluster.drive_once().expect("deliver proposal");
        cluster.services[2].is_recovering = false;
        let (mut cluster, parent) = finish_parent(cluster);
        let service = &mut cluster.services[2];
        if !replay {
            service.context.view_number = 1;
        }
        service
            .start_from_persisted(2, 50_215, parent, 50_000, 1)
            .expect("persisted parent");
        assert_eq!(service.primary_deadline_ms(), Some(53_216));
        assert_eq!(service.context().version, 1);
    }
}

#[test]
fn primary_timer_keeps_full_delay_on_fork_gap_or_restart() {
    for (h, same_parent) in [(2, false), (6, true)] {
        let (mut cluster, parent) = committed_parent(50_095);
        let service = &mut cluster.services[2];
        let hash = if same_parent { parent } else { UInt256::zero() };
        service.start(h, 50_215, hash, 0).expect("start");
        assert_eq!(service.context().get_timeout(), 3_000);
        service.start(2, 50_250, parent, 0).expect("start");
        assert_eq!(service.context().get_timeout(), 3_000);
    }
}

#[test]
fn primary_timer_disarms_on_view_change_or_pending_finalization() {
    let (mut cluster, parent) = committed_parent(50_095);
    let service = &mut cluster.services[2];
    service.start(2, 50_215, parent, 0).expect("start");
    assert_eq!(service.primary_deadline_ms(), Some(53_001));
    service.finalization_pending = true;
    assert_eq!(service.primary_deadline_ms(), None);
    service.finalization_pending = false;
    service.context.reset_for_new_view(1, 51_000);
    assert_eq!(service.primary_deadline_ms(), None);
    service.context.reset_for_new_view(4, 54_000);
    assert_eq!(service.primary_deadline_ms(), Some(57_001));
    service.context.prepare_request_received = true;
    assert_eq!(service.primary_deadline_ms(), None);
}

#[test]
fn primary_timer_ignores_uncommitted_and_recovered_parents() {
    for recovering in [false, true] {
        let (mut cluster, parent) = committed_parent(50_095);
        let service = &mut cluster.services[2];
        if recovering {
            service.resume(50_210, UInt256::zero(), 0).expect("resume");
            assert!(service.accepted_prepare.is_none());
        } else {
            service.context.state = crate::ConsensusState::Backup;
        }
        service.start(2, 50_215, parent, 0).expect("start");
        assert_eq!(service.primary_deadline_ms(), Some(53_216));
    }
}

#[test]
fn primary_timer_ignores_inactive_and_unrepresentable_deadlines() {
    let mut cluster = PersistCompletedHarness::new(0x4E454F, 4);
    let service = &mut cluster.services[2];
    assert_eq!(service.primary_deadline_ms(), None);
    service.set_expected_block_time(3_000);
    for start in [u64::MAX, u64::MAX - 3_000] {
        service.start(2, start, UInt256::zero(), 0).expect("start");
        assert_eq!(service.primary_deadline_ms(), None);
        assert!(!service.context().is_timed_out(u64::MAX));
    }
}

#[tokio::test]
async fn persist_completed_starts_consensus_round() {
    let network = 0x4E454F;
    let mut harness = PersistCompletedHarness::new(network, 4);
    let prev_hash = UInt256::from([0x01; 32]);

    harness
        .persist_completed_all(0, prev_hash, 1_000)
        .expect("persist completed");
    harness.fire_initial_timers().expect("initial timers");
    harness.drive_until_idle(50).expect("drive");

    assert!(harness.saw_prepare_request(1));
}

#[tokio::test]
async fn persist_completed_multiple_rounds() {
    let network = 0x4E454F;
    let mut harness = PersistCompletedHarness::new(network, 4);

    for round in 0u32..3 {
        let prev_hash = UInt256::from([round as u8; 32]);
        harness
            .persist_completed_all(round, prev_hash, 1_000 + round as u64)
            .expect("persist completed");
        harness.fire_initial_timers().expect("initial timers");
        harness.drive_until_idle(50).expect("drive");

        assert!(harness.saw_prepare_request(round + 1));
        harness.take_events();
    }
}

#[tokio::test]
async fn persist_completed_round_emits_block_committed() {
    let network = 0x4E454F;
    let mut harness = PersistCompletedHarness::new(network, 4);
    let prev_hash = UInt256::from([0x02; 32]);

    harness
        .persist_completed_all(0, prev_hash, 1_000)
        .expect("persist completed");
    harness.fire_initial_timers().expect("initial timers");
    harness.drive_until_idle(200).expect("drive");

    assert!(harness.saw_block_committed(1));
    let block_data = harness
        .take_events()
        .into_iter()
        .find_map(|event| match event {
            crate::ConsensusEvent::BlockCommitted { block_data, .. } => Some(block_data),
            _ => None,
        })
        .expect("timer-driven round must emit block data");
    let permit = block_data
        .commit_persistence
        .as_ref()
        .expect("final block containing a local Commit must carry a persistence permit");
    assert!(permit.validate().is_ok());
    let signature = block_data
        .signatures
        .iter()
        .find(|(validator, _)| *validator == permit.validator_index)
        .map(|(_, signature)| signature)
        .expect("permit validator signature");
    assert!(permit.covers_commit(
        block_data.block_index,
        permit.view_number,
        permit.validator_index,
        signature,
    ));
}

#[tokio::test]
async fn persist_completed_commits_with_one_validator_offline() {
    let network = 0x4E454F;
    let mut harness = PersistCompletedHarness::new(network, 4);
    // n=4 => f=1; three online validators are still a quorum.
    harness.set_offline(3);
    let prev_hash = UInt256::from([0x03; 32]);

    harness
        .persist_completed_all(0, prev_hash, 1_000)
        .expect("persist completed");
    harness.fire_initial_timers().expect("initial timers");
    harness.drive_until_idle(200).expect("drive");

    assert!(harness.saw_block_committed(1));
}
