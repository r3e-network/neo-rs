//! Provision one local MCP client. Secrets go only to owner-only files.

use anyhow::{Context, Result, ensure};
use neo_cryptography::Hex;
use rand::{RngCore, rngs::OsRng};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum Action {
    /// Generate read.token and mcp.json without starting a server or printing tokens.
    Init {
        /// New private directory. Its parent must already exist.
        #[arg(long, value_name = "PATH")]
        dir: PathBuf,
        /// Local Agent port used in the stdio client configuration.
        #[arg(long, default_value_t=49342, value_parser=clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Also provision a separate operator token. The client stays read-only.
        #[arg(long)]
        with_control: bool,
    },
}

impl Action {
    pub(crate) fn execute(self) -> Result<()> {
        let Self::Init {
            dir,
            port,
            with_control,
        } = self;
        let report = init(&dir, port, with_control)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        Ok(())
    }
}

pub(crate) fn init(dir: &Path, port: u16, with_control: bool) -> Result<Value> {
    create(dir, port, with_control, restrict_directory)
}

fn create(
    dir: &Path,
    port: u16,
    with_control: bool,
    restrict: impl FnOnce(&Path) -> Result<()>,
) -> Result<Value> {
    ensure!(port != 0, "Agent port must be nonzero");
    let dir = std::path::absolute(dir).context("invalid Agent directory")?;
    ensure!(
        dir.file_name().is_some(),
        "a new Agent directory is required"
    );
    let read = dir.join("read.token");
    let control = dir.join("control.token");
    let config = dir.join("mcp.json");
    let executable = std::env::current_exe().context("could not locate neo-node")?;
    let endpoint = format!("http://127.0.0.1:{port}/mcp");
    let port = port.to_string();
    let mut args = vec![
        "--agent",
        "--agent-port",
        &port,
        "--agent-token-file",
        utf8(&read)?,
    ];
    if with_control {
        args.extend(["--agent-control-token-file", utf8(&control)?]);
    }
    let client = json!({
        "mcpServers": {"neo-rs": {
            "command": utf8(&executable)?,
            "args": ["mcp", "--agent-url", endpoint, "--token-file", utf8(&read)?]
        }}
    });
    let report = json!({
        "endpoint": endpoint,
        "node_args": args,
        "client_config": utf8(&config)?
    });

    // Non-recursive create is the ownership boundary. Never chmod, reuse or
    // delete an existing directory, including one left by a previous init.
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut private = builder;
        private.mode(0o700);
        private
    };
    builder
        .create(&dir)
        .context("Agent directory must be new and its parent must already exist")?;
    let mut created = Vec::new();
    let result = (|| -> Result<()> {
        restrict(&dir)?;
        let read_token = token()?;
        write_new(&read, read_token.as_bytes(), &mut created)?;
        if with_control {
            let control_token = token()?;
            ensure!(
                control_token.as_str() != read_token.as_str(),
                "failed to generate distinct Agent tokens"
            );
            write_new(&control, control_token.as_bytes(), &mut created)?;
        }
        write_new(&config, &serde_json::to_vec_pretty(&client)?, &mut created)
    })();
    if let Err(error) = result {
        for path in created {
            let _ = fs::remove_file(path);
        }
        if fs::remove_dir(&dir).is_err() {
            return Err(error.context("incomplete Agent setup could not be removed; inspect the new directory before retrying"));
        }
        return Err(error);
    }
    Ok(report)
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str().context("Agent paths must be UTF-8")
}

fn token() -> Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(bytes.as_mut())
        .context("cannot obtain randomness for Agent token")?;
    Ok(Zeroizing::new(Hex::encode(bytes.as_slice())))
}

fn write_new(path: &Path, data: &[u8], created: &mut Vec<PathBuf>) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).context("cannot create Agent file")?;
    created.push(path.to_path_buf());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn restrict_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(windows)]
