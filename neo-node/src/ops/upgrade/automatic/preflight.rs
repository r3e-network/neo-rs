//! The running child and the candidate must agree that the same arguments
//! are a valid node, with the same storage schema and no missing features.

use super::super::{STORAGE_SCHEMA_VERSION, released_version, run_bounded_command};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// A stable incompatibility needs an operator, not a transient retry.
#[derive(Debug, thiserror::Error)]
pub(super) enum Incompatible {
    #[error("storage schema changed, manual upgrade required")]
    Schema,
    #[error("candidate lacks required feature '{0}'")]
    Feature(String),
}

#[derive(Serialize, Deserialize)]
struct Compatibility {
    version: String,
    storage_schema: u32,
    features: Vec<String>,
}

impl Compatibility {
    fn current() -> Self {
        // Report concrete capabilities, not labels like "default" or "full".
        macro_rules! features {
            ($($name:literal),+ $(,)?) => {{
                let mut enabled = Vec::new();
                $(if cfg!(feature = $name) { enabled.push($name.to_owned()); })+
                enabled
            }};
        }
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            storage_schema: STORAGE_SCHEMA_VERSION,
            features: features!(
                "mdbx",
                "admin",
                "neofs-sync",
                "sqlite-wallet",
                "exex-wasm",
                "mcp",
                "ai-diagnostics",
                "tee",
                "tee-sgx",
                "windows-tpm",
                "tss",
                "signclient-grpc",
                "hsm",
                "hsm-ledger",
                "hsm-pkcs11",
                "profiling",
                "profiling-full",
            ),
        }
    }

    fn check(&self, expected: &str) -> Result<()> {
        ensure!(
            self.version == expected,
            "candidate version changed during preflight"
        );
        ensure!(
            self.storage_schema == STORAGE_SCHEMA_VERSION,
            Incompatible::Schema
        );
        for name in Self::current().features {
            if !self.features.contains(&name) {
                return Err(Incompatible::Feature(name).into());
            }
        }
        Ok(())
    }
}

/// Only printed when --autoupgrade and --check-config are both present.
/// Do not echo configuration values, command-line arguments or environment.
pub(crate) fn print_compatibility() -> Result<()> {
    println!("{}", serde_json::to_string(&Compatibility::current())?);
    Ok(())
}

pub(super) fn candidate(path: &Path, tag: &str, launch_args: &[OsString]) -> Result<()> {
    let version = run_bounded_command(path, &[OsStr::new("--version")])?;
    ensure!(version.status.success(), "candidate failed --version");
    let expected = released_version(tag, std::str::from_utf8(&version.stdout)?)?;
    // Prepend the root switch so both flat CLI and 'run' retain their own
    // original arguments, including the opt-in that the next child must parse.
    let mut args = Vec::with_capacity(launch_args.len() + 1);
    args.push(OsStr::new("--check-config"));
    args.extend(launch_args.iter().map(OsString::as_os_str));
    let check = run_bounded_command(path, &args)?;
    ensure!(
        check.status.success(),
        "candidate failed --check-config ({})",
        check.status
    );
    let report: Compatibility = serde_json::from_slice(&check.stdout)
        .context("candidate did not return a compatibility report")?;
    report.check(expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compatible_reports_can_advance() {
        let mut report = Compatibility::current();
        let version = report.version.clone();
        report.check(&version).unwrap();
        assert!(!report.check("unrelated").unwrap_err().is::<Incompatible>());
        report.storage_schema += 1;
        assert!(report.check(&version).unwrap_err().is::<Incompatible>());
        report.storage_schema -= 1;
        report.features.push("new-optional-capability".into());
        report.check(&version).unwrap();
        if report.features.len() > 1 {
            report.features.remove(0);
            assert!(report.check(&version).unwrap_err().is::<Incompatible>());
        }
    }
}
