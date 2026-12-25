//! TokensTracker settings.
//!
//! Configuration for the tokens tracker including enabled standards,
//! database path, and history tracking options.

use serde::Deserialize;
use serde_json::Value;

use neo_primitives::UnhandledExceptionPolicy;

/// Configuration settings for the TokensTracker.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TokensTrackerSettings {
    /// Path to the token balance database.
    pub db_path: String,
    /// Whether to track transfer history (not just balances).
    pub track_history: bool,
    /// Maximum results to return in RPC queries.
    pub max_results: u32,
    /// Network ID this tracker is configured for.
    pub network: u32,
    /// List of enabled tracker standards (e.g., "NEP-11", "NEP-17").
    pub enabled_trackers: Vec<String>,
    /// Policy for handling unhandled exceptions.
    pub exception_policy: UnhandledExceptionPolicy,
    /// Optional sliding window of recent blocks for transfer history (`None`
    /// retains all transfer history). Account balances are always kept.
    pub retention_blocks: Option<u32>,
    /// Optional per-account cap on retained transfer history per direction
    /// (`sent` and `received` capped independently; `None` retains all).
    /// Account balances are always kept.
    pub max_transfers_per_account: Option<u32>,
}

impl Default for TokensTrackerSettings {
    fn default() -> Self {
        Self {
            db_path: "TokensBalanceData".to_string(),
            track_history: true,
            max_results: 1000,
            network: 860_833_102,
            enabled_trackers: Vec::new(),
            exception_policy: UnhandledExceptionPolicy::StopNode,
            retention_blocks: None,
            max_transfers_per_account: None,
        }
    }
}

impl TokensTrackerSettings {
    /// Configures an optional sliding-window retention limit in blocks for transfer history.
    #[must_use]
    pub fn with_retention_blocks(mut self, retention_blocks: Option<u32>) -> Self {
        self.retention_blocks = retention_blocks.filter(|&w| w > 0);
        self
    }

    /// Configures an optional per-account transfer history cap (per direction:
    /// sent and received independently). `Some(0)` disables the cap.
    #[must_use]
    pub fn with_max_transfers_per_account(mut self, limit: Option<u32>) -> Self {
        self.max_transfers_per_account = limit.filter(|&n| n > 0);
        self
    }

    /// Creates settings from a JSON configuration value.
    pub fn from_config(value: &Value) -> Self {
        let section = value.get("PluginConfiguration").unwrap_or(value);
        let mut settings = TokensTrackerSettings::default();

        if let Some(db_path) = section.get("DBPath").and_then(Value::as_str) {
            settings.db_path = db_path.to_string();
        }

        if let Some(track_history) = section
            .get("TrackHistory")
            .and_then(serde_json::Value::as_bool)
        {
            settings.track_history = track_history;
        }

        if let Some(max_results) = section
            .get("MaxResults")
            .and_then(serde_json::Value::as_u64)
        {
            settings.max_results = max_results as u32;
        }

        if let Some(network) = section.get("Network").and_then(serde_json::Value::as_u64) {
            settings.network = network as u32;
        }

        if let Some(trackers) = section.get("EnabledTrackers").and_then(|v| v.as_array()) {
            settings.enabled_trackers = trackers
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(std::string::ToString::to_string)
                .collect();
        }

        if let Some(policy) = section
            .get("UnhandledExceptionPolicy")
            .and_then(|v| v.as_str())
        {
            settings.exception_policy = match policy.to_ascii_lowercase().as_str() {
                "ignore" => UnhandledExceptionPolicy::Ignore,
                "stopplugin" => UnhandledExceptionPolicy::StopPlugin,
                "continue" => UnhandledExceptionPolicy::Continue,
                "terminate" => UnhandledExceptionPolicy::Terminate,
                _ => UnhandledExceptionPolicy::StopNode,
            };
        }

        if let Some(retention) = section
            .get("RetentionBlocks")
            .or_else(|| section.get("retention_blocks"))
            .and_then(serde_json::Value::as_u64)
        {
            settings.retention_blocks = u32::try_from(retention).ok().filter(|&w| w > 0);
        }

        if let Some(limit) = section
            .get("MaxTransfersPerAccount")
            .or_else(|| section.get("max_transfers_per_account"))
            .and_then(serde_json::Value::as_u64)
        {
            settings.max_transfers_per_account = u32::try_from(limit).ok().filter(|&n| n > 0);
        }

        settings
    }

    /// Returns true if NEP-11 tracking is enabled.
    pub fn enabled_nep11(&self) -> bool {
        self.enabled_trackers.iter().any(|s| s == "NEP-11")
    }

    /// Returns true if NEP-17 tracking is enabled.
    pub fn enabled_nep17(&self) -> bool {
        self.enabled_trackers.iter().any(|s| s == "NEP-17")
    }
}
