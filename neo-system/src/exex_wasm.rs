//! Sandboxed, fuel-metered WebAssembly ExEx plugin host (`wasmi`).
//!
//! Runs third-party execution extensions (indexers, telemetry hooks, alert
//! filters) against committed block summaries with strict capability isolation:
//!
//! - Zero WASI filesystem, network, clock, or environment imports are exposed.
//! - Every invocation runs under a deterministic `wasmi` fuel budget so
//!   infinite loops trap cleanly instead of stalling the ExEx consumer.
//! - Linear memory growth is hard-capped via [`wasmi::StoreLimitsBuilder`].
//! - Plugins can only emit bounded UTF-8 log messages through `neo_exex::log`
//!   (capped at [`MAX_PLUGIN_LOG_BYTES`] bytes per message and
//!   [`MAX_PLUGIN_LOGS_PER_EVENT`] messages per event).

use neo_primitives::UInt256;
use std::collections::VecDeque;
use thiserror::Error;
use wasmi::{Caller, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};

/// Maximum accepted raw `.wasm` module size (4 MiB).
pub const MAX_PLUGIN_MODULE_BYTES: usize = 4 * 1024 * 1024;

/// Default deterministic instruction fuel granted per committed block event.
pub const DEFAULT_PLUGIN_FUEL_LIMIT: u64 = 500_000;

/// Default maximum linear memory allowed per plugin instance (4 MiB).
pub const DEFAULT_PLUGIN_MAX_MEMORY_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum table elements allowed per plugin instance (blocks huge `(table N funcref)` OOM).
pub const DEFAULT_PLUGIN_MAX_TABLE_ELEMENTS: usize = 10_000;

/// Maximum UTF-8 bytes allowed per `neo_exex::log(ptr, len)` call.
pub const MAX_PLUGIN_LOG_BYTES: usize = 4096;

/// Maximum log records retained per single event invocation.
pub const MAX_PLUGIN_LOGS_PER_EVENT: usize = 64;

/// Resource limits enforced on every sandboxed WASM ExEx plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WasmExExConfig {
    /// Maximum `wasmi` fuel units consumed per `on_commit` invocation.
    pub fuel_limit: u64,
    /// Hard cap on linear memory growth in bytes.
    pub max_memory_bytes: usize,
    /// Hard cap on WebAssembly table elements per instance.
    pub max_table_elements: usize,
    /// Maximum accepted `.wasm` module size in bytes.
    pub max_module_bytes: usize,
}

impl Default for WasmExExConfig {
    fn default() -> Self {
        Self {
            fuel_limit: DEFAULT_PLUGIN_FUEL_LIMIT,
            max_memory_bytes: DEFAULT_PLUGIN_MAX_MEMORY_BYTES,
            max_table_elements: DEFAULT_PLUGIN_MAX_TABLE_ELEMENTS,
            max_module_bytes: MAX_PLUGIN_MODULE_BYTES,
        }
    }
}

/// Immutable committed-block summary delivered to a sandboxed ExEx plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExExCommitEvent {
    /// Committed block height.
    pub height: u32,
    /// Committed block hash.
    pub block_hash: UInt256,
    /// Number of transactions included in the block.
    pub tx_count: u32,
    /// Number of storage mutations persisted by the block.
    pub storage_writes: u32,
    /// Block timestamp in Unix milliseconds.
    pub timestamp_ms: u64,
}

/// Output captured from a single plugin invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInvocationOutput {
    /// Return status reported by the plugin's `on_commit` export (`0` = ok).
    pub status: i32,
    /// Bounded UTF-8 log lines emitted via `neo_exex::log`.
    pub logs: Vec<String>,
    /// Exact fuel consumed during this invocation.
    pub fuel_consumed: u64,
}

