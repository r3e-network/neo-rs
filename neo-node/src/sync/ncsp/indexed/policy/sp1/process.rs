//! Run only the installed, explicitly pinned verifier. The temporary copy
//! avoids hashing one executable and later running a different path target.

use anyhow::{Context, Result, bail, ensure};
use neo_cryptography::Hex;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[cfg(test)]
mod tests;

const HOST_ENV: &str = "NEO_NCSP_SP1_HOST";
const MAX_HOST_BYTES: u64 = 512 * 1024 * 1024;
const MAX_OUTPUT: u64 = 64 * 1024;

pub(super) struct Verifier {
    pub(super) work: TempDir,
    binary: PathBuf,
}

impl Verifier {
    pub(super) fn prepare(expected: &str) -> Result<Self> {
        let name = format!("neo-zk-ncsp-host{}", std::env::consts::EXE_SUFFIX);
        let path = match std::env::var_os(HOST_ENV) {
            Some(path) => PathBuf::from(path),
            None => std::env::current_exe()?.with_file_name(&name),
        };
        ensure!(
            path.is_absolute() && path.is_file(),
            "install neo-zk-ncsp-host beside neo-node or set {HOST_ENV} to a trusted absolute file path"
        );
        Self::stage(&path, &name, expected)
    }

    fn stage(host: &Path, name: &str, expected: &str) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("neo-ncsp-verify-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let work = builder
            .tempdir()
            .context("create private NCSP verification directory")?;
        let binary = std::path::absolute(work.path().join(name))?;
        let mut input = File::open(host)?.take(MAX_HOST_BYTES + 1);
        let mut copy = File::create_new(&binary)?;
        let mut sha = Sha256::new();
        let mut buffer = vec![0u8; 128 * 1024];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            sha.update(&buffer[..count]);
            copy.write_all(&buffer[..count])?;
        }
        ensure!(input.limit() != 0, "NCSP verifier executable is too large");
        ensure!(
            Hex::encode(sha.finalize()) == expected,
            "NCSP verifier SHA-256 mismatch"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            copy.set_permissions(std::fs::Permissions::from_mode(0o500))?;
        }
        drop(copy);
        Ok(Self { work, binary })
    }

    pub(super) fn command(&self) -> Command {
        let mut cmd = Command::new(&self.binary);
        let dir = self.work.path();
        cmd.env_clear()
            .current_dir(dir)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for var in ["HOME", "TMPDIR", "TMP", "TEMP", "USERPROFILE"] {
            cmd.env(var, dir);
        }
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
        cmd
    }
}

/// The importer may be called from a Tokio worker or a synchronous utility.
/// Keep child I/O and its deadline off the caller's runtime in either case.
pub(super) fn run(cmd: Command, timeout: Duration) -> Result<Vec<u8>> {
    std::thread::Builder::new()
        .name("ncsp-sp1-verify".into())
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(read_verdict(cmd, timeout))
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("NCSP verification thread panicked"))?
}

async fn read_verdict(mut cmd: Command, timeout: Duration) -> Result<Vec<u8>> {
    let mut child = cmd.spawn().context("start pinned NCSP verifier")?;
    let mut output = child
        .stdout
        .take()
        .context("no SP1 output stream")?
        .take(MAX_OUTPUT + 1);
    let result = tokio::time::timeout(timeout, async {
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await?;
        ensure!(output.limit() != 0, "SP1 verdict exceeds 64 KiB");
        let status = child.wait().await?;
        ensure!(status.success(), "SP1 proof verification failed ({status})");
        Ok(bytes)
    })
    .await;
    if !matches!(result, Ok(Ok(_))) {
        // Also reap a verifier that never closes stdout or never exits.
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    match result {
        Ok(verdict) => verdict,
        Err(_) => bail!("SP1 proof verification exceeded its deadline"),
    }
}