fn restrict_directory(path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    // Pass the new directory as data, never as PowerShell source. The ACL
    // must be protected and verified before creating anything inside it.
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$path = $env:NEO_RS_NEW_AGENT_DIRECTORY
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
$acl = [System.Security.AccessControl.DirectorySecurity]::new()
$acl.SetAccessRuleProtection($true, $false)
$rule = [System.Security.AccessControl.FileSystemAccessRule]::new(
    $sid, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow')
$acl.AddAccessRule($rule)
[System.IO.Directory]::SetAccessControl($path, $acl)
$saved = [System.IO.Directory]::GetAccessControl($path)
$rules = @($saved.GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]))
if (-not $saved.AreAccessRulesProtected -or $rules.Count -ne 1 -or
    $rules[0].IdentityReference.Value -ne $sid.Value -or
    $rules[0].AccessControlType -ne $rule.AccessControlType -or
    $rules[0].FileSystemRights -ne $rule.FileSystemRights -or
    $rules[0].InheritanceFlags -ne $rule.InheritanceFlags -or
    $rules[0].PropagationFlags -ne $rule.PropagationFlags) { exit 1 }
"#;
    let status = Command::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            SCRIPT,
        ])
        .env("NEO_RS_NEW_AGENT_DIRECTORY", path)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not start Windows PowerShell to restrict the new Agent directory")?;
    ensure!(
        status.success(),
        "failed to restrict new Agent directory to the current Windows user"
    );
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn restrict_directory(_: &Path) -> Result<()> {
    anyhow::bail!("owner-only Agent directory creation is unsupported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_emits_only_paths_and_a_read_only_client() {
        let tmp = tempfile::tempdir().unwrap();
        for (port, with_control) in [(49342, false), (u16::MAX, true)] {
            let dir = tmp.path().join(format!("agent [{port}] & local"));
            let report = create(&dir, port, with_control, |_| Ok(())).unwrap();
            let dir = std::path::absolute(&dir).unwrap();
            let read = dir.join("read.token");
            let control = dir.join("control.token");
            let config = dir.join("mcp.json");
            let endpoint = format!("http://127.0.0.1:{port}/mcp");
            assert_eq!(report["endpoint"], endpoint);
            assert_eq!(report["client_config"], json!(config));
            let mut expected = vec![
                "--agent".to_string(),
                "--agent-port".to_string(),
                port.to_string(),
                "--agent-token-file".to_string(),
                read.to_str().unwrap().to_owned(),
            ];
            if with_control {
                expected.extend([
                    "--agent-control-token-file".to_string(),
                    control.to_str().unwrap().to_owned(),
                ]);
            }
            assert_eq!(report["node_args"], json!(expected));
            let client = fs::read_to_string(&config).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&client).unwrap(),
                json!({
                    "mcpServers": {"neo-rs": {
                        "command": std::env::current_exe().unwrap(),
                        "args": ["mcp", "--agent-url", endpoint, "--token-file", read]
                    }}
                })
            );
            assert_eq!(control.exists(), with_control);
            let token = Zeroizing::new(fs::read_to_string(&read).unwrap());
            assert!(token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(
                !client.contains(token.as_str()) && !report.to_string().contains(token.as_str())
            );
            if with_control {
                let other = Zeroizing::new(fs::read_to_string(&control).unwrap());
                assert!(other.len() == 64 && other.bytes().all(|b| b.is_ascii_hexdigit()));
                assert!(token.as_str() != other.as_str());
                assert!(
                    !client.contains(other.as_str())
                        && !report.to_string().contains(other.as_str())
                );
            }
        }
    }

    #[test]
    fn invalid_or_existing_targets_stay_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("new");
        let never = |_: &Path| -> Result<()> { panic!("must not modify permissions") };
        assert!(create(&dir, 0, false, never).is_err());
        assert!(create(&dir.join("missing"), 49342, false, never).is_err());
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        let read = dir.join("read.token");
        fs::write(&read, "untouched").unwrap();
        assert!(create(&dir, 49342, true, never).is_err());
        assert_eq!(fs::read_to_string(read).unwrap(), "untouched");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn failure_before_or_during_writes_only_cleans_up_our_own_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("agent");
        let denied = create(&dir, 49342, true, |path| {
            assert_eq!(fs::read_dir(path)?.count(), 0);
            anyhow::bail!("permission check failed")
        });
        assert!(denied.is_err() && !dir.exists());
        let conflict = create(&dir, 49342, true, |path| {
            fs::write(path.join("mcp.json"), "untouched")?;
            Ok(())
        });
        assert!(conflict.is_err());
        assert_eq!(
            fs::read_to_string(dir.join("mcp.json")).unwrap(),
            "untouched"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("agent");
        init(&dir, 49342, true).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in ["read.token", "control.token", "mcp.json"] {
            assert_eq!(
                fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