/// Errors produced while loading or executing a sandboxed WASM ExEx plugin.
#[derive(Debug, Error)]
pub enum WasmExExError {
    /// Module exceeded configured byte limit.
    #[error("plugin module size {actual} exceeds limit {limit}")]
    ModuleTooLarge {
        /// Actual module byte size.
        actual: usize,
        /// Configured maximum module byte size.
        limit: usize,
    },
    /// Module failed validation or compilation.
    #[error("failed to compile WASM plugin: {0}")]
    Compile(String),
    /// Module failed instantiation (missing import, memory cap exceeded, etc.).
    #[error("failed to instantiate WASM plugin: {0}")]
    Instantiate(String),
    /// Required `on_commit(i64, i32, i32, i64) -> i32` export is missing.
    #[error("missing required export `on_commit(i64, i32, i32, i64) -> i32`")]
    MissingOnCommitExport,
    /// Plugin trapped during execution (e.g. fuel exhausted, OOB, unreachable).
    #[error("WASM plugin trapped: {0}")]
    Trap(String),
}

struct HostState {
    limits: StoreLimits,
    logs: VecDeque<String>,
}

/// Pure-Rust capability-isolated WebAssembly ExEx plugin host.
pub struct WasmExExHost {
    config: WasmExExConfig,
    engine: Engine,
    module: Module,
    linker: Linker<HostState>,
}

impl std::fmt::Debug for WasmExExHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmExExHost")
            .field("config", &self.config)
            .finish()
    }
}

impl WasmExExHost {
    /// Compiles and validates a raw `.wasm` (or WAT when `wasmi/wat` is active)
    /// ExEx plugin module under `config`.
    pub fn from_bytes(wasm_bytes: &[u8], config: WasmExExConfig) -> Result<Self, WasmExExError> {
        if wasm_bytes.len() > config.max_module_bytes {
            return Err(WasmExExError::ModuleTooLarge {
                actual: wasm_bytes.len(),
                limit: config.max_module_bytes,
            });
        }
        let mut engine_cfg = wasmi::Config::default();
        engine_cfg.consume_fuel(true);
        let engine = Engine::new(&engine_cfg);
        let module =
            Module::new(&engine, wasm_bytes).map_err(|e| WasmExExError::Compile(e.to_string()))?;

        let mut linker = Linker::<HostState>::new(&engine);
        // Only expose a single bounded read-only logging import; zero FS/net/clock.
        linker
            .func_wrap(
                "neo_exex",
                "log",
                |mut caller: Caller<'_, HostState>, ptr: u32, len: u32| {
                    let byte_len = (len as usize).min(MAX_PLUGIN_LOG_BYTES);
                    if caller.data().logs.len() >= MAX_PLUGIN_LOGS_PER_EVENT {
                        return;
                    }
                    let Some(mem) = caller
                        .get_export("memory")
                        .and_then(wasmi::Extern::into_memory)
                    else {
                        return;
                    };
                    let mut buf = vec![0u8; byte_len];
                    if mem.read(&caller, ptr as usize, &mut buf).is_ok() {
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        caller.data_mut().logs.push_back(line);
                    }
                },
            )
            .map_err(|e| WasmExExError::Compile(e.to_string()))?;

        Ok(Self {
            config,
            engine,
            module,
            linker,
        })
    }

    /// Runs the plugin's `on_commit` export on a fresh fuel-metered store.
    ///
    /// Using a fresh store per event prevents cross-block memory leaks and
    /// guarantees strict determinism and isolation on plugin traps.
    pub fn dispatch_commit(
        &self,
        event: &ExExCommitEvent,
    ) -> Result<PluginInvocationOutput, WasmExExError> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(self.config.max_memory_bytes)
            .table_elements(self.config.max_table_elements)
            .tables(2)
            .instances(1)
            .memories(1)
            .build();
        let state = HostState {
            limits,
            logs: VecDeque::new(),
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(self.config.fuel_limit)
            .map_err(|e| WasmExExError::Instantiate(e.to_string()))?;

        let instance = self
            .linker
            .instantiate_and_start(&mut store, &self.module)
            .map_err(|e| WasmExExError::Instantiate(e.to_string()))?;

        let on_commit: TypedFunc<(i64, i32, i32, i64), i32> = instance
            .get_typed_func(&store, "on_commit")
            .map_err(|_| WasmExExError::MissingOnCommitExport)?;

        let status = on_commit
            .call(
                &mut store,
                (
                    i64::from(event.height),
                    event.tx_count as i32,
                    event.storage_writes as i32,
                    event.timestamp_ms as i64,
                ),
            )
            .map_err(|e| WasmExExError::Trap(e.to_string()))?;

        let remaining = store.get_fuel().unwrap_or(0);
        let fuel_consumed = self.config.fuel_limit.saturating_sub(remaining);
        let logs = store.into_data().logs.into_iter().collect();

        Ok(PluginInvocationOutput {
            status,
            logs,
            fuel_consumed,
        })
    }

    /// Loads, validates, and compiles a `.wasm` ExEx plugin file from disk.
    pub fn from_file(
        path: impl AsRef<std::path::Path>,
        config: WasmExExConfig,
    ) -> Result<Self, WasmExExError> {
        let meta = std::fs::metadata(path.as_ref())
            .map_err(|e| WasmExExError::Compile(format!("stat plugin: {e}")))?;
        if meta.len() > config.max_module_bytes as u64 {
            return Err(WasmExExError::ModuleTooLarge {
                actual: meta.len() as usize,
                limit: config.max_module_bytes,
            });
        }
        let bytes = std::fs::read(path.as_ref())
            .map_err(|e| WasmExExError::Compile(format!("read plugin: {e}")))?;
        Self::from_bytes(&bytes, config)
    }
}

