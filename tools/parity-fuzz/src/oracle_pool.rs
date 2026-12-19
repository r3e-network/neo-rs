//! Persistent 3-way NDJSON oracle worker wrapper and 5-state divergence archive.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Persistent subprocess speaking `@PARITY@<json>\n` NDJSON.
pub(crate) struct OracleWorker {
    name: String,
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl std::fmt::Debug for OracleWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OracleWorker")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl OracleWorker {
    /// Spawns a persistent oracle worker process.
    pub(crate) fn spawn(program: &str, args: &[&str], name: &str) -> Result<Self, String> {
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
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| format!("{name} missing stdout"))?,
        );
        Ok(Self {
            name: name.to_string(),
            child,
            stdin,
            stdout,
        })
    }

    /// Sends one NDJSON request and returns the parsed `@PARITY@` JSON reply.
    pub(crate) fn call(&mut self, req: &Value) -> Result<Value, String> {
        let encoded = serde_json::to_string(req).map_err(|e| e.to_string())?;
        self.stdin
            .write_all(encoded.as_bytes())
            .map_err(|e| format!("{} write: {e}", self.name))?;
        self.stdin
            .write_all(b"\n")
            .map_err(|e| format!("{} newline: {e}", self.name))?;
        self.stdin
            .flush()
            .map_err(|e| format!("{} flush: {e}", self.name))?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .map_err(|e| format!("{} read: {e}", self.name))?;
            if n == 0 {
                return Err(format!("{} exited unexpectedly (EOF)", self.name));
            }
            if let Some(rest) = line.strip_prefix("@PARITY@") {
                return serde_json::from_str(rest.trim())
                    .map_err(|e| format!("{} json parse: {e}", self.name));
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

    /// Evaluates one request on all three oracles and returns `(classification, cs, go, rs)`.
    pub(crate) fn evaluate(&mut self, req: &Value) -> Result<(TriState, Value, Value, Value), String> {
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
        if op == "exec_blocks"
            && let Some(pb) = obj.get_mut("per_block").and_then(Value::as_array_mut)
        {
            for b in pb {
                if let Some(bo) = b.as_object_mut()
                    && bo
                        .get("tx_results")
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                {
                    bo.remove("tx_results");
                }
            }
        }
    }
    out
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
    let digest = neo_cryptography::Crypto::sha256(
        serde_json::to_string(req).unwrap_or_default().as_bytes(),
    );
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
