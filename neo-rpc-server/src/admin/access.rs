//! Console access. Source policy also applies to legacy programmatic bearer
//! requests. After enrollment an API token alone cannot perform any operation.

mod policy;
mod sessions;
#[cfg(test)]
mod tests;

use super::auth::canonical_source_key;
use super::state::unix_now;
use parking_lot::Mutex;
use policy::{Networks, SavedAccess};
use serde_json::{Value, json};
use sessions::Session;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Instant;

pub(super) use sessions::{Command, Grant, Operation, Proof};
pub(super) type AccessResult<T> = Result<T, AccessError>;

/// Additional opt-in deployment settings for a stateful admin console.
#[derive(Clone, Debug, Default)]
pub struct AdminAccessOptions {
    /// Owner-only file. Holds the policy and, when enrolled, the authenticator seed.
    pub policy_file: Option<PathBuf>,
    /// Browser-facing HTTPS origin behind the explicitly trusted reverse proxy.
    pub public_origin: Option<String>,
    /// Host capability. Operators must separately enable signing after enrollment.
    pub manual_signing: bool,
}

impl AdminAccessOptions {
    /// Check the proxy address and browser origin without loading a token or
    /// reading the policy file as a service installer.
    ///
    /// # Errors
    /// Rejects an unspecified proxy address or an invalid HTTPS origin.
    pub fn validate_proxy(proxy: IpAddr, origin: &str) -> Result<(), super::AdminError> {
        super::state::validate_trusted_proxy(proxy)?;
        normalize_origin(origin)
            .map(|_| ())
            .map_err(|e| super::AdminError::InsecureConfiguration(e.to_string()))
    }

    /// Validate deployment settings without starting a listener.
    ///
    /// # Errors
    /// Rejects invalid proxy/origin combinations and unreadable access policies.
    pub fn validate(
        &self,
        server: &super::state::AdminServerConfig,
    ) -> Result<(), super::AdminError> {
        self.clone().open_for(server).map(|_| ())
    }