/// Fault-isolated registry that fans out committed-block events to one or more
/// sandboxed [`WasmExExHost`] plugins without letting any plugin panic or trap
/// disrupt peer plugins or consensus.
#[derive(Default)]
pub struct WasmExExManager {
    plugins: Vec<(String, WasmExExHost)>,
}

impl std::fmt::Debug for WasmExExManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.plugins.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("WasmExExManager")
            .field("plugins", &names)
            .finish()
    }
}

impl WasmExExManager {
    /// Creates an empty plugin manager.
    #[must_use]
    pub fn new() -> Self {
        Self {
            plugins: Vec::new(),
        }
    }

    /// Registers a named sandboxed WASM ExEx plugin.
    pub fn register(&mut self, name: impl Into<String>, host: WasmExExHost) {
        self.plugins.push((name.into(), host));
    }

    /// Number of registered plugins.
    #[must_use]
    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// Returns `true` when no plugins are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Dispatches `event` to every registered plugin in isolation.
    ///
    /// Returns `(plugin_name, result)` for each plugin; a trap in one plugin
    /// never blocks subsequent plugins.
    #[must_use]
    pub fn dispatch_all(
        &self,
        event: &ExExCommitEvent,
    ) -> Vec<(String, Result<PluginInvocationOutput, WasmExExError>)> {
        self.plugins
            .iter()
            .map(|(name, host)| (name.clone(), host.dispatch_commit(event)))
            .collect()
    }
}

