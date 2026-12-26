// Copyright (C) 2015-2025 The Neo Project.
//
// Rust translation of Neo.Plugins.RpcServer.RpcServerSettings and
// RpcServersSettings. Provides JSON configuration deserialisation for the RPC
// server plugin.

use neo_execution::error::CoreResult;
use serde::Deserialize;
use serde::de::{self, Deserializer};
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;
use zeroize::Zeroizing;

/// Policy for handling unhandled exceptions in the RPC server.
///
/// Owned by `neo-primitives` so every plugin-style service shares one policy
/// vocabulary; it is re-exported here because the RPC server settings surface
/// is where operators configure it.
pub(crate) use neo_primitives::UnhandledExceptionPolicy;

fn deserialize_bind_address<'de, D>(deserializer: D) -> Result<IpAddr, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    inner.parse::<IpAddr>().map_err(de::Error::custom)
}

/// Represents a single RPC server configuration block (`RpcServersSettings`).
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct RpcServerConfig {
    /// Neo network magic number.
    #[serde(default = "RpcServerConfig::default_network", alias = "Network")]
    pub network: u32,
    /// IP address the RPC server binds to.
    #[serde(
        default = "RpcServerConfig::default_bind_address",
        alias = "BindAddress",
        deserialize_with = "deserialize_bind_address"
    )]
    pub bind_address: IpAddr,
    /// TCP port the RPC server listens on.
    #[serde(default = "RpcServerConfig::default_port", alias = "Port")]
    pub port: u16,
    /// Path to the PKCS#12 or PEM TLS certificate file.
    #[serde(default, alias = "SslCert")]
    pub ssl_cert: String,
    /// Password for the configured TLS certificate archive.
    #[serde(default, alias = "SslCertPassword")]
    pub ssl_cert_password: Zeroizing<String>,
    /// Paths to trusted client CA certificates for mutual TLS.
    #[serde(default, alias = "TrustedAuthorities")]
    pub trusted_authorities: Vec<String>,
    /// Maximum number of concurrent TCP/TLS connections admitted.
    #[serde(
        default = "RpcServerConfig::default_max_concurrent_connections",
        alias = "MaxConcurrentConnections"
    )]
    pub max_concurrent_connections: usize,
    /// Maximum requests per second per IP (0 disables rate limiting).
    #[serde(
        default = "RpcServerConfig::default_max_requests_per_second",
        alias = "MaxRequestsPerSecond"
    )]
    pub max_requests_per_second: u32,
    /// Burst capacity for the per-IP rate limiter (0 uses `max_requests_per_second`).
    #[serde(
        default = "RpcServerConfig::default_rate_limit_burst",
        alias = "RateLimitBurst"
    )]
    pub rate_limit_burst: u32,
    /// HTTP requests per second admitted per peer IP before authentication
    /// and before the request body is read.
    ///
    /// This is a budget of its own: it is never drawn from the per-method
    /// limiter above, so an admitted call is still charged exactly once, at
    /// its method tier. Unset derives it from `max_requests_per_second` (see
    /// [`RpcServerConfig::admission_rate_limit`]); 0 disables it.
    #[serde(default, alias = "AdmissionRequestsPerSecond")]
    pub admission_requests_per_second: Option<u32>,
    /// Burst capacity of the admission limiter. Unset or 0 uses
    /// `admission_requests_per_second` when that is set, otherwise the
    /// derived default.
    #[serde(default, alias = "AdmissionBurst")]
    pub admission_burst: Option<u32>,
    /// Maximum accepted HTTP request body size in bytes.
    #[serde(
        default = "RpcServerConfig::default_max_request_body_size",
        alias = "MaxRequestBodySize"
    )]
    pub max_request_body_size: usize,
    /// Username required for HTTP Basic authentication (empty disables auth).
    #[serde(default, alias = "RpcUser")]
    pub rpc_user: String,
    /// Password required for HTTP Basic authentication.
    #[serde(default, alias = "RpcPass")]
    pub rpc_pass: Zeroizing<String>,
    /// Whether CORS response headers are enabled.
    #[serde(default = "RpcServerConfig::default_enable_cors", alias = "EnableCors")]
    pub enable_cors: bool,
    /// Allowed CORS origin patterns when [`Self::enable_cors`] is `true`.
    #[serde(default, alias = "AllowOrigins")]
    pub allow_origins: Vec<String>,
    /// Optional IP / CIDR allowlist enforced fail-closed at the HTTP gate
    /// (e.g. `["127.0.0.1", "::1", "10.20.0.0/16"]`). Empty allows all peers.
    #[serde(default, alias = "AllowedIps")]
    pub allowed_ips: Vec<String>,
    /// HTTP keep-alive timeout in seconds (negative disables keep-alive timeout).
    #[serde(
        default = "RpcServerConfig::default_keep_alive_timeout",
        alias = "KeepAliveTimeout"
    )]
    pub keep_alive_timeout: i32,
    /// Timeout in seconds for reading HTTP request headers (`0` disables).
    #[serde(
        default = "RpcServerConfig::default_request_headers_timeout",
        alias = "RequestHeadersTimeout"
    )]
    pub request_headers_timeout: u64,
    /// Seconds allowed for receiving a whole request body, counted from the
    /// end of the headers (0 disables). Progress does not extend it, so it
    /// bounds how long a slowly dribbled body can hold a connection. It
    /// covers the body only, never the execution of the call.
    #[serde(
        default = "RpcServerConfig::default_request_body_timeout",
        alias = "RequestBodyTimeout"
    )]
    pub request_body_timeout: u64,
    /// Seconds a request body may go without receiving any data (0 disables).
    #[serde(
        default = "RpcServerConfig::default_request_body_idle_timeout",
        alias = "RequestBodyIdleTimeout"
    )]
    pub request_body_idle_timeout: u64,
    /// Maximum GAS budget for read-only script invocations (in datoshi).
    #[serde(
        default = "RpcServerConfig::default_max_gas_invocation",
        deserialize_with = "deserialize_gas_value",
        alias = "MaxGasInvoke"
    )]
    pub max_gas_invoke: i64,
    /// Maximum network fee allowed when building or signing wallet transactions (in datoshi).
    #[serde(
        default = "RpcServerConfig::default_max_fee",
        deserialize_with = "deserialize_gas_value",
        alias = "MaxFee"
    )]
    pub max_fee: i64,
    /// Maximum number of items returned per `traverseiterator` RPC call.
    #[serde(
        default = "RpcServerConfig::default_max_iterator_result_items",
        alias = "MaxIteratorResultItems"
    )]
    pub max_iterator_result_items: usize,
    /// Maximum bytes for one invoke stack item or one notification state array.
    #[serde(
        default = "RpcServerConfig::default_max_item_response_size",
        deserialize_with = "deserialize_item_limit",
        alias = "MaxItemResponseSize"
    )]
    pub max_item_response_size: usize,
    /// Total bytes for successful invoke stack items, subject to the local 2 MiB cap.
    #[serde(
        default = "RpcServerConfig::default_invoke_aggregate_size",
        deserialize_with = "deserialize_aggregate_limit",
        alias = "MaxResultStackSize"
    )]
    pub max_result_stack_size: usize,
    /// Total bytes for successful notification states, separately capped at 2 MiB.
    #[serde(
        default = "RpcServerConfig::default_invoke_aggregate_size",
        deserialize_with = "deserialize_aggregate_limit",
        alias = "MaxNotificationsSize"
    )]
    pub max_notifications_size: usize,
    /// Existing per-item bound for verification and diagnostics.
    #[serde(
        default = "RpcServerConfig::default_max_stack_size",
        alias = "MaxStackSize"
    )]
    pub max_stack_size: usize,
    /// RPC method names explicitly disabled on this server instance.
    #[serde(default, alias = "DisabledMethods")]
    pub disabled_methods: Vec<String>,
    /// Whether stateful RPC invocation sessions and iterator traversal are enabled.
    #[serde(default, alias = "SessionEnabled")]
    pub session_enabled: bool,
    /// Idle expiration timeout for invocation sessions in seconds.
    #[serde(
        default = "RpcServerConfig::default_session_expiration_seconds",
        alias = "SessionExpirationTime"
    )]
    pub session_expiration_time: u64,
    /// Number of entries returned per page by `findstorage`.
    #[serde(
        default = "RpcServerConfig::default_find_storage_page_size",
        alias = "FindStoragePageSize"
    )]
    pub find_storage_page_size: usize,
    /// Maximum number of JSON-RPC calls allowed in a single batch request.
    /// Prevents amplification attacks where a single HTTP request bypasses
    /// per-IP rate limiting. Matches Neo v3.11.6 `MaxBatchSize` (default 10).
    #[serde(
        default = "RpcServerConfig::default_max_batch_size",
        alias = "MaxBatchSize"
    )]
    pub max_batch_size: usize,
    /// Directory that `openwallet` paths must resolve under.
    ///
    /// Empty refuses `openwallet` outside unit tests (which fall back to CWD).
    /// Neo-node defaults this to `{storage.path}/wallets` when unset in TOML.
    #[serde(
        default = "RpcServerConfig::default_wallet_directory",
        alias = "WalletDirectory"
    )]
    pub wallet_directory: String,
    /// Maximum concurrent invoke iterator sessions. Must be positive even when disabled.
    #[serde(
        default = "RpcServerConfig::default_max_sessions",
        deserialize_with = "deserialize_max_sessions",
        alias = "MaxSessions"
    )]
    pub max_sessions: usize,
    /// Maximum concurrent invoke iterator sessions owned by a single client
    /// (peer address or connection). Bounds how much of the global pool one
    /// caller can monopolise.
    #[serde(
        default = "RpcServerConfig::default_max_sessions_per_client",
        alias = "MaxSessionsPerClient"
    )]
    pub max_sessions_per_client: usize,
    /// Absolute lifetime of an iterator session in seconds. Activity refreshes
    /// only the idle timeout, never this cap, so iterators cannot be held
    /// indefinitely.
    #[serde(
        default = "RpcServerConfig::default_session_max_lifetime_seconds",
        alias = "SessionMaxLifetime"
    )]
    pub session_max_lifetime_time: u64,
    /// Action taken when an RPC handler panics during execution.
    #[serde(
        default = "RpcServerConfig::default_exception_policy",
        alias = "UnhandledExceptionPolicy"
    )]
    pub exception_policy: UnhandledExceptionPolicy,
    /// Whether read-only invocations may enable VM diagnostics (`useDiagnostic = true`).
    /// Defaults to `false` (`RpcServersSettings.AllowDiagnostic`, Neo v3.11.6).
    #[serde(default, alias = "AllowDiagnostic")]
    pub allow_diagnostic: bool,
    /// Opt-in flag enabling non-standard `experimental_*` RPC methods.
    /// Defaults to `false` so standard builds match C# Neo N3's RPC surface.
    #[serde(default, alias = "EnableExperimentalMethods")]
    pub enable_experimental_methods: bool,
    /// Opt-in flag mounting the `POST /mcp` HTTP route when built with `--features mcp`.
    /// Defaults to `false` so standard nodes expose no agent endpoint.
    #[serde(default, alias = "EnableMcp")]
    pub enable_mcp: bool,
}

