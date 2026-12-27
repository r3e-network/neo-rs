//! Durable append-only signing state for production integrations.
//!
//! The journal file itself is a [`JsonlJournal`]; this module adds the fence
//! lock and the replay that rebuilds [`SigningState`] from the events.

use super::error::{SignError, SignErrorCode, SignResult};
use super::state::{BeginCheck, SigningState};
use super::store::{
    BeginSigningOutcome, BeginSigningRequest, PersistedSigningOperation, SigningAuditEvent,
    SigningRequestState, SigningRequestStatus, SigningStore,
};
use super::types::SignResponse;
use async_trait::async_trait;
use neo_primitives::durable_fs::{AppendError, JsonlJournal, OpenError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum JournalEvent {
    Begin {
        request: BeginSigningRequest,
    },
    Complete {
        request_id: String,
        response: SignResponse,
    },
    Fail {
        request_id: String,
        error: SignError,
    },
    Audit {
        record: SigningAuditEvent,
    },
}

#[derive(Debug)]
struct DurableInner {
    journal: JsonlJournal,
    state: SigningState,
}

/// Append-only signing store that synchronizes every state transition before returning.
///
/// A companion process lock is held for the lifetime of the store. If a process exits
/// uncleanly the lock remains, deliberately requiring operator verification before the
/// signer can be restarted. This conservative behavior prevents accidental dual-active
/// use of one signing journal.
#[derive(Debug)]
pub struct DurableSigningStore {
    inner: Arc<Mutex<DurableInner>>,
    lock_path: PathBuf,
    _lock_file: File,
}

impl DurableSigningStore {
    /// Derives the companion lock path without opening either file.
    ///
    /// # Errors
    ///
    /// Returns a storage error if removing the lock on shutdown would
    /// remove the signing journal itself.
    pub fn checked_lock_path(path: impl AsRef<Path>) -> SignResult<PathBuf> {
        let path = path.as_ref();
        let lock = path.with_extension("lock");
        if path == lock.as_path()
            || cfg!(windows) && path.as_os_str().eq_ignore_ascii_case(lock.as_os_str())
        {
            return Err(storage_error(
                "the signing journal must have a different name from its .lock file",
            ));
        }
        Ok(lock)
    }

    /// Opens or creates a durable signing journal and exclusively fences its path.
    pub fn open(path: impl AsRef<Path>) -> SignResult<Self> {
        let path = path.as_ref();
        let lock_path = Self::checked_lock_path(path)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|error| {
                storage_error(format!("failed to create signing state directory: {error}"))
            })?;
        }

        let lock_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .map_err(|error| {
                storage_error(format!(
                    "failed to acquire exclusive signing store fence '{}': {error}; verify no signer process is active before removing a stale fence",
                    lock_path.display()
                ))
            })?;

        let result = Self::open_fenced(path, lock_path.clone(), lock_file);
        if result.is_err() {
            let _ = fs::remove_file(lock_path);
        }
        result
    }

    fn open_fenced(path: &Path, lock_path: PathBuf, lock_file: File) -> SignResult<Self> {
        let mut state = SigningState::default();
        let journal =
            JsonlJournal::open(path, |event| replay_event(&mut state, event)).map_err(|error| {
                match error {
                    OpenError::Io(error) => {
                        storage_error(format!("failed to open signing journal: {error}"))
                    }
                    OpenError::Corrupt { source, .. } => storage_error(format!(
                        "signing journal contains a corrupt event: {source}"
                    )),
                    OpenError::Replay(error) => error,
                    _ => storage_error("failed to open signing journal: unknown open error"),
                }
            })?;

        Ok(Self {
            inner: Arc::new(Mutex::new(DurableInner { journal, state })),
            lock_path,
            _lock_file: lock_file,
        })
    }

    fn append(inner: &mut DurableInner, event: &JournalEvent) -> SignResult<()> {
        inner.journal.append(event).map_err(|error| match error {
            AppendError::Encode(error) => {
                storage_error(format!("failed to encode signing state: {error}"))
            }
            AppendError::Io(error) => {
                storage_error(format!("failed to durably append signing state: {error}"))
            }
            _ => storage_error("failed to append signing state: unknown append error"),
        })?;
        Ok(())
    }
}

