use super::super::rpc_error::RpcError;
use super::super::session::Session;
use super::RpcServer;
use crate::client_identity;
use parking_lot::Mutex;
use std::sync::Arc;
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

    /// Maximum age for an RPC session's pinned MVCC read-only transaction
    /// before its pin is released to prevent MDBX freelist growth (`MAP_FULL`).
    pub const MAX_SNAPSHOT_READ_PIN_AGE: Duration = Duration::from_secs(5);

    /// Removes all invocation sessions whose idle or absolute lifetime has expired
    /// and releases stale MVCC read pins on surviving sessions.
    pub fn purge_expired_sessions(&self) {
        if !self.session_enabled() {
            return;
        }
        let expiration = self.session_expiration();
        let max_lifetime = self.session_max_lifetime();
        self.sessions.retain(|_, (_, session_arc)| {
            let Some(session) = session_arc.try_lock() else {
                // Actively running session; leave it intact until the request finishes.
                return true;
            };
            if session.is_expired(expiration, max_lifetime) {
                return false;
            }
            if session.release_stale_read_pin(Self::MAX_SNAPSHOT_READ_PIN_AGE) {
                tracing::debug!(
                    target: "neo_rpc::session",
                    "released stale MVCC read pin on surviving RPC session"
                );
            }
            true
        });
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
        let client_key = client_key.unwrap_or(client_identity::ANONYMOUS_CLIENT_KEY);
        let max_sessions = self.settings.max_sessions;
        let max_per_client = self
            .settings
            .max_sessions_per_client
            .max(1)
            .min(max_sessions);
        let _insert_guard = self.session_insert_lock.lock();
        let count_for_client = || {
            self.sessions
                .iter()
                .filter(|entry| entry.value().0 == client_key)
                .count()
        };
        let mut purged = false;
        if self.sessions.len() >= max_sessions {
            self.purge_expired_sessions();
            purged = true;
            if self.sessions.len() >= max_sessions {
                return Err(
                    RpcError::access_denied().with_data("State iterator session capacity reached.")
                );
            }
        }
        if count_for_client() >= max_per_client {
            if !purged {
                self.purge_expired_sessions();
            }
            if count_for_client() >= max_per_client {
                return Err(
                    RpcError::access_denied().with_data("State iterator session capacity reached.")
                );
            }
        }
        session.set_client_key(client_key);
        let id = Uuid::new_v4();
        self.sessions
            .insert(id, (client_key.to_owned(), Arc::new(Mutex::new(session))));
        Ok(id)
    }

    /// Runs `func` with exclusive mutable access to the session identified by `id`.
    ///
    /// Lazily removes and rejects expired sessions so hot-path iterator
    /// traversal does not need a full-table `purge_expired_sessions` scan.
    pub fn with_session_mut<F, R>(&self, id: &Uuid, func: F) -> Option<R>
    where
        F: FnOnce(&mut Session) -> R,
    {
        let expiration = self.session_expiration();
        let max_lifetime = self.session_max_lifetime();
        let session_arc = self
            .sessions
            .get(id)
            .map(|entry| Arc::clone(&entry.value().1))?;
        let mut guard = session_arc.lock();
        if guard.is_expired(expiration, max_lifetime) {
            drop(guard);
            self.sessions.remove(id);
            return None;
        }
        Some(func(&mut guard))
    }

    /// Terminates and removes the session identified by `id`, returning `true`
    /// if a non-expired session existed.
    #[must_use]
    pub fn terminate_session(&self, id: &Uuid) -> bool {
        let expiration = self.session_expiration();
        let max_lifetime = self.session_max_lifetime();
        let Some((_, (_, session_arc))) = self.sessions.remove(id) else {
            return false;
        };
        !session_arc.lock().is_expired(expiration, max_lifetime)
    }
}
