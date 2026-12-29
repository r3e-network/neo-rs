//! Continuous multi-hour streaming soak engine (`neo-parity-fuzz soak`).
//!
//! Decouples `fuzz_workers` OS generator/self-check threads from `oracle_pools`
//! persistent `ThreeWayTrio` processes via a bounded channel (`O(1)` memory),
//! supports real cross-seed corpus splicing, root-cause cluster deduplication,
//! background auto-shrinking for new `RS`/`CS`/`SPLIT` clusters, periodic
//! atomic corpus/bitmap/cluster persistence, 30s live telemetry, and graceful
//! `Ctrl+C` shutdown.

use crate::coverage::{CoverageBitmap, FuzzRng, mutate_seed};
use crate::oracle_pool::{
    ClusterLedger, ThreeWayTrio, TriState, has_cs_rs_divergence, known_intentional_neors_policy,
    save_divergence,
};
use crate::shrink::shrink_divergence_with_trio;
use crate::targets::{SOAK_TARGETS, run_target};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CORPUS_PER_TARGET: usize = 4096;
const TELEMETRY_INTERVAL: Duration = Duration::from_secs(30);
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(60);

/// Parsed CLI configuration for `neo-parity-fuzz soak`.
#[derive(Debug, Clone)]
pub(crate) struct SoakConfig {
    /// Total duration to run before graceful shutdown.
    pub(crate) duration: Duration,
    /// Number of parallel fuzz/self-check generator threads.
    pub(crate) fuzz_workers: usize,
    /// Number of persistent `ThreeWayTrio` oracle pools.
    pub(crate) oracle_pools: usize,
    /// Directory storing persisted bitmap, corpus seeds, and cluster ledger.
    pub(crate) corpus_dir: PathBuf,
    /// Directory storing deduplicated divergences and shrunk PoCs.
    pub(crate) out_dir: PathBuf,
    /// Base deterministic seed.
    pub(crate) seed: u64,
    /// When true, skip spawning external oracle subprocesses (in-process self-checks only).
    pub(crate) no_oracle: bool,
}

/// Parses human durations such as `30s`, `5m`, `4h`, `12h`, or raw seconds (`600`).
pub(crate) fn parse_duration(spec: &str) -> Result<Duration, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("duration cannot be empty".to_string());
    }
    let (num_part, mult) = if let Some(n) = s.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600u64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86_400u64)
    } else {
        (s, 1u64)
    };
    let val: u64 = num_part
        .trim()
        .parse()
        .map_err(|_| format!("invalid duration `{spec}` (expected e.g. 30s, 5m, 4h)"))?;
    if val == 0 {
        return Err("duration must be greater than zero".to_string());
    }
    Ok(Duration::from_secs(val.saturating_mul(mult)))
}

struct SharedSoakState {
    bitmap: CoverageBitmap,
    corpus: RwLock<HashMap<String, Vec<Vec<u8>>>>,
    ledger: Mutex<ClusterLedger>,
    stop: AtomicBool,
    total_execs: AtomicU64,
    internal_bugs: AtomicU64,
    oracle_checked: AtomicU64,
    all_match: AtomicU64,
    known_policy: AtomicU64,
    rs_outliers: AtomicU64,
    cs_ne_rs: AtomicU64,
    cs_outliers: AtomicU64,
    go_outliers: AtomicU64,
    splits: AtomicU64,
    harness_errors: AtomicU64,
    oracle_restarts: AtomicU64,
    corpus_added: AtomicU64,
    shrunk_count: AtomicU64,
}