    pub(super) fn open_for(
        self,
        server: &super::state::AdminServerConfig,
    ) -> Result<Access, super::AdminError> {
        super::state::validate_admin_config(server)?;
        if self.public_origin.is_some() && server.trusted_proxy.is_none() {
            return Err(super::AdminError::InsecureConfiguration(
                "admin public origin requires a trusted TLS proxy".into(),
            ));
        }
        if self.manual_signing
            && ((!server.bind.is_loopback() || server.trusted_proxy.is_some())
                && self.public_origin.is_none()
                || self.policy_file.is_none()
                || server.token.is_none())
        {
            return Err(super::AdminError::InsecureConfiguration(
                "admin signing requires a persistent token and policy, plus loopback access or a trusted HTTPS proxy".into()));
        }
        Access::open(self).map_err(|e| super::AdminError::InsecureConfiguration(e.to_string()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(super) enum AccessError {
    #[error("invalid login or verification code")]
    Unauthorized,
    #[error("access denied by console policy")]
    Forbidden,
    #[error("sign in to the console to perform this operation")]
    SessionRequired,
    #[error("enter the administrator token again")]
    Confirm,
    #[error("a fresh authenticator code is required")]
    Otp,
    #[error("rate limit reached, retry later")]
    Throttled(u64),
    #[error("could not read or persist the console policy")]
    Storage,
    #[error("{0}")]
    Invalid(&'static str),
}

#[derive(Clone)]
pub(super) struct Access {
    pub options: AdminAccessOptions,
    // The local Agent shares live limits, revocations and audit events
    // with the console, but never receives the administrator credential.
    state: std::sync::Arc<Mutex<Runtime>>,
}

impl std::fmt::Debug for Access {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Access").finish_non_exhaustive()
    }
}

impl Default for Access {
    fn default() -> Self {
        Self::open(AdminAccessOptions::default()).expect("valid in-memory defaults")
    }
}

struct Runtime {
    saved: SavedAccess,
    // Runtime only. None if this console has no colocated Agent listener.
    agent_control: Option<bool>,
    networks: Networks,
    clients: HashMap<Option<IpAddr>, Client>,
    sessions: HashMap<[u8; 32], Session>,
    events: VecDeque<Value>,
}

struct Client {
    at: Instant,
    tokens: f64,
    failures: u32,
    failed_at: u64,
    banned_until: u64,
}

fn normalize_origin(origin: &str) -> AccessResult<String> {
    let invalid = AccessError::Invalid("admin public origin must be a single HTTPS origin");
    let url = url::Url::parse(origin).map_err(|_| invalid)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid);
    }
    Ok(url.origin().ascii_serialization())
}

impl Access {
    pub(super) fn open(mut options: AdminAccessOptions) -> AccessResult<Self> {
        if let Some(origin) = &mut options.public_origin {
            *origin = normalize_origin(origin)?;
        }
        let saved = SavedAccess::load(options.policy_file.as_deref())?;
        let networks = saved.policy.validate()?;
        Ok(Self {
            options,
            state: std::sync::Arc::new(Mutex::new(Runtime {
                saved,
                agent_control: None,
                networks,
                clients: HashMap::new(),
                sessions: HashMap::new(),
                events: VecDeque::new(),
            })),
        })
    }

    /// Bound both work and source tracking. IPv6 rate and failure limits are shared per /64.
    pub(super) fn admit(&self, source: Option<IpAddr>, now: u64, at: Instant) -> AccessResult<()> {
        let mut state = self.state.lock();
        if !state.networks.permits(source) {
            return Err(AccessError::Forbidden);
        }
        let key = source.map(canonical_source_key);
        const MAX_SOURCES: usize = 4096;
        if state.clients.len() >= MAX_SOURCES && !state.clients.contains_key(&key) {
            state.clients.retain(|_, c| {
                c.banned_until > now
                    || at.saturating_duration_since(c.at).as_secs() < 60
                    || (c.failures > 0 && now.saturating_sub(c.failed_at) < 300)
            });
            if state.clients.len() >= MAX_SOURCES {
                return Err(AccessError::Throttled(1));
            }
        }
        let rate = f64::from(state.saved.policy.requests_per_second);
        let burst = f64::from(state.saved.policy.burst);
        let client = state.clients.entry(key).or_insert(Client {
            at,
            tokens: burst,
            failures: 0,
            failed_at: 0,
            banned_until: 0,
        });
        if client.banned_until > now {
            return Err(AccessError::Throttled(client.banned_until - now));
        }
        let elapsed = at.saturating_duration_since(client.at).as_secs_f64();
        client.tokens = (client.tokens + elapsed * rate).min(burst);
        client.at = at;
        if client.tokens < 1.0 {
            return Err(AccessError::Throttled(1));
        }
        client.tokens -= 1.0;
        Ok(())
    }

    #[cfg(feature = "mcp")]
    pub(super) fn attach_agent(&self, control: bool) {
        self.state.lock().agent_control = Some(control);
    }

    /// Revalidate an already admitted automated request after waiting for
    /// a request body or worker, without debiting another rate-limit token.
    #[cfg(any(feature = "mcp", test))]
    pub(super) fn agent_allowed(&self, source: Option<IpAddr>, now: u64, control: bool) -> bool {
        let state = self.state.lock();
        let policy = &state.saved.policy;
        let enrolled = state.saved.factor.is_some();
        let bearer = policy.allow_bearer && !enrolled;
        let permitted = match policy.agent_access.unwrap_or_default() {
            policy::AgentLevel::Configured => bearer,
            policy::AgentLevel::ReadOnly => bearer && !control,
            policy::AgentLevel::MfaReadOnly => enrolled && !policy.allow_bearer && !control,
            policy::AgentLevel::Off => false,
        };
        permitted
            && state.networks.permits(source)
            && state
                .clients
                .get(&source.map(canonical_source_key))
                .is_none_or(|client| client.banned_until <= now)
    }

    pub(super) fn credential_result(&self, source: Option<IpAddr>, accepted: bool, now: u64) {
        let mut state = self.state.lock();
        let limit = state.saved.policy.failures_before_ban;
        let ban = state.saved.policy.ban_seconds;
        let key = source.map(canonical_source_key);
        let Some(client) = state.clients.get_mut(&key) else {
            return;
        };
        if accepted {
            client.failures = 0;
        } else {
            if now.saturating_sub(client.failed_at) >= 300 {
                client.failures = 0;
            }
            client.failed_at = now;
            client.failures = client.failures.saturating_add(1);
            if client.failures >= limit {
                client.banned_until = now.saturating_add(ban);
                client.failures = 0;
                state
                    .sessions
                    .retain(|_, s| Some(canonical_source_key(s.source)) != key);
            }
        }
    }

    /// Only fixed route names, result codes and source addresses enter the journal.
    /// Authentication headers, query strings, bodies and server error text are excluded.
    pub(super) fn record(&self, source: Option<IpAddr>, action: &str, status: u16) {
        let mut state = self.state.lock();
        if state.events.len() >= 256 {
            state.events.pop_front();
        }
        state
            .events
            .push_back(json!({"at":unix_now(),"source":source,"action":action,"status":status}));
        tracing::info!(target: "neo::admin::audit", ?source, action, status, "console operation");
    }
}
