//! With NotifyAccess=main the manager accepts only the supervisor's datagrams.
//! Each child gets a fresh socket. The supervisor never runs a keepalive timer.

use crate::startup::{notify_systemd_to, parse_watchdog_interval};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use tokio::net::UnixDatagram;
use tokio::process::Command;

// Longer than the longest permitted frame, including a 20-digit u64.
const BUFFER_SIZE: usize = 64;

pub(super) struct Relay {
    receiver: UnixDatagram,
    _directory: tempfile::TempDir,
    manager: OsString,
    watchdog: bool,
}

pub(super) fn prepare(cmd: &mut Command) -> io::Result<Option<Relay>> {
    configure(
        cmd,
        std::env::var_os("NOTIFY_SOCKET"),
        std::env::var("WATCHDOG_USEC").ok().as_deref(),
        std::env::var_os("WATCHDOG_PID").as_deref(),
    )
}

fn configure(
    cmd: &mut Command,
    manager: Option<OsString>,
    usec: Option<&str>,
    pid: Option<&OsStr>,
) -> io::Result<Option<Relay>> {
    let Some(manager) = manager.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let directory = tempfile::Builder::new()
        .prefix("neo-notify-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let path = directory.path().join("notify");
    let receiver = UnixDatagram::bind(&path)?;

    // Validate the original PID before letting the child use its own PID.
    // An invalid or non-UTF8 value must not be mistaken for an absent PID.
    let pid_text = pid.and_then(OsStr::to_str).filter(|s| !s.trim().is_empty());
    let watchdog = (pid.is_none() || pid_text.is_some())
        && parse_watchdog_interval(usec, pid_text, std::process::id()).is_some();
    cmd.env("NOTIFY_SOCKET", path).env_remove("WATCHDOG_PID");
    if !watchdog {
        cmd.env_remove("WATCHDOG_USEC");
    }
    Ok(Some(Relay {
        receiver,
        _directory: directory,
        manager,
        watchdog,
    }))
}

pub(super) async fn forward_one(relay: Option<&Relay>) {
    let Some(relay) = relay else {
        return std::future::pending().await;
    };
    let mut buffer = [0; BUFFER_SIZE];
    match relay.receiver.recv(&mut buffer).await {
        Ok(n) => match &buffer[..n] {
            // Replace any previous child's upgrade status in the same
            // datagram as the new child's readiness, including a rollback.
            b"READY=1" => notify_systemd_to(&relay.manager, "READY=1\nSTATUS=Node running"),
            b"WATCHDOG=1" if relay.watchdog => notify_systemd_to(&relay.manager, "WATCHDOG=1"),
            packet => forward_shutdown(&relay.manager, packet),
        },
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
        Err(error) => {
            tracing::warn!(target: "neo::supervisor", %error, "child notification socket failed");
            std::future::pending::<()>().await;
        }
    }
}

fn forward_shutdown(manager: &OsStr, packet: &[u8]) {
    let Ok(message) = std::str::from_utf8(packet) else {
        return;
    };
    if message == "STATUS=Applying node upgrade"
        || message
            .strip_prefix("STOPPING=1\nEXTEND_TIMEOUT_USEC=")
            .is_some_and(|n| {
                matches!(n.as_bytes().first(), Some(b'1'..=b'9')) && n.parse::<u64>().is_ok()
            })
    {
        notify_systemd_to(manager, message);
    }
}

impl Relay {
    /// The child may exit before Tokio reports its last datagram. Drain only
    /// shutdown/status messages, without delaying a restart or a canary swap.
    pub(super) fn finish(self) {
        // into_std retains nonblocking mode and bypasses Tokio's readiness cache.
        let Ok(receiver) = self.receiver.into_std() else {
            return;
        };
        let mut buffer = [0; BUFFER_SIZE];
        for _ in 0..16 {
            let Ok(n) = receiver.recv(&mut buffer) else {
                break;
            };
            forward_shutdown(&self.manager, &buffer[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;
    use std::path::Path;
    use std::time::Duration;

    fn setting<'a>(cmd: &'a Command, key: &str) -> Option<&'a OsStr> {
        cmd.as_std()
            .get_envs()
            .find(|(name, _)| *name == key)
            .and_then(|(_, value)| value)
    }

    fn expect_message(manager: &UnixDatagram, expected: Option<&[u8]>) {
        let mut buf = [0; BUFFER_SIZE];
        let result = manager.recv(&mut buf);
        match expected {
            Some(message) => assert_eq!(&buf[..result.unwrap()], message),
            None => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock),
        }
    }

    #[test]
    fn no_manager_leaves_the_command_unchanged() -> io::Result<()> {
        for manager in [None, Some(OsString::new())] {
            let mut cmd = Command::new("unused");
            assert!(configure(&mut cmd, manager, Some("4000000"), None)?.is_none());
            assert_eq!(cmd.as_std().get_envs().count(), 0);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_abstract_manager_receives_child_readiness() -> anyhow::Result<()> {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::SocketAddr;

        let dir = tempfile::tempdir()?;
        let name = format!(
            "neo-notify-{}",
            dir.path().file_name().unwrap().to_string_lossy()
        );
        let address = SocketAddr::from_abstract_name(name.as_bytes())?;
        let manager = UnixDatagram::bind_addr(&address)?;
        manager.set_nonblocking(true)?;
        let mut cmd = Command::new("unused");
        let relay = configure(&mut cmd, Some(format!("@{name}").into()), None, None)?.unwrap();
        notify_systemd_to(setting(&cmd, "NOTIFY_SOCKET").unwrap(), "READY=1");
        tokio::time::timeout(Duration::from_secs(2), forward_one(Some(&relay))).await?;
        expect_message(&manager, Some(b"READY=1\nSTATUS=Node running"));
        Ok(())
    }

    #[tokio::test]
    async fn only_the_addressed_supervisor_delegates_the_watchdog() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("manager");
        let manager = UnixDatagram::bind(&path)?;
        manager.set_nonblocking(true)?;
        let current = std::process::id().to_string();
        for (pid, usec, enabled) in [
            (Some(OsStr::new(&current)), "4000000", true),
            (None, "4000000", true),
            (Some(OsStr::new("0")), "4000000", false),
            (Some(OsStr::new("")), "4000000", false),
            (Some(OsStr::from_bytes(b"\xff")), "4000000", false),
            (None, "1", false),
        ] {
            let mut cmd = Command::new("unused");
            cmd.env("WATCHDOG_USEC", usec);
            if let Some(pid) = pid {
                cmd.env("WATCHDOG_PID", pid);
            }
            let relay = configure(
                &mut cmd,
                Some(path.clone().into_os_string()),
                Some(usec),
                pid,
            )?
            .unwrap();
            assert_eq!(setting(&cmd, "WATCHDOG_PID"), None);
            assert_eq!(
                setting(&cmd, "WATCHDOG_USEC"),
                enabled.then_some(OsStr::new(usec))
            );
            let child = setting(&cmd, "NOTIFY_SOCKET").unwrap();
            expect_message(&manager, None);
            notify_systemd_to(child, "WATCHDOG=1");
            tokio::time::timeout(Duration::from_secs(2), forward_one(Some(&relay))).await?;
            expect_message(&manager, enabled.then_some(b"WATCHDOG=1".as_slice()));
            notify_systemd_to(child, "READY=1");
            tokio::time::timeout(Duration::from_secs(2), forward_one(Some(&relay))).await?;
            expect_message(&manager, Some(b"READY=1\nSTATUS=Node running"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn per_child_socket_filters_complete_datagrams_and_drains_only_exit_status()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("manager");
        let manager = UnixDatagram::bind(&path)?;
        manager.set_nonblocking(true)?;
        let mut cmd = Command::new("unused");
        let relay = configure(
            &mut cmd,
            Some(path.clone().into_os_string()),
            Some("4000000"),
            None,
        )?
        .unwrap();
        let child = Path::new(setting(&cmd, "NOTIFY_SOCKET").unwrap());
        let private_dir = child.parent().unwrap();
        assert_ne!(child, path);
        assert_eq!(private_dir.metadata()?.permissions().mode() & 0o077, 0);

        let sender = UnixDatagram::unbound()?;
        sender.set_nonblocking(true)?;
        for (message, permitted) in [
            ("STATUS=Applying node upgrade", true),
            ("STOPPING=1\nEXTEND_TIMEOUT_USEC=90000000", true),
            ("STOPPING=1\nEXTEND_TIMEOUT_USEC=18446744073709551615", true),
            (
                "STOPPING=1\nEXTEND_TIMEOUT_USEC=18446744073709551616",
                false,
            ),
            ("STOPPING=1\nEXTEND_TIMEOUT_USEC=0", false),
            ("STOPPING=1\nEXTEND_TIMEOUT_USEC=+1", false),
            ("STOPPING=1\nEXTEND_TIMEOUT_USEC=1\nREADY=1", false),
            ("STOPPING=1", false),
            ("READY=1\nMAINPID=123", false),
            ("STATUS=not a node notification", false),
            ("WATCHDOG=1\0", false),
        ] {
            sender.send_to(message.as_bytes(), child)?;
            tokio::time::timeout(Duration::from_secs(2), forward_one(Some(&relay))).await?;
            expect_message(&manager, permitted.then_some(message.as_bytes()));
        }
        for message in ["READY=1", "WATCHDOG=1", "STATUS=Applying node upgrade"] {
            sender.send_to(message.as_bytes(), child)?;
        }
        relay.finish();
        expect_message(&manager, Some(b"STATUS=Applying node upgrade"));
        expect_message(&manager, None);
        assert!(!private_dir.exists());

        let mut next = Command::new("unused");
        let restarted = configure(&mut next, Some(path.into_os_string()), None, None)?.unwrap();
        let new_child = Path::new(setting(&next, "NOTIFY_SOCKET").unwrap());
        assert_ne!(child, new_child);
        assert!(sender.send_to(b"READY=1", child).is_err());
        let stop = b"STOPPING=1\nEXTEND_TIMEOUT_USEC=90000000";
        sender.send_to(stop, new_child)?;
        restarted.finish();
        expect_message(&manager, Some(stop));
        assert!(!new_child.exists());
        Ok(())
    }
}
