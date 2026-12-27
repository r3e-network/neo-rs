use super::*;
use std::net::Ipv4Addr;
use std::time::Duration;

const NOW: u64 = 1_810_000_020;
const IP: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn login(access: &Access) -> Grant {
    let login = access.login(IP, "", NOW).unwrap();
    access
        .authorize_session(
            Proof {
                cookie: login.cookie.as_str(),
                csrf: login.report["csrf"].as_str().unwrap(),
                code: "",
                source: IP,
                now: NOW,
                interactive: false,
            },
            Operation::Read,
        )
        .unwrap()
}

#[test]
fn login_rate_idle_absolute_expiration_and_ban_boundaries() {
    let access = Access::default();
    let grant = login(&access);
    let policy = policy::Policy {
        burst: 2,
        requests_per_second: 2,
        failures_before_ban: 4,
        ban_seconds: 60,
        idle_minutes: 1,
        lifetime_minutes: 2,
        ..Default::default()
    };
    access
        .change(&grant, Command::Set { policy }, "", NOW)
        .unwrap();
    let limits = access.report(&grant, false, NOW).unwrap();
    assert_eq!(limits["requests_per_second"], 2);
    assert_eq!(limits["burst"], 2);
    let at = Instant::now();
    let admit = |ms| access.admit(Some(IP), NOW + ms / 1000, at + Duration::from_millis(ms));
    admit(0).unwrap();
    admit(0).unwrap();
    // A previously admitted request can be rechecked without charging it twice.
    assert!(access.agent_allowed(Some(IP), NOW, false));
    assert_eq!(admit(499), Err(AccessError::Throttled(1)));
    admit(500).unwrap();
    let login = access.login(IP, "", NOW).unwrap();
    let refresh = |secs, interactive| {
        access.authorize_session(
            Proof {
                cookie: login.cookie.as_str(),
                csrf: "",
                code: "",
                source: IP,
                now: NOW + secs,
                interactive,
            },
            Operation::Read,
        )
    };
    assert!(refresh(59, true).is_ok());
    assert!(refresh(118, true).is_ok());
    assert!(refresh(119, false).is_ok());
    assert!(refresh(120, true).is_err());
    let idle = access.login(IP, "", NOW + 200).unwrap();
    assert_eq!(idle.report["burst"], 2);
    let ping = |secs| {
        access.authorize_session(
            Proof {
                cookie: idle.cookie.as_str(),
                csrf: "",
                code: "",
                source: IP,
                now: NOW + 200 + secs,
                interactive: false,
            },
            Operation::Read,
        )
    };
    assert!(ping(59).is_ok());
    assert!(ping(60).is_err());
    for _ in 0..3 {
        access.credential_result(Some(IP), false, NOW);
    }
    admit(1000).unwrap();
    access.credential_result(Some(IP), false, NOW + 1);
    assert!(!access.agent_allowed(Some(IP), NOW + 60, false));
    assert_eq!(admit(60_999), Err(AccessError::Throttled(1)));
    assert!(access.agent_allowed(Some(IP), NOW + 61, false));
    admit(61_000).unwrap();
}

#[test]
fn recheck_agent_after_policy_changes_without_charging_a_second_request() {
    let access = Access::default();
    access.admit(Some(IP), NOW, Instant::now()).unwrap();
    assert!(access.agent_allowed(Some(IP), NOW, false));
    let mut state = access.state.lock();
    state.saved.policy.denied_ips = vec![IP.to_string()];
    state.networks = state.saved.policy.validate().unwrap();
    drop(state);
    assert!(access.allow_token());
    assert!(!access.agent_allowed(Some(IP), NOW, false));
}

