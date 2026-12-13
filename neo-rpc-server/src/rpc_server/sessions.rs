use super::super::rpc_error::RpcError;
use super::super::session::Session;
use super::RpcServer;
use crate::client_identity;
use std::time::Duration;
use uuid::Uuid;

impl RpcServer {
    pub(super) const fn session_expiration(&self) -> Duration {
        Duration::from_secs(self.settings.session_expiration_time)
    }

    /// Absolute session lifetime. Never shorter than the idle timeout so a
    /// configuration mistake cannot expire sessions before they idle out.
    pub(super) fn session_max_lifetime(&self) -> Duration {
        let idle = self.settings.session_expiration_time.max(1);
        let configured = self.settings.session_max_lifetime_time.max(1);
        Duration::from_secs(configured.max(idle))
    }

    /// Returns `true` if iterator invocation sessions are enabled.
    #[must_use]
    pub const fn session_enabled(&self) -> bool {
        self.settings.session_enabled
    }

    /// Removes all invocation sessions whose idle or absolute lifetime has expired.
    pub fn purge_expired_sessions(&self) {
        if !self.session_enabled() {
            return;
        }
        let expiration = self.session_expiration();
        let max_lifetime = self.session_max_lifetime();
        let mut guard = self.sessions.lock();
        guard.retain(|_, session| !session.is_expired(expiration, max_lifetime));
    }

    /// Stores a session attributed to the client serving the current request.
    pub fn store_session(&self, session: Session) -> Result<Uuid, RpcError> {
        let client_key = client_identity::current_client_key();
        self.store_session_for_client(session, client_key.as_deref())
    }

    /// Stores a session for an explicit client identity.
    ///
    /// Enforces both the global session pool limit and the per-client quota so
    /// one caller cannot monopolise iterator sessions.
    pub fn store_session_for_client(
        &self,
        mut session: Session,
        client_key: Option<&str>,
    ) -> Result<Uuid, RpcError> {
        self.purge_expired_sessions();
        let client_key = client_key.unwrap_or(client_identity::ANONYMOUS_CLIENT_KEY);
        let max_sessions = self.settings.max_sessions.max(1);
        let max_per_client = self
            .settings
            .max_sessions_per_client
            .max(1)
            .min(max_sessions);
        let mut guard = self.sessions.lock();
        if guard.len() >= max_sessions {
            return Err(
                RpcError::access_denied().with_data("State iterator session capacity reached.")
            );
        }
        let client_sessions = guard
            .values()
            .filter(|existing| existing.client_key() == Some(client_key))
            .count();
        if client_sessions >= max_per_client {
            return Err(
                RpcError::access_denied().with_data("State iterator session capacity reached.")
            );
        }
        session.set_client_key(client_key);
        let id = Uuid::new_v4();
        guard.insert(id, session);
        Ok(id)
    }

    /// Runs `func` with exclusive mutable access to the session identified by `id`.
    pub fn with_session_mut<F, R>(&self, id: &Uuid, func: F) -> Option<R>
    where
        F: FnOnce(&mut Session) -> R,
    {
        let mut guard = self.sessions.lock();
        guard.get_mut(id).map(func)
    }

    /// Terminates and removes the session identified by `id`, returning `true` if it existed.
    #[must_use]
    pub fn terminate_session(&self, id: &Uuid) -> bool {
        self.sessions.lock().remove(id).is_some()
    }
}
