use super::*;

fn command(system: bool) -> Command {
    let mut cmd = Command::new("/usr/bin/systemctl");
    if !system {
        cmd.arg("--user");
    }
    cmd.args(["--no-pager", "--no-ask-password"]);
    cmd
}

fn control(instance: &Instance<'_>, action: &str, asynchronous: bool) -> Command {
    let mut cmd = command(instance.system);
    if asynchronous {
        cmd.arg("--no-block");
    }
    cmd.args([action, &instance.service_name]);
    cmd
}

fn status(instance: &Instance<'_>) -> Result<Value> {
    let raw = checked(command(instance.system)
        .args(["show", "--property=Id,FragmentPath,LoadState,ActiveState,SubState,MainPID,UnitFileState,ExecMainCode,ExecMainStatus"])
        .arg(&instance.service_name), "systemctl show")?;
    parse(instance, &raw)
}

fn parse(instance: &Instance<'_>, raw: &str) -> Result<Value> {
    let field = |key: &str| {
        raw.lines().find_map(|line| {
            line.split_once('=')
                .filter(|(k, _)| *k == key)
                .map(|(_, v)| v)
        })
    };
    ensure!(
        field("Id") == Some(instance.service_name.as_str()),
        "systemctl returned a different unit"
    );
    instance.check_loaded_path(
        field("FragmentPath").context("systemctl did not identify the unit file")?,
    )?;
    let active = field("ActiveState").context("systemctl did not report the service state")?;
    let sub = field("SubState").unwrap_or(active);
    let running = active == "active" && sub == "running";
    let state = if field("LoadState") != Some("loaded") {
        "load_error"
    } else if active == "active" {
        sub
    } else {
        active
    };
    let pid = field("MainPID")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|p| *p != 0);
    let boot = match field("UnitFileState") {
        Some("enabled") => Some(true),
        Some("disabled" | "enabled-runtime" | "masked" | "static") => Some(false),
        _ => None,
    };
    // systemd overloads ExecMainStatus with signal numbers. CLD_EXITED
    // is the only case in which the number is an exit code.
    let exit = if field("ExecMainCode") == Some("1") {
        field("ExecMainStatus").and_then(|s| s.parse().ok())
    } else {
        None
    };
    Ok(instance.report(state, running, pid, boot, exit))
}

fn reload(system: bool) -> Result<()> {
    checked(
        command(system).arg("daemon-reload"),
        "systemctl daemon-reload",
    )?;
    Ok(())
}

pub(super) fn install(instance: &Instance<'_>, boot: bool, start: bool) -> Result<Value> {
    reload(instance.system)?;
    let initial = status(instance)?;
    if boot || initial["boot"] == true {
        let action = if boot { "enable" } else { "disable" };
        checked(&mut control(instance, action, false), action)?;
    }
    if start {
        checked(&mut control(instance, "start", true), "systemctl start")?;
    }
    status(instance)
}

pub(super) fn manage(instance: &Instance<'_>, text: &str, op: Operation) -> Result<Value> {
    let current = status(instance)?;
    let action = match op {
        Operation::Status => return Ok(current),
        Operation::Start => "start",
        Operation::Stop => "stop",
        Operation::Restart => "restart",
        Operation::Uninstall => {
            // Wait for the drain before removing the definition. A failed
            // stop or disable must leave the unit in place for recovery.
            checked(&mut control(instance, "stop", false), "systemctl stop")?;
            checked(
                &mut control(instance, "disable", false),
                "systemctl disable",
            )?;
            instance.remove(text)?;
            reload(instance.system)
                .context("definition removed, run systemctl daemon-reload for this scope")?;
            return Ok(instance.report("not_installed", false, None, None, None));
        }
    };
    checked(&mut control(instance, action, true), action)?;
    // This is an observation, not a claim that a queued transition finished.
    status(instance)
}

#[cfg(test)]
#[test]
fn systemd_actions_are_scoped_and_status_uses_the_loaded_file() {
    let tmp = tempfile::tempdir().unwrap();
    let instance = Instance::at("alpha", false, Manager::Systemd, tmp.path().into()).unwrap();
    fs::write(&instance.file, "").unwrap();
    let command = control(&instance, "start", true);
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        [
            "--user",
            "--no-pager",
            "--no-ask-password",
            "--no-block",
            "start",
            "neo-rs-alpha.service"
        ]
    );
    let raw = format!(
        "Id=neo-rs-alpha.service\nFragmentPath={}\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=234\nUnitFileState=enabled\nExecMainCode=0\nExecMainStatus=0\n",
        instance.file.display()
    );
    let status = parse(&instance, &raw).unwrap();
    assert_eq!(status["manager"], "systemd");
    assert_eq!(status["state"], "running");
    assert_eq!(status["running"], true);
    assert_eq!(status["boot"], true);
    assert_eq!(status["pid"], 234);
    assert!(status["exit_code"].is_null());
    let inactive = raw
        .replace("=active", "=failed")
        .replace("MainPID=234", "MainPID=0")
        .replace("Code=0", "Code=1")
        .replace("Status=0", "Status=78");
    let status = parse(&instance, &inactive).unwrap();
    assert_eq!(status["running"], false);
    assert!(status["pid"].is_null());
    assert_eq!(status["exit_code"], 78);
    assert!(parse(&instance, &raw.replace("alpha", "beta")).is_err());
    let system = Instance::at("alpha", true, Manager::Systemd, tmp.path().into()).unwrap();
    assert!(
        !control(&system, "stop", false)
            .get_args()
            .any(|a| a == "--user" || a == "--no-block")
    );
}
