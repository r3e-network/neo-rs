//! Persistent 3-way NDJSON oracle worker wrapper with watchdog timeouts,
//! automatic crash restart, graceful rotation, and clustered divergence archive.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Per-request wall-clock watchdog timeout protecting soak runs from hung subprocesses.
pub(crate) const DEFAULT_ORACLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Graceful worker recycle threshold to prevent long-run memory creep in oracle runtimes.
pub(crate) const MAX_CALLS_BEFORE_ROTATE: u64 = 25_000;
/// Maximum JSON sample artifacts retained per unique root-cause cluster on disk.
pub(crate) const MAX_SAMPLES_PER_CLUSTER: usize = 3;

/// Persistent subprocess speaking `@PARITY@<json>\n` NDJSON with timeout watchdog
/// and automatic crash restart / periodic rotation.
pub(crate) struct OracleWorker {
    name: String,
    program: String,
    args: Vec<String>,
    child: Child,
    stdin: BufWriter<ChildStdin>,
    rx: Receiver<Result<String, String>>,
    calls_since_spawn: u64,
    restarts: u64,
}

impl std::fmt::Debug for OracleWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OracleWorker")
            .field("name", &self.name)
            .field("calls_since_spawn", &self.calls_since_spawn)
            .field("restarts", &self.restarts)
            .finish_non_exhaustive()
    }
}

impl OracleWorker {
    /// Spawns a persistent oracle worker process backed by a stdout reader thread.
    pub(crate) fn spawn(program: &str, args: &[&str], name: &str) -> Result<Self, String> {
        let own_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let (child, stdin, rx) = Self::spawn_inner(program, &own_args, name)?;
        Ok(Self {
            name: name.to_string(),
            program: program.to_string(),
            args: own_args,
            child,
            stdin,
            rx,
            calls_since_spawn: 0,
            restarts: 0,
        })
    }

    fn spawn_inner(
        program: &str,
        args: &[String],
        name: &str,
    ) -> Result<
        (
            Child,
            BufWriter<ChildStdin>,
            Receiver<Result<String, String>>,
        ),
        String,
    > {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn {name} ({program}): {e}"))?;
        let stdin = BufWriter::new(
            child
                .stdin
                .take()
                .ok_or_else(|| format!("{name} missing stdin"))?,
        );
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("{name} missing stdout"))?;
        let (tx, rx) = mpsc::channel();
        let tname = format!("oracle-reader-{name}");
        let label = name.to_string();
        let _ = thread::Builder::new().name(tname).spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Err(format!("{label} exited unexpectedly (EOF)")));
                        break;
                    }
                    Ok(_) => {
                        if let Some(rest) = line.strip_prefix("@PARITY@")
                            && tx.send(Ok(rest.trim().to_string())).is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("{label} read: {e}")));
                        break;
                    }
                }
            }
        });
        Ok((child, stdin, rx))
    }

    /// Terminates the current subprocess and starts a fresh instance after optional backoff.
    pub(crate) fn restart(&mut self, backoff: Duration) -> Result<(), String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !backoff.is_zero() {
            thread::sleep(backoff);
        }
        let (child, stdin, rx) = Self::spawn_inner(&self.program, &self.args, &self.name)?;
        self.child = child;
        self.stdin = stdin;
        self.rx = rx;
        self.calls_since_spawn = 0;
        self.restarts = self.restarts.saturating_add(1);
        Ok(())
    }

    /// Returns total restarts (crashes + graceful rotations) performed by this worker.
    #[must_use]
    pub(crate) const fn restart_count(&self) -> u64 {
        self.restarts
    }

    /// Sends one NDJSON request with the default 10-second watchdog timeout.
    pub(crate) fn call(&mut self, req: &Value) -> Result<Value, String> {
        self.call_timeout(req, DEFAULT_ORACLE_TIMEOUT)
    }

    /// Sends one NDJSON request, rotating cleanly at `MAX_CALLS_BEFORE_ROTATE` and
    /// restarting automatically after crashes or timeouts.
    pub(crate) fn call_timeout(&mut self, req: &Value, timeout: Duration) -> Result<Value, String> {
        if self.calls_since_spawn >= MAX_CALLS_BEFORE_ROTATE {
            let _ = self.restart(Duration::ZERO);
        }
        let encoded = serde_json::to_string(req).map_err(|e| e.to_string())?;
        if let Err(e) = self
            .stdin
            .write_all(encoded.as_bytes())
            .and_then(|()| self.stdin.write_all(b"\n"))
            .and_then(|()| self.stdin.flush())
        {
            let _ = self.restart(Duration::from_millis(50));
            return Err(format!("{} write: {e}", self.name));
        }

        match self.rx.recv_timeout(timeout) {
            Ok(Ok(payload)) => {
                self.calls_since_spawn = self.calls_since_spawn.saturating_add(1);
                serde_json::from_str(&payload).map_err(|e| {
                    let _ = self.restart(Duration::from_millis(50));
                    format!("{} json parse: {e}", self.name)
                })
            }
            Ok(Err(err)) => {
                let _ = self.restart(Duration::from_millis(50));
                Err(err)
            }
            Err(RecvTimeoutError::Timeout) => {
                let _ = self.restart(Duration::from_millis(50));
                Err(format!(
                    "{} timed out after {}ms (restarted)",
                    self.name,
                    timeout.as_millis()
                ))
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = self.restart(Duration::from_millis(50));
                Err(format!("{} reader disconnected (restarted)", self.name))
            }
        }
    }
}

