//! Strict configuration and security-boundary validation.

use anyhow::{Context, Result, bail};
use neo_cryptography::{Crypto, Hex, ct_hash_eq};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use url::Url;

/// Top-level configuration loaded from the validator TOML file.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct ValidatorConfig {
    /// Network magic and protocol configuration settings.
    pub network: NetworkConfig,
    /// Local storage, polling, and execution parameters for the validator.
    pub validator: ValidationConfig,
    /// Upstream configuration for the `neo-cli` reference node.
    pub neo_cli: UpstreamConfig,
    /// Upstream configuration for the `neo-go` reference node.
    pub neo_go: UpstreamConfig,
    /// Authentication tokens, listener bindings, and RPC policy limits.
    pub security: SecurityConfig,
}

/// Network identity and protocol definition overrides.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    /// Expected Neo network magic number.
    pub magic: Option<u32>,
    /// Optional explicit path to the protocol configuration file.
    pub protocol_path: Option<PathBuf>,
}

/// Validator runtime, storage, and block verification settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ValidationConfig {
    /// Directory for the validator's local blockchain and state-root database.
    pub data_path: PathBuf,
    /// File path for the append-only JSONL audit journal.
    pub audit_path: PathBuf,
    /// Interval in milliseconds between upstream tip polling iterations.
    pub poll_interval_ms: u64,
    /// Timeout in milliseconds for individual upstream RPC requests.
    pub rpc_timeout_ms: u64,
    /// Maximum number of blocks verified in a single polling iteration.
    pub max_catch_up_blocks: u32,
    /// Maximum allowed serialized block payload size in bytes.
    pub max_block_bytes: usize,
    /// Whether application execution logs are required from both upstreams.
    pub require_application_logs: bool,
    /// `canonical` (default), `auto`, or fail-closed dual-execution `verify`.
    pub execution_mode: String,
}

impl Default for ValidationConfig {
    fn default() -> Self {
        Self {
            data_path: PathBuf::from("./validator-data"),
            audit_path: PathBuf::from("./validator-audit.jsonl"),
            poll_interval_ms: 500,
            rpc_timeout_ms: 3_000,
            max_catch_up_blocks: 128,
            max_block_bytes: 16 * 1024 * 1024,
            require_application_logs: true,
            execution_mode: "canonical".to_string(),
        }
    }
}

/// Connection, directory, and local proxy settings for a single upstream node.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpstreamConfig {
    /// Filesystem directory containing the upstream node's configuration.
    pub path: PathBuf,
    /// Base HTTP or HTTPS JSON-RPC endpoint URL for the upstream node.
    pub rpc_url: String,
    /// Socket address on which the fail-closed RPC proxy listens for this upstream.
    pub proxy_listen: Option<SocketAddr>,
    /// Environment variable name holding the upstream RPC basic-auth username.
    pub rpc_username_env: Option<String>,
    /// Environment variable name holding the upstream RPC basic-auth password.
    pub rpc_password_env: Option<String>,
}

/// Listener bindings, bearer token digests, and size/method restrictions.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// Loopback socket address for the validator administrative API.
    pub admin_listen: SocketAddr,
    /// Hex-encoded SHA-256 digest of the administrative bearer token.
    pub admin_token_sha256: String,
    /// Hex-encoded SHA-256 digest of the read-only status bearer token.
    pub read_token_sha256: String,
    /// Optional hex-encoded SHA-256 digest of the proxy bearer token.
    pub proxy_token_sha256: Option<String>,
    /// Allowlist of JSON-RPC method names permitted through the RPC proxy.
    pub allowed_methods: BTreeSet<String>,
    /// Maximum HTTP request body size in bytes accepted by proxy and admin listeners.
    pub max_request_body_bytes: usize,
    /// Maximum HTTP response body size in bytes read from upstream nodes.
    pub max_response_body_bytes: usize,
    /// Whether non-loopback proxy listen addresses are permitted.
    pub allow_public_proxy: bool,
    /// Whether non-loopback HTTPS upstream RPC endpoints are permitted.
    pub allow_remote_upstreams: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            admin_listen: SocketAddr::from(([127, 0, 0, 1], 20400)),
            admin_token_sha256: String::new(),
            read_token_sha256: String::new(),
            proxy_token_sha256: None,
            allowed_methods: BTreeSet::new(),
            max_request_body_bytes: 1024 * 1024,
            max_response_body_bytes: 16 * 1024 * 1024,
            allow_public_proxy: false,
            allow_remote_upstreams: false,
        }
    }
}

/// Redacted SHA-256 digest of a bearer authentication token.
#[derive(Clone)]
pub struct TokenDigest([u8; 32]);