impl std::fmt::Debug for RpcServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcServerConfig")
            .field("network", &self.network)
            .field("bind_address", &self.bind_address)
            .field("port", &self.port)
            .field("ssl_cert", &self.ssl_cert)
            .field(
                "ssl_cert_password",
                &if self.ssl_cert_password.as_str().is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field(
                "rpc_user",
                &if self.rpc_user.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field(
                "rpc_pass",
                &if self.rpc_pass.as_str().is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field("enable_cors", &self.enable_cors)
            .field("allow_origins", &self.allow_origins)
            .field("allowed_ips", &self.allowed_ips)
            .finish_non_exhaustive()
    }
}

impl RpcServerConfig {
    const fn default_exception_policy() -> UnhandledExceptionPolicy {
        UnhandledExceptionPolicy::Ignore
    }

    const fn default_network() -> u32 {
        5_195_086
    }

    const fn default_bind_address() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    const fn default_port() -> u16 {
        10332
    }

    const fn default_max_concurrent_connections() -> usize {
        100
    }

    const fn default_max_request_body_size() -> usize {
        5 * 1024 * 1024
    }

    const fn default_max_requests_per_second() -> u32 {
        100
    }

    const fn default_rate_limit_burst() -> u32 {
        200
    }

    const fn default_enable_cors() -> bool {
        // Default closed: open CORS (`*`) with wallet RPCs is an ops footgun.
        false
    }

    const fn default_max_sessions() -> usize {
        100
    }

    const fn default_max_sessions_per_client() -> usize {
        8
    }

    const fn default_session_max_lifetime_seconds() -> u64 {
        300
    }

    const fn default_wallet_directory() -> String {
        String::new()
    }

    const fn default_keep_alive_timeout() -> i32 {
        60
    }

    const fn default_request_headers_timeout() -> u64 {
        15
    }

    // A maximum-size transaction (102,400 bytes) is about 137 KB as a
    // base64 `sendrawtransaction` body, which fits in 120 s at 1.2 KB/s; a
    // body at the default 5 MiB size limit needs about 44 KB/s.
    const fn default_request_body_timeout() -> u64 {
        120
    }

    const fn default_request_body_idle_timeout() -> u64 {
        30
    }

    const fn gas_datoshi_factor() -> i64 {
        100_000_000
    }

    const fn default_max_gas_invocation() -> i64 {
        10 * Self::gas_datoshi_factor()
    }

    const fn default_max_fee() -> i64 {
        (Self::gas_datoshi_factor() as f64 * 0.1) as i64
    }

    const fn default_max_iterator_result_items() -> usize {
        100
    }

    const fn default_max_item_response_size() -> usize {
        neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE
    }

    const fn default_invoke_aggregate_size() -> usize {
        i32::MAX as usize
    }

    const fn default_max_stack_size() -> usize {
        u16::MAX as usize
    }

    const fn default_session_expiration_seconds() -> u64 {
        60
    }

    const fn default_find_storage_page_size() -> usize {
        50
    }

    const fn default_max_batch_size() -> usize {
        10
    }

    /// Headroom of the derived admission budget over the per-method limiter.
    ///
    /// The method tiers together allow 3.3x the configured rate (Cheap x2,
    /// Standard x1, Expensive /5, Write /10), so 4x never binds before a
    /// method tier does for a client that stays within them.
    const ADMISSION_HEADROOM: u32 = 4;

    /// Burst capacity of the per-method rate limiter: an unset burst (`0`)
    /// falls back to `max_requests_per_second`, so the bucket holds at least
    /// one second's worth of requests.
    #[must_use]
    pub const fn effective_rate_limit_burst(&self) -> u32 {
        if self.rate_limit_burst == 0 {
            self.max_requests_per_second
        } else {
            self.rate_limit_burst
        }
    }

    /// Resolved `(requests per second, burst)` of the pre-authentication
    /// admission limiter, or `None` when it is disabled.
    ///
    /// With `admission_requests_per_second` unset the budget is four times
    /// the per-method limiter (rate and effective burst), and is disabled
    /// when that limiter is disabled.
    #[must_use]
    pub fn admission_rate_limit(&self) -> Option<(u32, u32)> {
        let explicit_burst = self.admission_burst.filter(|burst| *burst > 0);
        let (rate, default_burst) = match self.admission_requests_per_second {
            Some(rate) => (rate, rate),
            None => {
                let method_burst = self.effective_rate_limit_burst();
                (
                    self.max_requests_per_second
                        .saturating_mul(Self::ADMISSION_HEADROOM),
                    method_burst.saturating_mul(Self::ADMISSION_HEADROOM),
                )
            }
        };
        (rate > 0).then(|| (rate, explicit_burst.unwrap_or(default_burst)))
    }

    /// Returns [`Self::request_headers_timeout`] as a [`Duration`].
    #[must_use]
    pub const fn request_headers_timeout_duration(&self) -> Duration {
        Duration::from_secs(self.request_headers_timeout)
    }

    /// Deadline for receiving a whole request body, or `None` when disabled.
    #[must_use]
    pub const fn request_body_timeout_duration(&self) -> Option<Duration> {
        if self.request_body_timeout == 0 {
            None
        } else {
            Some(Duration::from_secs(self.request_body_timeout))
        }
    }

    /// Longest pause tolerated while receiving a request body, or `None`
    /// when disabled.
    #[must_use]
    pub const fn request_body_idle_timeout_duration(&self) -> Option<Duration> {
        if self.request_body_idle_timeout == 0 {
            None
        } else {
            Some(Duration::from_secs(self.request_body_idle_timeout))
        }
    }

    /// Returns [`Self::keep_alive_timeout`] as a [`Duration`], or `None` when negative.
    #[must_use]
    pub const fn keep_alive_timeout_duration(&self) -> Option<Duration> {
        if self.keep_alive_timeout < 0 {
            None
        } else {
            Some(Duration::from_secs(self.keep_alive_timeout as u64))
        }
    }

    /// Parses and validates [`Self::allowed_ips`] into CIDR matchers.
    pub fn parsed_allowed_ips(&self) -> Result<Vec<IpCidr>, String> {
        parse_ip_allowlist(&self.allowed_ips)
    }
}

/// Parsed IPv4 or IPv6 address/CIDR entry for RPC peer allowlisting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpCidr {
    /// IPv4 network prefix (`mask` has the top `prefix_len` bits set).
    V4 {
        /// Masked network bits in host byte order.
        network: u32,
        /// Prefix bitmask in host byte order.
        mask: u32,
    },
    /// IPv6 network prefix (`mask` has the top `prefix_len` bits set).
    V6 {
        /// Masked network bits in host byte order.
        network: u128,
        /// Prefix bitmask in host byte order.
        mask: u128,
    },
}

