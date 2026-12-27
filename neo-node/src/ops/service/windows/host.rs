//! SCM invokes this binary as a small service host. The node itself uses
//! its normal entry point, with its lifetime tied to our stdin pipe.
use super::{HOST, grace, service_name, validate_name};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};
use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
};

define_windows_service!(service_entry, service_main);

struct Host {
    name: String,
    work_dir: PathBuf,
    grace: Duration,
    args: Vec<OsString>,
}

impl Host {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self> {
        const INVALID: &str = "Invalid neo-node service host registration";
        ensure!(args.next().as_deref() == Some(HOST.as_ref()), INVALID);
        let name = args
            .next()
            .and_then(|v| v.into_string().ok())
            .context(INVALID)?;
        validate_name(&name)?;
        let work_dir = PathBuf::from(args.next().context(INVALID)?);
        let drain = args
            .next()
            .and_then(|v| v.to_str()?.parse().ok())
            .context(INVALID)?;
        ensure!(
            work_dir.is_absolute() && args.next().as_deref() == Some("--".as_ref()),
            INVALID
        );
        Ok(Self {
            name,
            work_dir,
            grace: grace(drain),
            args: args.collect(),
        })
    }

    fn command(&self) -> Result<Command> {
        let mut cmd = Command::new(std::env::current_exe()?);
        if !self.args.iter().any(|arg| arg == "--stop-on-eof") {
            cmd.arg("--stop-on-eof");
        }
        cmd.args(&self.args)
            .current_dir(&self.work_dir)
            .env("NEO_RS_SERVICE_NAME", &self.name)
            .env("NEO_RS_SERVICE_MANAGER", "windows_service")
            .env("NEO_RS_SERVICE_SCOPE", "system")
            .stdin(Stdio::piped());
        Ok(cmd)
    }
}

pub(super) fn dispatch() -> Result<()> {
    let host = Host::parse(std::env::args_os().skip(1))?;
    service_dispatcher::start(service_name(&host.name), service_entry).context(
        "The neo-node service host must be launched by the Windows Service Control Manager",
    )
}

fn status(state: ServiceState, checkpoint: u32, exit_code: ServiceExitCode) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code,
        checkpoint,
        wait_hint: if checkpoint == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs(15)
        },
        process_id: None,
    }
}