impl Drop for OracleWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Complete 3-way oracle trio (`csharp-oracle`, `go-oracle`, `neo-parity-oracle`).
#[derive(Debug)]
pub(crate) struct ThreeWayTrio {
    /// Neo C# v3.11.3 worker.
    pub(crate) cs: OracleWorker,
    /// NeoGo v0.124.0 worker.
    pub(crate) go: OracleWorker,
    /// neo-rs worker.
    pub(crate) rs: OracleWorker,
}

impl ThreeWayTrio {
    /// Spawns all three persistent oracle processes from `repo_root`.
    pub(crate) fn spawn_from_repo(repo_root: &Path) -> Result<Self, String> {
        let cs_dll = repo_root
            .join("tools/parity-oracle/csharp-oracle/bin/Release/net10.0/csharp-oracle.dll");
        let go_exe = repo_root.join(if cfg!(windows) {
            "tools/parity-oracle/go-oracle/go-oracle.exe"
        } else {
            "tools/parity-oracle/go-oracle/go-oracle"
        });
        let rs_exe = repo_root.join(if cfg!(windows) {
            "target/release/neo-parity-oracle.exe"
        } else {
            "target/release/neo-parity-oracle"
        });
        let cs_str = cs_dll.to_string_lossy().into_owned();
        let go_str = go_exe.to_string_lossy().into_owned();
        let rs_str = rs_exe.to_string_lossy().into_owned();
        Ok(Self {
            cs: OracleWorker::spawn("dotnet", &[&cs_str], "csharp-oracle")?,
            go: OracleWorker::spawn(&go_str, &[], "go-oracle")?,
            rs: OracleWorker::spawn(&rs_str, &[], "neo-parity-oracle")?,
        })
    }

    /// Total subprocess restarts (crash recoveries + rotations) across all 3 workers.
    #[must_use]
    pub(crate) const fn total_restarts(&self) -> u64 {
        self.cs.restart_count() + self.go.restart_count() + self.rs.restart_count()
    }

    /// Evaluates one request on all three oracles and returns `(classification, cs, go, rs)`.
    pub(crate) fn evaluate(
        &mut self,
        req: &Value,
    ) -> Result<(TriState, Value, Value, Value), String> {
        let op = req.get("op").and_then(Value::as_str).unwrap_or("");
        let r_cs = self.cs.call(req)?;
        let r_go = self.go.call(req)?;
        let r_rs = self.rs.call(req)?;
        if r_cs.get("harness_error").is_some()
            || r_go.get("harness_error").is_some()
            || r_rs.get("harness_error").is_some()
        {
            return Ok((TriState::HarnessError, r_cs, r_go, r_rs));
        }
        let n_cs = normalize_l1(op, &r_cs);
        let n_go = normalize_l1(op, &r_go);
        let n_rs = normalize_l1(op, &r_rs);
        let eq_cs_rs = n_cs == n_rs;
        let eq_cs_go = n_cs == n_go;
        let eq_rs_go = n_rs == n_go;
        let state = if eq_cs_rs && eq_cs_go {
            TriState::AllMatch
        } else if eq_cs_go {
            TriState::RsOutlier
        } else if eq_cs_rs {
            TriState::GoOutlier
        } else if eq_rs_go {
            TriState::CsOutlier
        } else {
            TriState::ThreeWaySplit
        };
        Ok((state, r_cs, r_go, r_rs))
    }
}

/// 5-state majority triangulation outcome plus harness errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriState {
    /// All three clients agree (`CS == GO == RS`).
    AllMatch,
    /// `CS == GO != RS` (high-confidence `neo-rs` bug).
    RsOutlier,
    /// `CS == RS != GO` (high-confidence `neo-go` divergence).
    GoOutlier,
    /// `RS == GO != CS` (suspected C# quirk/bug).
    CsOutlier,
    /// `CS != GO != RS` (3-way ambiguity).
    ThreeWaySplit,
    /// One or more oracle harnesses returned `harness_error`.
    HarnessError,
}

