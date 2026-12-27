//! Native service registration. No shell, privilege escalation or node data
//! management. A failed manager operation leaves an identifiable definition.

use super::*;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

mod launchd;
mod systemd;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Manager {
    Systemd,
    Launchd,
}

struct Instance<'a> {
    manager: Manager,
    name: &'a str,
    system: bool,
    service_name: String,
    file: PathBuf,
}

fn directory(
    manager: Manager,
    system: bool,
    home: Option<PathBuf>,
    xdg: Option<PathBuf>,
) -> Result<PathBuf> {
    let root = match (manager, system) {
        (Manager::Systemd, true) => "/etc/systemd/system".into(),
        (Manager::Launchd, true) => "/Library/LaunchDaemons".into(),
        (Manager::Systemd, false) => xdg
            .filter(|path| !path.as_os_str().is_empty())
            .or_else(|| home.map(|p| p.join(".config")))
            .context("set XDG_CONFIG_HOME or HOME for a user service")?
            .join("systemd/user"),
        (Manager::Launchd, false) => home
            .context("set HOME for a LaunchAgent")?
            .join("Library/LaunchAgents"),
    };
    ensure!(
        root.is_absolute(),
        "service configuration directory must be absolute"
    );
    Ok(root)
}

impl<'a> Instance<'a> {
    fn target(name: &'a str, system: bool) -> Result<Self> {
        let manager = if cfg!(target_os = "linux") {
            Manager::Systemd
        } else if cfg!(target_os = "macos") {
            Manager::Launchd
        } else {
            anyhow::bail!("native service control requires Linux or macOS");
        };
        let root = directory(
            manager,
            system,
            std::env::var_os("HOME").map(Into::into),
            std::env::var_os("XDG_CONFIG_HOME").map(Into::into),
        )?;
        Self::at(name, system, manager, root)
    }

    fn at(name: &'a str, system: bool, manager: Manager, root: PathBuf) -> Result<Self> {
        validate_name(name)?;
        let (service_name, file) = match manager {
            Manager::Systemd => {
                let unit = format!("neo-rs-{name}.service");
                let file = root.join(&unit);
                (unit, file)
            }
            Manager::Launchd => {
                let label = format!("org.neo-rs.{name}");
                let file = root.join(format!("{label}.plist"));
                (label, file)
            }
        };
        Ok(Self {
            manager,
            name,
            system,
            service_name,
            file,
        })
    }

    fn scope(&self) -> &'static str {
        if self.system { "system" } else { "user" }
    }

    fn report(
        &self,
        state: &str,
        running: bool,
        pid: Option<u32>,
        boot: Option<bool>,
        exit: Option<i32>,
    ) -> Value {
        json!({
            "manager": match self.manager { Manager::Systemd => "systemd", Manager::Launchd => "launchd" },
            "scope": self.scope(), "name":self.name, "service_name": self.service_name,
            "state":state, "running":running, "pid":pid, "boot":boot, "exit_code":exit
        })
    }

    fn check_definition(&self, text: &str) -> Result<()> {
        let has = |expected: &str| text.lines().any(|line| line.trim() == expected);
        let matches = match self.manager {
            Manager::Systemd => {
                text.starts_with("# Managed by neo-node service\n[Unit]\n")
                    && has(&format!("Environment=NEO_RS_SERVICE_NAME={}", self.name))
                    && has(&format!(
                        "Environment=NEO_RS_SERVICE_SCOPE={}",
                        self.scope()
                    ))
                    && has("Environment=NEO_RS_SERVICE_MANAGER=systemd")
            }
            Manager::Launchd => {
                text.lines().nth(1) == Some("<!-- Managed by neo-node service -->")
                    && has(&format!(
                        "<key>Label</key><string>{}</string>",
                        self.service_name
                    ))
                    && has(&format!(
                        "<key>NEO_RS_SERVICE_NAME</key><string>{}</string>",
                        self.name
                    ))
                    && has(&format!(
                        "<key>NEO_RS_SERVICE_SCOPE</key><string>{}</string>",
                        self.scope()
                    ))
                    && has("<key>NEO_RS_SERVICE_MANAGER</key><string>launchd</string>")
            }
        };
        ensure!(
            matches,
            "refusing to manage an unrelated definition at {}",
            self.file.display()
        );
        Ok(())
    }

    fn read(&self) -> Result<Option<String>> {
        let metadata = match fs::symlink_metadata(&self.file) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            metadata.is_file()
                && metadata.mode() & 0o022 == 0
                && (!self.system || metadata.uid() == 0),
            "expected a regular service definition with restricted write permissions at {}",
            self.file.display()
        );
        let text = fs::read_to_string(&self.file)?;
        self.check_definition(&text)?;
        Ok(Some(text))
    }

    fn write(&self, text: &str) -> Result<()> {
        self.check_definition(text)?;
        if !self.system {
            fs::create_dir_all(self.file.parent().context("missing service directory")?)?;
        }
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(if self.system { 0o644 } else { 0o600 })
            .open(&self.file)
            .with_context(|| {
                format!(
                    "cannot install {}. Check permissions and use a new service name",
                    self.file.display()
                )
            })?;
        if let Err(err) = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(&self.file);
            return Err(err.into());
        }
        Ok(())
    }

    fn remove(&self, original: &str) -> Result<()> {
        ensure!(
            self.read()?.as_deref() == Some(original),
            "service definition changed during uninstall. Inspect it before retrying"
        );
        fs::remove_file(&self.file)?;
        Ok(())
    }

    fn check_loaded_path(&self, path: &str) -> Result<()> {
        ensure!(
            Path::new(path).is_absolute()
                && fs::canonicalize(path)? == fs::canonicalize(&self.file)?,
            "manager loaded a different file for {}",
            self.service_name
        );
        Ok(())
    }
}

// Manager output may contain arguments and environment values. Parse only
// known status fields and never copy raw output into an error or report.
fn output(cmd: &mut Command) -> Result<Output> {
    cmd.env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not run {}", Path::new(cmd.get_program()).display()))
}

fn checked(cmd: &mut Command, action: &str) -> Result<String> {
    let result = output(cmd)?;
    ensure!(
        result.status.success(),
        "{action} failed ({})",
        result.status
    );
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

pub(super) fn install(plan: &Plan, start: bool) -> Result<Value> {
    let instance = Instance::target(&plan.name, plan.system)?;
    let text = match instance.manager {
        Manager::Systemd => unit::systemd(plan)?,
        Manager::Launchd => unit::launchd(plan)?,
    };
    instance.write(&text)?;
    let result = match instance.manager {
        Manager::Systemd => systemd::install(&instance, plan.boot, start),
        Manager::Launchd => launchd::install(&instance, plan.boot, start),
    };
    result.with_context(|| format!("definition saved at {}. Check the {} service manager and retry start or uninstall this instance", instance.file.display(), instance.scope()))
}

pub(super) fn manage(name: &str, system: bool, op: Operation) -> Result<Value> {
    let instance = Instance::target(name, system)?;
    let Some(text) = instance.read()? else {
        ensure!(
            op == Operation::Status,
            "service definition missing at {}",
            instance.file.display()
        );
        return Ok(instance.report("not_installed", false, None, None, None));
    };
    match instance.manager {
        Manager::Systemd => systemd::manage(&instance, &text, op),
        Manager::Launchd => launchd::manage(&instance, &text, op),
    }
}