impl std::fmt::Debug for TokenDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenDigest(REDACTED)")
    }
}

impl TokenDigest {
    /// Parses a 32-byte hex-encoded SHA-256 token digest for `field`.
    pub fn parse(value: &str, field: &str) -> Result<Self> {
        let bytes = Hex::decode(value).with_context(|| format!("{field} must be hex"))?;
        let array: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("{field} must contain exactly 32 bytes"))?;
        Ok(Self(array))
    }

    /// Computes a [`TokenDigest`] by hashing a raw bearer token string.
    pub fn from_token(token: &str) -> Self {
        Self(Crypto::sha256(token.as_bytes()))
    }

    /// Performs constant-time verification of `presented` against this digest.
    pub fn verify(&self, presented: &str) -> bool {
        ct_hash_eq(&self.0, &Crypto::sha256(presented.as_bytes()))
    }
}

/// Basic-auth credentials loaded from environment variables for an upstream node.
#[derive(Debug, Clone)]
pub struct UpstreamCredentials {
    /// Zeroized basic-auth username.
    pub username: zeroize::Zeroizing<String>,
    /// Zeroized basic-auth password.
    pub password: zeroize::Zeroizing<String>,
}

impl UpstreamConfig {
    /// Resolves optional upstream basic-auth credentials from configured environment variables.
    pub fn credentials(&self) -> Result<Option<UpstreamCredentials>> {
        match (&self.rpc_username_env, &self.rpc_password_env) {
            (None, None) => Ok(None),
            (Some(username_env), Some(password_env)) => {
                for name in [username_env, password_env] {
                    if name.is_empty() || name.contains(['=', '\0']) {
                        bail!("RPC credential environment variable names are invalid");
                    }
                }
                let username = std::env::var(username_env).with_context(|| {
                    format!("RPC username environment variable {username_env} is missing")
                })?;
                let password = std::env::var(password_env).with_context(|| {
                    format!("RPC password environment variable {password_env} is missing")
                })?;
                Ok(Some(UpstreamCredentials {
                    username: zeroize::Zeroizing::new(username),
                    password: zeroize::Zeroizing::new(password),
                }))
            }
            _ => bail!("rpc_username_env and rpc_password_env must be configured together"),
        }
    }

    /// Parses and validates the upstream HTTP(S) URL, rejecting embedded credentials.
    pub fn parsed_url(&self) -> Result<Url> {
        let url = Url::parse(&self.rpc_url).context("invalid upstream rpc_url")?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            bail!("upstream RPC URL must be absolute HTTP(S)");
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("upstream credentials must use environment variables, not rpc_url");
        }
        Ok(url)
    }
}