impl TriState {
    /// Returns the subdirectory name under `tools/parity-oracle/divergences/`.
    #[must_use]
    pub(crate) const fn bucket_dir(self) -> &'static str {
        match self {
            Self::RsOutlier => "neors_bugs",
            Self::CsOutlier => "csharp_bugs",
            Self::GoOutlier => "neogo_bugs",
            Self::ThreeWaySplit => "spec_splits",
            Self::AllMatch | Self::HarnessError => "other",
        }
    }

    /// Returns the canonical uppercase classification label.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::AllMatch => "ALL_MATCH",
            Self::RsOutlier => "RS_OUTLIER",
            Self::GoOutlier => "GO_OUTLIER",
            Self::CsOutlier => "CS_OUTLIER",
            Self::ThreeWaySplit => "THREE_WAY_SPLIT",
            Self::HarnessError => "HARNESS_ERROR",
        }
    }
}

/// Normalizes L1 consensus fields by masking human-readable fault/error strings.
#[must_use]
pub(crate) fn normalize_l1(op: &str, resp: &Value) -> Value {
    let mut out = resp.clone();
    if let Some(obj) = out.as_object_mut() {
        if obj.get("fault").is_some_and(|v| !v.is_null()) {
            obj.insert("fault".to_string(), json!("<FAULT>"));
        }
        if obj.get("error").is_some_and(Value::is_string) {
            obj.insert("error".to_string(), json!("<ERR>"));
        }
        if let Some(arr) = obj.get_mut("tx_results").and_then(Value::as_array_mut) {
            for t in arr {
                if let Some(to) = t.as_object_mut()
                    && to.get("fault").is_some_and(|v| !v.is_null())
                {
                    to.insert("fault".to_string(), json!("<FAULT>"));
                }
            }
        }
        if op == "parse_manifest" && !obj.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return json!({ "ok": false });
        }
        if op == "rpc_batch"
            && let Some(pb) = obj.get_mut("per_block").and_then(Value::as_array_mut)
        {
            for b in pb {
                if let Some(bo) = b.as_object_mut() {
                    bo.remove("state_root");
                }
            }
        }
        if matches!(op, "rpc_batch" | "state_rpc_batch" | "plugins_rpc_batch")
            && let Some(resps) = obj.get_mut("responses").and_then(Value::as_array_mut)
        {
            for r in resps {
                if let Some(err) = r.get_mut("error").and_then(Value::as_object_mut) {
                    if err.contains_key("message") {
                        err.insert("message".to_string(), json!("<RPC_ERR>"));
                    }
                    err.remove("data");
                }
            }
        }
        if op == "exec_blocks"
            && let Some(pb) = obj.get_mut("per_block").and_then(Value::as_array_mut)
        {
            for b in pb {
                if let Some(bo) = b.as_object_mut()
                    && let Some(txs) = bo.get_mut("tx_results").and_then(Value::as_array_mut)
                {
                    if txs.is_empty() {
                        bo.remove("tx_results");
                    } else {
                        for t in txs {
                            if let Some(to) = t.as_object_mut()
                                && to.get("fault").is_some_and(|v| !v.is_null())
                            {
                                to.insert("fault".to_string(), json!("<FAULT>"));
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Persisted root-cause cluster statistics preventing duplicate disk flooding across 12h+ runs.
#[derive(Debug, Default)]
pub(crate) struct ClusterLedger {
    counts: HashMap<String, usize>,
    saved: HashMap<String, usize>,
    classifications: HashMap<String, String>,
}

impl ClusterLedger {
    /// Loads previously persisted cluster counts from `path`, returning an empty ledger if absent.
    pub(crate) fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return Self::default();
        };
        let mut ledger = Self::default();
        if let Some(map) = val.as_object() {
            for (k, v) in map {
                if let Some(c) = v.get("count").and_then(Value::as_u64) {
                    ledger.counts.insert(k.clone(), c as usize);
                }
                if let Some(s) = v.get("saved").and_then(Value::as_u64) {
                    ledger.saved.insert(k.clone(), s as usize);
                }
                if let Some(cls) = v.get("classification").and_then(Value::as_str) {
                    ledger.classifications.insert(k.clone(), cls.to_string());
                }
            }
        }
        ledger
    }

    /// Atomically persists the cluster ledger JSON.
    pub(crate) fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut obj = serde_json::Map::new();
        for (k, &count) in &self.counts {
            let saved = self.saved.get(k).copied().unwrap_or(0);
            let cls = self
                .classifications
                .get(k)
                .map_or("UNKNOWN", String::as_str);
            obj.insert(
                k.clone(),
                json!({
                    "classification": cls,
                    "count": count,
                    "saved": saved,
                }),
            );
        }
        let tmp = path.with_extension("tmp");
        let text = serde_json::to_string_pretty(&Value::Object(obj)).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    /// Records an occurrence of a divergence and returns `(cluster_key, is_new, should_save)`.
    pub(crate) fn record(
        &mut self,
        target: &str,
        state: TriState,
        req: &Value,
        r_cs: &Value,
        r_go: &Value,
        r_rs: &Value,
    ) -> (String, bool, bool) {
        let op = req.get("op").and_then(Value::as_str).unwrap_or("");
        let diff_path = first_diff_path(&normalize_l1(op, r_cs), &normalize_l1(op, r_rs))
            .or_else(|| first_diff_path(&normalize_l1(op, r_cs), &normalize_l1(op, r_go)))
            .unwrap_or_else(|| "$".to_string());
        let fp_raw = format!("{target}|{}|{op}|{diff_path}", state.label());
        let digest = neo_cryptography::Crypto::sha256(fp_raw.as_bytes());
        let key = format!(
            "{target}:{}:{}:{}",
            state.label(),
            op,
            hex::encode(&digest[..5])
        );
        let entry = self.counts.entry(key.clone()).or_insert(0);
        let is_new = *entry == 0;
        *entry += 1;
        self.classifications
            .entry(key.clone())
            .or_insert_with(|| state.label().to_string());
        let saved_entry = self.saved.entry(key.clone()).or_insert(0);
        let should_save = *saved_entry < MAX_SAMPLES_PER_CLUSTER;
        if should_save {
            *saved_entry += 1;
        }
        (key, is_new, should_save)
    }

    /// Returns unique cluster counts keyed by classification label.
    #[must_use]
    pub(crate) fn unique_counts(&self) -> (usize, usize, usize, usize) {
        let (mut rs, mut cs, mut go, mut split) = (0, 0, 0, 0);
        for cls in self.classifications.values() {
            match cls.as_str() {
                "RS_OUTLIER" => rs += 1,
                "CS_OUTLIER" => cs += 1,
                "GO_OUTLIER" => go += 1,
                "THREE_WAY_SPLIT" => split += 1,
                _ => {}
            }
        }
        (rs, cs, go, split)
    }
}

fn first_diff_path(a: &Value, b: &Value) -> Option<String> {
    if a == b {
        return None;
    }
    match (a, b) {
        (Value::Object(ma), Value::Object(mb)) => {
            let mut keys: Vec<&String> = ma.keys().chain(mb.keys()).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                match (ma.get(k), mb.get(k)) {
                    (Some(va), Some(vb)) if va != vb => {
                        let sub = first_diff_path(va, vb).unwrap_or_default();
                        return Some(if sub.is_empty() || sub == "$" {
                            format!("$.{k}")
                        } else {
                            format!("$.{k}{}", sub.trim_start_matches('$'))
                        });
                    }
                    (Some(_), None) | (None, Some(_)) => {
                        return Some(format!("$.{k}(missing)"));
                    }
                    _ => {}
                }
            }
            Some("$".to_string())
        }
        (Value::Array(aa), Value::Array(ab)) => {
            if aa.len() != ab.len() {
                return Some("$.len".to_string());
            }
            for (va, vb) in aa.iter().zip(ab.iter()) {
                if va != vb {
                    let sub = first_diff_path(va, vb).unwrap_or_default();
                    return Some(if sub.is_empty() || sub == "$" {
                        "$[*]".to_string()
                    } else {
                        format!("$[*]{}", sub.trim_start_matches('$'))
                    });
                }
            }
            Some("$".to_string())
        }
        _ => Some("$".to_string()),
    }
}

/// Archives a discovered divergence JSON artifact into `base_dir/<bucket_dir>/`.
pub(crate) fn save_divergence(
    base_dir: &Path,
    target: &str,
    state: TriState,
    req: &Value,
    r_cs: &Value,
    r_go: &Value,
    r_rs: &Value,
) -> Result<PathBuf, String> {
    let dir = base_dir.join(state.bucket_dir());
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let digest =
        neo_cryptography::Crypto::sha256(serde_json::to_string(req).unwrap_or_default().as_bytes());
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let filename = format!("{target}_{}_{}.json", hex::encode(&digest[..6]), ts);
    let path = dir.join(filename);
    let record = json!({
        "target": target,
        "classification": state.label(),
        "req": req,
        "responses": {
            "cs": r_cs,
            "go": r_go,
            "rs": r_rs,
        }
    });
    let text = serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(path)
}