impl IpCidr {
    /// Parses a single IP literal (`127.0.0.1`, `::1`) or CIDR block (`10.0.0.0/8`, `fd00::/8`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("allowed IP/CIDR entry must not be empty".to_string());
        }
        let (addr_str, prefix_opt) = match trimmed.split_once('/') {
            Some((addr, prefix)) => (addr.trim(), Some(prefix.trim())),
            None => (trimmed, None),
        };
        let addr_str = addr_str
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(addr_str);
        let ip: IpAddr = addr_str
            .parse()
            .map_err(|_| format!("invalid IP address '{raw}' in allowed_ips"))?;
        match ip {
            IpAddr::V4(v4) => {
                let prefix = match prefix_opt {
                    None => 32u8,
                    Some(p) => p
                        .parse::<u8>()
                        .ok()
                        .filter(|&bits| bits <= 32)
                        .ok_or_else(|| format!("invalid IPv4 CIDR prefix '{raw}'"))?,
                };
                let mask = if prefix == 0 {
                    0u32
                } else {
                    !0u32 << (32 - prefix)
                };
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                let prefix = match prefix_opt {
                    None => 128u8,
                    Some(p) => p
                        .parse::<u8>()
                        .ok()
                        .filter(|&bits| bits <= 128)
                        .ok_or_else(|| format!("invalid IPv6 CIDR prefix '{raw}'"))?,
                };
                let mask = if prefix == 0 {
                    0u128
                } else {
                    !0u128 << (128 - prefix)
                };
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    /// Returns `true` when `ip` falls inside this address or CIDR block.
    /// IPv4-mapped IPv6 peers (`::ffff:a.b.c.d`) are also checked against IPv4 rules.
    #[must_use]
    pub fn contains(self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == network,
            (Self::V4 { network, mask }, IpAddr::V6(v6)) => v6
                .to_ipv4_mapped()
                .is_some_and(|v4| (u32::from(v4) & mask) == network),
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == network,
            (Self::V6 { .. }, IpAddr::V4(_)) => false,
        }
    }
}

