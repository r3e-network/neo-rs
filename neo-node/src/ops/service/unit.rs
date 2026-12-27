//! Render native service definitions without invoking a shell or changing the host.

use super::Plan;
use anyhow::{Context, Result, ensure};
use std::fmt::Write;

fn paths(plan: &Plan) -> Result<(&str, &str)> {
    let executable = plan
        .executable
        .to_str()
        .context("service executable path must be UTF-8")?;
    let work = plan
        .work_dir
        .to_str()
        .context("service working directory must be UTF-8")?;
    ensure!(
        executable.starts_with('/') && work.starts_with('/'),
        "Unix service paths must be absolute"
    );
    ensure!(
        plan.system == plan.user.is_some() && plan.user.as_deref() != Some(""),
        "system services require a service user and user services must omit it"
    );
    for value in [executable, work, &plan.name]
        .into_iter()
        .chain(plan.user.as_deref())
        .chain(plan.args.iter().map(String::as_str))
    {
        ensure!(
            !value
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}')),
            "service fields cannot contain control or invalid XML characters"
        );
    }
    Ok((executable, work))
}

fn scope(plan: &Plan) -> &'static str {
    if plan.system { "system" } else { "user" }
}

fn supervised(plan: &Plan) -> bool {
    plan.autoupgrade || plan.args.iter().any(|arg| arg == "--supervise")
}

// Allow the supervisor's drain + 90s flush window and time to reap children.
// Bound the native timeout even when a CLI duration would overflow.
fn stop_secs(plan: &Plan) -> u64 {
    plan.drain_secs
        .saturating_add(120)
        .clamp(180, 365 * 24 * 3600)
}