impl SharedSoakState {
    fn load_from(corpus_dir: &Path) -> Self {
        let bitmap = CoverageBitmap::new();
        let bitmap_path = corpus_dir.join("bitmap.bin");
        match bitmap.load_from_file(&bitmap_path) {
            Ok(true) => println!(
                "Resumed coverage bitmap from {} ({} active edges)",
                bitmap_path.display(),
                bitmap.active_edges()
            ),
            Ok(false) => {}
            Err(e) => eprintln!("warning: bitmap load failed: {e}"),
        }

        let mut corpus_map: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
        for &t in SOAK_TARGETS {
            let t_dir = corpus_dir.join("corpus").join(t);
            let mut entries = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&t_dir) {
                for ent in rd.flatten() {
                    if let Ok(bytes) = std::fs::read(ent.path())
                        && !bytes.is_empty()
                    {
                        entries.push(bytes);
                    }
                }
            }
            if !entries.is_empty() {
                corpus_map.insert(t.to_string(), entries);
            }
        }
        let ledger = ClusterLedger::load(&corpus_dir.join("clusters.json"));
        Self {
            bitmap,
            corpus: RwLock::new(corpus_map),
            ledger: Mutex::new(ledger),
            stop: AtomicBool::new(false),
            total_execs: AtomicU64::new(0),
            internal_bugs: AtomicU64::new(0),
            oracle_checked: AtomicU64::new(0),
            all_match: AtomicU64::new(0),
            known_policy: AtomicU64::new(0),
            rs_outliers: AtomicU64::new(0),
            cs_ne_rs: AtomicU64::new(0),
            cs_outliers: AtomicU64::new(0),
            go_outliers: AtomicU64::new(0),
            splits: AtomicU64::new(0),
            harness_errors: AtomicU64::new(0),
            oracle_restarts: AtomicU64::new(0),
            corpus_added: AtomicU64::new(0),
            shrunk_count: AtomicU64::new(0),
        }
    }

    fn corpus_total(&self) -> usize {
        self.corpus
            .read()
            .map_or(0, |m| m.values().map(Vec::len).sum())
    }

    fn save_checkpoint(&self, corpus_dir: &Path, out_dir: &Path, elapsed: Duration) {
        let _ = std::fs::create_dir_all(corpus_dir);
        let _ = std::fs::create_dir_all(out_dir);
        if let Err(e) = self.bitmap.save_to_file(&corpus_dir.join("bitmap.bin")) {
            eprintln!("warning: bitmap checkpoint failed: {e}");
        }
        if let Ok(ledger) = self.ledger.lock()
            && let Err(e) = ledger.save(&corpus_dir.join("clusters.json"))
        {
            eprintln!("warning: cluster ledger checkpoint failed: {e}");
        }
        if let Ok(corpus) = self.corpus.read() {
            for (t_name, seeds) in corpus.iter() {
                let t_dir = corpus_dir.join("corpus").join(t_name);
                let _ = std::fs::create_dir_all(&t_dir);
                for (i, seed) in seeds.iter().enumerate() {
                    let p = t_dir.join(format!("seed_{i:04}.bin"));
                    if !p.exists() {
                        let _ = std::fs::write(p, seed);
                    }
                }
            }
        }
        let (u_rs, u_cs, u_go, u_split) = self
            .ledger
            .lock()
            .map_or((0, 0, 0, 0), |l| l.unique_counts());
        let summary = json!({
            "elapsed_secs": elapsed.as_secs(),
            "total_execs": self.total_execs.load(Ordering::Relaxed),
            "internal_bugs": self.internal_bugs.load(Ordering::Relaxed),
            "oracle_checked": self.oracle_checked.load(Ordering::Relaxed),
            "ALL_MATCH": self.all_match.load(Ordering::Relaxed),
            "KNOWN_POLICY": self.known_policy.load(Ordering::Relaxed),
            "RS_OUTLIER": self.rs_outliers.load(Ordering::Relaxed),
            "cs_ne_rs": self.cs_ne_rs.load(Ordering::Relaxed),
            "CS_OUTLIER": self.cs_outliers.load(Ordering::Relaxed),
            "GO_OUTLIER": self.go_outliers.load(Ordering::Relaxed),
            "THREE_WAY_SPLIT": self.splits.load(Ordering::Relaxed),
            "HARNESS_ERROR": self.harness_errors.load(Ordering::Relaxed),
            "unique_clusters": {
                "RS_OUTLIER": u_rs,
                "CS_OUTLIER": u_cs,
                "GO_OUTLIER": u_go,
                "THREE_WAY_SPLIT": u_split,
            },
            "active_edges": self.bitmap.active_edges(),
            "corpus_entries": self.corpus_total(),
            "corpus_added": self.corpus_added.load(Ordering::Relaxed),
            "oracle_restarts": self.oracle_restarts.load(Ordering::Relaxed),
            "shrunk_pocs": self.shrunk_count.load(Ordering::Relaxed),
        });
        let tmp = out_dir.join("soak_summary.tmp");
        let dst = out_dir.join("soak_summary.json");
        if let Ok(text) = serde_json::to_string_pretty(&summary) {
            let _ = std::fs::write(&tmp, text);
            let _ = std::fs::rename(&tmp, &dst);
        }
    }

    fn print_telemetry(&self, elapsed: Duration) {
        let (u_rs, u_cs, u_go, u_split) = self
            .ledger
            .lock()
            .map_or((0, 0, 0, 0), |l| l.unique_counts());
        let secs = elapsed.as_secs().max(1);
        let execs = self.total_execs.load(Ordering::Relaxed);
        println!(
            "[soak {:>5}s] execs={execs} ({}/s) 3way={} edges={} corpus=+{} int_bugs={} known={} cs!=rs={} clusters(RS={u_rs} CS={u_cs} GO={u_go} SPLIT={u_split}) herr={} restarts={} shrunk={}",
            secs,
            execs / secs,
            self.oracle_checked.load(Ordering::Relaxed),
            self.bitmap.active_edges(),
            self.corpus_added.load(Ordering::Relaxed),
            self.internal_bugs.load(Ordering::Relaxed),
            self.known_policy.load(Ordering::Relaxed),
            self.cs_ne_rs.load(Ordering::Relaxed),
            self.harness_errors.load(Ordering::Relaxed),
            self.oracle_restarts.load(Ordering::Relaxed),
            self.shrunk_count.load(Ordering::Relaxed),
        );
    }
}