/// Parses a list of IP/CIDR strings into [`IpCidr`] matchers, failing closed on any invalid entry.
pub fn parse_ip_allowlist(entries: &[String]) -> Result<Vec<IpCidr>, String> {
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        parsed.push(IpCidr::parse(entry)?);
    }
    Ok(parsed)
}

/// Returns `true` when `rules` is empty or `ip` matches at least one entry.
#[must_use]
pub fn ip_matches_allowlist(ip: IpAddr, rules: &[IpCidr]) -> bool {
    rules.is_empty() || rules.iter().any(|cidr| cidr.contains(ip))
}

fn deserialize_item_limit<'de, D: Deserializer<'de>>(input: D) -> Result<usize, D::Error> {
    deserialize_rpc_limit(
        input,
        RpcServerConfig::default_max_item_response_size(),
        "invoke size limit",
    )
}

fn deserialize_aggregate_limit<'de, D: Deserializer<'de>>(input: D) -> Result<usize, D::Error> {
    deserialize_rpc_limit(
        input,
        RpcServerConfig::default_invoke_aggregate_size(),
        "invoke size limit",
    )
}

fn deserialize_max_sessions<'de, D: Deserializer<'de>>(input: D) -> Result<usize, D::Error> {
    deserialize_rpc_limit(
        input,
        RpcServerConfig::default_max_sessions(),
        "MaxSessions",
    )
}

