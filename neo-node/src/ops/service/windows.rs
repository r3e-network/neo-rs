//! Windows Service Control Manager adapter. Only registrations for the
//! current neo-node executable and its own service host may be controlled.
use super::{Operation, Plan, validate_name};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use windows_service::{
    service::{
        Service, ServiceAccess, ServiceConfig, ServiceErrorControl, ServiceExitCode, ServiceInfo,
        ServiceStartType, ServiceState, ServiceStatus, ServiceType,
    },
    service_manager::{ServiceManager, ServiceManagerAccess},
};

mod host;
#[cfg(test)]
mod tests;

const ACCOUNT: &str = r"NT AUTHORITY\LocalService";
const HOST: &str = "__service-host";
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const START_TIMEOUT: Duration = Duration::from_secs(30);
const WRONG_HOST: &str = "This registration does not belong to this neo-node service host";

fn service_name(name: &str) -> String {
    format!("neo-rs-{name}")
}

fn display_name(name: &str) -> OsString {
    format!("Neo N3 node ({name})").into()
}

// Include the node drain, supervisor flush and process exit. SCM timeout
// values are millisecond DWORDs even when the CLI accepts a u64 in seconds.
fn grace(drain_secs: u64) -> Duration {
    Duration::from_secs(
        drain_secs
            .saturating_add(120)
            .clamp(180, u64::from(u32::MAX) / 1000),
    )
}

fn registration(plan: &Plan) -> Result<ServiceInfo> {
    validate_name(&plan.name)?;
    ensure!(
        plan.system && plan.user.is_none(),
        "Windows services use LocalService. Omit --user"
    );
    ensure!(
        plan.executable.is_absolute()
            && plan.work_dir.is_absolute()
            && plan.executable.to_str().is_some()
            && plan.work_dir.to_str().is_some(),
        "Windows service paths must be absolute Unicode paths"
    );
    let mut launch_arguments = vec![
        OsString::from(HOST),
        OsString::from(&plan.name),
        plan.work_dir.clone().into_os_string(),
        OsString::from(plan.drain_secs.to_string()),
        OsString::from("--"),
    ];
    // windows-service quotes the program and every argument separately.
    launch_arguments.extend(plan.args.iter().map(OsString::from));
    Ok(ServiceInfo {
        name: service_name(&plan.name).into(),
        display_name: display_name(&plan.name),
        service_type: ServiceType::OWN_PROCESS,
        start_type: if plan.boot {
            ServiceStartType::AutoStart
        } else {
            ServiceStartType::OnDemand
        },
        error_control: ServiceErrorControl::Normal,
        executable_path: plan.executable.clone(),
        launch_arguments,
        dependencies: Vec::new(),
        account_name: Some(ACCOUNT.into()),
        account_password: None,
    })
}

// QueryServiceConfigW returns ImagePath as one command line. Only the two
// absolute filesystem paths can be quoted in the fixed host prefix. Leave the
// rest opaque: it may contain literal quotes and is never executed by manage().
fn path_word(line: &str) -> Option<(&str, &str)> {
    let (word, tail) = if let Some(quoted) = line.strip_prefix('"') {
        let (word, rest) = quoted.split_once('"')?;
        if word.bytes().rev().take_while(|b| *b == b'\\').count() % 2 != 0 {
            return None;
        }
        (word, rest.strip_prefix(' ')?)
    } else {
        line.split_once(' ')?
    };
    (Path::new(word).is_absolute() && !word.contains(['"', '\t', '\n', '\r']))
        .then_some((word, tail))
}

fn registered_grace(config: &ServiceConfig, name: &str) -> Result<Duration> {
    ensure!(
        config.service_type == ServiceType::OWN_PROCESS
            && config.display_name == display_name(name)
            && config
                .account_name
                .as_deref()
                .and_then(|a| a.to_str())
                .is_some_and(|a| a.eq_ignore_ascii_case(ACCOUNT)),
        WRONG_HOST
    );
    let raw = config.executable_path.to_str().context(WRONG_HOST)?;
    let (exe, rest) = path_word(raw).context(WRONG_HOST)?;
    let rest = rest
        .strip_prefix(&format!("{HOST} {name} "))
        .context(WRONG_HOST)?;
    let (_, rest) = path_word(rest).context(WRONG_HOST)?;
    let (drain, tail) = rest.split_once(' ').context(WRONG_HOST)?;
    ensure!(tail == "--" || tail.starts_with("-- "), WRONG_HOST);
    let seconds = drain.parse::<u64>().context(WRONG_HOST)?;
    ensure!(
        Path::new(exe).canonicalize().context(WRONG_HOST)?
            == std::env::current_exe()?.canonicalize()?,
        WRONG_HOST
    );
    Ok(grace(seconds))
}

fn state_name(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Stopped => "stopped",
        ServiceState::StartPending => "start_pending",
        ServiceState::StopPending => "stop_pending",
        ServiceState::Running => "running",
        ServiceState::ContinuePending => "continue_pending",
        ServiceState::PausePending => "pause_pending",
        ServiceState::Paused => "paused",
    }
}

