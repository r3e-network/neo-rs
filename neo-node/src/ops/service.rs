//! Native service lifecycle. Planning is read-only. Never serialize inline
//! credentials or let a service manager interpret an argument as a shell command.
use crate::{
    cli::NodeCli,
    config::{NodeConfig, NodeRole},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::PathBuf;

#[cfg(any(unix, test))]
#[cfg_attr(not(test), allow(dead_code))]
mod unit;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(crate) fn dispatch_windows() -> Result<()> {
    windows::dispatch()
}

#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum Action {
    /// Render a native service plan without installing it. Put node arguments after --.
    Plan(Deployment),
    /// Register a new service. Never replace an existing definition.
    Install {
        #[command(flatten)]
        deployment: Deployment,
        /// Start this instance once it has been registered.
        #[arg(long)]
        start: bool,
    },
    /// Report service manager state as JSON.
    Status(Instance),
    /// Ask the service manager to start the instance.
    Start(Instance),
    /// Request a graceful shutdown.
    Stop(Instance),
    /// Restart the managed instance.
    Restart(Instance),
    /// Stop and remove only the service definition, preserving node data.
    Uninstall(Instance),
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Instance {
    /// Instance identifier, e.g. exchange-1.
    #[arg(long, default_value = "node")]
    name: String,
    /// System service instead of a per-user service. Implied on Windows.
    #[arg(long)]
    system: bool,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Deployment {
    #[command(flatten)]
    instance: Instance,
    /// Existing directory for configuration, data and relative paths.
    #[arg(long, value_name = "DIR")]
    work_dir: PathBuf,
    /// Unix account for a system service (defaults to neo). Windows uses LocalService.
    #[arg(long, value_name = "ACCOUNT", requires = "system")]
    user: Option<String>,
    /// Enable automatic start at boot or at user login.
    #[arg(long)]
    boot: bool,
    /// Run options after --, e.g. -- --config node.toml --web --admin-token-file web.token.
    #[arg(last = true, value_name = "NODE_ARG")]
    node_args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Status,
    Start,
    Stop,
    Restart,
    Uninstall,
}

#[derive(Debug)]
struct Plan {
    name: String,
    executable: PathBuf,
    work_dir: PathBuf,
    args: Vec<String>,
    system: bool,
    user: Option<String>,
    notify: bool,
    autoupgrade: bool,
    drain_secs: u64,
    boot: bool,
}

pub(super) fn validate_name(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 48
            && name.starts_with(|ch: char| ch.is_ascii_lowercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')),
        "use a lowercase instance name of at most 48 bytes, starting with a letter and containing only a-z, 0-9, - or _"
    );
    Ok(())
}

fn account(system: bool, user: Option<String>) -> Result<Option<String>> {
    if cfg!(windows) || !system {
        ensure!(user.is_none(), "--user is for Unix system services only");
        return Ok(None);
    }
    let name = user.unwrap_or_else(|| "neo".into());
    ensure!(
        name.len() <= 32
            && name != "root"
            && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "specify a dedicated non-root service account"
    );
    Ok(Some(name))
}

impl Plan {
    fn resolve(deployment: Deployment) -> Result<Self> {
        let Deployment {
            instance: Instance { name, system },
            work_dir,
            boot,
            user,
            node_args: mut args,
        } = deployment;
        validate_name(&name)?;
        let system = system || cfg!(windows);
        let user = account(system, user)?;
        let work_dir = work_dir
            .canonicalize()
            .context("open the service working directory")?;
        ensure!(
            work_dir.is_dir(),
            "--work-dir must be an existing directory"
        );
        let executable = std::env::current_exe()?.canonicalize()?;
        let os_args = args
            .iter()
            .map(Into::into)
            .collect::<Vec<std::ffi::OsString>>();
        ensure!(
            crate::startup::cli::detect_plaintext_cli_secret_flags(&os_args).is_empty(),
            "service arguments cannot contain plaintext credentials. Use --admin-token-file, --wallet-password-file, --rpc-pass-file or --rpc-tls-cert-password-file"
        );
        for value in args.iter().map(String::as_str).chain([
            work_dir.to_str().context("non-UTF8 work directory")?,
            executable.to_str().context("non-UTF8 executable")?,
        ]) {
            ensure!(
                !value.chars().any(char::is_control),
                "control characters cannot appear in service arguments or paths"
            );
        }
        let mut cli = NodeCli::parse_service_args(&args)?;
        if let Some(option) = cli.non_daemon_option(true) {
            anyhow::bail!("{option} cannot run as a service");
        }
        ensure!(
            !cli.stop_on_eof
                && !cli.check_config
                && !cli.devnet.as_ref().is_some_and(|d| d.init_only),
            "a service cannot run with --stop-on-eof, --check-config or --init-only"
        );
        let devnet = cli.devnet.is_some();
        let neofs = if let Some(args) = &cli.devnet {
            ensure!(cfg!(feature = "mdbx"), "devnet requires the mdbx feature");
            args.validate_service(&work_dir, &cli)?;
            false
        } else {
            let path = cli.config.as_ref().map(|f| work_dir.join(f));
            let mut config = NodeConfig::load_deployment_with_profile(
                cli.network.as_deref(),
                path.as_deref(),
                cli.role,
                cli.network_magic,
                |_| {},
            )?;
            // Apply role defaults and arguments without opening credential
            // files or starting a service as the installer.
            crate::startup::cli::apply_deployment_overrides(&mut cli, &mut config)?;
            cli.check_autoupgrade_role(config.role)?;
            let neofs = config.role == Some(NodeRole::NeoFs);
            if neofs {
                // SCM has no POSIX termination signal to flush a native Go storage
                // node. The Linux storage service either execs it or relays SIGTERM.
                ensure!(
                    !cfg!(windows),
                    "NeoFS storage services require a Unix host with graceful SIGTERM (Linux or WSL)"
                );
                super::neofs_node::validate_service(&cli, &config)?;
            } else {
                crate::startup::cli::validate_service_bootstrap(&cli, &config, &work_dir)?;
                #[cfg(feature = "admin")]
                let _ = crate::admin::plan_web_listener(&cli, &config)?;
                super::listeners::validate(&config, Some(&cli))?;
            }
            neofs
        };
        if cli.autoupgrade && cli.upgrade_dir.is_none() {
            let dir = work_dir.join("upgrades");
            args.splice(
                0..0,
                [
                    "--upgrade-dir".into(),
                    dir.to_str()
                        .context("non-UTF8 upgrade directory")?
                        .to_owned(),
                ],
            );
        }
        Ok(Self {
            name,
            executable,
            work_dir,
            args,
            system,
            user,
            notify: !devnet && !neofs,
            autoupgrade: cli.autoupgrade,
            drain_secs: cli.shutdown_drain_secs,
            boot,
        })
    }

    fn report(&self) -> Result<Value> {
        #[cfg(target_os = "linux")]
        let (manager, definition) = ("systemd", Value::String(unit::systemd(self)?));
        #[cfg(target_os = "macos")]
        let (manager, definition) = ("launchd", Value::String(unit::launchd(self)?));
        #[cfg(windows)]
        let (manager, definition) = (
            "windows_service",
            json!({
                "account":r"NT AUTHORITY\LocalService", "service_name":format!("neo-rs-{}",self.name),
                "dispatcher":"__service-host", "log":self.work_dir.join("neo-node-service.log")
            }),
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let (manager, definition) = ("unavailable", Value::Null);
        Ok(json!({
            "name":self.name, "manager":manager,"scope":if self.system {"system"}else{"user"},
            "user":self.user,"work_dir":self.work_dir,"executable":self.executable,"args":self.args,
            "autoupgrade":self.autoupgrade,"notify":self.notify&&cfg!(target_os="linux"),
            "boot":self.boot,"drain_secs":self.drain_secs,"definition":definition
        }))
    }

    fn preflight(&self) -> Result<()> {
        // N3 has a side-effect-limited validator. Never run a separate storage
        // executable as the installer, or initialize a devnet as the wrong user.
        if !self.notify {
            return Ok(());
        }
        let mut command = std::process::Command::new(&self.executable);
        command
            .current_dir(&self.work_dir)
            .arg("--check-config")
            .args(self.args.iter().filter(|s| s.as_str() != "--supervise"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if name.starts_with("NEO_")
                || name.starts_with("SECURE_SIGN_")
                || name == "CREDENTIALS_DIRECTORY"
            {
                command.env_remove(key);
            }
        }
        let status = command.status().context("run N3 service preflight")?;
        ensure!(
            status.success(),
            "service preflight failed ({status}), no service was installed"
        );
        Ok(())
    }
}

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

fn run(action: Action) -> Result<Value> {
    let (instance, op) = match action {
        Action::Plan(d) => return Plan::resolve(d)?.report(),
        Action::Install { deployment, start } => {
            let plan = Plan::resolve(deployment)?;
            plan.report()?;
            plan.preflight()?;
            return platform::install(&plan, start);
        }
        Action::Status(i) => (i, Operation::Status),
        Action::Start(i) => (i, Operation::Start),
        Action::Stop(i) => (i, Operation::Stop),
        Action::Restart(i) => (i, Operation::Restart),
        Action::Uninstall(i) => (i, Operation::Uninstall),
    };
    validate_name(&instance.name)?;
    platform::manage(&instance.name, instance.system || cfg!(windows), op)
}

pub(crate) fn execute(action: Action) -> Result<()> {
    let report = run(action)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests;
