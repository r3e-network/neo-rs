use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

/// Supported HTTP model provider wire protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// OpenAI Chat Completions compatible JSON API.
    OpenAiCompatible,
    /// Anthropic Messages API.
    Anthropic,
    /// Local or remote Ollama `/api/chat` API.
    Ollama,
    /// Nous Research Hermes (OpenAI-compatible endpoint with `<think>`/`<tool_call>` JSON parsing).
    Hermes,
}

/// Validated environment variable name holding a provider credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct CredentialEnv(String);

impl TryFrom<String> for CredentialEnv {
    type Error = ProviderError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl CredentialEnv {
    /// Validates and constructs an uppercase environment variable reference name.
    pub fn new(name: impl Into<String>) -> Result<Self, ProviderError> {
        let name = name.into();
        let valid = !name.is_empty()
            && name.len() <= 128
            && name.chars().all(|character| {
                character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
            })
            && name
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_uppercase() || character == '_');
        if !valid {
            return Err(ProviderError::InvalidConfig(
                "credential_env must be an uppercase environment variable name".to_owned(),
            ));
        }
        Ok(Self(name))
    }

    fn resolve(&self) -> Result<String, ProviderError> {
        std::env::var(&self.0).map_err(|_| ProviderError::MissingCredential(self.0.clone()))
    }

    /// Returns the environment variable name without reading its secret value.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.0
    }
}

/// Circuit breaker thresholds governing consecutive retryable provider failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CircuitBreakerConfig {
    /// Number of consecutive retryable failures before opening the circuit.
    pub failure_threshold: u32,
    /// Duration in milliseconds the circuit stays open before retrying.
    pub open_for_ms: u64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            open_for_ms: 30_000,
        }
    }
}

/// Timeout, concurrency, request/token budget, retry, and circuit-breaker limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeLimits {
    /// Per-attempt request and semaphore acquisition timeout in milliseconds.
    pub request_timeout_ms: u64,
    /// Maximum number of concurrent in-flight provider calls.
    pub max_concurrency: usize,
    /// Maximum total requests permitted per [`Self::budget_window_ms`] window.
    pub request_budget: u64,
    /// Maximum cumulative estimated tokens permitted per [`Self::budget_window_ms`] window.
    pub token_budget: u64,
    /// Sliding budget reset window in milliseconds (`0` enforces a lifetime budget).
    pub budget_window_ms: u64,
    /// Maximum retry attempts after a retryable failure (at most 5).
    pub max_retries: u8,
    /// Linear backoff base in milliseconds between retry attempts.
    pub retry_backoff_ms: u64,
    /// Circuit breaker configuration for consecutive transient errors.
    pub circuit_breaker: CircuitBreakerConfig,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            request_timeout_ms: 15_000,
            max_concurrency: 2,
            request_budget: 100,
            token_budget: 100_000,
            budget_window_ms: 3_600_000,
            max_retries: 2,
            retry_backoff_ms: 100,
            circuit_breaker: CircuitBreakerConfig::default(),
        }
    }
}

/// Upper bound on circuit-breaker open duration (24 hours) so `Instant::checked_add` never overflows.
const MAX_CIRCUIT_BREAKER_OPEN_MS: u64 = 24 * 60 * 60 * 1000;

impl RuntimeLimits {
    fn validate(self) -> Result<Self, ProviderError> {
        if self.request_timeout_ms == 0
            || self.max_concurrency == 0
            || self.request_budget == 0
            || self.token_budget == 0
            || self.circuit_breaker.failure_threshold == 0
            || self.circuit_breaker.open_for_ms == 0
        {
            return Err(ProviderError::InvalidConfig(
                "runtime limits and circuit-breaker values must be non-zero".to_owned(),
            ));
        }
        if self.circuit_breaker.open_for_ms > MAX_CIRCUIT_BREAKER_OPEN_MS {
            return Err(ProviderError::InvalidConfig(format!(
                "circuit_breaker.open_for_ms must not exceed {MAX_CIRCUIT_BREAKER_OPEN_MS}"
            )));
        }
        if self.max_retries > 5 {
            return Err(ProviderError::InvalidConfig(
                "max_retries must not exceed 5".to_owned(),
            ));
        }
        Ok(self)
    }
}