impl ValidatorConfig {
    /// Loads and validates a [`ValidatorConfig`] from the TOML file at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        use std::io::Read as _;
        const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;
        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if let Ok(meta) = file.metadata()
            && meta.len() > MAX_CONFIG_BYTES as u64
        {
            bail!(
                "validator config {} exceeds maximum {MAX_CONFIG_BYTES} bytes",
                path.display()
            );
        }
        let mut text = String::new();
        file.take((MAX_CONFIG_BYTES + 1) as u64)
            .read_to_string(&mut text)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if text.len() > MAX_CONFIG_BYTES {
            bail!(
                "validator config {} exceeds maximum {MAX_CONFIG_BYTES} bytes",
                path.display()
            );
        }
        let config: Self = toml::from_str(&text).context("invalid validator TOML")?;
        config.validate()?;
        Ok(config)
    }

    /// Validates security boundaries, listeners, credentials, and execution limits.
    pub fn validate(&self) -> Result<()> {
        self.validator
            .execution_mode
            .parse::<neo_system::ExecutionMode>()
            .map_err(anyhow::Error::msg)
            .context("invalid validator.execution_mode")?;
        let Some(_) = self.network.magic else {
            bail!("network.magic is required");
        };
        for (name, upstream) in [("neo_cli", &self.neo_cli), ("neo_go", &self.neo_go)] {
            if upstream.path.as_os_str().is_empty() || !upstream.path.is_dir() {
                bail!("{name}.path must name an existing node directory");
            }
            let url = upstream.parsed_url()?;
            if !url_is_loopback(&url) {
                if !self.security.allow_remote_upstreams {
                    bail!("{name} uses a remote upstream without allow_remote_upstreams");
                }
                if url.scheme() != "https" {
                    bail!("remote upstream {name} must use HTTPS");
                }
            }
            let Some(listen) = upstream.proxy_listen else {
                bail!("{name}.proxy_listen is required");
            };
            if !listen.ip().is_loopback() && !self.security.allow_public_proxy {
                bail!("public {name} proxy requires allow_public_proxy");
            }
            if listen == self.security.admin_listen {
                bail!("proxy and admin listeners must be distinct");
            }
            upstream.credentials()?;
        }
        if self.neo_cli.proxy_listen == self.neo_go.proxy_listen {
            bail!("neo_cli and neo_go proxy listeners must be distinct");
        }
        if !self.security.admin_listen.ip().is_loopback() {
            bail!("security.admin_listen must be loopback");
        }
        let admin_digest =
            TokenDigest::parse(&self.security.admin_token_sha256, "admin_token_sha256")?;
        let read_digest =
            TokenDigest::parse(&self.security.read_token_sha256, "read_token_sha256")?;
        if ct_hash_eq(&admin_digest.0, &read_digest.0) {
            bail!("admin and read tokens must be different");
        }
        if self.security.allow_public_proxy {
            let token = self.security.proxy_token_sha256.as_deref().ok_or_else(|| {
                anyhow::anyhow!("public proxies require security.proxy_token_sha256")
            })?;
            TokenDigest::parse(token, "proxy_token_sha256")?;
        } else if let Some(token) = &self.security.proxy_token_sha256 {
            TokenDigest::parse(token, "proxy_token_sha256")?;
        }
        if self.security.allowed_methods.is_empty()
            || self
                .security
                .allowed_methods
                .iter()
                .any(|method| !valid_method(method))
        {
            bail!("allowed_methods must contain non-empty lowercase RPC method names");
        }
        if !(50..=60_000).contains(&self.validator.poll_interval_ms) {
            bail!("poll_interval_ms must be between 50 and 60000");
        }
        if !(100..=120_000).contains(&self.validator.rpc_timeout_ms) {
            bail!("rpc_timeout_ms must be between 100 and 120000");
        }
        if !(1..=10_000).contains(&self.validator.max_catch_up_blocks) {
            bail!("max_catch_up_blocks must be between 1 and 10000");
        }
        if !self.validator.require_application_logs {
            bail!("strict validation requires require_application_logs = true");
        }
        if self.validator.max_block_bytes < 1_024
            || self.security.max_request_body_bytes < 128
            || self.security.max_response_body_bytes < 128
        {
            bail!("configured byte limits are too small");
        }
        if self.validator.data_path == self.neo_cli.path
            || self.validator.data_path == self.neo_go.path
            || self.validator.data_path.starts_with(&self.neo_cli.path)
            || self.validator.data_path.starts_with(&self.neo_go.path)
        {
            bail!("validator data must be outside both upstream directories");
        }
        if self.validator.audit_path == self.validator.data_path {
            bail!("audit path must not be the validator data directory");
        }
        Ok(())
    }
}

fn valid_method(method: &str) -> bool {
    !method.is_empty()
        && method
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn url_is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_comparison_uses_digest_not_configuration_plaintext() {
        let digest = TokenDigest::from_token("correct horse battery staple");
        assert!(digest.verify("correct horse battery staple"));
        assert!(!digest.verify("correct horse battery staplf"));
    }

    #[test]
    fn non_loopback_admin_is_rejected() {
        let mut config = ValidatorConfig::default();
        config.security.admin_listen = "0.0.0.0:20400".parse().unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn mixed_case_duplicate_admin_and_read_token_digests_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let cli_dir = dir.path().join("cli");
        let go_dir = dir.path().join("go");
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::create_dir_all(&go_dir).unwrap();

        let mut config = ValidatorConfig::default();
        config.network.magic = Some(860_833_102);
        config.neo_cli.path = cli_dir;
        config.neo_cli.rpc_url = "http://127.0.0.1:10332".to_owned();
        config.neo_cli.proxy_listen = Some("127.0.0.1:20332".parse().unwrap());
        config.neo_go.path = go_dir;
        config.neo_go.rpc_url = "http://127.0.0.1:10333".to_owned();
        config.neo_go.proxy_listen = Some("127.0.0.1:20333".parse().unwrap());
        config.validator.data_path = dir.path().join("validator-data");
        config.validator.audit_path = dir.path().join("validator-audit.jsonl");
        config
            .security
            .allowed_methods
            .insert("getblockcount".to_owned());

        let lower = "ab".repeat(32);
        let upper = "AB".repeat(32);
        config.security.admin_token_sha256 = lower;
        config.security.read_token_sha256 = upper;
        assert!(config.validate().is_err());

        config.security.read_token_sha256 = "cd".repeat(32);
        assert!(config.validate().is_ok());
    }
}