impl Drop for DurableSigningStore {
    fn drop(&mut self) {
        let _ = self._lock_file.sync_all();
        let _ = fs::remove_file(&self.lock_path);
    }
}

#[cfg(not(target_arch = "wasm32"))]
async fn run_blocking<T, F>(f: F) -> SignResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> SignResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| storage_error(format!("signing store task failed: {error}")))?
}

#[cfg(target_arch = "wasm32")]
async fn run_blocking<T, F>(f: F) -> SignResult<T>
where
    F: FnOnce() -> SignResult<T>,
{
    f()
}

#[async_trait]
impl SigningStore for DurableSigningStore {
    async fn begin(&self, request: BeginSigningRequest) -> SignResult<BeginSigningOutcome> {
        let inner = Arc::clone(&self.inner);
        run_blocking(move || {
            let mut inner = inner.lock();
            match inner.state.check_begin(&request)? {
                BeginCheck::Existing(outcome) => Ok(outcome),
                BeginCheck::Reserve(plan) => {
                    // The journal record must be durable before memory claims the
                    // reservation, so a crash cannot lose a consumed quota unit.
                    Self::append(
                        &mut inner,
                        &JournalEvent::Begin {
                            request: request.clone(),
                        },
                    )?;
                    inner.state.apply_begin(request, plan);
                    Ok(BeginSigningOutcome::Acquired)
                }
            }
        })
        .await
    }

    async fn status(
        &self,
        request_id: &str,
        provider: &str,
        request_digest: [u8; 32],
    ) -> SignResult<SigningRequestStatus> {
        let inner = Arc::clone(&self.inner);
        let request_id = request_id.to_string();
        let provider = provider.to_string();
        run_blocking(move || {
            inner
                .lock()
                .state
                .status(&request_id, &provider, request_digest)
        })
        .await
    }

    async fn load(&self, request_id: &str) -> SignResult<Option<PersistedSigningOperation>> {
        let inner = Arc::clone(&self.inner);
        let request_id = request_id.to_string();
        run_blocking(move || inner.lock().state.load(&request_id)).await
    }

    async fn complete(&self, request_id: &str, response: SignResponse) -> SignResult<()> {
        let inner = Arc::clone(&self.inner);
        let request_id = request_id.to_string();
        run_blocking(move || {
            let mut inner = inner.lock();
            inner.state.check_completion(&request_id, &response)?;
            Self::append(
                &mut inner,
                &JournalEvent::Complete {
                    request_id: request_id.clone(),
                    response: response.clone(),
                },
            )?;
            inner.state.apply_completion(&request_id, response);
            Ok(())
        })
        .await
    }

    async fn fail(&self, request_id: &str, error: SignError) -> SignResult<()> {
        let inner = Arc::clone(&self.inner);
        let request_id = request_id.to_string();
        run_blocking(move || {
            let mut inner = inner.lock();
            inner.state.check_failure(&request_id)?;
            Self::append(
                &mut inner,
                &JournalEvent::Fail {
                    request_id: request_id.clone(),
                    error: error.clone(),
                },
            )?;
            inner.state.apply_failure(&request_id, error);
            Ok(())
        })
        .await
    }

    async fn append_audit(&self, event: SigningAuditEvent) -> SignResult<()> {
        let inner = Arc::clone(&self.inner);
        run_blocking(move || {
            let mut inner = inner.lock();
            Self::append(&mut inner, &JournalEvent::Audit { record: event })
        })
        .await
    }
}