/// Endpoint, model, credential reference, and runtime limits for an HTTP model provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpProviderConfig {
    /// HTTPS provider endpoint URL (or HTTP only for loopback hosts).
    pub endpoint: Url,
    /// Model identifier passed to the provider API.
    pub model: String,
    /// Optional environment variable holding the API bearer token or key.
    pub credential_env: Option<CredentialEnv>,
    /// Execution limits enforced by [`GovernedProvider`].
    pub limits: RuntimeLimits,
}

impl HttpProviderConfig {
    pub(super) fn validate_for(&self, kind: ProviderKind) -> Result<(), ProviderError> {
        self.validate(kind != ProviderKind::Ollama)
    }

    /// Validates model name, endpoint scheme/credentials, required credential ref, and limits.
    pub fn validate(&self, credential_required: bool) -> Result<(), ProviderError> {
        if self.model.trim().is_empty() || self.model.len() > 256 {
            return Err(ProviderError::InvalidConfig(
                "model must be non-empty".to_owned(),
            ));
        }
        if let Some(credential_env) = &self.credential_env {
            CredentialEnv::new(credential_env.name())?;
        }
        if credential_required && self.credential_env.is_none() {
            return Err(ProviderError::InvalidConfig(
                "this provider requires a credential_env reference".to_owned(),
            ));
        }
        if !endpoint_is_allowed(&self.endpoint) {
            return Err(ProviderError::InvalidConfig(
                "endpoint must use HTTPS, except loopback HTTP endpoints".to_owned(),
            ));
        }
        if !self.endpoint.username().is_empty()
            || self.endpoint.password().is_some()
            || self.endpoint.query().is_some()
            || self.endpoint.fragment().is_some()
        {
            return Err(ProviderError::InvalidConfig(
                "endpoint must not embed credentials, query parameters, or fragments".to_owned(),
            ));
        }
        self.limits.validate().map(|_| ())
    }
}

fn endpoint_is_allowed(endpoint: &Url) -> bool {
    match endpoint.scheme() {
        "https" => match endpoint.host() {
            Some(url::Host::Ipv4(v4)) => {
                // Reject link-local / cloud metadata (169.254.0.0/16) even over HTTPS
                // while preserving self-hosted LAN HTTPS endpoints.
                let o = v4.octets();
                !(o[0] == 169 && o[1] == 254)
            }
            Some(url::Host::Ipv6(v6)) => {
                let s = v6.segments();
                let is_link_local = (s[0] & 0xffc0) == 0xfe80;
                let is_aws_imds = s == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
                let mapped_link_local = v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.octets()[0] == 169 && v4.octets()[1] == 254);
                !(is_link_local || is_aws_imds || mapped_link_local)
            }
            Some(url::Host::Domain(domain)) => {
                let lower = domain.trim_end_matches('.').to_ascii_lowercase();
                !matches!(
                    lower.as_str(),
                    "metadata.google.internal"
                        | "metadata.goog"
                        | "instance-data"
                        | "instance-data.ec2.internal"
                )
            }
            None => false,
        },
        "http" => match endpoint.host() {
            Some(url::Host::Ipv4(v4)) => v4.is_loopback(),
            Some(url::Host::Ipv6(v6)) => v6.is_loopback(),
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            None => false,
        },
        _ => false,
    }
}

/// Bounded prompt payload sent to a [`ModelProvider`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRequest {
    /// Fixed system instruction constraining the advisory JSON output format.
    pub system_instruction: String,
    /// Serialized, redacted diagnostic evidence envelope.
    pub evidence_json: String,
    /// Maximum output tokens requested from the model.
    pub max_output_tokens: u32,
}