// Neo v3.11.6 loads these settings with IConfiguration.GetValue<int>.
// A negative size allows no output. A non-positive session limit is rejected
// only after selecting the network, so an inactive server can still be parsed.
fn deserialize_rpc_limit<'de, D: Deserializer<'de>>(
    input: D,
    default: usize,
    label: &str,
) -> Result<usize, D::Error> {
    let limit = match Value::deserialize(input)? {
        Value::Number(n) => n.as_i64().and_then(|n| i32::try_from(n).ok()),
        Value::String(s) => parse_rpc_limit(s.trim()),
        // JSON configuration sections with no scalar value use the default.
        // The .NET provider represents an empty array as an empty string.
        Value::Null | Value::Object(_) => return Ok(default),
        Value::Array(items) if !items.is_empty() => return Ok(default),
        _ => None,
    }
    .ok_or_else(|| de::Error::custom(format_args!("{label} must be a signed 32-bit integer")))?;
    Ok(limit.max(0) as usize)
}

fn parse_rpc_limit(text: &str) -> Option<i32> {
    // Int32Converter also accepts prefixed hexadecimal two's-complement values.
    fn strip_hex(s: &str) -> Option<&str> {
        s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
    }
    let hex = strip_hex(text)
        .or_else(|| text.strip_prefix('#'))
        .or_else(|| text.strip_prefix("&h"))
        .or_else(|| text.strip_prefix("&H"));
    if let Some(digits) = hex {
        let digits = strip_hex(digits).unwrap_or(digits);
        return u32::from_str_radix(digits, 16).ok().map(|n| n as i32);
    }
    text.trim_end_matches('\0').trim_end().parse().ok()
}