impl crate::events::handlers::CommittedHandler for WasmExExManager {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(
        &self,
        _system: Option<&crate::neo_system::NeoSystem>,
        block: &neo_protocol::payloads::Block,
    ) {
        let event = ExExCommitEvent {
            height: block.index(),
            block_hash: block.hash(),
            tx_count: block.transactions.len() as u32,
            storage_writes: 0,
            timestamp_ms: block.timestamp(),
        };
        for (name, outcome) in self.dispatch_all(&event) {
            match outcome {
                Ok(out) => {
                    tracing::debug!(
                        target: "neo.exex_wasm",
                        plugin = %name,
                        height = event.height,
                        status = out.status,
                        fuel = out.fuel_consumed,
                        logs = out.logs.len(),
                        "WASM ExEx plugin completed"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        target: "neo.exex_wasm",
                        plugin = %name,
                        height = event.height,
                        error = %err,
                        "WASM ExEx plugin failed (isolated)"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(height: u32, tx_count: u32) -> ExExCommitEvent {
        ExExCommitEvent {
            height,
            block_hash: UInt256::zero(),
            tx_count,
            storage_writes: 7,
            timestamp_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn wasm_exex_plugin_processes_commit_and_logs() {
        let wat = r#"
            (module
              (import "neo_exex" "log" (func $log (param i32 i32)))
              (memory (export "memory") 1)
              (data (i32.const 0) "ok")
              (func (export "on_commit") (param $h i64) (param $tx i32) (param $wr i32) (param $ts i64) (result i32)
                (call $log (i32.const 0) (i32.const 2))
                (i32.add (local.get $tx) (local.get $wr))
              )
            )
        "#;
        let host = WasmExExHost::from_bytes(wat.as_bytes(), WasmExExConfig::default())
            .expect("compile wat");
        let out = host
            .dispatch_commit(&sample_event(42, 5))
            .expect("dispatch");
        assert_eq!(out.status, 12);
        assert_eq!(out.logs, vec!["ok".to_string()]);
        assert!(out.fuel_consumed > 0);
    }

    #[test]
    fn wasm_exex_infinite_loop_traps_on_fuel_limit() {
        let wat = r#"
            (module
              (func (export "on_commit") (param i64 i32 i32 i64) (result i32)
                (loop $spin (br $spin))
                (i32.const 0)
              )
            )
        "#;
        let cfg = WasmExExConfig {
            fuel_limit: 1_000,
            ..WasmExExConfig::default()
        };
        let host = WasmExExHost::from_bytes(wat.as_bytes(), cfg).expect("compile");
        let err = host
            .dispatch_commit(&sample_event(1, 0))
            .expect_err("must trap on fuel");
        assert!(matches!(err, WasmExExError::Trap(_)));
    }

    #[test]
    fn wasm_exex_enforces_memory_limit_and_no_wasi_imports() {
        let big_mem = r#"
            (module
              (memory (export "memory") 128)
              (func (export "on_commit") (param i64 i32 i32 i64) (result i32)
                (i32.const 0)
              )
            )
        "#;
        let cfg = WasmExExConfig {
            max_memory_bytes: 64 * 1024,
            ..WasmExExConfig::default()
        };
        let host = WasmExExHost::from_bytes(big_mem.as_bytes(), cfg).expect("compile");
        assert!(matches!(
            host.dispatch_commit(&sample_event(1, 0)),
            Err(WasmExExError::Instantiate(_))
        ));

        let wasi_import = r#"
            (module
              (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
              (func (export "on_commit") (param i64 i32 i32 i64) (result i32)
                (i32.const 0)
              )
            )
        "#;
        let host2 = WasmExExHost::from_bytes(wasi_import.as_bytes(), WasmExExConfig::default())
            .expect("compile");
        assert!(matches!(
            host2.dispatch_commit(&sample_event(1, 0)),
            Err(WasmExExError::Instantiate(_))
        ));
    }

    #[test]
    fn wasm_exex_manager_isolates_trapping_plugin_from_peers() {
        let spin_wat = r#"
            (module
              (func (export "on_commit") (param i64 i32 i32 i64) (result i32)
                (loop $spin (br $spin))
                (i32.const 0)
              )
            )
        "#;
        let ok_wat = r#"
            (module
              (func (export "on_commit") (param $h i64) (param i32) (param i32) (param i64) (result i32)
                (i32.wrap_i64 (local.get $h))
              )
            )
        "#;
        let mut mgr = WasmExExManager::new();
        mgr.register(
            "spinner",
            WasmExExHost::from_bytes(
                spin_wat.as_bytes(),
                WasmExExConfig {
                    fuel_limit: 500,
                    ..WasmExExConfig::default()
                },
            )
            .unwrap(),
        );
        mgr.register(
            "healthy",
            WasmExExHost::from_bytes(ok_wat.as_bytes(), WasmExExConfig::default()).unwrap(),
        );
        assert_eq!(mgr.len(), 2);
        let results = mgr.dispatch_all(&sample_event(99, 1));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "spinner");
        assert!(matches!(results[0].1, Err(WasmExExError::Trap(_))));
        assert_eq!(results[1].0, "healthy");
        assert_eq!(results[1].1.as_ref().unwrap().status, 99);
    }

    #[test]
    fn wasm_exex_rejects_oversized_table_allocation() {
        let huge_table_wat = r#"
            (module
              (table 20000 funcref)
              (func (export "on_commit") (param i64 i32 i32 i64) (result i32)
                (i32.const 0)
              )
            )
        "#;
        let host = WasmExExHost::from_bytes(huge_table_wat.as_bytes(), WasmExExConfig::default())
            .expect("compile wat");
        assert!(matches!(
            host.dispatch_commit(&sample_event(1, 0)),
            Err(WasmExExError::Instantiate(_))
        ));
    }
}