fn systemd_arg(value: &str) -> String {
    if value == ";" {
        return r"\;".into();
    }
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

pub(super) fn systemd(plan: &Plan) -> Result<String> {
    let (executable, work) = paths(plan)?;
    // systemd disallows quotes and backslashes in the executable after parsing.
    ensure!(
        !executable.contains(['\'', '"', '\\']),
        "systemd executable path cannot contain quotes or backslashes"
    );
    // WorkingDirectory is a scalar path, not an ExecStart argument. Quoting it
    // would change the path. A trailing backslash would continue the unit line.
    ensure!(
        !work.ends_with([' ', '\\']),
        "systemd working directory cannot end with a space or backslash"
    );

    let mut unit = format!(
        "# Managed by neo-node service\n[Unit]\nDescription=Neo node {}\n",
        plan.name
    );
    if plan.system {
        unit.push_str(
            "Wants=network-online.target\nAfter=network-online.target time-sync.target\n",
        );
    }
    unit.push_str("\n[Service]\n");
    if plan.notify {
        // Initial bootstrap precedes READY and may include a full snapshot import.
        unit.push_str("Type=notify\nNotifyAccess=main\nTimeoutStartSec=infinity\n");
        // The supervisor relays child heartbeats. A planned drain and cold
        // startup leave a gap that a fixed watchdog would mistake for a hang.
        if !supervised(plan) {
            unit.push_str("WatchdogSec=60s\n");
        }
    } else {
        unit.push_str("Type=simple\n");
    }
    if let Some(user) = &plan.user {
        writeln!(unit, "User={user}")?;
    }
    writeln!(unit, "WorkingDirectory={}", work.replace('%', "%%"))?;
    writeln!(unit, "Environment=NEO_RS_SERVICE_NAME={}", plan.name)?;
    unit.push_str("Environment=NEO_RS_SERVICE_MANAGER=systemd\n");
    writeln!(unit, "Environment=NEO_RS_SERVICE_SCOPE={}", scope(plan))?;

    // The ':' command prefix disables environment substitution for the entire
    // argv. Each argument remains a single word, including empty strings.
    write!(unit, "ExecStart=\":{}\"", executable.replace('%', "%%"))?;
    for arg in &plan.args {
        write!(unit, " {}", systemd_arg(arg))?;
    }
    unit.push_str("\nUMask=0077\nNoNewPrivileges=true\nLimitCORE=0\n");
    // Signal only the supervisor first so it can drain its own children.
    unit.push_str("KillMode=mixed\nKillSignal=SIGTERM\n");
    writeln!(unit, "TimeoutStopSec={}s", stop_secs(plan))?;
    unit.push_str("Restart=on-failure\nRestartSec=10s\n");
    writeln!(
        unit,
        "RestartPreventExitStatus={}",
        crate::ops::supervisor::EXIT_CODE_NO_RETRY
    )?;
    let target = if plan.system { "multi-user" } else { "default" };
    writeln!(unit, "\n[Install]\nWantedBy={target}.target")?;
    Ok(unit)
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(super) fn launchd(plan: &Plan) -> Result<String> {
    let (executable, work) = paths(plan)?;
    let mut plist = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Managed by neo-node service -->
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
"#,
    );
    writeln!(
        plist,
        "  <key>Label</key><string>org.neo-rs.{}</string>",
        xml(&plan.name)
    )?;
    if let Some(user) = &plan.user {
        writeln!(plist, "  <key>UserName</key><string>{}</string>", xml(user))?;
    }
    plist.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for arg in std::iter::once(executable).chain(plan.args.iter().map(String::as_str)) {
        writeln!(plist, "    <string>{}</string>", xml(arg))?;
    }
    plist.push_str("  </array>\n  <key>EnvironmentVariables</key>\n  <dict>\n");
    writeln!(
        plist,
        "    <key>NEO_RS_SERVICE_NAME</key><string>{}</string>",
        xml(&plan.name)
    )?;
    plist.push_str("    <key>NEO_RS_SERVICE_MANAGER</key><string>launchd</string>\n");
    writeln!(
        plist,
        "    <key>NEO_RS_SERVICE_SCOPE</key><string>{}</string>",
        scope(plan)
    )?;
    plist.push_str("  </dict>\n");
    let work = xml(work);
    writeln!(
        plist,
        "  <key>WorkingDirectory</key><string>{work}</string>"
    )?;
    let log = format!("{}/neo-node-service.log", work.trim_end_matches('/'));
    writeln!(plist, "  <key>StandardOutPath</key><string>{log}</string>")?;
    writeln!(
        plist,
        "  <key>StandardErrorPath</key><string>{log}</string>"
    )?;
    // Plist integers are decimal. 63 represents octal 0077.
    plist.push_str("  <key>Umask</key><integer>63</integer>\n");
    writeln!(
        plist,
        "  <key>ExitTimeOut</key><integer>{}</integer>",
        stop_secs(plan)
    )?;
    if plan.boot {
        plist.push_str("  <key>RunAtLoad</key><true/>\n");
        if supervised(plan) {
            // The supervisor owns retries. Relaunching it after a deliberate
            // exit (including 78) would reset its consensus restart budget.
            plist.push_str("  <key>KeepAlive</key><dict><key>Crashed</key><true/></dict>\n");
        } else {
            plist
                .push_str("  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n");
        }
        plist.push_str("  <key>ThrottleInterval</key><integer>10</integer>\n");
    } else {
        // SuccessfulExit itself implies RunAtLoad. Omit it for manual jobs.
        plist.push_str("  <key>RunAtLoad</key><false/>\n");
    }
    plist.push_str("</dict>\n</plist>\n");
    Ok(plist)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        Plan {
            name: "neo-test".into(),
            executable: "/opt/Neo Node/neo-node".into(),
            work_dir: "/srv/neo data".into(),
            args: vec!["run".into(), "--config".into(), "node one.toml".into()],
            system: false,
            user: None,
            notify: true,
            autoupgrade: false,
            drain_secs: 30,
            boot: false,
        }
    }

    #[test]
    fn systemd_preserves_literal_argv_and_working_directory() {
        let mut plan = plan();
        plan.work_dir = "/srv/my data/%i/$HOME".into();
        plan.executable = "/opt/100% Neo/neo-node".into();
        plan.args
            .extend([r#"$HOME/%n/\"file""#.into(), ";".into(), String::new()]);
        let unit = systemd(&plan).unwrap();
        assert!(unit.starts_with("# Managed by neo-node service\n[Unit]\n"));
        assert!(unit.contains("WorkingDirectory=/srv/my data/%%i/$HOME\n"));
        let command = concat!(
            r#"ExecStart=":/opt/100%% Neo/neo-node" "run" "--config" "node one.toml" "#,
            r#""$HOME/%%n/\\\"file\"" \; """#
        );
        assert!(unit.lines().any(|line| line == command));
        assert!(!unit.contains("User="));
        assert!(unit.contains("Type=notify\nNotifyAccess=main\n"));
        assert!(unit.contains("WatchdogSec=60s\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert!(unit.contains("Environment=NEO_RS_SERVICE_MANAGER=systemd\n"));
        assert!(unit.contains("Environment=NEO_RS_SERVICE_SCOPE=user\n"));
    }

    #[test]
    fn systemd_avoids_watchdog_during_swaps_and_notify_for_other_roles() {
        let mut plan = plan();
        plan.system = true;
        plan.user = Some("neo".into());
        plan.autoupgrade = true;
        plan.args.extend(
            ["--autoupgrade", "--upgrade-dir", "/srv/neo data/upgrades"].map(str::to_owned),
        );
        let unit = systemd(&plan).unwrap();
        assert!(unit.contains("User=neo\n"));
        assert!(unit.contains("Type=notify\n"));
        assert!(!unit.contains("WatchdogSec="));
        assert!(unit.contains("KillMode=mixed\n"));
        assert!(unit.contains("UMask=0077\n"));
        assert!(unit.contains("Environment=NEO_RS_SERVICE_SCOPE=system\n"));
        assert!(unit.contains("WantedBy=multi-user.target\n"));
        assert_eq!(unit.matches("--upgrade-dir").count(), 1);
        assert!(unit.contains(r#""--upgrade-dir" "/srv/neo data/upgrades""#));
        plan.args = vec!["--supervise".into()];
        plan.autoupgrade = false;
        assert!(!systemd(&plan).unwrap().contains("WatchdogSec="));
        plan.notify = false;
        plan.args = vec!["devnet".into(), "--nodes".into(), "4".into()];
        let unit = systemd(&plan).unwrap();
        assert!(unit.contains("Type=simple\n"));
        assert!(!unit.contains("WatchdogSec=") && !unit.contains("NotifyAccess="));
    }

    #[test]
    fn both_managers_allow_the_full_drain_and_bound_the_native_timeout() {
        let mut plan = plan();
        plan.drain_secs = 300;
        assert!(systemd(&plan).unwrap().contains("TimeoutStopSec=420s\n"));
        assert!(
            launchd(&plan)
                .unwrap()
                .contains("<key>ExitTimeOut</key><integer>420</integer>")
        );
        plan.drain_secs = u64::MAX;
        assert_eq!(stop_secs(&plan), 365 * 24 * 3600);
    }

    #[test]
    fn launchd_encodes_each_argument_and_logs_in_the_work_dir() {
        let mut plan = plan();
        plan.args.push(r#"A&B<"x">'%$"#.into());
        let plist = launchd(&plan).unwrap();
        assert_eq!(
            plist.lines().nth(1),
            Some("<!-- Managed by neo-node service -->")
        );
        assert!(plist.contains("<string>org.neo-rs.neo-test</string>"));
        assert!(plist.contains("<string>/opt/Neo Node/neo-node</string>"));
        assert!(plist.contains("<string>node one.toml</string>"));
        assert!(plist.contains("<string>A&amp;B&lt;&quot;x&quot;&gt;&apos;%$</string>"));
        assert_eq!(
            plist.matches("/srv/neo data/neo-node-service.log").count(),
            2
        );
        assert!(plist.contains("<key>Umask</key><integer>63</integer>"));
        assert!(plist.contains("<key>RunAtLoad</key><false/>"));
        assert!(!plist.contains("KeepAlive") && !plist.contains("UserName"));
        assert!(plist.contains("<key>NEO_RS_SERVICE_MANAGER</key><string>launchd</string>"));
        plan.boot = true;
        plan.system = true;
        plan.user = Some("_neo".into());
        let daemon = launchd(&plan).unwrap();
        assert!(daemon.contains("<key>UserName</key><string>_neo</string>"));
        assert!(daemon.contains("<key>RunAtLoad</key><true/>"));
        assert!(daemon.contains("<key>SuccessfulExit</key><false/>"));
        assert!(daemon.contains("<key>NEO_RS_SERVICE_SCOPE</key><string>system</string>"));
    }

    #[test]
    fn supervised_boot_jobs_preserve_terminal_stops_and_manual_takeover() {
        for option in ["--supervise", "--autoupgrade"] {
            let mut plan = plan();
            plan.args.push(option.into());
            plan.autoupgrade = option == "--autoupgrade";
            let manual = launchd(&plan).unwrap();
            assert!(manual.contains("<key>RunAtLoad</key><false/>"));
            assert!(!manual.contains("KeepAlive"));

            plan.boot = true;
            let unit = systemd(&plan).unwrap();
            assert!(unit.contains("Restart=on-failure\n"));
            assert!(unit.contains("RestartPreventExitStatus=78\n"));
            assert!(!unit.contains("WatchdogSec="));
            let plist = launchd(&plan).unwrap();
            assert!(plist.contains("<key>RunAtLoad</key><true/>"));
            assert!(plist.contains("<key>KeepAlive</key><dict><key>Crashed</key><true/></dict>"));
            assert!(!plist.contains("SuccessfulExit"));
        }
    }

    #[test]
    fn rejects_unrepresentable_values_and_missing_system_account() {
        let mut plan = plan();
        plan.system = true;
        assert!(systemd(&plan).is_err() && launchd(&plan).is_err());
        plan.user = Some("neo".into());
        plan.args.push("invalid\nargument".into());
        assert!(systemd(&plan).is_err() && launchd(&plan).is_err());
        plan.args.clear();
        plan.executable = r#"/opt/"neo"/node"#.into();
        assert!(systemd(&plan).is_err());
        assert!(
            launchd(&plan)
                .unwrap()
                .contains("/opt/&quot;neo&quot;/node")
        );
        plan.executable = "/opt/neo".into();
        plan.work_dir = "/srv/neo\\".into();
        assert!(systemd(&plan).is_err());
    }
}