const GAS_UNIT_THRESHOLD: i64 = 1_000;

/// Both gas-denominated fields (`MaxGasInvoke`, `MaxFee`) share one
/// deserializer; values below the GAS unit threshold are scaled to datoshi
/// by [`parse_gas_value`].
fn deserialize_gas_value<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    parse_gas_value(value).map_err(de::Error::custom)
}

fn parse_gas_value(value: Value) -> Result<i64, String> {
    match value {
        Value::Number(number) => parse_gas_number(&number),
        Value::String(text) => parse_gas_string(&text),
        Value::Null => Err("gas value cannot be null".to_string()),
        _ => Err("gas value must be a number or string".to_string()),
    }
}

fn parse_gas_number(number: &serde_json::Number) -> Result<i64, String> {
    if let Some(int_value) = number.as_i64() {
        return apply_gas_threshold(int_value);
    }
    if let Some(uint_value) = number.as_u64() {
        let int_value =
            i64::try_from(uint_value).map_err(|_| "gas value exceeds i64".to_string())?;
        return apply_gas_threshold(int_value);
    }
    let float_value = number
        .as_f64()
        .ok_or_else(|| "gas value must be numeric".to_string())?;
    convert_gas_units(float_value)
}

fn parse_gas_string(text: &str) -> Result<i64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("gas value cannot be empty".to_string());
    }
    if let Ok(int_value) = trimmed.parse::<i64>() {
        return apply_gas_threshold(int_value);
    }
    let float_value = trimmed
        .parse::<f64>()
        .map_err(|_| "gas value must be numeric".to_string())?;
    convert_gas_units(float_value)
}

