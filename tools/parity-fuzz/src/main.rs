//! 24-core coverage-guided structure-aware 3-way differential fuzzer and shrinker.

#![forbid(unsafe_code)]

mod analysis;
mod coverage;
mod oracle_pool;
mod shrink;
mod soak;
mod soak_probes;
mod targets;

use clap::{Parser, Subcommand};
use coverage::{CoverageBitmap, FuzzRng, mutate_seed};
use oracle_pool::{ThreeWayTrio, TriState, save_divergence};
use parking_lot_stub::Mutex;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use targets::{ALL_TARGETS, SOAK_TARGETS, run_target};

mod parking_lot_stub {
    pub(crate) use std::sync::Mutex;
}

#[derive(Debug, Parser)]
#[command(
    name = "neo-parity-fuzz",
    about = "Coverage-guided 3-way Neo N3 differential fuzzer"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Lists all 7 structure-aware fuzz targets.
    ListTargets,
    /// Runs the 24-core coverage-guided fuzzer with periodic/new-edge 3-way verification.
    Fuzz {
        /// Target name or `all`.
        #[arg(long, default_value = "all")]
        target: String,
        /// In-process coverage-guided iterations per target.
        #[arg(long, default_value_t = 10_000)]
        iterations: usize,
        /// Rayon worker thread count (defaults to logical CPU count).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        /// Maximum new-edge/sampled inputs escalated to the 3-way oracle pool per target.
        #[arg(long, default_value_t = 200)]
        oracle_verify_cap: usize,
        /// Deterministic base seed.
        #[arg(long, default_value_t = 20261220)]
        seed: u64,
        /// Directory for archived divergences.
        #[arg(long, default_value = "tools/parity-oracle/divergences")]
        out_dir: PathBuf,
        /// Skip spawning external C#/Go/Rust oracle subprocesses (in-process only).
        #[arg(long)]
        no_oracle: bool,
    },
    /// Runs the continuous multi-hour streaming soak engine with 4-way self-checks,
    /// watchdog-guarded oracle pools, cluster deduplication, auto-shrink, and checkpoints.
    Soak {
        /// Total runtime duration (e.g. `30s`, `5m`, `4h`, `12h`).
        #[arg(long, default_value = "4h")]
        duration: String,
        /// Number of parallel fuzz/self-check generator threads.
        #[arg(long, default_value_t = 16)]
        fuzz_workers: usize,
        /// Number of persistent 3-way oracle subprocess trios.
        #[arg(long, default_value_t = 8)]
        oracle_pools: usize,
        /// Directory for persisted coverage bitmap, corpus seeds, and cluster ledger.
        #[arg(long, default_value = "tools/parity-oracle/corpus")]
        corpus_dir: PathBuf,
        /// Directory for deduplicated divergence JSONs, shrunk PoCs, and `soak_summary.json`.
        #[arg(long, default_value = "tools/parity-oracle/divergences")]
        out_dir: PathBuf,
        /// Deterministic base seed.
        #[arg(long, default_value_t = 20261220)]
        seed: u64,
        /// Skip spawning external C#/Go/Rust oracle subprocesses (in-process self-checks only).
        #[arg(long)]
        no_oracle: bool,
    },
    /// Minimizes a recorded divergence JSON via delta-debugging.
    Shrink {
        /// Path to the divergence JSON containing `req`.
        #[arg(long)]
        input: PathBuf,
        /// Output root directory containing `neors_bugs/`, `csharp_bugs/`, etc.
        #[arg(long, default_value = "tools/parity-oracle/divergences")]
        output_dir: PathBuf,
    },
    /// Runs deep 3-way forensics (causal blame, decoded Neo N3 storage diffs,
    /// and instruction-level `exec_trace` alignment) on a request or divergence JSON.
    Analyze {
        /// Path to a divergence JSON (with `req`) or a raw oracle request JSON.
        #[arg(long)]
        input: PathBuf,
        /// Optional path to write the enriched JSON forensics report.
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

fn main() {
    let cli = Cli::parse();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map_or_else(|| PathBuf::from("."), PathBuf::from);

    match cli.command {
        Commands::ListTargets => {
            for t in SOAK_TARGETS {
                println!("{t}");
            }
        }
        Commands::Soak {
            duration,
            fuzz_workers,
            oracle_pools,
            corpus_dir,
            out_dir,
            seed,
            no_oracle,
        } => {
            let parsed_duration = match soak::parse_duration(&duration) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("invalid --duration: {e}");
                    std::process::exit(2);
                }
            };
            let cfg = soak::SoakConfig {
                duration: parsed_duration,
                fuzz_workers,
                oracle_pools,
                corpus_dir,
                out_dir,
                seed,
                no_oracle,
            };
            if let Err(e) = soak::run_soak(&repo_root, &cfg) {
                eprintln!("soak exited with error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Shrink { input, output_dir } => {
            if let Err(err) = shrink::shrink_divergence(&repo_root, &input, &output_dir) {
                eprintln!("shrink failed: {err}");
                std::process::exit(1);
            }
        }
        Commands::Analyze { input, output } => {
            let raw = match std::fs::read_to_string(&input) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("read {} failed: {e}", input.display());
                    std::process::exit(1);
                }
            };
            let doc: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("parse {} failed: {e}", input.display());
                    std::process::exit(1);
                }
            };
            let target_name = doc
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("analyze")
                .to_string();
            let req = doc.get("req").cloned().unwrap_or(doc);
            let mut trio = match ThreeWayTrio::spawn_from_repo(&repo_root) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("failed to spawn 3-way oracle trio: {e}");
                    std::process::exit(1);
                }
            };
            let (st, r_cs, r_go, r_rs) = match trio.evaluate(&req) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("3-way evaluate failed: {e}");
                    std::process::exit(1);
                }
            };
            let forensics = analysis::build_forensics_report(
                Some(&mut trio),
                &target_name,
                st,
                &req,
                &r_cs,
                &r_go,
                &r_rs,
            );
            println!("{}", analysis::format_forensics_summary(&forensics));
            if let Some(out_path) = output {
                let enriched = json!({
                    "target": target_name,
                    "classification": st.label(),
                    "forensics": forensics,
                    "req": req,
                    "responses": { "cs": r_cs, "go": r_go, "rs": r_rs },
                });
                if let Some(parent) = out_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Err(e) = std::fs::write(
                    &out_path,
                    serde_json::to_string_pretty(&enriched).unwrap_or_default(),
                ) {
                    eprintln!("write {} failed: {e}", out_path.display());
                    std::process::exit(1);
                }
                println!("Forensics written to {}", out_path.display());
            }
        }
        Commands::Fuzz {
            target,
            iterations,
            threads,
            oracle_verify_cap,
            seed,
            out_dir,
            no_oracle,
        } => {
            if threads > 0 {
                let _ = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build_global();
            }
            let selected: Vec<&str> = if target == "all" {
                ALL_TARGETS.to_vec()
            } else {
                vec![target.as_str()]
            };

            let mut summary = Vec::new();
            let mut total_rs_bugs = 0usize;
            let mut total_internal_bugs = 0usize;
            let mut trio = if no_oracle {
                None
            } else {
                match ThreeWayTrio::spawn_from_repo(&repo_root) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        eprintln!(
                            "warning: could not start 3-way oracle trio ({e}); running in-process only"
                        );
                        None
                    }
                }
            };

            for (t_idx, &t_name) in selected.iter().enumerate() {
                let bitmap = Arc::new(CoverageBitmap::new());
                let corpus: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
                let candidates: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
                let internal_bugs = Arc::new(AtomicUsize::new(0));
                let start = Instant::now();
                let worker_count = rayon::current_num_threads().max(1);
                let per_worker = (iterations / worker_count).max(1);
                let target_seed = seed.wrapping_add((t_idx as u64).wrapping_mul(0x9E37_79B9));

                std::thread::scope(|s| {
                    for w_id in 0..worker_count {
                        let bitmap = Arc::clone(&bitmap);
                        let corpus = Arc::clone(&corpus);
                        let candidates = Arc::clone(&candidates);
                        let internal_bugs = Arc::clone(&internal_bugs);
                        s.spawn(move || {
                            let mut rng = FuzzRng::new(
                                target_seed ^ ((w_id as u64 + 1).wrapping_mul(0xBF58_476D)),
                            );
                            let mut buf = vec![0u8; 64];
                            for i in 0..per_worker {
                                if i == 0 || rng.range(4) == 0 {
                                    let len = 32 + rng.range(96);
                                    buf.resize(len, 0);
                                    rng.fill_bytes(&mut buf);
                                } else {
                                    let (snap, splice_snap) =
                                        corpus.lock().ok().map_or((None, Vec::new()), |c| {
                                            if c.is_empty() {
                                                (None, Vec::new())
                                            } else {
                                                let chosen = c[rng.range(c.len())].clone();
                                                let mut splice = Vec::with_capacity(4);
                                                for _ in 0..4 {
                                                    splice.push(c[rng.range(c.len())].clone());
                                                }
                                                (Some(chosen), splice)
                                            }
                                        });
                                    if let Some(s) = snap {
                                        buf = s;
                                    }
                                    mutate_seed(&mut rng, &splice_snap, &mut buf);
                                }

                                let outcome = run_target(t_name, &buf, &bitmap);
                                if let Some(bug) = outcome.internal_bug {
                                    internal_bugs.fetch_add(1, Ordering::Relaxed);
                                    eprintln!("[INTERNAL_BUG] target={t_name}: {bug}");
                                }
                                if outcome.new_coverage {
                                    if let Ok(mut c) = corpus.lock()
                                        && c.len() < 2048
                                    {
                                        c.push(buf.clone());
                                    }
                                    if let Some(req) = outcome.oracle_req
                                        && let Ok(mut cand) = candidates.lock()
                                        && cand.len() < oracle_verify_cap
                                    {
                                        cand.push(req);
                                    }
                                } else if let Some(req) = outcome.oracle_req
                                    && i % 100 == 0
                                    && let Ok(mut cand) = candidates.lock()
                                    && cand.len() < oracle_verify_cap
                                {
                                    cand.push(req);
                                }
                            }
                        });
                    }
                });

                let exec_total = per_worker * worker_count;
                let elapsed = start.elapsed().as_secs_f64();
                let eps = (exec_total as f64 / elapsed.max(0.000_1)) as u64;
                let edges = bitmap.active_edges();
                let cands = candidates.lock().map_or_default(|v| v.clone());
                let int_bugs = internal_bugs.load(Ordering::Relaxed);
                total_internal_bugs += int_bugs;

                let (mut match_n, mut rs_n, mut go_n, mut cs_n, mut split_n, mut herr_n) =
                    (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
                if let Some(ref mut pool) = trio {
                    for req in &cands {
                        match pool.evaluate(req) {
                            Ok((st, r_cs, r_go, r_rs)) => match st {
                                TriState::AllMatch => match_n += 1,
                                TriState::RsOutlier => {
                                    rs_n += 1;
                                    let _ = save_divergence(
                                        &out_dir,
                                        t_name,
                                        st,
                                        req,
                                        &r_cs,
                                        &r_go,
                                        &r_rs,
                                        Some(pool),
                                    );
                                }
                                TriState::GoOutlier => {
                                    go_n += 1;
                                    let _ = save_divergence(
                                        &out_dir, t_name, st, req, &r_cs, &r_go, &r_rs, None,
                                    );
                                }
                                TriState::CsOutlier => {
                                    cs_n += 1;
                                    let _ = save_divergence(
                                        &out_dir,
                                        t_name,
                                        st,
                                        req,
                                        &r_cs,
                                        &r_go,
                                        &r_rs,
                                        Some(pool),
                                    );
                                }
                                TriState::ThreeWaySplit => {
                                    split_n += 1;
                                    let _ = save_divergence(
                                        &out_dir,
                                        t_name,
                                        st,
                                        req,
                                        &r_cs,
                                        &r_go,
                                        &r_rs,
                                        Some(pool),
                                    );
                                }
                                TriState::HarnessError => herr_n += 1,
                            },
                            Err(e) => {
                                herr_n += 1;
                                eprintln!("[ORACLE_ERR] {t_name}: {e}");
                            }
                        }
                    }
                }
                total_rs_bugs += rs_n;

                println!(
                    "[{t_name:<24}] execs={exec_total:<6} ({eps:>7} exec/s) edges={edges:<4} int_bugs={int_bugs} | 3way={} match={match_n} RS={rs_n} GO={go_n} CS={cs_n} SPLIT={split_n} herr={herr_n}",
                    cands.len()
                );
                summary.push(json!({
                    "target": t_name,
                    "execs": exec_total,
                    "elapsed_secs": (elapsed * 100.0).round() / 100.0,
                    "exec_per_sec": eps,
                    "active_edges": edges,
                    "internal_bugs": int_bugs,
                    "oracle_checked": cands.len(),
                    "ALL_MATCH": match_n,
                    "RS_OUTLIER": rs_n,
                    "GO_OUTLIER": go_n,
                    "CS_OUTLIER": cs_n,
                    "THREE_WAY_SPLIT": split_n,
                    "HARNESS_ERROR": herr_n,
                }));
            }

            let _ = std::fs::create_dir_all(&out_dir);
            let report_path = out_dir.join("fuzz_summary.json");
            let _ = std::fs::write(
                &report_path,
                serde_json::to_string_pretty(&json!({ "targets": summary })).unwrap_or_default(),
            );
            println!("Fuzz summary written to {}", report_path.display());

            if total_rs_bugs > 0 || total_internal_bugs > 0 {
                std::process::exit(1);
            }
        }
    }
}