#[test]
fn agent_ceiling_survives_legacy_policy_edits_and_restarts() {
    use policy::{AgentLevel, Policy};

    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("policy.json");
    let options = AdminAccessOptions {
        policy_file: Some(file.clone()),
        ..Default::default()
    };
    let access = Access::open(options.clone()).unwrap();
    let grant = login(&access);
    let set = |level| {
        let policy = Policy {
            agent_access: level,
            ..Policy::default()
        };
        access
            .change(&grant, Command::Set { policy }, "", NOW)
            .unwrap();
    };
    let check = |expected, read, control| {
        let restored = Access::open(options.clone()).unwrap();
        for current in [&access, &restored] {
            assert_eq!(current.agent_allowed(Some(IP), NOW, false), read);
            assert_eq!(current.agent_allowed(Some(IP), NOW, true), control);
            assert!(current.allow_token(), "Web bearer is a separate credential");
        }
        let report = access.report(&grant, true, NOW).unwrap();
        assert_eq!(report["policy"]["agent_access"], expected);
        assert_eq!(report["agent_configured"], false);
        assert_eq!(report["agent_control_configured"], false);
    };
    check("configured", true, true);
    set(Some(AgentLevel::ReadOnly));
    check("read_only", true, false);
    set(None);
    check("read_only", true, false);
    set(Some(AgentLevel::Off));
    set(None);
    check("off", false, false);
    set(Some(AgentLevel::Configured));
    check("configured", true, true);
    let saved: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert!(saved["policy"].get("agent_access").is_none());
    let mut invalid = saved["policy"].clone();
    invalid["agent_access"] = json!("unknown");
    assert!(serde_json::from_value::<Policy>(invalid).is_err());
}

#[cfg(feature = "mcp")]
#[test]
fn monitoring_grant_needs_fresh_mfa_and_reverts_to_off_on_removal() {
    use policy::{AgentLevel, Policy};

    let tmp = tempfile::tempdir().unwrap();
    let options = AdminAccessOptions {
        policy_file: Some(tmp.path().join("policy.json")),
        ..Default::default()
    };
    let access = Access::open(options.clone()).unwrap();
    let grant = login(&access);
    let set = |level, code: &str, now| {
        let policy = Policy {
            agent_access: level,
            ..Policy::default()
        };
        access.change(&grant, Command::Set { policy }, code, now)
    };
    let monitor = Some(AgentLevel::MfaReadOnly);
    assert!(matches!(
        set(monitor, "", NOW),
        Err(AccessError::Invalid(_))
    ));
    set(Some(AgentLevel::ReadOnly), "", NOW).unwrap();
    let enrollment = access.change(&grant, Command::Enroll, "", NOW).unwrap();
    let totp = totp_rs::Builder::new()
        .with_secret(
            totp_rs::Secret::try_from_base32(enrollment["secret"].as_str().unwrap()).unwrap(),
        )
        .build()
        .unwrap();
    let code = |time| totp.generate(time).to_string();
    access
        .change(
            &grant,
            Command::Activate {
                code: code(NOW).into(),
            },
            "",
            NOW,
        )
        .unwrap();
    let check = |now, permitted| {
        for active in [&access, &Access::open(options.clone()).unwrap()] {
            assert!(!active.allow_token());
            assert_eq!(active.agent_allowed(Some(IP), now, false), permitted);
            assert!(!active.agent_allowed(Some(IP), now, true));
        }
    };
    check(NOW, false);
    let now = NOW + 30;
    assert!(matches!(
        set(monitor, &code(now), now),
        Err(AccessError::Invalid(_))
    ));
    access.attach_agent(true);
    assert_eq!(set(monitor, "", now), Err(AccessError::Otp));
    assert_eq!(
        set(monitor, &code(NOW), now),
        Err(AccessError::Unauthorized)
    );
    check(now, false);
    set(monitor, &code(now), now).unwrap();
    check(now, true);
    assert_eq!(set(None, &code(now), now), Err(AccessError::Unauthorized));
    let now = now + 30;
    // Legacy edits must neither widen nor silently clear the explicit grant.
    set(None, &code(now), now).unwrap();
    check(now, true);
    let now = now + 30;
    set(Some(AgentLevel::Off), &code(now), now).unwrap();
    check(now, false);
    let now = now + 30;
    set(monitor, &code(now), now).unwrap();
    check(now, true);
    let now = now + 30;
    access
        .change(&grant, Command::Disable, &code(now), now)
        .unwrap();
    check(now, false);
    assert_eq!(
        access.report(&grant, true, now).unwrap()["policy"]["agent_access"],
        "off"
    );
    set(None, "", now).unwrap();
    assert!(access.allow_token());
    assert!(!access.agent_allowed(Some(IP), now, false));
}

