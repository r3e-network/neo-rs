use super::tests::send_router_request;
use super::*;
use crate::config::{NodeConfig, NodeRole};
use crate::consensus::RecoveryStatus;
use crate::ops::role::RoleMonitor;

fn sample(state: &'static str) -> RecoveryStatus {
    RecoveryStatus {
        enabled: true,
        state,
        heartbeat_age_ms: Some(1_250),
        height: Some(19_231_122),
        height_age_ms: Some(82_218_923),
        restarts: 2,
        recovery_requests: 11,
        peer_retries: 7,
        retry_in_ms: (state == "backoff").then_some(750),
        last_action: Some("private detail"),
    }
}

fn render(role: NodeRole, status: &RecoveryStatus, standby: Option<bool>) -> String {
    let mut body = Vec::new();
    write_recovery_metrics(&mut body, role, status, standby);
    String::from_utf8(body).unwrap()
}

/// Include optional listener families in the shared asset and documentation checks.
pub(in crate::ops) fn recovery_exposition() -> String {
    render(NodeRole::Candidate, &sample("backoff"), Some(false))
}

#[test]
fn recovery_exposes_only_bounded_states_actions_and_available_durations() {
    for state in [
        "starting",
        "healthy",
        "disconnected",
        "stalled",
        "unresponsive",
        "backoff",
        "exhausted",
        "stopped",
        "private future state",
    ] {
        let status = sample(state);
        let text = render(NodeRole::Consensus, &status, None);
        let active = if state.starts_with("private") {
            "unknown"
        } else {
            state
        };
        let states: Vec<_> = text
            .lines()
            .filter(|l| l.starts_with("neo_consensus_recovery_state{"))
            .collect();
        assert_eq!(states.len(), 9);
        assert_eq!(states.iter().filter(|l| l.ends_with(" 1")).count(), 1);
        let expected =
            format!(r#"neo_consensus_recovery_state{{role="consensus",state="{active}"}} 1"#);
        for line in [
            expected.as_str(),
            r#"neo_consensus_recovery_enabled{role="consensus"} 1"#,
            r#"neo_consensus_heartbeat_age_seconds{role="consensus"} 1.25"#,
            r#"neo_consensus_recovery_actions_total{role="consensus",action="restart_actor"} 2"#,
            r#"neo_consensus_recovery_actions_total{role="consensus",action="request_recovery"} 11"#,
            r#"neo_consensus_recovery_actions_total{role="consensus",action="retry_peers"} 7"#,
        ] {
            assert_eq!(text.lines().filter(|s| *s == line).count(), 1, "{line}");
        }
        assert_eq!(
            text.contains(r#"neo_consensus_recovery_retry_in_seconds{role="consensus"} 0.75"#),
            state == "backoff"
        );
        for forbidden in [
            "private",
            "19231122",
            "82218923",
            "height",
            "candidate_standby",
        ] {
            assert!(!text.contains(forbidden), "{text}");
        }
    }
    let mut starting = sample("starting");
    starting.enabled = false;
    starting.heartbeat_age_ms = None;
    let text = render(NodeRole::Consensus, &starting, None);
    assert!(text.contains(r#"neo_consensus_recovery_enabled{role="consensus"} 0"#));
    assert!(!text.contains("heartbeat_age_seconds"));
    assert!(!text.contains("retry_in_seconds"));
    assert!(render(NodeRole::Oracle, &starting, None).is_empty());
}

#[tokio::test]
async fn stopped_controller_metrics_survive_a_missing_election_without_marking_it_ready() {
    use crate::consensus::DbftConsensusController;
    use neo_consensus::{ConsensusResult, ConsensusSignContext, ConsensusSigner};
    use neo_primitives::UInt160;

    struct InactiveSigner;
    impl ConsensusSigner for InactiveSigner {
        fn can_sign(&self, _: &UInt160) -> bool {
            false
        }
        fn sign(
            &self,
            _: &[u8],
            _: &UInt160,
            _: &ConsensusSignContext,
        ) -> ConsensusResult<Vec<u8>> {
            panic!("metrics cannot sign")
        }
    }

    let system = neo_system::NeoSystem::new(
        neo_protocol::ProtocolSettings {
            network: 42,
            seed_list: Vec::new(),
            ..neo_protocol::ProtocolSettings::default_settings()
        },
        None,
        None,
    )
    .unwrap();
    let mut config = NodeConfig {
        role: Some(NodeRole::Consensus),
        ..Default::default()
    };
    let section = config.dbft.get_or_insert_default();
    section.enabled = true;
    section.auto_recover = Some(false);
    let settings = config.dbft_settings(system.settings()).unwrap().unwrap();
    let controller = Arc::new(DbftConsensusController::new_with_signer(
        system.clone(),
        settings,
        Arc::new(InactiveSigner),
    ));
    system
        .add_service::<DbftConsensusController, _>(controller.clone())
        .unwrap();
    let state = HealthState {
        role: RoleMonitor::install(&system, &config).unwrap(),
        ..Default::default()
    };
    let app = routes(Arc::new(RwLock::new(state)), DEFAULT_MAX_HEADER_LAG, false);
    let (code, _, body) = send_router_request(&app, "GET", "/metrics").await;
    assert_eq!(code, 200);
    let text = String::from_utf8(body).unwrap();
    for expected in [
        r#"neo_consensus_recovery_enabled{role="consensus"} 0"#,
        r#"neo_consensus_recovery_state{role="consensus",state="stopped"} 1"#,
        r#"neo_node_role_sample_current{role="consensus"} 0"#,
    ] {
        assert!(text.lines().any(|line| line == expected), "{expected}");
    }
    assert!(!text.contains("neo_consensus_heartbeat_age_seconds"));
    assert!(!text.contains("neo_consensus_candidate_standby"));
    for (path, status) in [("/readyz", 503), ("/live", 200)] {
        let (code, _, body) = send_router_request(&app, "GET", path).await;
        assert_eq!(code, status);
        assert!(
            !String::from_utf8(body)
                .unwrap()
                .contains("consensus_recovery")
        );
    }
    assert!(!controller.is_running());
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn standby_requires_a_current_healthy_candidate_without_changing_readiness() {
    let settings = neo_protocol::ProtocolSettings {
        network: 42,
        validators_count: 1,
        standby_committee: vec![
            neo_protocol::ProtocolSettings::mainnet().standby_validators()[0].clone(),
        ],
        seed_list: Vec::new(),
        ..neo_protocol::ProtocolSettings::default_settings()
    };
    let system = neo_system::NeoSystem::new(settings, None, None).unwrap();
    let monitor = RoleMonitor::install(
        &system,
        &NodeConfig {
            role: Some(NodeRole::Candidate),
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    monitor.update(&system, None, None);
    let state = HealthState {
        role: Some(monitor.clone()),
        height_sampled_at: Some(Instant::now()),
        ..Default::default()
    };
    // Observer-only candidates have no worker. Do not invent a healthy standby.
    assert!(monitor.recovery_status().is_none());
    let mut role = RoleObservation::capture(&state, true).unwrap();
    let app = routes(Arc::new(RwLock::new(state)), DEFAULT_MAX_HEADER_LAG, false);
    let (code, _, body) = send_router_request(&app, "GET", "/metrics").await;
    assert_eq!(code, 200);
    assert!(
        !String::from_utf8(body)
            .unwrap()
            .contains("neo_consensus_recovery_")
    );
    let (code, _, body) = send_router_request(&app, "GET", "/readyz").await;
    assert_eq!(code, 200);
    assert!(
        !String::from_utf8(body)
            .unwrap()
            .contains("consensus_recovery")
    );

    let mut recovery = sample("healthy");
    recovery.height = role.status.observed_height;
    assert_eq!(role.candidate_standby(&recovery), Some(false));
    role.status.state = "standby";
    let project = |role: &RoleObservation, recovery: &RecoveryStatus| {
        render(role.status.role, recovery, role.candidate_standby(recovery))
    };
    assert!(
        project(&role, &recovery)
            .contains(r#"neo_consensus_candidate_standby{role="candidate"} 1"#)
    );
    for state in ["disconnected", "unresponsive", "backoff", "exhausted"] {
        recovery.state = state;
        assert_eq!(role.candidate_standby(&recovery), Some(false));
    }
    recovery.state = "healthy";
    role.ready = false;
    assert_eq!(role.candidate_standby(&recovery), Some(false));
    role.ready = true;
    role.current = false;
    assert!(!project(&role, &recovery).contains("candidate_standby"));
    role.current = true;
    recovery.height = Some(1);
    let advanced = project(&role, &recovery);
    assert!(!advanced.contains("candidate_standby"));
    assert!(advanced.contains("recovery_actions_total"));
    system.shutdown().await.unwrap();
}
