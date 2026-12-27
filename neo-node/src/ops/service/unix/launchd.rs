use super::*;

struct Domain {
    name: String,
    target: String,
}

impl Domain {
    fn current(instance: &Instance<'_>) -> Result<Self> {
        let name = if instance.system {
            "system".to_owned()
        } else {
            let uid = checked(Command::new("/usr/bin/id").arg("-u"), "id -u")?;
            format!(
                "gui/{}",
                uid.trim().parse::<u32>().context("invalid macOS user id")?
            )
        };
        Ok(Self {
            target: format!("{name}/{}", instance.service_name),
            name,
        })
    }

    fn control(&self, action: &str) -> Command {
        let mut cmd = Command::new("/bin/launchctl");
        cmd.args([action, &self.target]);
        cmd
    }

    fn bootstrap(&self, plist: &Path) -> Command {
        let mut cmd = Command::new("/bin/launchctl");
        cmd.args(["bootstrap", &self.name]).arg(plist);
        cmd
    }
}

fn parse(instance: &Instance<'_>, raw: &str, boot: Option<bool>) -> Result<Value> {
    // Only the outermost dictionary describes the job. Nested dictionaries
    // can carry unrelated environment keys or resource states.
    let field = |key: &str| {
        raw.lines().find_map(|line| {
            let outer = line
                .strip_prefix('\t')
                .or_else(|| line.strip_prefix("    "))?;
            let (k, v) = outer.split_once(" = ")?;
            (k == key).then_some(v.trim())
        })
    };
    instance
        .check_loaded_path(field("path").context("launchctl did not identify the service file")?)?;
    let state = field("state").context("launchctl did not report service state")?;
    let pid = field("pid")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|p| *p != 0);
    let exit = field("last exit code").and_then(|s| s.parse().ok());
    Ok(instance.report(state, state == "running", pid, boot, exit))
}

fn status(instance: &Instance<'_>, domain: &Domain, on_load: bool) -> Result<Value> {
    let boot = if on_load {
        checked(
            Command::new("/bin/launchctl").args(["print-disabled", &domain.name]),
            "launchctl print-disabled",
        )
        .ok()
        .map(|text| !disabled(&text, &instance.service_name))
    } else {
        Some(false)
    };
    let out = output(&mut domain.control("print"))?;
    if !out.status.success() {
        let missing = String::from_utf8_lossy(&out.stderr).contains("Could not find service");
        ensure!(
            missing,
            "launchctl print failed ({}). Check the selected login domain",
            out.status
        );
        return Ok(instance.report("not_loaded", false, None, boot, None));
    }
    parse(instance, &String::from_utf8_lossy(&out.stdout), boot)
}

fn disabled(text: &str, label: &str) -> bool {
    text.lines()
        .filter_map(|line| line.split_once("=>"))
        .any(|(name, value)| {
            name.trim().trim_matches('"') == label && matches!(value.trim(), "disabled" | "true")
        })
}

fn start(instance: &Instance<'_>, domain: &Domain, loaded: bool, on_load: bool) -> Result<()> {
    if !loaded {
        checked(&mut domain.bootstrap(&instance.file), "launchctl bootstrap")?;
    }
    // A newly bootstrapped RunAtLoad job is already launched. Never use
    // kickstart -k, which would forcibly kill an instance during a drain.
    if loaded || !on_load {
        checked(&mut domain.control("kickstart"), "launchctl kickstart")?;
    }
    Ok(())
}

pub(super) fn install(instance: &Instance<'_>, boot: bool, run: bool) -> Result<Value> {
    let domain = Domain::current(instance)?;
    let current = status(instance, &domain, boot)?;
    if boot || run {
        checked(&mut domain.control("enable"), "launchctl enable")?;
    }
    if run && current["running"] != true {
        start(instance, &domain, current["state"] != "not_loaded", boot)?;
    }
    status(instance, &domain, boot)
}

pub(super) fn manage(instance: &Instance<'_>, text: &str, op: Operation) -> Result<Value> {
    let domain = Domain::current(instance)?;
    let on_load = text
        .lines()
        .any(|l| l.trim() == "<key>RunAtLoad</key><true/>");
    let current = status(instance, &domain, on_load)?;
    let loaded = current["state"] != "not_loaded";
    match op {
        Operation::Status => return Ok(current),
        Operation::Start => {
            if current["running"] != true {
                start(instance, &domain, loaded, on_load)?;
            }
        }
        Operation::Stop | Operation::Restart | Operation::Uninstall => {
            if loaded {
                checked(&mut domain.control("bootout"), "launchctl bootout")?;
            }
            if op == Operation::Uninstall {
                instance.remove(text)?;
                return Ok(instance.report("not_installed", false, None, None, None));
            }
            if op == Operation::Restart {
                start(instance, &domain, false, on_load)?;
            }
        }
    }
    status(instance, &domain, on_load)
}

#[cfg(test)]
#[test]
fn launchd_targets_one_label_and_ignores_nested_state() {
    let tmp = tempfile::tempdir().unwrap();
    let instance = Instance::at("alpha", false, Manager::Launchd, tmp.path().into()).unwrap();
    fs::write(&instance.file, "").unwrap();
    let domain = Domain {
        name: "gui/501".into(),
        target: "gui/501/org.neo-rs.alpha".into(),
    };
    let boot = domain.bootstrap(&instance.file);
    assert_eq!(
        boot.get_args().collect::<Vec<_>>(),
        ["bootstrap", "gui/501", instance.file.to_str().unwrap()]
    );
    assert_eq!(
        domain.control("bootout").get_args().collect::<Vec<_>>(),
        ["bootout", "gui/501/org.neo-rs.alpha"]
    );
    assert_eq!(
        domain.control("kickstart").get_args().collect::<Vec<_>>(),
        ["kickstart", "gui/501/org.neo-rs.alpha"]
    );
    assert!(disabled(
        "\t\"org.neo-rs.alpha\" => disabled",
        &instance.service_name
    ));
    assert!(!disabled(
        "\t\"org.neo-rs.alphabet\" => disabled",
        &instance.service_name
    ));
    let raw = format!(
        "{} = {{\n\tpath = {}\n\tstate = running\n\tenvironment = {{\n\t\tpid = 999\n\t}}\n\tpid = 617\n\tlast exit code = (never exited)\n}}",
        domain.target,
        instance.file.display()
    );
    let status = parse(&instance, &raw, Some(true)).unwrap();
    assert_eq!(status["service_name"], instance.service_name);
    assert_eq!(status["pid"], 617);
    assert_eq!(status["running"], true);
    assert!(status["exit_code"].is_null());
    let stopped = raw
        .replace(" = running", " = not running")
        .replace("(never exited)", "4");
    let status = parse(&instance, &stopped, Some(false)).unwrap();
    assert_eq!(status["running"], false);
    assert_eq!(status["exit_code"], 4);
    assert_eq!(status["boot"], false);
    assert!(parse(&instance, &raw.replace("alpha.plist", "beta.plist"), None).is_err());
}