impl ModelRequest {
    fn estimated_tokens(&self) -> u64 {
        let bytes = self
            .system_instruction
            .len()
            .saturating_add(self.evidence_json.len());
        (bytes as u64).div_ceil(4) + u64::from(self.max_output_tokens)
    }
}

/// Structured response text and optional token usage counts returned by a [`ModelProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelResponse {
    /// Raw completion text returned by the model.
    pub content: String,
    /// Prompt token count reported by the provider, if available.
    pub input_tokens: Option<u64>,
    /// Completion token count reported by the provider, if available.
    pub output_tokens: Option<u64>,
}

/// Asynchronous advisory completion interface implemented by model providers.
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// Submits a redacted diagnostic `request` and returns the raw model response.
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ProviderError>;
}

/// Errors returned when configuring or calling a [`ModelProvider`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderError {
    /// Provider configuration failed validation.
    #[error("provider configuration is invalid: {0}")]
    InvalidConfig(String),
    /// Configured credential environment variable was not set or unreadable.
    #[error("credential environment variable is unavailable: {0}")]
    MissingCredential(String),
    /// Provider request or concurrency acquisition timed out.
    #[error("provider request timed out")]
    Timeout,
    /// Lifetime request or token budget has been exhausted.
    #[error("provider request or token budget is exhausted")]
    BudgetExhausted,
    /// Circuit breaker is open due to consecutive transient failures.
    #[error("provider circuit breaker is open")]
    CircuitOpen,
    /// Underlying HTTP transport or I/O call failed.
    #[error("provider transport failed: {0}")]
    Transport(String),
    /// Provider returned a non-success HTTP status code.
    #[error("provider returned HTTP {status}: {message}")]
    Http {
        /// HTTP status code returned by the provider.
        status: u16,
        /// Truncated response body or fallback description.
        message: String,
    },
    /// Provider response exceeded the size limit or lacked valid structured content.
    #[error("provider response is invalid: {0}")]
    InvalidResponse(String),
}

impl ProviderError {
    fn is_retryable(&self) -> bool {
        matches!(self, Self::Timeout | Self::Transport(_))
            || matches!(self, Self::Http { status, .. } if *status == 429 || *status >= 500)
    }
}

#[derive(Debug, Default)]
struct RuntimeState {
    requests_used: u64,
    tokens_reserved: u64,
    window_started_at: Option<Instant>,
    consecutive_failures: u32,
    open_until: Option<Instant>,
}

/// Wrapper enforcing budgets, concurrency caps, timeouts, retries, and a circuit breaker.
#[derive(Debug)]
pub struct GovernedProvider<P> {
    inner: P,
    limits: RuntimeLimits,
    concurrency: Arc<Semaphore>,
    state: Mutex<RuntimeState>,
}

impl<P> GovernedProvider<P> {
    /// Wraps `inner` with validated [`RuntimeLimits`].
    pub fn new(inner: P, limits: RuntimeLimits) -> Result<Self, ProviderError> {
        let limits = limits.validate()?;
        Ok(Self {
            inner,
            limits,
            concurrency: Arc::new(Semaphore::new(limits.max_concurrency)),
            state: Mutex::new(RuntimeState::default()),
        })
    }

    fn reserve(&self, request: &ModelRequest) -> Result<(), ProviderError> {
        let mut state = self.state.lock();
        let now = Instant::now();
        if state.open_until.is_some_and(|until| until > now) {
            return Err(ProviderError::CircuitOpen);
        }
        if state.open_until.is_some() {
            state.open_until = None;
            state.consecutive_failures = 0;
        }
        if self.limits.budget_window_ms > 0 {
            let window = Duration::from_millis(self.limits.budget_window_ms);
            match state.window_started_at {
                Some(started) if now.duration_since(started) >= window => {
                    state.requests_used = 0;
                    state.tokens_reserved = 0;
                    state.window_started_at = Some(now);
                }
                None => state.window_started_at = Some(now),
                Some(_) => {}
            }
        }
        let tokens = request.estimated_tokens();
        if state.requests_used >= self.limits.request_budget
            || state.tokens_reserved.saturating_add(tokens) > self.limits.token_budget
        {
            return Err(ProviderError::BudgetExhausted);
        }
        state.requests_used += 1;
        state.tokens_reserved += tokens;
        Ok(())
    }