/// Applies one journaled event to the replayed state.
fn replay_event(state: &mut SigningState, event: JournalEvent) -> SignResult<()> {
    match event {
        JournalEvent::Begin { request } => {
            if request.quota.window_ms <= 0 {
                return Err(storage_error(
                    "signing journal contains an invalid quota window",
                ));
            }
            if state.record(&request.request.request_id).is_some() {
                return Err(storage_error(
                    "signing journal contains a duplicate begin event",
                ));
            }
            let plan = state
                .replay_plan(&request)
                .ok_or_else(|| storage_error("signing journal quota counter overflow"))?;
            state.apply_begin(request, plan);
        }
        JournalEvent::Complete {
            request_id,
            response,
        } => {
            let Some(record) = state.record(&request_id) else {
                return Err(storage_error(
                    "signing journal completes an unknown request",
                ));
            };
            if record.state != SigningRequestState::Pending || !record.response_matches(&response) {
                return Err(storage_error(
                    "signing journal contains a mismatched completion binding",
                ));
            }
            state.apply_completion(&request_id, response);
        }
        JournalEvent::Fail { request_id, error } => {
            let Some(record) = state.record(&request_id) else {
                return Err(storage_error("signing journal fails an unknown request"));
            };
            if record.state != SigningRequestState::Pending {
                return Err(storage_error(
                    "signing journal fails a request that is already in a terminal state",
                ));
            }
            state.apply_failure(&request_id, error);
        }
        JournalEvent::Audit { .. } => {}
    }
    Ok(())
}