fn apply_gas_threshold(value: i64) -> Result<i64, String> {
    if value.abs() <= GAS_UNIT_THRESHOLD {
        value
            .checked_mul(RpcServerConfig::gas_datoshi_factor())
            .ok_or_else(|| "gas value overflow".to_string())
    } else {
        Ok(value)
    }
}

fn convert_gas_units(value: f64) -> Result<i64, String> {
    if !value.is_finite() {
        return Err("gas value must be finite".to_string());
    }
    let scaled = value * RpcServerConfig::gas_datoshi_factor() as f64;
    if scaled > i64::MAX as f64 || scaled < i64::MIN as f64 {
        return Err("gas value overflow".to_string());
    }
    Ok(scaled.round() as i64)
}

/// Parsed RPC server plugin settings (mirrors `RpcServerSettings` in C# without global statics).
#[derive(Debug, Clone)]
pub struct RpcServerSettings {
    servers: Vec<RpcServerConfig>,
    exception_policy: UnhandledExceptionPolicy,
}

impl Default for RpcServerConfig {
    fn default() -> Self {
        Self {
            network: Self::default_network(),
            bind_address: Self::default_bind_address(),
            port: Self::default_port(),
            ssl_cert: String::new(),
            ssl_cert_password: Zeroizing::new(String::new()),
            trusted_authorities: Vec::new(),
            max_concurrent_connections: Self::default_max_concurrent_connections(),
            max_requests_per_second: Self::default_max_requests_per_second(),
            rate_limit_burst: Self::default_rate_limit_burst(),
            admission_requests_per_second: None,
            admission_burst: None,
            max_request_body_size: Self::default_max_request_body_size(),
            rpc_user: String::new(),
            rpc_pass: Zeroizing::new(String::new()),
            enable_cors: Self::default_enable_cors(),
            allow_origins: Vec::new(),
            allowed_ips: Vec::new(),
            keep_alive_timeout: Self::default_keep_alive_timeout(),
            request_headers_timeout: Self::default_request_headers_timeout(),
            request_body_timeout: Self::default_request_body_timeout(),
            request_body_idle_timeout: Self::default_request_body_idle_timeout(),
            max_gas_invoke: Self::default_max_gas_invocation(),
            max_fee: Self::default_max_fee(),
            max_iterator_result_items: Self::default_max_iterator_result_items(),
            max_item_response_size: Self::default_max_item_response_size(),
            max_result_stack_size: Self::default_invoke_aggregate_size(),
            max_notifications_size: Self::default_invoke_aggregate_size(),
            max_stack_size: Self::default_max_stack_size(),
            disabled_methods: Vec::new(),
            session_enabled: false,
            session_expiration_time: Self::default_session_expiration_seconds(),
            find_storage_page_size: Self::default_find_storage_page_size(),
            max_batch_size: Self::default_max_batch_size(),
            wallet_directory: Self::default_wallet_directory(),
            max_sessions: Self::default_max_sessions(),
            max_sessions_per_client: Self::default_max_sessions_per_client(),
            session_max_lifetime_time: Self::default_session_max_lifetime_seconds(),
            exception_policy: Self::default_exception_policy(),
            allow_diagnostic: false,
            enable_experimental_methods: false,
            enable_mcp: false,
        }
    }
}

