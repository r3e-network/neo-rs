//! Multi-transport endpoint addressing for Split-Enclave `neo-signer-server`.
//!
//! Unifies:
//! - `tcp://host:port` (TCP mTLS for remote independent HSMs / cross-host signers)
//! - `unix:///path/to/signer.sock` (local Unix Domain Socket for Gramine/Occlum
//!   or co-located sandboxed signer processes; zero TCP exposure)
//! - `vsock://<cid>:<port>` (Linux `AF_VSOCK` for AWS Nitro Enclaves and QEMU
//!   `vhost-vsock` minimal-TCB `< 5MB` `neo-enclave-agent` deployments)
//!
//! Written in 100% safe Rust (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;

use neo_wallets::signing::{SignError, SignErrorCode, SignResult};

/// Well-known `AF_VSOCK` CID representing the parent EC2 host instance.
pub const VSOCK_PARENT_CID: u32 = 3;

/// Supported transport endpoints for connecting to or binding a signer agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SignerEndpoint {
    /// TCP socket endpoint (always wrapped in mutual TLS).
    Tcp(SocketAddr),
    /// Unix Domain Socket path (`unix:///abs/path.sock`).
    Unix(PathBuf),
    /// `AF_VSOCK` endpoint (`vsock://<cid>:<port>` for AWS Nitro Enclaves).
    Vsock {
        /// Context ID (`3` = parent host; enclave uses its assigned CID).
        cid: u32,
        /// Listening port number.
        port: u32,
    },
}

impl SignerEndpoint {
    /// Returns the transport scheme label (`"tcp"`, `"unix"`, or `"vsock"`).
    #[must_use]
    pub const fn scheme(&self) -> &'static str {
        match self {
            Self::Tcp(_) => "tcp",
            Self::Unix(_) => "unix",
            Self::Vsock { .. } => "vsock",
        }
    }

    /// Returns whether this endpoint's native OS transport is available on the
    /// current build target (honestly returns `false` on unsupported OSes).
    #[must_use]
    pub const fn is_supported_on_target(&self) -> bool {
        match self {
            Self::Tcp(_) => true,
            Self::Unix(_) => cfg!(unix),
            Self::Vsock { .. } => cfg!(target_os = "linux"),
        }
    }

    /// Fails closed if the endpoint scheme is unavailable on the current OS.
    pub fn ensure_supported_on_target(&self) -> SignResult<()> {
        if self.is_supported_on_target() {
            return Ok(());
        }
        Err(SignError::new(
            SignErrorCode::CapabilityUnavailable,
            format!(
                "signer transport '{}' ({self}) is not supported on target OS '{}'",
                self.scheme(),
                std::env::consts::OS
            ),
        ))
    }
}

impl fmt::Display for SignerEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "tcp://{addr}"),
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
            Self::Vsock { cid, port } => write!(f, "vsock://{cid}:{port}"),
        }
    }
}

impl FromStr for SignerEndpoint {
    type Err = SignError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        let bad = |msg: String| SignError::new(SignErrorCode::InvalidRequest, msg);

        if let Some(rest) = trimmed.strip_prefix("tcp://") {
            let addr: SocketAddr = rest
                .parse()
                .map_err(|e| bad(format!("invalid tcp signer endpoint '{trimmed}': {e}")))?;
            return Ok(Self::Tcp(addr));
        }
        if let Some(rest) = trimmed.strip_prefix("unix://") {
            if rest.is_empty() {
                return Err(bad("unix:// signer endpoint requires a socket path".into()));
            }
            if rest.contains('\0') {
                return Err(bad("unix:// signer endpoint path contains NUL byte".into()));
            }
            return Ok(Self::Unix(PathBuf::from(rest)));
        }
        if let Some(rest) = trimmed.strip_prefix("vsock://") {
            let (cid_str, port_str) = rest.split_once(':').ok_or_else(|| {
                bad(format!(
                    "invalid vsock signer endpoint '{trimmed}' (expected vsock://<cid>:<port>)"
                ))
            })?;
            let cid: u32 = cid_str
                .parse()
                .map_err(|e| bad(format!("invalid vsock CID '{cid_str}': {e}")))?;
            let port: u32 = port_str
                .parse()
                .map_err(|e| bad(format!("invalid vsock port '{port_str}': {e}")))?;
            if port == 0 {
                return Err(bad("vsock port must be non-zero".into()));
            }
            return Ok(Self::Vsock { cid, port });
        }

        // Backwards-compatible bare SocketAddr parses as TCP.
        let addr: SocketAddr = trimmed.parse().map_err(|_| {
            bad(format!(
                "invalid signer endpoint '{trimmed}' (expected tcp://host:port, unix:///path, or vsock://<cid>:<port>)"
            ))
        })?;
        Ok(Self::Tcp(addr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tcp_unix_and_vsock_endpoints_and_checks_os_support() {
        let tcp: SignerEndpoint = "tcp://127.0.0.1:8443".parse().unwrap();
        assert_eq!(tcp.scheme(), "tcp");
        assert!(tcp.is_supported_on_target());
        assert_eq!(tcp.to_string(), "tcp://127.0.0.1:8443");

        let bare: SignerEndpoint = "127.0.0.1:9443".parse().unwrap();
        assert_eq!(bare.scheme(), "tcp");

        let unix: SignerEndpoint = "unix:///run/neo/signer.sock".parse().unwrap();
        assert_eq!(unix.scheme(), "unix");
        assert_eq!(unix.is_supported_on_target(), cfg!(unix));

        let vsock: SignerEndpoint = "vsock://16:5000".parse().unwrap();
        assert_eq!(
            vsock,
            SignerEndpoint::Vsock {
                cid: 16,
                port: 5000
            }
        );
        assert_eq!(vsock.is_supported_on_target(), cfg!(target_os = "linux"));
        assert_eq!(vsock.to_string(), "vsock://16:5000");

        if !cfg!(target_os = "linux") {
            assert!(vsock.ensure_supported_on_target().is_err());
        }
        assert!("vsock://16:0".parse::<SignerEndpoint>().is_err());
        assert!("unix://".parse::<SignerEndpoint>().is_err());
        assert!("ftp://1.2.3.4:21".parse::<SignerEndpoint>().is_err());
    }
}
