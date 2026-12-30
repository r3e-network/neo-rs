//! Owner-only filesystem permissions for TEE host artifacts.
//!
//! See `docs/tee-fs-acl.md`.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
#[cfg(windows)]
use std::process::Command;

/// Restrict `path` so only the current owner/user can access it.
pub(crate) fn restrict_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    #[cfg(windows)]
    {
        restrict_windows_acl(path)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// Write `data` to `path` atomically with owner-only access.
pub(crate) fn write_owner_only(path: &Path, data: &[u8]) -> io::Result<()> {
    write_owner_only_staged(path, data).map_err(|(_, err)| err)
}

/// Same as [`write_owner_only`], also reporting whether `path` was already
/// replaced before a post-rename failure (such as Unix parent-directory fsync).
pub(crate) fn write_owner_only_staged(path: &Path, data: &[u8]) -> Result<(), (bool, io::Error)> {
    // Write to an exclusively created sibling temp file, fsync it, lock down its
    // permissions/ACL before swapping into place, and remove the temp file on any
    // error so plaintext never lingers or truncates an existing file on failure.
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().map_or_else(
        || "secret".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    static NEXT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (tmp_path, mut file) = loop {
        let seq = NEXT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err((false, err)),
        }
    };
    #[cfg_attr(windows, allow(unused_mut))]
    let mut replaced = false;
    let result = (|| -> io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        restrict_owner_only(&tmp_path)?;
        #[cfg(not(windows))]
        {
            fs::rename(&tmp_path, path)?;
            replaced = true;
            neo_primitives::durable_fs::sync_parent_directory(path)?;
        }
        #[cfg(windows)]
        {
            neo_primitives::durable_fs::replace_file_durable(&tmp_path, path)?;
        }
        Ok(())
    })();
    if let Err(err) = result {
        if !replaced {
            let _ = fs::remove_file(&tmp_path);
        }
        return Err((replaced, err));
    }
    Ok(())
}

#[cfg(windows)]
fn system32_exe(name: &str) -> std::path::PathBuf {
    if let Ok(root) = std::env::var("SystemRoot")
        && !root.trim().is_empty()
    {
        return std::path::PathBuf::from(root).join("System32").join(name);
    }
    std::path::PathBuf::from(name)
}

#[cfg(windows)]
fn current_windows_user() -> io::Result<String> {
    if let Ok(user) = std::env::var("USERNAME")
        && !user.trim().is_empty()
    {
        return Ok(match std::env::var("USERDOMAIN") {
            Ok(domain) if !domain.trim().is_empty() => format!("{domain}\\{user}"),
            _ => user,
        });
    }
    // Service accounts may omit USERNAME; fall back to `whoami.exe`.
    let output = Command::new(system32_exe("whoami.exe")).output()?;
    if output.status.success() {
        let user = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !user.is_empty() {
            return Ok(user);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "unable to determine current Windows user to set owner-only ACLs",
    ))
}

#[cfg(windows)]
fn run_icacls(args: &[&str]) -> io::Result<()> {
    let output = Command::new(system32_exe("icacls.exe"))
        .args(args)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(format!(
            "icacls {} failed: {}",
            args.join(" "),
            stderr.trim()
        )))
    }
}

#[cfg(windows)]
fn restrict_windows_acl(path: &Path) -> io::Result<()> {
    let path_str = path.to_string_lossy();
    let user = current_windows_user()?;
    let grant = if path.is_dir() {
        format!("{user}:(OI)(CI)F")
    } else {
        format!("{user}:F")
    };

    // Ensure the current user has an explicit ACE before stripping inheritance.
    // If inheritance is removed first and grant fails, the file can become
    // permanently inaccessible to this process.
    run_icacls(&[path_str.as_ref(), "/grant:r", &grant])?;
    run_icacls(&[path_str.as_ref(), "/inheritance:r"])?;
    // Re-assert the owner grant after inheritance conversion (explicit ACE set).
    run_icacls(&[path_str.as_ref(), "/grant:r", &grant])?;

    // Remove broad principals via locale-independent well-known SIDs:
    // Everyone (S-1-1-0), BUILTIN\Users (S-1-5-32-545), Authenticated Users (S-1-5-11).
    for sid in ["*S-1-1-0", "*S-1-5-32-545", "*S-1-5-11"] {
        let _ = run_icacls(&[path_str.as_ref(), "/remove:g", sid]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn restrict_owner_only_roundtrip() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("secret.bin");
        write_owner_only(&file, b"tee-secret").expect("write_owner_only");
        assert_eq!(fs::read(&file).unwrap(), b"tee-secret");
        restrict_owner_only(dir.path()).expect("restrict dir");
    }
}