    async fn acquire(&self) -> Result<OwnedSemaphorePermit, ProviderError> {
        self.concurrency
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ProviderError::Transport("concurrency limiter closed".to_owned()))
    }

    fn record_result(&self, result: &Result<ModelResponse, ProviderError>) {
        let mut state = self.state.lock();
        match result {
            Ok(_) => state.consecutive_failures = 0,
            Err(error) if error.is_retryable() => {
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                if state.consecutive_failures >= self.limits.circuit_breaker.failure_threshold {
                    state.open_until = Instant::now()
                        .checked_add(Duration::from_millis(
                            self.limits.circuit_breaker.open_for_ms,
                        ))
                        .or(Some(Instant::now()));
                }
            }
            Err(_) => {}
        }
    }
}

#[async_trait]
impl<P: ModelProvider> ModelProvider for GovernedProvider<P> {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ProviderError> {
        self.reserve(&request)?;
        let _permit = tokio::time::timeout(
            Duration::from_millis(self.limits.request_timeout_ms),
            self.acquire(),
        )
        .await
        .map_err(|_| ProviderError::Timeout)??;
        let mut attempt = 0_u8;
        let result = loop {
            let call = self.inner.complete(request.clone());
            let current = match tokio::time::timeout(
                Duration::from_millis(self.limits.request_timeout_ms),
                call,
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(ProviderError::Timeout),
            };
            if !current.as_ref().is_err_and(ProviderError::is_retryable)
                || attempt >= self.limits.max_retries
            {
                break current;
            }
            attempt += 1;
            // Charge retry attempts against the request/token budget so transient
            // failures cannot multiply provider spend beyond configured caps.
            if let Err(budget_err) = self.reserve(&request) {
                break Err(budget_err);
            }
            let backoff = self
                .limits
                .retry_backoff_ms
                .saturating_mul(u64::from(attempt));
            tokio::time::sleep(Duration::from_millis(backoff)).await;
        };
        self.record_result(&result);
        result
    }
}

/// DNS-time guard blocking cloud metadata / link-local IPs (`169.254.0.0/16`,
/// `fe80::/10`, `fd00:ec2::254`, IPv4-mapped link-local) so DNS rebinding cannot
/// bypass URL-string host checks while still allowing self-hosted LAN endpoints.
#[derive(Debug, Default)]
struct ImdsGuardDnsResolver;

fn is_imds_or_link_local_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 169 && o[1] == 254
        }
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            let is_link_local = (s[0] & 0xffc0) == 0xfe80;
            let is_aws_imds = s == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
            let mapped_link_local = v6
                .to_ipv4_mapped()
                .is_some_and(|v4| v4.octets()[0] == 169 && v4.octets()[1] == 254);
            is_link_local || is_aws_imds || mapped_link_local
        }
    }
}