impl RpcServerSettings {
    /// Parses and validates RPC server settings from an optional JSON plugin configuration.
    pub fn parse(config: Option<&Value>) -> CoreResult<Self> {
        let settings = if let Some(value) = config {
            let plugin_configuration = value.get("PluginConfiguration").unwrap_or(value);
            let mut servers: Vec<RpcServerConfig> = match plugin_configuration.get("Servers") {
                None | Some(Value::Null) => vec![RpcServerConfig::default()],
                Some(servers_section) => {
                    serde_json::from_value(servers_section.clone()).map_err(|err| {
                        neo_execution::error::CoreError::invalid_data(format!(
                            "Invalid RpcServer Servers configuration: {err}"
                        ))
                    })?
                }
            };
            let top_policy = match plugin_configuration.get("UnhandledExceptionPolicy") {
                None | Some(Value::Null) => None,
                Some(policy) => Some(serde_json::from_value(policy.clone()).map_err(|err| {
                    neo_execution::error::CoreError::invalid_data(format!(
                        "Invalid UnhandledExceptionPolicy in RpcServer configuration: {err}"
                    ))
                })?),
            };
            if servers.is_empty() {
                servers.push(RpcServerConfig::default());
            }
            if let Some(policy) = top_policy {
                for server in &mut servers {
                    server.exception_policy = policy;
                }
            }
            Self {
                servers,
                exception_policy: top_policy.unwrap_or(UnhandledExceptionPolicy::Ignore),
            }
        } else {
            Self::default()
        };

        // Validate settings early to fail fast on unsupported or insecure combos.
        settings.validate()?;
        Ok(settings)
    }

    fn validate(&self) -> CoreResult<()> {
        for server in &self.servers {
            let _has_auth = !server.rpc_user.trim().is_empty();
            server
                .parsed_allowed_ips()
                .map_err(neo_execution::error::CoreError::invalid_data)?;

            if server.max_requests_per_second == 0 && !server.bind_address.is_loopback() {
                tracing::warn!(
                    target: "neo::rpc",
                    bind_address = %server.bind_address,
                    port = server.port,
                    "RPC rate limiting is disabled (MaxRequestsPerSecond=0) on a non-localhost \
                     bind address; this exposes the node to denial-of-service attacks"
                );
            }
        }
        Ok(())
    }

    /// Returns the configured RPC server entries.
    #[must_use]
    pub fn servers(&self) -> &[RpcServerConfig] {
        &self.servers
    }

    /// Returns the configured unhandled exception policy.
    #[must_use]
    pub const fn exception_policy(&self) -> UnhandledExceptionPolicy {
        self.exception_policy
    }

    /// Returns the server configuration matching `network`, if present.
    #[must_use]
    pub fn server_for_network(&self, network: u32) -> Option<RpcServerConfig> {
        self.servers
            .iter()
            .find(|cfg| cfg.network == network)
            .cloned()
    }
}

impl Default for RpcServerSettings {
    fn default() -> Self {
        Self {
            servers: vec![RpcServerConfig::default()],
            exception_policy: UnhandledExceptionPolicy::Ignore,
        }
    }
}

#[cfg(test)]
mod tests;
