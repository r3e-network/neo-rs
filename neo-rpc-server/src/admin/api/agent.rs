//! An explicitly provisioned machine credential grants a narrow set of MCP
//! operations. It is never a login, signing or general administration token.
use super::{AdminListener, unix_now};
use crate::admin::{
    AdminAccessOptions, AdminError,
    access::{Access, AccessError},
};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Instant;
use subtle::ConstantTimeEq;

// Used only by the dedicated IPv4 loopback socket. A proxy cannot change it.
const LOCAL: Option<IpAddr> = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));

/// Allowed set of tools for one local Agent request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentScope {
    /// Status, transaction inspection, simulations and reconciliation.
    Read,
    /// Read tools plus the bounded controls offered by this process.
    Control,
}

/// Failed Agent admission. The wire adapter supplies a generic error.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentDenied {
    /// Invalid credential.
    Unauthorized,
    /// An IP rule, bearer-token restriction or second factor prevents access.
    Forbidden,
    /// Wait at least this many seconds.
    Limited(u64),
}

/// Independent credential digests and the active access policy.
#[derive(Clone)]
pub struct AgentAccess {
    policy: Access,
    read: [u8; 32],
    control: Option<[u8; 32]>,
}

impl std::fmt::Debug for AgentAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentAccess")
            .field("control_enabled", &self.control.is_some())
            .finish_non_exhaustive()
    }
}

impl AgentAccess {
    /// Load the saved policy, even when the browser console is disabled.
    ///
    /// # Errors
    /// Rejects invalid or reused credentials and unreadable policies.
    pub fn new(
        options: AdminAccessOptions,
        read: &str,
        control: Option<&str>,
        admin: Option<&str>,
    ) -> Result<Self, AdminError> {
        let digest = |value: &str| -> Result<[u8; 32], AdminError> {
            if !(32..=128).contains(&value.len()) || !value.bytes().all(|c| c.is_ascii_graphic()) {
                return Err(AdminError::InsecureConfiguration(
                    "agent tokens must contain 32 to 128 visible ASCII characters without spaces"
                        .into(),
                ));
            }
            Ok(Sha256::digest(value.as_bytes()).into())
        };
        let read = digest(read)?;
        let control = control.map(digest).transpose()?;
        if control.is_some_and(|c| c == read)
            || admin.is_some_and(|s| {
                let a: [u8; 32] = Sha256::digest(s.as_bytes()).into();
                a == read || Some(a) == control
            })
        {
            return Err(AdminError::InsecureConfiguration(
                "use separate tokens for Agent reads, control and Web login".into(),
            ));
        }
        let policy =
            Access::open(options).map_err(|e| AdminError::InsecureConfiguration(e.to_string()))?;
        Ok(Self {
            policy,
            read,
            control,
        })
    }

    /// Use live updates and the same rate budget as a colocated Web console.
    pub fn share_policy(&mut self, listener: &AdminListener) {
        self.policy = listener.auth.access.clone();
        self.policy.attach_agent(self.control.is_some());
    }

    /// Authenticate a single request. No browser session can be minted here.
    ///
    /// # Errors
    /// Returns a minimal decision without exposing credential material.
    pub fn authorize(&self, presented: &str) -> Result<AgentScope, AgentDenied> {
        let now = unix_now();
        self.policy
            .admit(LOCAL, now, Instant::now())
            .map_err(|e| match e {
                AccessError::Throttled(wait) => AgentDenied::Limited(wait),
                _ => AgentDenied::Forbidden,
            })?;
        if !self.allows(AgentScope::Read) {
            return Err(AgentDenied::Forbidden);
        }
        let bytes: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        let read = bool::from(self.read.ct_eq(&bytes));
        let control = self.control.is_some_and(|key| key.ct_eq(&bytes).into());
        let scope = if control {
            AgentScope::Control
        } else if read {
            AgentScope::Read
        } else {
            self.policy.credential_result(LOCAL, false, now);
            return Err(AgentDenied::Unauthorized);
        };
        // Reject a revoked control token even on read methods. Do not
        // treat a known but disabled credential as a failed password.
        if !self.allows(scope) {
            return Err(AgentDenied::Forbidden);
        }
        self.policy.credential_result(LOCAL, true, now);
        Ok(scope)
    }

    /// Recheck IP, ban and bearer policy without spending another rate token.
    #[must_use]
    pub fn allows(&self, scope: AgentScope) -> bool {
        let control = scope == AgentScope::Control;
        (!control || self.control.is_some())
            && self.policy.agent_allowed(LOCAL, unix_now(), control)
    }

    /// Record only the fixed server-side operation name and status.
    pub fn record(&self, action: &'static str, status: u16) {
        self.policy.record(LOCAL, action, status);
    }
}
