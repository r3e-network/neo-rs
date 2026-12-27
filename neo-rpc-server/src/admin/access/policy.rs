//! Operator-managed console policy. Only this module reads and writes the second factor.

use super::{AccessError, AccessResult};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use zeroize::Zeroizing;

const MAX_FILE_BYTES: u64 = 128 * 1024;
const MAX_NETWORKS: usize = 128;

/// A ceiling for the independent Agent endpoint. No policy grants a
/// credential or opens a listener on its own.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AgentLevel {
    #[default]
    Configured,
    ReadOnly,
    /// Explicit service-account exception while human MFA remains mandatory.
    MfaReadOnly,
    Off,
}

/// The exact same validation runs during startup and before an online policy change.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    pub loopback_only: bool,
    pub allowed_ips: Vec<String>,
    pub denied_ips: Vec<String>,
    pub requests_per_second: u32,
    pub burst: u32,
    pub failures_before_ban: u32,
    pub ban_seconds: u64,
    pub idle_minutes: u64,
    pub lifetime_minutes: u64,
    pub max_sessions: usize,
    pub allow_bearer: bool,
    // Old clients omit this key. Preserve restrictions on such edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) agent_access: Option<AgentLevel>,
    pub otp_for_all_changes: bool,
    pub allow_signing: bool,
    pub allow_model_analysis: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            loopback_only: false,
            allowed_ips: vec![],
            denied_ips: vec![],
            requests_per_second: 30,
            burst: 60,
            failures_before_ban: 10,
            ban_seconds: 600,
            idle_minutes: 30,
            lifetime_minutes: 720,
            max_sessions: 8,
            allow_bearer: true,
            agent_access: None,
            otp_for_all_changes: true,
            allow_signing: false,
            allow_model_analysis: false,
        }
    }
}

pub(super) struct Networks {
    allow: Vec<IpNet>,
    deny: Vec<IpNet>,
    loopback_only: bool,
}

impl Networks {
    pub(super) fn permits(&self, source: Option<IpAddr>) -> bool {
        let Some(ip) = source.map(|ip| ip.to_canonical()) else {
            return !self.loopback_only && self.allow.is_empty() && self.deny.is_empty();
        };
        (!self.loopback_only || ip.is_loopback())
            && !self.deny.iter().any(|net| net.contains(&ip))
            && (self.allow.is_empty() || self.allow.iter().any(|net| net.contains(&ip)))
    }
}

fn parse_networks(entries: &[String]) -> AccessResult<Vec<IpNet>> {
    if entries.len() > MAX_NETWORKS {
        return Err(AccessError::Invalid(
            "at most 128 addresses or networks per list",
        ));
    }
    entries
        .iter()
        .map(|entry| {
            let entry = entry.trim();
            let network = entry
                .parse::<IpAddr>()
                .map(|ip| IpNet::from(ip.to_canonical()))
                .or_else(|_| entry.parse::<IpNet>())
                .map_err(|_| AccessError::Invalid("invalid IP address or CIDR"))?;
            if network.addr() != network.addr().to_canonical() {
                return Err(AccessError::Invalid(
                    "use IPv4 notation for mapped IPv4 networks",
                ));
            }
            if network.addr() != network.network() {
                return Err(AccessError::Invalid(
                    "use a network address without host bits for CIDR rules",
                ));
            }
            Ok(network)
        })
        .collect()
}

impl Policy {
    pub(super) fn validate(&self) -> AccessResult<Networks> {
        if !(1..=10_000).contains(&self.requests_per_second) || !(1..=20_000).contains(&self.burst)
        {
            return Err(AccessError::Invalid(
                "rate must be 1..10000 and burst 1..20000",
            ));
        }
        if !(4..=100).contains(&self.failures_before_ban)
            || !(30..=86_400).contains(&self.ban_seconds)
        {
            return Err(AccessError::Invalid(
                "ban after 4..100 failures for 30..86400 seconds",
            ));
        }
        if !(1..=1440).contains(&self.idle_minutes)
            || !(self.idle_minutes..=1440).contains(&self.lifetime_minutes)
            || !(1..=64).contains(&self.max_sessions)
        {
            return Err(AccessError::Invalid(
                "require 1..64 sessions and 1 <= idle <= lifetime <= 1440 minutes",
            ));
        }
        Ok(Networks {
            loopback_only: self.loopback_only,
            allow: parse_networks(&self.allowed_ips)?,
            deny: parse_networks(&self.denied_ips)?,
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Factor {
    pub secret: Zeroizing<String>,
    pub last_step: u64,
}

impl Factor {
    pub(super) fn totp(&self) -> AccessResult<totp_rs::Totp> {
        let secret = totp_rs::Secret::try_from_base32(self.secret.as_str())
            .map_err(|_| AccessError::Storage)?;
        totp_rs::Builder::new()
            .with_secret(secret)
            .with_skew(1)
            .with_account_name("operator")
            .with_issuer(Some("neo-rs"))
            .build()
            .map_err(|_| AccessError::Storage)
    }

    pub(super) fn verify(&mut self, code: &str, now: u64) -> AccessResult<()> {
        let step = self
            .totp()?
            .check(code, now)
            .filter(|step| *step > self.last_step)
            .ok_or(AccessError::Unauthorized)?;
        self.last_step = step;
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedAccess {
    pub policy: Policy,
    pub factor: Option<Factor>,
}

impl SavedAccess {
    pub(super) fn load(file: Option<&Path>) -> AccessResult<Self> {
        let Some(file) = file else {
            return Ok(Self::default());
        };
        let info = match file.symlink_metadata() {
            Ok(info) => info,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(AccessError::Storage),
        };
        if !info.is_file() || info.len() > MAX_FILE_BYTES {
            return Err(AccessError::Storage);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if info.permissions().mode() & 0o077 != 0 {
                return Err(AccessError::Invalid(
                    "admin policy must have owner-only permissions (0600)",
                ));
            }
        }
        let bytes = Zeroizing::new(std::fs::read(file).map_err(|_| AccessError::Storage)?);
        let value: Self = serde_json::from_slice(&bytes).map_err(|_| AccessError::Storage)?;
        if let Some(factor) = &value.factor {
            factor.totp()?;
        } else if value.policy.allow_signing {
            return Err(AccessError::Invalid(
                "manual signing requires an enrolled authenticator",
            ));
        }
        if value.policy.agent_access == Some(AgentLevel::MfaReadOnly)
            && (value.factor.is_none() || value.policy.allow_bearer)
        {
            return Err(AccessError::Invalid(
                "MFA monitoring requires an authenticator and Web bearer access disabled",
            ));
        }
        Ok(value)
    }

    pub(super) fn persist(&self, file: Option<&Path>) -> AccessResult<()> {
        let Some(file) = file else { return Ok(()) };
        let dir = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            let bytes = Zeroizing::new(serde_json::to_vec(self)?);
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return Err(std::io::Error::other("policy too large"));
            }
            tmp.write_all(&bytes)?;
            tmp.as_file().sync_all()?;
            tmp.persist(file)?;
            #[cfg(unix)]
            std::fs::File::open(dir)?.sync_all()?;
            Ok(())
        };
        write().map_err(|_| AccessError::Storage)
    }
}
