//! Temporary files and command construction only. No manager is invoked.
use super::*;

#[test]
fn native_roots_follow_the_requested_scope() {
    let home = || Some(PathBuf::from("/home/alice"));
    let xdg = || Some(PathBuf::from("/home/alice/Settings"));
    for (manager, system, base, expected) in [
        (Manager::Systemd, true, xdg(), "/etc/systemd/system"),
        (
            Manager::Systemd,
            false,
            None,
            "/home/alice/.config/systemd/user",
        ),
        (
            Manager::Systemd,
            false,
            xdg(),
            "/home/alice/Settings/systemd/user",
        ),
        (Manager::Launchd, true, xdg(), "/Library/LaunchDaemons"),
        (
            Manager::Launchd,
            false,
            xdg(),
            "/home/alice/Library/LaunchAgents",
        ),
    ] {
        assert_eq!(
            directory(manager, system, home(), base).unwrap(),
            Path::new(expected)
        );
    }
    assert!(directory(Manager::Systemd, false, None, None).is_err());
    assert!(directory(Manager::Systemd, false, home(), Some("relative".into())).is_err());
}

#[test]
fn definitions_are_exclusive_and_uninstall_only_removes_our_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    fs::create_dir(&data).unwrap();
    let plan = Plan {
        name: "alpha".into(),
        executable: "/opt/neo node/neo-node".into(),
        work_dir: data.clone(),
        args: vec!["run".into()],
        system: false,
        user: None,
        notify: true,
        autoupgrade: false,
        drain_secs: 0,
        boot: false,
    };
    for (manager, definition) in [
        (Manager::Systemd, unit::systemd(&plan).unwrap()),
        (Manager::Launchd, unit::launchd(&plan).unwrap()),
    ] {
        let root = tmp.path().join("service definitions");
        let instance = Instance::at(&plan.name, false, manager, root.clone()).unwrap();
        assert!(Instance::at("../alpha", false, manager, root.clone()).is_err());
        assert!(instance.read().unwrap().is_none());
        instance.write(&definition).unwrap();
        assert!(instance.write(&definition).is_err());
        let installed = instance.read().unwrap().unwrap();
        assert_eq!(definition, installed);
        assert_eq!(fs::metadata(&instance.file).unwrap().mode() & 0o777, 0o600);
        let other = Instance::at("beta", false, manager, root.clone()).unwrap();
        assert!(other.check_definition(&definition).is_err());
        assert!(
            instance
                .check_definition(&definition.replace("Managed by neo-node service", "unmanaged"))
                .is_err()
        );
        let system = Instance::at(&plan.name, true, manager, root).unwrap();
        assert!(system.check_definition(&definition).is_err());
        std::os::unix::fs::symlink(&instance.file, &other.file).unwrap();
        assert!(other.read().is_err());
        fs::remove_file(other.file).unwrap();
        fs::write(&instance.file, format!("{definition}\n")).unwrap();
        assert!(instance.remove(&installed).is_err());
        instance.remove(&instance.read().unwrap().unwrap()).unwrap();
        assert!(!instance.file.exists());
        assert!(data.is_dir());
    }
}
