//! Persistent 3-way NDJSON oracle worker wrapper with watchdog timeouts,
//! automatic crash restart, graceful rotation, and clustered divergence archive.

use neo_primitives::codec::{BinaryWriter, MemoryReader};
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
        let n_cs = normalize_l1_with_req(op, Some(req), &r_cs);
        let n_go = normalize_l1_with_req(op, Some(req), &r_go);
        let n_rs = normalize_l1_with_req(op, Some(req), &r_rs);
        let eq_cs_rs = n_cs == n_rs;
        let eq_cs_go = n_cs == n_go;
        let eq_rs_go = n_rs == n_go;
        let mut state = if eq_cs_rs && eq_cs_go {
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
        if matches!(state, TriState::AllMatch | TriState::GoOutlier)
            && crate::analysis::check_cs_rs_ledger_storage(op, &r_cs, &r_rs).is_some()
        {
            state = TriState::RsOutlier;
        }
        if op == "state_rpc_batch" && state != TriState::HarnessError {
            let xcheck_issues = self.cross_verify_state_proofs(req, &r_cs, &r_go, &r_rs);
            if !xcheck_issues.is_empty() {
                let rs_failed = xcheck_issues.iter().any(|issue| {
                    let dir = issue.get("direction").and_then(Value::as_str).unwrap_or("");
                    dir.ends_with("->rs") || dir.starts_with("rs->")
                });
                if rs_failed {
                    state = TriState::RsOutlier;
                } else if state == TriState::AllMatch {
                    state = TriState::ThreeWaySplit;
                }
            }
        }
        Ok((state, r_cs, r_go, r_rs))
    }

    /// Runs 6-way cross-client Merkle proof verification for every `getproof` and
    /// `findstates` (`firstProof`/`lastProof`) result inside a `state_rpc_batch` response.
    fn cross_verify_state_proofs(
        &mut self,
        req: &Value,
        r_cs: &Value,
        r_go: &Value,
        r_rs: &Value,
    ) -> Vec<Value> {
        let Some(calls) = req.get("calls").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut issues = Vec::new();
        let blocks = req.get("blocks").cloned().unwrap_or_else(|| json!([]));
        let hardfork = req
            .get("hardfork")
            .and_then(Value::as_str)
            .unwrap_or("huyao");
        let hardfork_schedule = req.get("hardfork_schedule").cloned();

        for (call_idx, call) in calls.iter().enumerate() {
            let method = call.get("method").and_then(Value::as_str).unwrap_or("");
            if method != "getproof" && method != "findstates" {
                continue;
            }
            let Some(root_param) = call
                .get("params")
                .and_then(Value::as_array)
                .and_then(|p| p.first())
                .and_then(Value::as_str)
            else {
                continue;
            };
            let root_hash = if let Some(rest) = root_param.strip_prefix("$ROOT:")
                && let Ok(h_idx) = rest.parse::<usize>()
                && let Some(raw_hex) = r_cs
                    .get("per_block")
                    .and_then(Value::as_array)
                    .and_then(|pb| pb.get(h_idx))
                    .and_then(|b| b.get("state_root"))
                    .and_then(Value::as_str)
                && let Ok(raw_bytes) = hex::decode(raw_hex)
            {
                let mut be = raw_bytes;
                be.reverse();
                format!("0x{}", hex::encode(be))
            } else {
                root_param.to_string()
            };

            let extract_proofs = |resp: &Value| -> Vec<(String, Option<String>)> {
                let Some(entry) = resp
                    .get("responses")
                    .and_then(Value::as_array)
                    .and_then(|a| a.get(call_idx))
                else {
                    return Vec::new();
                };
                if method == "getproof" {
                    entry
                        .get("result")
                        .and_then(Value::as_str)
                        .map_or_else(Vec::new, |s| vec![(s.to_string(), None)])
                } else {
                    let mut out = Vec::new();
                    if let Some(obj) = entry.get("result").and_then(Value::as_object) {
                        let results = obj.get("results").and_then(Value::as_array);
                        let first_val = results
                            .and_then(|a| a.first())
                            .and_then(|e| e.get("value"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let last_val = results
                            .and_then(|a| a.last())
                            .and_then(|e| e.get("value"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        for (k, expected) in [("firstProof", first_val), ("lastProof", last_val)] {
                            if let Some(s) = obj.get(k).and_then(Value::as_str)
                                && !s.is_empty()
                            {
                                out.push((s.to_string(), expected));
                            }
                        }
                    }
                    out
                }
            };

            let producer_sets = [
                ("cs", extract_proofs(r_cs)),
                ("go", extract_proofs(r_go)),
                ("rs", extract_proofs(r_rs)),
            ];
            for (producer, proofs) in &producer_sets {
                for (proof_b64, expected_value) in proofs {
                    let mut values: [Option<String>; 3] = [None, None, None];
                    for (idx, verifier) in ["cs", "go", "rs"].iter().enumerate() {
                        let mut vreq = json!({
                            "op": "state_rpc_batch",
                            "hardfork": hardfork,
                            "blocks": blocks,
                            "calls": [{ "method": "verifyproof", "params": [root_hash, proof_b64] }],
                        });
                        if let Some(ref sched) = hardfork_schedule {
                            vreq["hardfork_schedule"] = sched.clone();
                        }
                        let vresp = match *verifier {
                            "cs" => self.cs.call(&vreq),
                            "go" => self.go.call(&vreq),
                            _ => self.rs.call(&vreq),
                        };
                        let value = vresp.as_ref().ok().and_then(|vr| {
                            vr.get("responses")
                                .and_then(Value::as_array)
                                .and_then(|a| a.first())
                                .filter(|item| item.get("error").is_none_or(Value::is_null))
                                .and_then(|item| item.get("result"))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        });
                        let ok = match (value.as_deref(), expected_value.as_deref()) {
                            (Some(actual), Some(expected)) => actual == expected,
                            (Some(_), None) => true,
                            (None, _) => false,
                        };
                        values[idx] = value;
                        if !ok && *verifier != *producer {
                            issues.push(json!({
                                "direction": format!("{producer}->{verifier}"),
                                "method": method,
                                "root_hash": root_hash,
                            }));
                        }
                    }
                    if let Some(dir) =
                        classify_verify_proof_mismatch(producer, &values[0], &values[1], &values[2])
                    {
                        issues.push(json!({
                            "direction": dir,
                            "method": method,
                            "root_hash": root_hash,
                        }));
                    }
                }
            }
        }
        issues
    }
}

/// Classifies disagreement across `(cs, go, rs)` `verifyproof` outputs.
fn classify_verify_proof_mismatch(
    producer: &str,
    cs_val: &Option<String>,
    go_val: &Option<String>,
    rs_val: &Option<String>,
) -> Option<String> {
    if cs_val == go_val && go_val == rs_val {
        None
    } else if cs_val == go_val {
        Some(format!("{producer}->rs"))
    } else if cs_val == rs_val {
        Some(format!("{producer}->go"))
    } else if go_val == rs_val {
        Some(format!("{producer}->cs"))
    } else {
        Some(format!("{producer}->disagree"))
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

/// Returns true if `CS` and `RS` disagree under L1 normalization (including `LedgerContract -4`).
#[must_use]
pub(crate) fn has_cs_rs_divergence(op: &str, req: &Value, r_cs: &Value, r_rs: &Value) -> bool {
    normalize_l1_with_req(op, Some(req), r_cs) != normalize_l1_with_req(op, Some(req), r_rs)
        || crate::analysis::check_cs_rs_ledger_storage(op, r_cs, r_rs).is_some()
}

/// Normalizes L1 consensus fields by masking human-readable fault/error strings.
#[must_use]
pub(crate) fn normalize_l1(op: &str, resp: &Value) -> Value {
    normalize_l1_with_req(op, None, resp)
}

fn b64_decode_std(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    for chunk in chunks {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let pad_c = chunk[2] == b'=';
        let pad_d = chunk[3] == b'=';
        if pad_c && !pad_d {
            return None;
        }
        let c = if pad_c { 0 } else { val(chunk[2])? };
        let d = if pad_d { 0 } else { val(chunk[3])? };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if !pad_c {
            out.push((triple >> 8) as u8);
        }
        if !pad_d {
            out.push(triple as u8);
        }
    }
    Some(out)
}

fn b64_encode_std(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Canonicalizes a Neo N3 MPT proof base64 string by sorting its proof node set
/// lexicographically so `HashSet` iteration order differences never mask real bugs.
/// Returns `None` on malformed input so invalid proof strings are never altered.
#[must_use]
pub(crate) fn canonicalize_mpt_proof_b64(b64: &str) -> Option<String> {
    let raw = b64_decode_std(b64)?;
    let mut reader = MemoryReader::new(&raw);
    let key = reader.read_var_bytes(1024).ok()?;
    let count = usize::try_from(reader.read_var_int(1024).ok()?).ok()?;
    let mut nodes: Vec<Vec<u8>> = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        nodes.push(reader.read_var_bytes(65_535).ok()?);
    }
    if reader.position() != raw.len() {
        return None;
    }
    nodes.sort();
    let mut writer = BinaryWriter::new();
    writer.write_var_bytes(&key).ok()?;
    writer.write_var_int(nodes.len() as u64).ok()?;
    for node in &nodes {
        writer.write_var_bytes(node).ok()?;
    }
    Some(b64_encode_std(&writer.into_bytes()))
}

fn mask_interop_ids(val: &mut Value) {
    match val {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("InteropInterface")
                && map.get("id").is_some_and(Value::is_string)
            {
                map.insert("id".to_string(), json!("<UUID>"));
            }
            if let Some(inner) = map.get_mut("value") {
                mask_interop_ids(inner);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                mask_interop_ids(item);
            }
        }
        _ => {}
    }
}

fn normalize_getversion_result(res_obj: &mut serde_json::Map<String, Value>) {
    if !res_obj.contains_key("useragent") || !res_obj.get("protocol").is_some_and(Value::is_object)
    {
        return;
    }
    for transport_key in ["useragent", "nonce", "tcpport", "wsport", "rpc"] {
        res_obj.remove(transport_key);
    }
    const CONSENSUS_PROTO_KEYS: &[&str] = &[
        "network",
        "validatorscount",
        "msperblock",
        "maxvaliduntilblockincrement",
        "maxtraceableblocks",
        "addressversion",
        "maxtransactionsperblock",
        "memorypoolmaxtransactions",
        "initialgasdistribution",
    ];
    if let Some(Value::Object(proto)) = res_obj.get_mut("protocol") {
        proto.retain(|k, _| CONSENSUS_PROTO_KEYS.contains(&k.as_str()));
    }
}

/// Normalizes L1 consensus fields using optional request context (for method-gated proof sorting).
#[must_use]
pub(crate) fn normalize_l1_with_req(op: &str, req: Option<&Value>, resp: &Value) -> Value {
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
            let calls = req.and_then(|rq| rq.get("calls")).and_then(Value::as_array);
            for (call_idx, r) in resps.iter_mut().enumerate() {
                let method = calls
                    .and_then(|arr| arr.get(call_idx))
                    .and_then(|c| c.get("method"))
                    .and_then(Value::as_str);
                if let Some(err) = r.get_mut("error").and_then(Value::as_object_mut) {
                    if err.contains_key("message") {
                        err.insert("message".to_string(), json!("<RPC_ERR>"));
                    }
                    err.remove("data");
                }
                if op == "state_rpc_batch"
                    && method == Some("getproof")
                    && let Some(proof_b64) = r.get("result").and_then(Value::as_str)
                    && let Some(canon) = canonicalize_mpt_proof_b64(proof_b64)
                {
                    r["result"] = Value::String(canon);
                }
                if let Some(res_obj) = r.get_mut("result").and_then(Value::as_object_mut) {
                    if matches!(op, "rpc_batch" | "state_rpc_batch")
                        && res_obj.contains_key("localrootindex")
                    {
                        let vr = res_obj.get("validatedrootindex");
                        if vr.is_none() || vr == Some(&Value::Null) || vr == Some(&json!(0)) {
                            res_obj.insert("validatedrootindex".to_string(), Value::Null);
                        }
                    }
                    if op == "plugins_rpc_batch"
                        && method == Some("getapplicationlog")
                        && let Some(execs) =
                            res_obj.get_mut("executions").and_then(Value::as_array_mut)
                    {
                        // NeoGo always emits optional `"invocations": null`; strip only null so
                        // non-null invocation records still surface as diffs.
                        for exec in execs {
                            if let Some(eo) = exec.as_object_mut()
                                && eo.get("invocations") == Some(&Value::Null)
                            {
                                eo.remove("invocations");
                            }
                        }
                    }
                    if op == "state_rpc_batch" && method == Some("findstates") {
                        for k in ["firstProof", "lastProof"] {
                            if let Some(proof_b64) = res_obj.get(k).and_then(Value::as_str)
                                && let Some(canon) = canonicalize_mpt_proof_b64(proof_b64)
                            {
                                res_obj.insert(k.to_string(), Value::String(canon));
                            }
                        }
                    }
                    if res_obj
                        .get("session")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        res_obj.insert("session".to_string(), json!("<UUID>"));
                    }
                    if let Some(stk) = res_obj.get_mut("stack") {
                        mask_interop_ids(stk);
                    }
                    normalize_getversion_result(res_obj);
                }
            }
        }
        if matches!(op, "exec_blocks" | "exec_block") {
            let field = if op == "exec_blocks" {
                "final_storage"
            } else {
                "storage"
            };
            if let Some(arr) = obj.get_mut(field).and_then(Value::as_array_mut) {
                arr.retain(|entry| entry.get("id").and_then(Value::as_i64) != Some(-4));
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
        let (key, _sig) =
            crate::analysis::semantic_cluster_fingerprint(target, state, req, r_cs, r_go, r_rs);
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

/// Returns a stable bucket label when `(cls, op, req, r_cs, r_go, r_rs)` matches
/// one of the explicitly audited, intentional `neo-rs` hardening differences so
/// continuous soak runs do not drown novel bugs in known noise:
///
/// 1. `p2p_decode` `Ping` (`0x18`) / `Pong` (`0x19`) with extra trailing bytes.
/// 2. `consensus_fsm` `CommitSent` timeout emitting `RecoveryRequest` alongside
///    `RecoveryMessage` (liveness hardening, `lifecycle.rs`).
/// 3. `consensus_fsm` suppressing `PrepareResponse` while holding an unverified
///    future-view self-`Commit` (`commit_view > current_view`, cross-view lock).
fn is_ping_pong_with_trailing_bytes(msg_hex: &str, r_rs: &Value) -> bool {
    let err = r_rs.get("error").and_then(Value::as_str).unwrap_or("");
    if !err.to_ascii_lowercase().contains("trailing") {
        return false;
    }
    let Ok(bytes) = hex::decode(msg_hex) else {
        return false;
    };
    if bytes.len() < 3 || !matches!(bytes[1], 0x18 | 0x19) {
        return false;
    }
    let compressed = (bytes[0] & 0x01) != 0;
    let mut reader = neo_primitives::codec::MemoryReader::new(&bytes[2..]);
    let Ok(payload_len) = reader.read_var_int(neo_p2p::p2p::PAYLOAD_MAX_SIZE as u64) else {
        return false;
    };
    let pos = reader.position();
    let Ok(payload_len) = usize::try_from(payload_len) else {
        return false;
    };
    let Some(end) = (2 + pos).checked_add(payload_len) else {
        return false;
    };
    let Some(raw) = bytes.get(2 + pos..end) else {
        return false;
    };
    if compressed {
        neo_primitives::codec::compression::decompress_lz4(raw, neo_p2p::p2p::PAYLOAD_MAX_SIZE)
            .is_ok_and(|out| out.len() > 12)
    } else {
        raw.len() > 12
    }
}

#[must_use]
pub(crate) fn known_intentional_neors_policy(
    op: &str,
    req: &Value,
    r_cs: &Value,
    r_go: &Value,
    r_rs: &Value,
) -> Option<&'static str> {
    if op == "p2p_decode" {
        let hex_s = req.get("msg_hex").and_then(Value::as_str).unwrap_or("");
        if r_rs.get("ok").and_then(Value::as_bool) == Some(false)
            && r_cs.get("ok").and_then(Value::as_bool) == Some(true)
            && is_ping_pong_with_trailing_bytes(hex_s, r_rs)
        {
            return Some("p2p_ping_pong_trailing_bytes");
        }
        return None;
    }
    if op == "consensus_fsm" {
        let cs_steps = r_cs.get("steps").and_then(Value::as_array)?;
        let go_steps = r_go.get("steps").and_then(Value::as_array)?;
        let rs_steps = r_rs.get("steps").and_then(Value::as_array)?;
        if cs_steps.len() != rs_steps.len() || cs_steps.len() != go_steps.len() {
            return None;
        }
        let my_idx = req.get("my_index").and_then(Value::as_u64)?;
        let req_steps = req.get("steps").and_then(Value::as_array)?;
        let mut saw_recovery_liveness = false;
        let mut saw_future_commit_lock = false;

        let has_future_self_commit = |before_step: usize, cur_view: u64| -> bool {
            req_steps.iter().take(before_step).any(|st| {
                if st.get("action").and_then(Value::as_str) != Some("message") {
                    return false;
                }
                let Some(hex_s) = st.get("payload_hex").and_then(Value::as_str) else {
                    return false;
                };
                let Ok(b) = hex::decode(hex_s) else {
                    return false;
                };
                // ExtensiblePayload: category(varstr "dBFT"=5B) + valid_start(4B) +
                // valid_end(4B) + sender(20B) = 33B header before `data` varbytes.
                if b.len() < 34 + 7 {
                    return false;
                }
                let dlen = usize::from(b[33]);
                if b.len() < 34 + dlen || dlen < 7 {
                    return false;
                }
                let data = &b[34..34 + dlen];
                data[0] == 0x30 && u64::from(data[5]) == my_idx && u64::from(data[6]) > cur_view
            })
        };

        fn emit_strs(v: &Value) -> Option<Vec<&str>> {
            v.get("emitted_types")?
                .as_array()?
                .iter()
                .map(Value::as_str)
                .collect()
        }

        for (i, ((c, g), r)) in cs_steps
            .iter()
            .zip(go_steps.iter())
            .zip(rs_steps.iter())
            .enumerate()
        {
            let core_same = c.get("view_number") == r.get("view_number")
                && c.get("block_committed") == r.get("block_committed")
                && c.get("request_received") == r.get("request_received")
                && c.get("commit_count") == r.get("commit_count")
                && c.get("view_changing") == r.get("view_changing");
            if !core_same {
                return None;
            }
            let ce = emit_strs(c)?;
            let ge = emit_strs(g)?;
            let re = emit_strs(r)?;
            if ce == re && c.get("response_count") == r.get("response_count") {
                continue;
            }
            if ce == ["RecoveryMessage"] && re == ["RecoveryMessage", "RecoveryRequest"] {
                saw_recovery_liveness = true;
                continue;
            }
            let cur_view = c.get("view_number").and_then(Value::as_u64)?;
            let c_resp = c.get("response_count").and_then(Value::as_u64)?;
            let r_resp = r.get("response_count").and_then(Value::as_u64)?;
            if ce == ["PrepareResponse"]
                && ge == ["PrepareResponse"]
                && re.is_empty()
                && c_resp == r_resp.saturating_add(1)
                && has_future_self_commit(i, cur_view)
            {
                saw_future_commit_lock = true;
                continue;
            }
            return None;
        }
        if saw_future_commit_lock {
            return Some("consensus_future_view_self_commit_lock");
        }
        if saw_recovery_liveness {
            return Some("consensus_recovery_request_liveness");
        }
    }
    None
}

/// Archives a discovered divergence JSON artifact into `base_dir/<bucket_dir>/`
/// enriched with semantic forensics (and 3-way `exec_trace` when `trio_opt` is provided).
pub(crate) fn save_divergence(
    base_dir: &Path,
    target: &str,
    state: TriState,
    req: &Value,
    r_cs: &Value,
    r_go: &Value,
    r_rs: &Value,
    trio_opt: Option<&mut ThreeWayTrio>,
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
    let forensics =
        crate::analysis::build_forensics_report(trio_opt, target, state, req, r_cs, r_go, r_rs);
    let record = json!({
        "target": target,
        "classification": state.label(),
        "forensics": forensics,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_intentional_policy_filters_only_audited_cases() {
        // 1. Ping/Pong trailing bytes (real 13-byte payload + trailing error).
        let ping_req = json!({ "op": "p2p_decode", "msg_hex": "00180d00000000000000000000000000" });
        let ok = json!({ "ok": true });
        let err = json!({ "ok": false, "error": "trailing bytes in Ping payload" });
        assert_eq!(
            known_intentional_neors_policy("p2p_decode", &ping_req, &ok, &ok, &err),
            Some("p2p_ping_pong_trailing_bytes")
        );
        // Valid 12-byte Ping or non-trailing error must NOT be suppressed.
        let valid_ping = json!({ "op": "p2p_decode", "msg_hex": "00180c000000000000000000000000" });
        assert_eq!(
            known_intentional_neors_policy("p2p_decode", &valid_ping, &ok, &ok, &err),
            None
        );
        let non_trailing = json!({ "ok": false, "error": "truncated" });
        assert_eq!(
            known_intentional_neors_policy("p2p_decode", &ping_req, &ok, &ok, &non_trailing),
            None
        );
        // Other P2P command must NOT be suppressed.
        let other_req = json!({ "op": "p2p_decode", "msg_hex": "001100" });
        assert_eq!(
            known_intentional_neors_policy("p2p_decode", &other_req, &ok, &ok, &err),
            None
        );

        // 2. Consensus RecoveryMessage + RecoveryRequest liveness hardening.
        let rec_req =
            json!({ "op": "consensus_fsm", "my_index": 0, "steps": [{ "action": "timer" }] });
        let cs_rec = json!({ "steps": [{
            "view_number": 0, "block_committed": false, "request_received": false,
            "commit_count": 1, "response_count": 0, "view_changing": false,
            "emitted_types": ["RecoveryMessage"]
        }]});
        let rs_rec = json!({ "steps": [{
            "view_number": 0, "block_committed": false, "request_received": false,
            "commit_count": 1, "response_count": 0, "view_changing": false,
            "emitted_types": ["RecoveryMessage", "RecoveryRequest"]
        }]});
        assert_eq!(
            known_intentional_neors_policy("consensus_fsm", &rec_req, &cs_rec, &cs_rec, &rs_rec),
            Some("consensus_recovery_request_liveness")
        );
        // Commit count mismatch must NEVER be suppressed.
        let rs_bad = json!({ "steps": [{
            "view_number": 0, "block_committed": false, "request_received": false,
            "commit_count": 2, "response_count": 0, "view_changing": false,
            "emitted_types": ["RecoveryMessage", "RecoveryRequest"]
        }]});
        assert_eq!(
            known_intentional_neors_policy("consensus_fsm", &rec_req, &cs_rec, &cs_rec, &rs_bad),
            None
        );

        // 3. Future-view self-Commit suppressing view-0 PrepareResponse.
        let mut payload = vec![0u8; 34 + 7];
        payload[33] = 7;
        payload[34] = 0x30; // Commit
        payload[39] = 3; // my_index
        payload[40] = 1; // view 1 > cur_view 0
        let fv_req = json!({
            "op": "consensus_fsm",
            "my_index": 3,
            "steps": [
                { "action": "message", "payload_hex": hex::encode(&payload) },
                { "action": "message", "payload_hex": "00" },
            ]
        });
        let cs_fv = json!({ "steps": [
            { "view_number": 0, "block_committed": false, "request_received": false, "commit_count": 1, "response_count": 0, "view_changing": false, "emitted_types": [] },
            { "view_number": 0, "block_committed": false, "request_received": true,  "commit_count": 1, "response_count": 2, "view_changing": false, "emitted_types": ["PrepareResponse"] },
        ]});
        let rs_fv = json!({ "steps": [
            { "view_number": 0, "block_committed": false, "request_received": false, "commit_count": 1, "response_count": 0, "view_changing": false, "emitted_types": [] },
            { "view_number": 0, "block_committed": false, "request_received": true,  "commit_count": 1, "response_count": 1, "view_changing": false, "emitted_types": [] },
        ]});
        assert_eq!(
            known_intentional_neors_policy("consensus_fsm", &fv_req, &cs_fv, &cs_fv, &rs_fv),
            Some("consensus_future_view_self_commit_lock")
        );
    }

    #[test]
    fn verify_proof_mismatch_flags_rs_outlier() {
        assert_eq!(
            classify_verify_proof_mismatch(
                "cs",
                &Some("A".to_string()),
                &Some("A".to_string()),
                &Some("B".to_string()),
            )
            .as_deref(),
            Some("cs->rs")
        );
        assert_eq!(
            classify_verify_proof_mismatch(
                "go",
                &Some("A".to_string()),
                &Some("A".to_string()),
                &Some("B".to_string()),
            )
            .as_deref(),
            Some("go->rs")
        );
        assert_eq!(
            classify_verify_proof_mismatch(
                "rs",
                &Some("A".to_string()),
                &Some("B".to_string()),
                &Some("C".to_string()),
            )
            .as_deref(),
            Some("rs->disagree")
        );
        assert_eq!(
            classify_verify_proof_mismatch(
                "cs",
                &Some("A".to_string()),
                &Some("A".to_string()),
                &Some("A".to_string()),
            ),
            None
        );
    }
}