fn report(name: &str, state: &str, status: Option<&ServiceStatus>, boot: Option<bool>) -> Value {
    let exit_code = status.map(|s| match s.exit_code {
        ServiceExitCode::ServiceSpecific(code) | ServiceExitCode::Win32(code) => code,
    });
    json!({
        "manager": "windows_service", "scope": "system", "name": name,
        "service_name": service_name(name), "state": state, "running": state == "running",
        "pid": status.and_then(|s| s.process_id).filter(|pid| *pid != 0),
        "boot": boot, "exit_code": exit_code,
    })
}

fn waiting_for_change(state: ServiceState, stopping: bool) -> Result<bool> {
    match state {
        ServiceState::Stopped => Ok(false),
        // ControlService can return before the worker publishes StopPending.
        // Seeing the old Running sample must not trigger a premature restart.
        ServiceState::Running => Ok(stopping),
        ServiceState::StartPending | ServiceState::StopPending => Ok(true),
        _ => bail!("Unexpected SCM state {}", state_name(state)),
    }
}

fn settled(service: &Service, timeout: Duration, stopping: bool) -> Result<ServiceStatus> {
    let started = Instant::now();
    loop {
        let status = service.query_status()?;
        if !waiting_for_change(status.current_state, stopping)? {
            return Ok(status);
        }
        ensure!(
            started.elapsed() < timeout,
            "SCM is still {}. Check status and neo-node-service.log before continuing",
            state_name(status.current_state)
        );
        thread::sleep(Duration::from_millis(250));
    }
}

fn control(
    service: &Service,
    name: &str,
    op: Operation,
    boot: bool,
    grace: Duration,
) -> Result<Value> {
    let mut status = service.query_status()?;
    if op != Operation::Status {
        let timeout = grace + Duration::from_secs(10);
        if status.current_state != ServiceState::Running
            && status.current_state != ServiceState::Stopped
        {
            status = settled(service, timeout, false)?;
        }
        if matches!(
            op,
            Operation::Stop | Operation::Restart | Operation::Uninstall
        ) && status.current_state != ServiceState::Stopped
        {
            service
                .stop()
                .context("SCM did not accept the stop request")?;
            status = settled(service, timeout, true)?;
            ensure!(
                status.current_state == ServiceState::Stopped,
                "SCM did not stop the service"
            );
        }
        if op == Operation::Uninstall {
            service.delete().context("SCM did not accept removal")?;
            // The registration is only removed when every open handle is closed.
            return Ok(report(name, "deletion_pending", Some(&status), None));
        }
        if matches!(op, Operation::Start | Operation::Restart)
            && status.current_state != ServiceState::Running
        {
            service
                .start::<&str>(&[])
                .context("SCM did not start the service")?;
            status = settled(service, START_TIMEOUT, false)?;
            ensure!(
                status.current_state == ServiceState::Running,
                "Service exited during startup. Check LocalService access to the working directory and neo-node-service.log"
            );
        }
    }
    Ok(report(
        name,
        state_name(status.current_state),
        Some(&status),
        Some(boot),
    ))
}

pub(super) fn install(plan: &Plan, start: bool) -> Result<Value> {
    let info = registration(plan)?;
    ensure!(
        info.executable_path.canonicalize()? == std::env::current_exe()?.canonicalize()?,
        WRONG_HOST
    );
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let mut access =
        ServiceAccess::QUERY_STATUS | ServiceAccess::CHANGE_CONFIG | ServiceAccess::DELETE;
    if start {
        access |= ServiceAccess::START;
    }
    // CreateService refuses a collision atomically. Never edit an existing service.
    let service = manager.create_service(&info, access).context(
        "Cannot create Windows service. Check administrator rights and that the name is unused",
    )?;
    let grace = grace(plan.drain_secs);
    if let Err(error) = service.set_preshutdown_timeout(grace) {
        service
            .delete()
            .context("Failed to set preshutdown timeout and remove the incomplete registration")?;
        return Err(error).context("Could not configure the Windows preshutdown timeout");
    }
    let op = if start {
        Operation::Start
    } else {
        Operation::Status
    };
    control(&service, &plan.name, op, plan.boot, grace)
        .context("Service was installed. Check its status before retrying")
}

fn access(op: Operation) -> ServiceAccess {
    ServiceAccess::QUERY_STATUS
        | ServiceAccess::QUERY_CONFIG
        | match op {
            Operation::Status => ServiceAccess::empty(),
            Operation::Start => ServiceAccess::START,
            Operation::Stop => ServiceAccess::STOP,
            Operation::Restart => ServiceAccess::START | ServiceAccess::STOP,
            Operation::Uninstall => ServiceAccess::STOP | ServiceAccess::DELETE,
        }
}

pub(super) fn manage(name: &str, system: bool, op: Operation) -> Result<Value> {
    validate_name(name)?;
    ensure!(system, "Windows services require system scope");
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = match manager.open_service(service_name(name), access(op)) {
        Ok(service) => service,
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST)
                && matches!(op, Operation::Status | Operation::Uninstall) =>
        {
            return Ok(report(name, "not_installed", None, None));
        }
        Err(error) => return Err(error).context("Cannot open Windows service"),
    };
    let config = service.query_config()?;
    let timeout = registered_grace(&config, name)?;
    control(
        &service,
        name,
        op,
        config.start_type == ServiceStartType::AutoStart,
        timeout,
    )
}

pub(super) fn dispatch() -> Result<()> {
    host::dispatch()
}