fn service_main(_start_arguments: Vec<OsString>) {
    // StartService arguments are not installation settings. Only use the
    // registered process command line, already checked by dispatch().
    let Ok(host) = Host::parse(std::env::args_os().skip(1)) else {
        return;
    };
    let (stop, events) = mpsc::channel();
    let control = move |request| match request {
        ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
            let _ = stop.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(handle) = service_control_handler::register(service_name(&host.name), control) else {
        return;
    };
    let code = match run(&host, handle, &events) {
        Ok(exit) if exit.success() => ServiceExitCode::NO_ERROR,
        Ok(exit) => ServiceExitCode::ServiceSpecific(exit.code().unwrap_or(1) as u32),
        Err(_) => ServiceExitCode::ServiceSpecific(1),
    };
    let _ = handle.set_service_status(status(ServiceState::Stopped, 0, code));
}

fn run(host: &Host, handle: ServiceStatusHandle, events: &Receiver<()>) -> Result<ExitStatus> {
    handle.set_service_status(status(
        ServiceState::StartPending,
        1,
        ServiceExitCode::NO_ERROR,
    ))?;
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(host.work_dir.join("neo-node-service.log"))?;
    let mut child = host
        .command()?
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .spawn()
        .inspect_err(|error| {
            let _ = writeln!(log, "Could not launch neo-node: {error}");
        })?;

    // Even a failed SCM status update after spawn must go through EOF and reap.
    let running =
        handle.set_service_status(status(ServiceState::Running, 0, ServiceExitCode::NO_ERROR));
    let exited = if running.is_ok() {
        wait_until_stop(child.stdin.take(), events, || child.try_wait())
    } else {
        drop(child.stdin.take());
        Ok(None)
    };
    if let Ok(Some(exit)) = exited {
        return Ok(exit);
    }
    let exit = drain(&mut child, handle, host.grace, &mut log)?;
    running?;
    exited?;
    Ok(exit)
}

// The sole writer drops before drain, including when the control channel
// disconnects or polling fails. Child::wait before this point would close it
// prematurely and turn a successful service start into an immediate shutdown.
fn wait_until_stop<W>(
    _stdin: W,
    events: &Receiver<()>,
    mut poll: impl FnMut() -> std::io::Result<Option<ExitStatus>>,
) -> std::io::Result<Option<ExitStatus>> {
    loop {
        if let Some(exit) = poll()? {
            return Ok(Some(exit));
        }
        if !matches!(
            events.recv_timeout(Duration::from_millis(250)),
            Err(RecvTimeoutError::Timeout)
        ) {
            return Ok(None);
        }
    }
}

fn drain(
    child: &mut Child,
    handle: ServiceStatusHandle,
    grace: Duration,
    log: &mut File,
) -> Result<ExitStatus> {
    let started = Instant::now();
    let mut checkpoint = 0u32;
    let mut overdue = false;
    loop {
        if checkpoint == 0 || started.elapsed().as_secs() / 3 >= u64::from(checkpoint) {
            checkpoint = checkpoint.saturating_add(1);
            let _ = handle.set_service_status(status(
                ServiceState::StopPending,
                checkpoint,
                ServiceExitCode::NO_ERROR,
            ));
        }
        match child.try_wait() {
            Ok(Some(exit)) => return Ok(exit),
            Ok(None) => {}
            Err(_) => return Ok(child.wait()?),
        }
        if !overdue && started.elapsed() >= grace {
            // An N3 upgrade supervisor, devnet or storage role can own more
            // processes. Killing only its parent would leave the service running
            // outside SCM. Keep ownership while the management command times out.
            overdue = true;
            let _ = writeln!(
                log,
                "neo-node exceeded the service stop deadline. Waiting for its process tree to drain."
            );
        }
        thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, io::Read, os::windows::process::ExitStatusExt};

    fn host_args() -> Vec<OsString> {
        [
            HOST,
            "east",
            r"C:\Node data",
            "100",
            "--",
            "run",
            "--role",
            "exchange",
            "--config",
            "my node.toml",
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    #[test]
    fn registered_argv_is_forwarded_verbatim_with_one_lifetime_pipe_flag() {
        for existing in [false, true] {
            let mut args = host_args();
            if existing {
                args.push("--stop-on-eof".into());
            }
            let host = Host::parse(args.into_iter()).unwrap();
            let cmd = host.command().unwrap();
            assert_eq!(cmd.get_current_dir(), Some(host.work_dir.as_path()));
            assert_eq!(
                cmd.get_program(),
                std::env::current_exe().unwrap().as_os_str()
            );
            let args = cmd.get_args().collect::<Vec<_>>();
            assert_eq!(args.iter().filter(|a| **a == "--stop-on-eof").count(), 1);
            assert!(args.contains(&OsStr::new("my node.toml")));
            assert!(!args.contains(&OsStr::new(HOST)));
            for (k, v) in [
                ("NEO_RS_SERVICE_NAME", "east"),
                ("NEO_RS_SERVICE_MANAGER", "windows_service"),
                ("NEO_RS_SERVICE_SCOPE", "system"),
            ] {
                assert!(
                    cmd.get_envs()
                        .any(|(name, value)| name == k && value == Some(OsStr::new(v)))
                );
            }
        }
        for (i, bad) in [
            (0, "run"),
            (1, "../other"),
            (2, "relative"),
            (3, "-1"),
            (4, "-"),
        ] {
            let mut args = host_args();
            args[i] = bad.into();
            assert!(Host::parse(args.into_iter()).is_err());
        }
    }

    #[test]
    fn scm_stop_and_channel_loss_close_the_only_pipe_writer() {
        for send in [true, false] {
            let (mut reader, writer) = std::io::pipe().unwrap();
            let (tx, rx) = mpsc::channel();
            if send {
                tx.send(()).unwrap();
            }
            drop(tx);
            assert_eq!(wait_until_stop(writer, &rx, || Ok(None)).unwrap(), None);
            assert_eq!(reader.read(&mut [0u8; 1]).unwrap(), 0);
        }
        let (_tx, rx) = mpsc::channel();
        let exit = ExitStatus::from_raw(19);
        assert_eq!(
            wait_until_stop((), &rx, || Ok(Some(exit))).unwrap(),
            Some(exit)
        );
    }

    #[test]
    fn only_running_accepts_controls_and_pending_reports_progress() {
        let running = status(ServiceState::Running, 0, ServiceExitCode::NO_ERROR);
        assert!(
            running
                .controls_accepted
                .contains(ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN)
        );
        assert_eq!(running.wait_hint, Duration::ZERO);
        let pending = status(ServiceState::StopPending, 2, ServiceExitCode::NO_ERROR);
        assert_eq!(pending.checkpoint, 2);
        assert!(pending.wait_hint > Duration::ZERO);
        assert!(pending.controls_accepted.is_empty());
    }
}