#[test]
fn saved_monitoring_without_a_factor_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let options = AdminAccessOptions {
        policy_file: Some(tmp.path().join("policy.json")),
        ..Default::default()
    };
    let mut saved = SavedAccess::default();
    saved.policy.agent_access = Some(policy::AgentLevel::MfaReadOnly);
    saved.policy.allow_bearer = false;
    saved.persist(options.policy_file.as_deref()).unwrap();
    assert!(matches!(
        Access::open(options),
        Err(AccessError::Invalid(_))
    ));
}

#[test]
fn durable_second_factor_blocks_bearer_reuse_across_restarts_and_binds_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("access.json");
    let options = AdminAccessOptions {
        policy_file: Some(path.clone()),
        manual_signing: true,
        public_origin: None,
    };
    let access = Access::open(options.clone()).unwrap();
    let grant = login(&access);
    let other = login(&access);
    let enrollment = access.change(&grant, Command::Enroll, "", NOW).unwrap();
    let secret = enrollment["secret"].as_str().unwrap();
    let code = |time| {
        totp_rs::Builder::new()
            .with_secret(totp_rs::Secret::try_from_base32(secret).unwrap())
            .build()
            .unwrap()
            .generate(time)
            .to_string()
    };
    assert!(
        access
            .change(
                &other,
                Command::Activate {
                    code: code(NOW).into()
                },
                "",
                NOW
            )
            .is_err()
    );
    access
        .change(
            &grant,
            Command::Activate {
                code: code(NOW).into(),
            },
            "",
            NOW,
        )
        .unwrap();
    assert!(!access.allow_token());
    assert!(!access.agent_allowed(Some(IP), NOW, false));
    assert!(access.report(&other, true, NOW).is_err());
    assert!(
        !access
            .report(&grant, true, NOW)
            .unwrap()
            .to_string()
            .contains(secret)
    );
    assert!(access.login(IP, &code(NOW), NOW).is_err());
    drop(access);
    let access = Access::open(options).unwrap();
    assert!(!access.allow_token());
    assert!(!access.agent_allowed(Some(IP), NOW, false));
    assert!(access.login(IP, &code(NOW), NOW + 1).is_err());
    let session = access.login(IP, &code(NOW + 30), NOW + 30).unwrap();
    let proof = |now| Proof {
        cookie: session.cookie.as_str(),
        csrf: session.report["csrf"].as_str().unwrap(),
        code: "",
        source: IP,
        now,
        interactive: true,
    };
    let grant = access
        .authorize_session(proof(NOW + 30), Operation::Read)
        .unwrap();
    assert!(
        access
            .authorize_session(proof(NOW + 30), Operation::Sensitive)
            .is_err()
    );
    assert!(
        access
            .prepare_signature(&grant, json!({}), &json!({}), NOW + 30)
            .is_err()
    );
    let policy = policy::Policy {
        allow_signing: true,
        ..Default::default()
    };
    access
        .change(&grant, Command::Set { policy }, &code(NOW + 60), NOW + 60)
        .unwrap();
    assert_eq!(
        access.report(&grant, true, NOW + 60).unwrap()["policy"]["allow_bearer"],
        false
    );
    let preview = access
        .prepare_signature(&grant, json!({"tx":17}), &json!({"tx":17}), NOW + 60)
        .unwrap();
    let nonce = preview["challenge"].as_str().unwrap();
    assert!(
        access
            .take_signature(&grant, nonce, &code(NOW + 60), NOW + 60)
            .is_err()
    );
    assert!(
        access
            .take_signature(&grant, "wrong", &code(NOW + 90), NOW + 90)
            .is_err()
    );
    assert_eq!(
        access
            .take_signature(&grant, nonce, &code(NOW + 90), NOW + 90)
            .unwrap(),
        (
            crate::admin::SigningStage::approved(&json!({"tx":17})),
            json!({"tx":17})
        )
    );
    assert!(
        access
            .take_signature(&grant, nonce, &code(NOW + 120), NOW + 120)
            .is_err()
    );
    let next = access
        .prepare_signature(&grant, json!({"tx":18}), &json!({"tx":18}), NOW + 120)
        .unwrap();
    assert!(
        access
            .take_signature(
                &grant,
                next["challenge"].as_str().unwrap(),
                &code(NOW + 240),
                NOW + 240
            )
            .is_err()
    );
    access
        .change(&grant, Command::Disable, &code(NOW + 270), NOW + 270)
        .unwrap();
    assert!(!access.allow_token());
    assert!(!access.agent_allowed(Some(IP), NOW + 270, true));
}