impl reqwest::dns::Resolve for ImdsGuardDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let mut filtered = Vec::new();
            for addr in addrs {
                if is_imds_or_link_local_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "blocked link-local / metadata IP {} for model endpoint {host}",
                            addr.ip()
                        ),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                filtered.push(addr);
            }
            if filtered.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("DNS returned no addresses for {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(filtered.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

#[derive(Debug)]
struct HttpTransport {
    kind: ProviderKind,
    config: HttpProviderConfig,
    client: reqwest::Client,
}

impl HttpTransport {
    fn new(kind: ProviderKind, config: HttpProviderConfig) -> Result<Self, ProviderError> {
        config.validate_for(kind)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(ImdsGuardDnsResolver))
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_millis(config.limits.request_timeout_ms))
            .build()
            .map_err(|error| ProviderError::InvalidConfig(error.to_string()))?;
        Ok(Self {
            kind,
            config,
            client,
        })
    }

    fn request_headers(&self) -> Result<HeaderMap, ProviderError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(reference) = &self.config.credential_env {
            let credential = zeroize::Zeroizing::new(reference.resolve()?);
            match self.kind {
                ProviderKind::OpenAiCompatible | ProviderKind::Ollama | ProviderKind::Hermes => {
                    let bearer = zeroize::Zeroizing::new(format!("Bearer {}", credential.as_str()));
                    let mut value = HeaderValue::from_str(bearer.as_str()).map_err(|_| {
                        ProviderError::InvalidConfig(
                            "credential contains invalid header bytes".to_owned(),
                        )
                    })?;
                    value.set_sensitive(true);
                    headers.insert(AUTHORIZATION, value);
                }
                ProviderKind::Anthropic => {
                    let mut value = HeaderValue::from_str(credential.as_str()).map_err(|_| {
                        ProviderError::InvalidConfig(
                            "credential contains invalid header bytes".to_owned(),
                        )
                    })?;
                    value.set_sensitive(true);
                    headers.insert("x-api-key", value);
                    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
                }
            }
        }
        Ok(headers)
    }

    fn payload(&self, request: &ModelRequest) -> Value {
        match self.kind {
            ProviderKind::OpenAiCompatible | ProviderKind::Hermes => json!({
                "model": self.config.model,
                "temperature": 0,
                "max_tokens": request.max_output_tokens,
                "response_format": {"type": "json_object"},
                "messages": [
                    {"role": "system", "content": request.system_instruction},
                    {"role": "user", "content": request.evidence_json}
                ]
            }),
            ProviderKind::Anthropic => json!({
                "model": self.config.model,
                "temperature": 0,
                "max_tokens": request.max_output_tokens,
                "system": request.system_instruction,
                "messages": [{"role": "user", "content": request.evidence_json}]
            }),
            ProviderKind::Ollama => json!({
                "model": self.config.model,
                "stream": false,
                "format": "json",
                "options": {"temperature": 0, "num_predict": request.max_output_tokens},
                "messages": [
                    {"role": "system", "content": request.system_instruction},
                    {"role": "user", "content": request.evidence_json}
                ]
            }),
        }
    }

    fn parse_response(&self, value: Value) -> Result<ModelResponse, ProviderError> {
        let (content, input_tokens, output_tokens) = match self.kind {
            ProviderKind::OpenAiCompatible => (
                value
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str),
                value
                    .pointer("/usage/prompt_tokens")
                    .and_then(Value::as_u64),
                value
                    .pointer("/usage/completion_tokens")
                    .and_then(Value::as_u64),
            ),
            ProviderKind::Hermes => (
                value
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str)
                    .map(extract_hermes_json_payload),
                value
                    .pointer("/usage/prompt_tokens")
                    .and_then(Value::as_u64),
                value
                    .pointer("/usage/completion_tokens")
                    .and_then(Value::as_u64),
            ),
            ProviderKind::Anthropic => (
                value.pointer("/content/0/text").and_then(Value::as_str),
                value.pointer("/usage/input_tokens").and_then(Value::as_u64),
                value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64),
            ),
            ProviderKind::Ollama => (
                value.pointer("/message/content").and_then(Value::as_str),
                value.get("prompt_eval_count").and_then(Value::as_u64),
                value.get("eval_count").and_then(Value::as_u64),
            ),
        };
        let content = content.ok_or_else(|| {
            ProviderError::InvalidResponse("missing structured message content".to_owned())
        })?;
        Ok(ModelResponse {
            content: content.to_owned(),
            input_tokens,
            output_tokens,
        })
    }
}

