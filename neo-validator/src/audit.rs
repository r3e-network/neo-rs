//! Append-only security and validation audit records. Secrets and RPC bodies are excluded.

use anyhow::{Context, Result};
use neo_primitives::durable_fs::JsonlJournal;
use neo_primitives::time_provider::unix_millis;
use parking_lot::Mutex;
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub struct AuditLog {
    journal: Arc<Mutex<JsonlJournal>>,
}

impl AuditLog {
    pub fn open(path: &Path) -> Result<Self> {
        let journal = JsonlJournal::create(path)
            .with_context(|| format!("failed to open audit log {}", path.display()))?;
        Ok(Self {
            journal: Arc::new(Mutex::new(journal)),
        })
    }

    pub fn append<T: Serialize>(&self, action: &str, record: &T) -> Result<()> {
        #[derive(Serialize)]
        struct Envelope<'a, T> {
            observed_at_unix_ms: u64,
            action: &'a str,
            record: &'a T,
        }
        let envelope = Envelope {
            observed_at_unix_ms: unix_millis(),
            action,
            record,
        };
        self.journal.lock().append(&envelope)?;
        Ok(())
    }
}