#[test]
fn council_inspection_is_browser_bound_expires_and_never_authorizes_signing() {
    use crate::admin::council_analysis::CouncilSample;
    let mut access = Access::default();
    let grant = login(&access);
    let other = login(&access);
    let tx = json!({
        "kind":"council", "hash":"hash", "block_hash":"block", "block_height":33,
        "network_magic":42, "valid_until_block":150,
        "signature_count":0,"threshold":1,"members":["member"],
        "simulation":{"vmstate":"HALT","gasconsumed":"1"},
        "calls":[{"method":"setPrice","arguments":["11"],"current":"10"}],
        "total_fees":"4","min_network_fee":"1","network_fee":"2","system_fee":"2"
    });
    let sample = || CouncilSample::from_preview(&tx).unwrap();
    let inspect = |access: &Access, now| {
        let result = access.prepare_inspection(&grant, sample(), now).unwrap();
        assert_eq!(result["read_only"], true);
        assert!(result.get("challenge").is_none());
        result["review_id"].as_str().unwrap().to_owned()
    };
    let initial = inspect(&access, NOW);
    assert!(access.council_sample(&grant, &initial, NOW).is_err());
    assert!(access.take_signature(&grant, &initial, "", NOW).is_err());
    {
        access.state.lock().saved.policy.allow_model_analysis = true;
    }
    let current = inspect(&access, NOW);
    assert!(access.council_sample(&other, &current, NOW).is_err());
    assert!(access.council_sample(&grant, &initial, NOW).is_err());
    assert_eq!(
        access
            .council_sample(&grant, &current, NOW + 119)
            .unwrap()
            .hash,
        "hash"
    );
    assert!(access.council_sample(&grant, &current, NOW + 120).is_err());
    access.options.manual_signing = true;
    let factor = policy::Factor {
        secret: zeroize::Zeroizing::new(totp_rs::Secret::from([7u8; 20].as_slice()).to_base32()),
        last_step: 0,
    };
    let code = factor.totp().unwrap().generate(NOW + 120).to_string();
    {
        let mut state = access.state.lock();
        state.saved.factor = Some(factor);
        state.saved.policy.allow_signing = true;
    }
    let sign = access
        .prepare_signature(&grant, json!({"tx":1}), &tx, NOW + 120)
        .unwrap();
    let challenge = sign["challenge"].as_str().unwrap();
    let signing_review = sign["review_id"].as_str().unwrap();
    assert_ne!(challenge, signing_review);
    assert!(access.council_sample(&grant, challenge, NOW + 120).is_err());
    let fresh = inspect(&access, NOW + 120);
    assert!(
        access
            .council_sample(&grant, signing_review, NOW + 120)
            .is_err()
    );
    for other_id in [&fresh, challenge, signing_review] {
        assert!(
            access
                .take_signature(&grant, other_id, &code, NOW + 120)
                .is_err()
        );
    }
    // A successful policy update revokes the review. The failed approvals
    // above did not consume the single-use authenticator code.
    let policy = policy::Policy {
        allow_model_analysis: true,
        allow_signing: true,
        ..Default::default()
    };
    access
        .change(&grant, Command::Set { policy }, &code, NOW + 120)
        .unwrap();
    assert!(access.council_sample(&grant, &fresh, NOW + 120).is_err());
}