fn storage_error(message: impl Into<String>) -> SignError {
    SignError::new(SignErrorCode::StorageFailure, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ALGORITHM_ECDSA_P256_SHA256, AuthenticatedContext, IdempotencyInfo, KeyInfo, KeyRef,
        ProtocolContext, QuotaReservation, SIGNING_SCHEMA_VERSION, SecurityLevel, SignPayload,
        SignPurpose, SignRequest,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write;
    use tempfile::tempdir;

    fn begin_request(id: &str) -> BeginSigningRequest {
        BeginSigningRequest {
            request: SignRequest {
                schema_version: SIGNING_SCHEMA_VERSION,
                request_id: id.to_string(),
                network: 860_833_102,
                purpose: SignPurpose::Transaction,
                key_ref: KeyRef::new("wallet", "key", 2),
                payload: SignPayload::Canonical {
                    encoding: "neo-n3-sign-data-v1".to_string(),
                    bytes: vec![1, 2, 3],
                },
                protocol_context: ProtocolContext {
                    schema_version: SIGNING_SCHEMA_VERSION,
                    protocol: "neo-n3-transaction".to_string(),
                    protocol_version: "1".to_string(),
                    fields: BTreeMap::from([("operation".to_string(), id.to_string())]),
                },
                policy_version: "policy-v1".to_string(),
                deadline_unix_ms: 2_000,
                idempotency: IdempotencyInfo {
                    schema_version: SIGNING_SCHEMA_VERSION,
                    key: format!("idem-{id}"),
                    replay_nonce: format!("nonce-{id}"),
                },
                fee_units: 0,
                quota_units: 1,
                account: Some("account".to_string()),
                targets: BTreeSet::new(),
            },
            context: AuthenticatedContext {
                schema_version: SIGNING_SCHEMA_VERSION,
                principal: "service".to_string(),
                tenant: "node".to_string(),
                authentication_method: "local".to_string(),
                scopes: BTreeSet::from(["sign:transaction".to_string()]),
                claims: BTreeMap::new(),
            },
            request_digest: [7; 32],
            key_info: KeyInfo {
                schema_version: SIGNING_SCHEMA_VERSION,
                key_ref: KeyRef::new("wallet", "key", 2),
                algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
                public_key: vec![2; 33],
                security_level: SecurityLevel::Software,
                enabled: true,
                attributes: BTreeMap::new(),
            },
            quota: QuotaReservation {
                scope: "scope".to_string(),
                units: 1,
                limit: 10,
                window_ms: 10_000,
            },
            now_unix_ms: 1_000,
        }
    }

    fn response(id: &str) -> SignResponse {
        SignResponse {
            schema_version: SIGNING_SCHEMA_VERSION,
            request_id: id.to_string(),
            key_ref: KeyRef::new("wallet", "key", 2),
            algorithm: "ecdsa-p256-sha256".to_string(),
            signature: vec![1; 64],
            signed_digest: SignPayload::Canonical {
                encoding: "neo-n3-sign-data-v1".to_string(),
                bytes: vec![1, 2, 3],
            }
            .signing_digest(),
            request_digest: [7; 32],
            policy_version: "policy-v1".to_string(),
            completed_at_unix_ms: 1_100,
            idempotent_replay: false,
        }
    }

    #[test]
    fn signer_journal_path_cannot_share_the_lock_file() {
        let directory = tempdir().unwrap();
        let parent = directory.path().join("new");
        for name in [
            "signing.lock",
            #[cfg(windows)]
            "signing.LoCk",
        ] {
            let error = DurableSigningStore::open(parent.join(name)).unwrap_err();
            assert_eq!(error.code, SignErrorCode::StorageFailure);
            assert!(error.message.contains(".lock"), "{error}");
            assert!(!parent.exists());
        }
        let journal = parent.join("signing.jsonl");
        let lock = parent.join("signing.lock");
        let store = DurableSigningStore::open(&journal).unwrap();
        assert!(lock.is_file());
        drop(store);
        assert!(!lock.exists());
        assert!(journal.is_file());
    }

    #[tokio::test]
    async fn completed_response_survives_reopen() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("signing.jsonl");
        {
            let store = DurableSigningStore::open(&path).expect("open");
            assert_eq!(
                store.begin(begin_request("one")).await.expect("begin"),
                BeginSigningOutcome::Acquired
            );
            store
                .complete("one", response("one"))
                .await
                .expect("complete");
        }
        let store = DurableSigningStore::open(&path).expect("reopen");
        let cached = store.begin(begin_request("one")).await.expect("cached");
        assert!(matches!(cached, BeginSigningOutcome::Cached(_)));
    }

    #[tokio::test]
    async fn pending_response_remains_unknown_after_reopen() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("signing.jsonl");
        {
            let store = DurableSigningStore::open(&path).expect("open");
            store.begin(begin_request("pending")).await.expect("begin");
        }
        let store = DurableSigningStore::open(&path).expect("reopen");
        assert_eq!(
            store
                .status("pending", "wallet", [7; 32])
                .await
                .expect("persisted status"),
            SigningRequestStatus::Pending
        );
        let mismatch = store
            .status("pending", "other-provider", [7; 32])
            .await
            .expect_err("persisted provider binding must be enforced");
        assert_eq!(mismatch.code, SignErrorCode::IdempotencyConflict);
        let error = store
            .begin(begin_request("pending"))
            .await
            .expect_err("pending must remain fail closed");
        assert_eq!(error.code, SignErrorCode::RequestInProgress);
    }

    #[tokio::test]
    async fn completion_rejects_changed_key_version_binding() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("signing.jsonl");
        let store = DurableSigningStore::open(&path).expect("open");
        store.begin(begin_request("bound")).await.expect("begin");
        let mut changed = response("bound");
        changed.key_ref = KeyRef::new("wallet", "key", 3);
        let error = store
            .complete("bound", changed)
            .await
            .expect_err("completion must retain the exact historical key version");
        assert_eq!(error.code, SignErrorCode::CorruptState);
        assert_eq!(
            store
                .status("bound", "wallet", [7; 32])
                .await
                .expect("pending status"),
            SigningRequestStatus::Pending
        );
    }

    #[tokio::test]
    async fn unterminated_tail_is_truncated_before_next_durable_append() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("signing.jsonl");
        {
            let store = DurableSigningStore::open(&path).expect("open");
            store
                .begin(begin_request("first"))
                .await
                .expect("first begin");
        }
        {
            let mut file = OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("open partial tail");
            file.write_all(b"{\"event\":\"begin\"")
                .expect("write partial tail");
            file.sync_all().expect("sync partial tail");
        }
        {
            let store = DurableSigningStore::open(&path).expect("repair and reopen");
            let loaded = store
                .load("first")
                .await
                .expect("load first")
                .expect("persisted first request");
            assert_eq!(loaded.request.deadline_unix_ms, 2_000);
            assert_eq!(loaded.context.principal, "service");
            store
                .begin(begin_request("second"))
                .await
                .expect("append after repair");
        }
        let bytes = fs::read(&path).expect("read repaired journal");
        assert!(bytes.ends_with(b"\n"));
        // Not the naive filter-count idiom: the workspace has no bytecount dep.
        assert_eq!(
            bytes
                .iter()
                .map(|byte| usize::from(*byte == b'\n'))
                .sum::<usize>(),
            2
        );
        let store = DurableSigningStore::open(&path).expect("repaired journal replays");
        assert!(store.load("first").await.expect("first load").is_some());
        assert!(store.load("second").await.expect("second load").is_some());
    }

    #[tokio::test]
    async fn a_complete_record_without_its_line_break_is_kept() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("signing.jsonl");
        {
            let store = DurableSigningStore::open(&path).expect("open");
            store.begin(begin_request("first")).await.expect("begin");
        }
        // The crash happened after the record was written but before its line break.
        let mut bytes = fs::read(&path).expect("read journal");
        bytes.pop();
        fs::write(&path, bytes).expect("drop the line break");

        let store = DurableSigningStore::open(&path).expect("repair and reopen");
        assert_eq!(
            store
                .status("first", "wallet", [7; 32])
                .await
                .expect("the reserved request stays pending"),
            SigningRequestStatus::Pending
        );
        store
            .complete("first", response("first"))
            .await
            .expect("append after repair");
    }

    #[test]
    fn second_active_store_is_fenced() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("signing.jsonl");
        let _first = DurableSigningStore::open(&path).expect("first");
        let error = DurableSigningStore::open(&path).expect_err("second must fail");
        assert_eq!(error.code, SignErrorCode::StorageFailure);
    }

    #[tokio::test]
    async fn fail_and_replayed_fail_cannot_overwrite_terminal_completed_request() {
        let directory = tempdir().expect("temp dir");
        let path = directory.path().join("signing.jsonl");
        {
            let store = DurableSigningStore::open(&path).expect("open");
            store.begin(begin_request("done")).await.expect("begin");
            store
                .complete("done", response("done"))
                .await
                .expect("complete");

            let err = store
                .fail(
                    "done",
                    SignError::new(SignErrorCode::ProviderFailure, "late failure"),
                )
                .await
                .expect_err("late fail must not overwrite Succeeded state");
            assert_eq!(err.code, SignErrorCode::CorruptState);
            let status = store
                .status("done", "wallet", [7; 32])
                .await
                .expect("status");
            assert!(
                matches!(status, SigningRequestStatus::Succeeded(_)),
                "expected Succeeded status, got {status:?}"
            );
        }

        // Also test journal replay rejecting a forged trailing Fail after Complete.
        {
            let mut file = OpenOptions::new().append(true).open(&path).expect("append");
            let late_fail = JournalEvent::Fail {
                request_id: "done".to_string(),
                error: SignError::new(SignErrorCode::ProviderFailure, "replayed fail"),
            };
            let line = serde_json::to_string(&late_fail).expect("serialize");
            writeln!(file, "{line}").expect("write fail event");
            file.sync_all().expect("sync");
        }
        let err = DurableSigningStore::open(&path)
            .expect_err("journal replay must reject Fail after Complete");
        assert_eq!(err.code, SignErrorCode::StorageFailure);
    }
}