#[async_trait]
impl ModelProvider for HttpTransport {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ProviderError> {
        let response = self
            .client
            .post(self.config.endpoint.clone())
            .headers(self.request_headers()?)
            .json(&self.payload(&request))
            .send()
            .await
            .map_err(|error| ProviderError::Transport(error.to_string()))?;
        let status = response.status();
        let body = read_body_limited(response).await;
        if !status.is_success() {
            let raw_message = body.as_ref().map_or_else(
                |_| "unreadable response".to_owned(),
                |body| String::from_utf8_lossy(body).into_owned(),
            );
            let sanitized = crate::ai_agent::taint::redact_secrets_in_text(&raw_message);
            return Err(ProviderError::Http {
                status: status.as_u16(),
                message: sanitized.chars().take(512).collect(),
            });
        }
        let value: Value = serde_json::from_slice(&body?)
            .map_err(|error| ProviderError::InvalidResponse(error.to_string()))?;
        self.parse_response(value)
    }
}

/// Largest provider response body read into memory, declared or streamed.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Reads a response body of at most [`MAX_RESPONSE_BYTES`] bytes.
///
/// The request timeout bounds time, not size: a provider that answers with an
/// endless body must not be buffered without limit.
async fn read_body_limited(response: reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    let oversized = || {
        ProviderError::InvalidResponse(format!(
            "response body exceeds the {MAX_RESPONSE_BYTES}-byte limit"
        ))
    };
    let mut response = response;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(oversized());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ProviderError::Transport(error.to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(oversized());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

macro_rules! http_provider {
    ($name:ident, $kind:expr, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug)]
        pub struct $name {
            inner: GovernedProvider<HttpTransport>,
        }

        impl $name {
            /// Validates `config` and constructs a governed HTTP model provider.
            pub fn new(config: HttpProviderConfig) -> Result<Self, ProviderError> {
                let limits = config.limits;
                let transport = HttpTransport::new($kind, config)?;
                Ok(Self {
                    inner: GovernedProvider::new(transport, limits)?,
                })
            }
        }

        #[async_trait]
        impl ModelProvider for $name {
            async fn complete(
                &self,
                request: ModelRequest,
            ) -> Result<ModelResponse, ProviderError> {
                self.inner.complete(request).await
            }
        }
    };
}

http_provider!(
    OpenAiCompatibleProvider,
    ProviderKind::OpenAiCompatible,
    "Governed OpenAI-compatible HTTP advisory model provider."
);
http_provider!(
    AnthropicProvider,
    ProviderKind::Anthropic,
    "Governed Anthropic HTTP advisory model provider."
);
/// Strips optional `<think>...</think>` reasoning blocks and unwraps
/// `<tool_call>...</tool_call>` JSON payloads emitted by Nous Hermes models.
#[must_use]
pub fn extract_hermes_json_payload(raw: &str) -> &str {
    let mut trimmed = raw.trim();
    while let Some(start) = trimmed.find("<think>") {
        if let Some(end_rel) = trimmed[start..].find("</think>") {
            let after = start + end_rel + "</think>".len();
            if start == 0 {
                trimmed = trimmed[after..].trim();
                continue;
            }
        }
        break;
    }
    if let Some(tc_start) = trimmed.find("<tool_call>")
        && let Some(tc_end_rel) = trimmed[tc_start..].find("</tool_call>")
    {
        let inner = &trimmed[tc_start + "<tool_call>".len()..tc_start + tc_end_rel];
        return inner.trim();
    }
    trimmed
}

http_provider!(
    OllamaProvider,
    ProviderKind::Ollama,
    "Governed Ollama HTTP advisory model provider."
);
http_provider!(
    HermesProvider,
    ProviderKind::Hermes,
    "Governed Nous Research Hermes HTTP advisory model provider."
);

#[cfg(test)]
mod tests;