#[test]
fn council_delivery_is_bound_to_one_session_policy_and_time_window() {
    let mut access = Access::default();
    access.options.manual_signing = true;
    let grant = login(&access);
    let other = login(&access);
    let factor = policy::Factor {
        secret: zeroize::Zeroizing::new(totp_rs::Secret::from([7u8; 20].as_slice()).to_base32()),
        last_step: 0,
    };
    let totp = factor.totp().unwrap();
    {
        let mut state = access.state.lock();
        state.saved.factor = Some(factor);
        state.saved.policy.allow_signing = true;
        state.saved.policy.otp_for_all_changes = true;
    }
    let issue = |ticket, now| access.bind_council_ticket(&grant, ticket, now).unwrap();
    let submit = |actor: &Grant, ticket: &str, now| {
        access.authorize_council_submission(actor, ticket, &totp.generate(now).to_string(), now)
    };
    issue("old", NOW);
    issue("current", NOW);
    assert!(submit(&other, "current", NOW).is_err());
    assert!(submit(&grant, "old", NOW).is_err());
    assert_eq!(
        access.authorize_council_submission(&grant, "current", "", NOW),
        Err(AccessError::Otp)
    );
    submit(&grant, "current", NOW + 299).unwrap();
    assert!(submit(&grant, "current", NOW + 330).is_err());
    issue("expired", NOW + 330);
    assert!(submit(&grant, "expired", NOW + 630).is_err());
    issue("prior-policy", NOW + 630);
    let policy = policy::Policy {
        allow_signing: true,
        ..Default::default()
    };
    access
        .change(
            &grant,
            Command::Set { policy },
            &totp.generate(NOW + 660).to_string(),
            NOW + 660,
        )
        .unwrap();
    assert!(submit(&grant, "prior-policy", NOW + 690).is_err());
    issue("new-policy", NOW + 690);
    submit(&grant, "new-policy", NOW + 690).unwrap();
}

#[test]
fn persistence_failure_keeps_the_previous_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("policy");
    let options = AdminAccessOptions {
        policy_file: Some(file.clone()),
        ..Default::default()
    };
    let access = Access::open(options.clone()).unwrap();
    let grant = login(&access);
    std::fs::create_dir(&file).unwrap();
    let policy = policy::Policy {
        allow_bearer: false,
        ..Default::default()
    };
    assert_eq!(
        access.change(&grant, Command::Set { policy }, "", NOW),
        Err(AccessError::Storage)
    );
    assert!(access.allow_token());
    assert!(Access::open(options).is_err());
}

#[test]
fn clock_correction_does_not_evict_other_sessions() {
    let access = Access::default();
    let grant = login(&access);
    assert!(access.report(&grant, false, NOW - 3).is_ok());
    let earlier = access.login(IP, "", NOW - 4).unwrap();
    assert!(access.report(&grant, true, NOW + 1).is_ok());
    assert!(
        access
            .authorize_session(
                Proof {
                    cookie: earlier.cookie.as_str(),
                    csrf: "",
                    code: "",
                    source: IP,
                    now: NOW + 1,
                    interactive: false,
                },
                Operation::Read
            )
            .is_ok()
    );
}
