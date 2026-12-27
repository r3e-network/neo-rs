//! Offline SCM fixtures only. No manager is opened and no service is registered.
use super::*;
use std::path::PathBuf;

fn plan() -> Plan {
    Plan {
        name: "east".into(),
        executable: std::env::current_exe().unwrap().canonicalize().unwrap(),
        work_dir: PathBuf::from(r"C:\Node data\节点"),
        args: vec!["run".into(), "--config".into(), "my node.toml".into()],
        system: true,
        user: None,
        notify: true,
        autoupgrade: false,
        drain_secs: 100,
        boot: false,
    }
}

fn config() -> ServiceConfig {
    let plan = plan();
    let info = registration(&plan).unwrap();
    ServiceConfig {
        service_type: info.service_type,
        start_type: info.start_type,
        error_control: info.error_control,
        executable_path: PathBuf::from(format!(
            r#""{}" {HOST} east "{}" 100 -- run --config "my node.toml""#,
            plan.executable.display(),
            plan.work_dir.display()
        )),
        load_order_group: None,
        tag_id: 0,
        dependencies: Vec::new(),
        account_name: info.account_name,
        display_name: info.display_name,
    }
}

#[test]
fn system_registration_uses_local_service_and_separate_launch_arguments() {
    let mut plan = plan();
    let info = registration(&plan).unwrap();
    assert_eq!(info.name, "neo-rs-east");
    assert_eq!(info.service_type, ServiceType::OWN_PROCESS);
    assert_eq!(info.account_name, Some(ACCOUNT.into()));
    assert!(info.account_password.is_none());
    assert_eq!(info.start_type, ServiceStartType::OnDemand);
    let expected: Vec<OsString> = [
        "__service-host",
        "east",
        r"C:\Node data\节点",
        "100",
        "--",
        "run",
        "--config",
        "my node.toml",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(info.launch_arguments, expected);
    plan.boot = true;
    assert_eq!(
        registration(&plan).unwrap().start_type,
        ServiceStartType::AutoStart
    );
    plan.user = Some("other".into());
    assert!(registration(&plan).is_err());
    plan.user = None;
    plan.system = false;
    assert!(registration(&plan).is_err());
}

#[test]
fn reject_other_programs_accounts_and_instance_names_before_control() {
    let cfg = config();
    assert_eq!(
        registered_grace(&cfg, "east").unwrap(),
        Duration::from_secs(220)
    );
    let command = cfg.executable_path.to_str().unwrap();
    for changed in [
        command.replace("__service-host", "run"),
        command.replace("east ", "east2 "),
        command.replace("100 --", "100 "),
        command.replace("100 --", "bad --"),
        command.replace(r"C:\Node data\节点", "relative"),
        format!(r#""C:\some other service.exe" {HOST} east "C:\Node data" 100 --"#),
    ] {
        let mut other = cfg.clone();
        other.executable_path = changed.into();
        assert!(registered_grace(&other, "east").is_err());
    }
    let mut other = cfg.clone();
    other.account_name = Some("LocalSystem".into());
    assert!(registered_grace(&other, "east").is_err());
    other = cfg.clone();
    other.service_type = ServiceType::SHARE_PROCESS;
    assert!(registered_grace(&other, "east").is_err());
    assert!(registered_grace(&cfg, "west").is_err());
    assert!(path_word(r"C:\Neo\neo-node.exe __service-host east").is_some());
    assert!(path_word(r#""C:\Neo data\\" 100 --"#).is_some());
    assert!(path_word(r#""C:\Neo data\" 100 --"#).is_none());
}

#[test]
fn service_stop_waits_for_stopped_and_status_has_read_only_permissions() {
    assert!(waiting_for_change(ServiceState::Running, true).unwrap());
    assert!(waiting_for_change(ServiceState::StopPending, true).unwrap());
    assert!(!waiting_for_change(ServiceState::Stopped, true).unwrap());
    assert!(waiting_for_change(ServiceState::StartPending, false).unwrap());
    assert!(!waiting_for_change(ServiceState::Running, false).unwrap());
    assert!(waiting_for_change(ServiceState::Paused, false).is_err());
    assert_eq!(
        access(Operation::Status),
        ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG
    );
    assert!(access(Operation::Restart).contains(ServiceAccess::START | ServiceAccess::STOP));
    assert!(!access(Operation::Restart).contains(ServiceAccess::DELETE));
    assert!(access(Operation::Uninstall).contains(ServiceAccess::DELETE | ServiceAccess::STOP));
    assert_eq!(grace(0), Duration::from_secs(180));
    assert!(grace(u64::MAX).as_millis() <= u128::from(u32::MAX));
    let missing = report("east", "not_installed", None, None);
    assert_eq!(missing["manager"], "windows_service");
    assert_eq!(missing["running"], false);
    assert!(missing["pid"].is_null());
}