/// Runs the continuous multi-hour streaming soak engine until `--duration` elapses or `Ctrl+C` fires.
pub(crate) fn run_soak(repo_root: &Path, cfg: &SoakConfig) -> Result<(), String> {
    let state = Arc::new(SharedSoakState::load_from(&cfg.corpus_dir));
    let _ = std::fs::create_dir_all(&cfg.out_dir);

    // Install Ctrl+C signal watcher on a tiny current-thread Tokio runtime.
    let stop_sig = Arc::clone(&state);
    let _ = thread::Builder::new()
        .name("soak-ctrlc".to_string())
        .spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let _ = rt.block_on(tokio::signal::ctrl_c());
                eprintln!("\n[soak] Ctrl+C received; flushing checkpoint and shutting down...");
                stop_sig.stop.store(true, Ordering::Release);
            }
        });

    let queue_cap = (cfg.oracle_pools.max(1) * 16).max(32);
    let (req_tx, req_rx) = mpsc::sync_channel::<(&'static str, Value)>(queue_cap);
    let shared_rx = Arc::new(Mutex::new(req_rx));
    let (shrink_tx, shrink_rx) = mpsc::sync_channel::<PathBuf>(64);

    // Spawn background auto-shrink worker (reuses one persistent ThreeWayTrio).
    let shrink_handle = if !cfg.no_oracle {
        let rr = repo_root.to_path_buf();
        let od = cfg.out_dir.clone();
        let st = Arc::clone(&state);
        Some(
            thread::Builder::new()
                .name("soak-shrink".to_string())
                .spawn(move || {
                    let mut trio_opt: Option<ThreeWayTrio> = None;
                    while let Ok(poc_path) = shrink_rx.recv() {
                        if st.stop.load(Ordering::Acquire) {
                            break;
                        }
                        if trio_opt.is_none() {
                            trio_opt = ThreeWayTrio::spawn_from_repo(&rr).ok();
                        }
                        if let Some(ref mut trio) = trio_opt {
                            match shrink_divergence_with_trio(trio, &poc_path, &od) {
                                Ok(shrunk_path) => {
                                    st.shrunk_count.fetch_add(1, Ordering::Relaxed);
                                    println!("[SHRUNK] {}", shrunk_path.display());
                                }
                                Err(e) => eprintln!("[shrink] skipped {}: {e}", poc_path.display()),
                            }
                        }
                    }
                })
                .map_err(|e| format!("spawn shrink worker: {e}"))?,
        )
    } else {
        drop(shrink_rx);
        None
    };

    // Spawn persistent 3-way oracle pool workers.
    let mut oracle_handles = Vec::new();
    if !cfg.no_oracle {
        for o_id in 0..cfg.oracle_pools.max(1) {
            let rr = repo_root.to_path_buf();
            let rx = Arc::clone(&shared_rx);
            let st = Arc::clone(&state);
            let od = cfg.out_dir.clone();
            let sh_tx = shrink_tx.clone();
            let h = thread::Builder::new()
                .name(format!("soak-oracle-{o_id}"))
                .spawn(move || {
                    let mut trio = match ThreeWayTrio::spawn_from_repo(&rr) {
                        Ok(t) => t,
                        Err(e) => {
                            eprintln!("[soak-oracle-{o_id}] failed to start trio: {e}");
                            return;
                        }
                    };
                    let mut last_restarts = 0u64;
                    loop {
                        if st.stop.load(Ordering::Acquire) {
                            break;
                        }
                        let msg = rx
                            .lock()
                            .ok()
                            .and_then(|guard| guard.recv_timeout(Duration::from_millis(200)).ok());
                        let Some((t_name, req)) = msg else {
                            continue;
                        };
                        let res = trio.evaluate(&req);
                        let cur_restarts = trio.total_restarts();
                        if cur_restarts > last_restarts {
                            st.oracle_restarts
                                .fetch_add(cur_restarts - last_restarts, Ordering::Relaxed);
                            last_restarts = cur_restarts;
                        }
                        match res {
                            Ok((cls, r_cs, r_go, r_rs)) => {
                                if cls != TriState::HarnessError {
                                    st.oracle_checked.fetch_add(1, Ordering::Relaxed);
                                }
                                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                                if cls != TriState::HarnessError
                                    && has_cs_rs_divergence(op, &req, &r_cs, &r_rs)
                                {
                                    st.cs_ne_rs.fetch_add(1, Ordering::Relaxed);
                                }
                                match cls {
                                    TriState::AllMatch => {
                                        st.all_match.fetch_add(1, Ordering::Relaxed);
                                    }
                                    TriState::HarnessError => {
                                        st.harness_errors.fetch_add(1, Ordering::Relaxed);
                                    }
                                    TriState::RsOutlier
                                    | TriState::CsOutlier
                                    | TriState::GoOutlier
                                    | TriState::ThreeWaySplit => {
                                        if matches!(
                                            cls,
                                            TriState::RsOutlier | TriState::ThreeWaySplit
                                        ) && known_intentional_neors_policy(
                                            op, &req, &r_cs, &r_go, &r_rs,
                                        )
                                        .is_some()
                                        {
                                            st.known_policy.fetch_add(1, Ordering::Relaxed);
                                            continue;
                                        }
                                        match cls {
                                            TriState::RsOutlier => {
                                                st.rs_outliers.fetch_add(1, Ordering::Relaxed);
                                            }
                                            TriState::CsOutlier => {
                                                st.cs_outliers.fetch_add(1, Ordering::Relaxed);
                                            }
                                            TriState::GoOutlier => {
                                                st.go_outliers.fetch_add(1, Ordering::Relaxed);
                                            }
                                            TriState::ThreeWaySplit => {
                                                st.splits.fetch_add(1, Ordering::Relaxed);
                                            }
                                            _ => {}
                                        }
                                        let (cluster_key, is_new, should_save) =
                                            st.ledger.lock().map_or_else(
                                                |_| (String::new(), false, false),
                                                |mut l| {
                                                    l.record(t_name, cls, &req, &r_cs, &r_go, &r_rs)
                                                },
                                            );
                                        if should_save
                                            && let Ok(saved_path) = save_divergence(
                                                &od,
                                                t_name,
                                                cls,
                                                &req,
                                                &r_cs,
                                                &r_go,
                                                &r_rs,
                                                if is_new && cls != TriState::GoOutlier {
                                                    Some(&mut trio)
                                                } else {
                                                    None
                                                },
                                            )
                                            && is_new
                                            && cls != TriState::GoOutlier
                                        {
                                            println!(
                                                "[NEW {}] cluster={cluster_key} -> {}",
                                                cls.label(),
                                                saved_path.display()
                                            );
                                            let _ = sh_tx.try_send(saved_path);
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                st.harness_errors.fetch_add(1, Ordering::Relaxed);
                                eprintln!("[soak-oracle-{o_id}] {t_name}: {e}");
                            }
                        }
                    }
                })
                .map_err(|e| format!("spawn oracle worker {o_id}: {e}"))?;
            oracle_handles.push(h);
        }
    }
    drop(shrink_tx);

    // Spawn fuzz generator / in-process self-check workers.
    let mut fuzz_handles = Vec::new();
    for w_id in 0..cfg.fuzz_workers.max(1) {
        let st = Arc::clone(&state);
        let tx: SyncSender<(&'static str, Value)> = req_tx.clone();
        let od = cfg.out_dir.clone();
        let seed = cfg.seed ^ ((w_id as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
        let no_oracle = cfg.no_oracle;
        let h = thread::Builder::new()
            .name(format!("soak-fuzz-{w_id}"))
            .spawn(move || {
                let mut rng = FuzzRng::new(seed);
                let mut buf = vec![0u8; 96];
                let mut iter = 0u64;
                // Dedicate worker 0 (and every 8th worker) primarily to the heavy 4-way internal probe
                // so fast stateless targets never starve deep state-machine checking.
                let heavy_worker = w_id % 8 == 0;
                while !st.stop.load(Ordering::Acquire) {
                    let t_name = if heavy_worker && rng.range(2) == 0 {
                        match rng.range(6) {
                            0 => "block_stm_high_contention_and_policy",
                            1 => "governance_election_and_fastpath_turnover",
                            2 => "witness_rules_and_nep_callbacks",
                            3 => "midchain_hardfork_and_committee_turnover",
                            4 => "wave3_fastpath_and_governance",
                            _ => "internal_4way_self_diff",
                        }
                    } else if rng.range(8) == 0 {
                        match rng.range(3) {
                            0 => "block_stm_high_contention_and_policy",
                            1 => "governance_election_and_fastpath_turnover",
                            _ => "witness_rules_and_nep_callbacks",
                        }
                    } else {
                        SOAK_TARGETS[rng.range(SOAK_TARGETS.len())]
                    };

                    if iter == 0 || rng.range(5) == 0 {
                        let len = 48 + rng.range(160);
                        buf.resize(len, 0);
                        rng.fill_bytes(&mut buf);
                    } else {
                        let (seed_opt, splice_snap): (Option<Vec<u8>>, Vec<Vec<u8>>) = st
                            .corpus
                            .read()
                            .ok()
                            .and_then(|map| {
                                let list = map.get(t_name)?;
                                if list.is_empty() {
                                    return None;
                                }
                                let chosen = list[rng.range(list.len())].clone();
                                let mut splice = Vec::with_capacity(4);
                                for _ in 0..4 {
                                    splice.push(list[rng.range(list.len())].clone());
                                }
                                Some((Some(chosen), splice))
                            })
                            .unwrap_or((None, Vec::new()));
                        if let Some(s) = seed_opt {
                            buf = s;
                        }
                        mutate_seed(&mut rng, &splice_snap, &mut buf);
                    }

                    let outcome = run_target(t_name, &buf, &st.bitmap);
                    st.total_execs.fetch_add(1, Ordering::Relaxed);
                    iter = iter.wrapping_add(1);

                    if let Some(bug) = outcome.internal_bug {
                        st.internal_bugs.fetch_add(1, Ordering::Relaxed);
                        eprintln!("[INTERNAL_BUG] target={t_name}: {bug}");
                        let bug_dir = od.join("internal_bugs");
                        let _ = std::fs::create_dir_all(&bug_dir);
                        let digest = neo_cryptography::Crypto::sha256(bug.as_bytes());
                        let p =
                            bug_dir.join(format!("{t_name}_{}.json", hex::encode(&digest[..6])));
                        if !p.exists() {
                            let _ = std::fs::write(
                                p,
                                serde_json::to_string_pretty(&json!({
                                    "target": t_name,
                                    "bug": bug,
                                    "seed_hex": hex::encode(&buf),
                                }))
                                .unwrap_or_default(),
                            );
                        }
                    }

                    if outcome.new_coverage {
                        if let Ok(mut map) = st.corpus.write() {
                            let list = map.entry(t_name.to_string()).or_default();
                            if list.len() < MAX_CORPUS_PER_TARGET {
                                list.push(buf.clone());
                                st.corpus_added.fetch_add(1, Ordering::Relaxed);
                            } else {
                                let idx = rng.range(list.len());
                                list[idx] = buf.clone();
                            }
                        }
                        if !no_oracle && let Some(req) = outcome.oracle_req {
                            let _ = tx.try_send((t_name, req));
                        }
                    } else if !no_oracle
                        && iter.is_multiple_of(4)
                        && let Some(req) = outcome.oracle_req
                    {
                        match tx.try_send((t_name, req)) {
                            Ok(()) | Err(TrySendError::Full(_)) => {}
                            Err(TrySendError::Disconnected(_)) => break,
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn fuzz worker {w_id}: {e}"))?;
        fuzz_handles.push(h);
    }
    drop(req_tx);

    // Main telemetry & checkpoint loop.
    let started = Instant::now();
    let mut last_telemetry = started;
    let mut last_checkpoint = started;
    while !state.stop.load(Ordering::Acquire) && started.elapsed() < cfg.duration {
        thread::sleep(Duration::from_millis(500));
        if last_telemetry.elapsed() >= TELEMETRY_INTERVAL {
            state.print_telemetry(started.elapsed());
            last_telemetry = Instant::now();
        }
        if last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL {
            state.save_checkpoint(&cfg.corpus_dir, &cfg.out_dir, started.elapsed());
            last_checkpoint = Instant::now();
        }
    }
    state.stop.store(true, Ordering::Release);

    for h in fuzz_handles {
        let _ = h.join();
    }
    for h in oracle_handles {
        let _ = h.join();
    }
    if let Some(h) = shrink_handle {
        let _ = h.join();
    }

    let elapsed = started.elapsed();
    state.print_telemetry(elapsed);
    state.save_checkpoint(&cfg.corpus_dir, &cfg.out_dir, elapsed);
    if state.internal_bugs.load(Ordering::Relaxed) > 0 {
        return Err("soak detected internal neo-rs bugs".to_string());
    }
    if state.rs_outliers.load(Ordering::Relaxed) > 0 {
        return Err("soak detected neo-rs consensus outliers".to_string());
    }
    if !cfg.no_oracle && state.oracle_checked.load(Ordering::Relaxed) == 0 {
        let harness_errors = state.harness_errors.load(Ordering::Relaxed);
        return Err(format!(
            "soak completed with zero effective oracle checks (harness_errors={harness_errors})"
        ));
    }
    println!(
        "[soak] finished cleanly -> {}",
        cfg.out_dir.join("soak_summary.json").display()
    );
    Ok(())
}
