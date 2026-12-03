//! Self-contained regression gate for the NeoVM differential vector corpus.
//!
//! `vectors/vm/diff-vectors.json` (synthetic opcode-boundary probes) and
//! `vectors/vm/chain-vectors.json` (real MainNet witness scripts) are produced
//! for the cross-implementation lane: `neo-rpc-client/examples/vm_diff_runner.rs`
//! (Rust) and `tools/csharp-vm-runner` (C#) emit the same envelope and
//! `scripts/vm-diff.py` compares them field-by-field. That lane needs a .NET
//! reference build and is run manually / in the compatibility workflow.
//!
//! This test closes the gap that the corpus had **no automated `cargo test`
//! consumer**: it replays every vector through the *same bare-engine path* the
//! Rust runner uses (`ExecutionEngine::new(None)` -> `Script::new_relaxed` ->
//! `load_script(rvcount = -1, 0)` -> `execute()`) and pins the Rust-side
//! baseline so a VM change cannot silently drift where scripts stop.
//!
//! Scope boundary (deliberate): this is a Rust-side regression guard, not the
//! authoritative C# alignment proof. Per-vector result-stack / fault-family
//! equality against C# remains `scripts/vm-diff.py` + `tools/csharp-vm-runner`.
//! The pinned census below was captured from the verified v0.22.0 VM, whose
//! contiguous MainNet state-root sweep [0, 13_141_250] matched C# with zero
//! mismatches (`reports/mainnet-replay-root-sweep`).
//!
//! Complements the hand-baked `csharp_vm_vectors.rs` parity probes (inline hex,
//! 26 cases) by consuming the full generated JSON corpora end-to-end.

use neo_cryptography::Hex;
use neo_vm::{ExecutionEngine, Script, VmState};
use serde_json::Value;

const DIFF_VECTORS: &str = include_str!("../../vectors/vm/diff-vectors.json");
const CHAIN_VECTORS: &str = include_str!("../../vectors/vm/chain-vectors.json");

/// Outcome of replaying one vector on the bare engine.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    /// "HALT" | "FAULT" | "NONE" | "BREAK".
    state: String,
    /// Coarse fault family (mirrors the runner's `classify`), or None.
    fault: Option<String>,
    /// Set only when the harness itself could not run the vector.
    harness_error: Option<String>,
}

/// Decode a hex script exactly like the runner (odd length / bad digit = error).
fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err(format!("odd-length hex script ({} chars)", s.len()));
    }
    Hex::try_decode(s).map_err(|err| format!("bad hex: {err}"))
}

/// Coarse fault classification, copied from `vm_diff_runner.rs` so the family
/// vocabulary matches the cross-implementation lane.
fn classify(message: &str) -> String {
    let m = message.to_ascii_lowercase();
    if m.contains("overflow") {
        "overflow".into()
    } else if m.contains("underflow")
        || m.contains("stack is empty")
        || m.contains("empty stack")
        || m.contains("insufficient")
        || m.contains("pop")
    {
        "underflow".into()
    } else if m.contains("divide") || m.contains("division") || m.contains("modulo by zero") {
        "divzero".into()
    } else if m.contains("index") || m.contains("out of bounds") || m.contains("range") {
        "range".into()
    } else if m.contains("type")
        || m.contains("cast")
        || m.contains("expected")
        || m.contains("not a")
    {
        "type".into()
    } else if m.contains("unexpected") || m.contains("invalid") || m.contains("bad") {
        "invalid".into()
    } else {
        "other".into()
    }
}

/// Replay one vector through the runner's exact bare-engine path.
fn run_one(script_hex: &str, rvcount: Option<i64>) -> Outcome {
    let code = match decode_hex(script_hex) {
        Ok(code) => code,
        Err(err) => {
            return Outcome {
                state: "HARNESS_ERROR".into(),
                fault: None,
                harness_error: Some(err),
            };
        }
    };

    let mut engine = ExecutionEngine::new(None);
    let mut fault = None;
    let script = Script::new_relaxed(code);
    let rvcount = rvcount.unwrap_or(-1) as i32;
    if let Err(err) = engine.load_script(script, rvcount, 0) {
        fault = Some(classify(&err.to_string()));
    } else {
        engine.execute();
        if let Some(exception) = engine.uncaught_exception() {
            fault = Some(classify(&format!("{exception:?}")));
        }
    }

    let state = engine.state();
    let state_name = match state.final_name() {
        Some(name) => name.to_string(),
        None => match state {
            VmState::None => "NONE".to_string(),
            VmState::Break => "BREAK".to_string(),
            VmState::Halt => "HALT".to_string(),
            VmState::Fault => "FAULT".to_string(),
        },
    };

    Outcome {
        state: state_name,
        fault,
        harness_error: None,
    }
}

/// Parse the corpus and replay every vector, returning (name, outcome) pairs.
fn replay(corpus: &str) -> Vec<(String, Outcome)> {
    let file: Value = serde_json::from_str(corpus).expect("vector corpus is valid JSON");
    let vectors = file["vectors"]
        .as_array()
        .expect("corpus has a vectors array");
    let mut out = Vec::with_capacity(vectors.len());
    for vector in vectors {
        let name = vector["name"].as_str().expect("vector name").to_string();
        let script = vector["script"].as_str().expect("vector script");
        let rvcount = vector.get("rvcount").and_then(Value::as_i64);
        out.push((name.clone(), run_one(script, rvcount)));
    }
    out
}

fn census(results: &[(String, Outcome)]) -> (usize, usize, usize) {
    let halt = results.iter().filter(|(_, o)| o.state == "HALT").count();
    let fault = results.iter().filter(|(_, o)| o.state == "FAULT").count();
    let harness = results
        .iter()
        .filter(|(_, o)| o.harness_error.is_some())
        .count();
    (halt, fault, harness)
}

/// Every vector must reach a terminal state with no harness error: the bare VM
/// can load and run the whole corpus (real MainNet scripts included) without
/// panicking or getting stuck.
fn assert_clean_terminal(results: &[(String, Outcome)], label: &str) {
    for (name, outcome) in results {
        assert!(
            outcome.harness_error.is_none(),
            "{label}: harness error for {name}: {:?}",
            outcome.harness_error
        );
        assert!(
            outcome.state == "HALT" || outcome.state == "FAULT",
            "{label}: {name} did not reach a terminal state: {} ({:?})",
            outcome.state,
            outcome.fault
        );
    }
}

#[test]
fn diff_vectors_replay_clean_and_match_census() {
    let results = replay(DIFF_VECTORS);
    assert_clean_terminal(&results, "diff-vectors");
    let (halt, fault, harness) = census(&results);
    eprintln!(
        "diff-vectors census: total={} HALT={halt} FAULT={fault} harness_error={harness}",
        results.len()
    );
    assert_eq!(harness, 0, "diff-vectors must have zero harness errors");
    // Pinned Rust-side baseline (verified v0.22.0 VM). The 14 FAULTs are the
    // intentional boundary probes (divzero / overflow / invalid shift /
    // unregistered syscall / range / underflow / assert). Any drift here means
    // the bare VM changed where a probe stops: re-verify against C# via
    // scripts/vm-diff.py before updating these numbers.
    assert_eq!(results.len(), 99, "diff-vectors corpus size drifted");
    assert_eq!(halt, 85, "diff-vectors HALT census drifted");
    assert_eq!(fault, 14, "diff-vectors FAULT census drifted");
}

#[test]
fn chain_vectors_replay_clean_and_match_census() {
    let results = replay(CHAIN_VECTORS);
    assert_clean_terminal(&results, "chain-vectors");
    let (halt, fault, harness) = census(&results);
    eprintln!(
        "chain-vectors census: total={} HALT={halt} FAULT={fault} harness_error={harness}",
        results.len()
    );
    assert_eq!(harness, 0, "chain-vectors must have zero harness errors");
    // Pinned Rust-side baseline. 561 HALT / 147 FAULT reproduces EXACTLY the
    // census recorded when this corpus was differential-verified against C#
    // (see overview.md): the 147 FAULTs are real witness scripts whose SYSCALL
    // stops identically on a bare engine. Drift => re-verify against C# first.
    assert_eq!(results.len(), 708, "chain-vectors corpus size drifted");
    assert_eq!(halt, 561, "chain-vectors HALT census drifted");
    assert_eq!(fault, 147, "chain-vectors FAULT census drifted");
}

/// Replaying the corpus twice must yield identical behaviour: the bare VM is
/// deterministic for these scripts (no host, no randomness, no time).
#[test]
fn bare_vm_replay_is_deterministic() {
    for (label, corpus) in [
        ("diff-vectors", DIFF_VECTORS),
        ("chain-vectors", CHAIN_VECTORS),
    ] {
        let first = replay(corpus);
        let second = replay(corpus);
        assert_eq!(first.len(), second.len(), "{label}: vector count changed");
        for ((name_a, a), (name_b, b)) in first.iter().zip(second.iter()) {
            assert_eq!(name_a, name_b, "{label}: vector order changed");
            assert_eq!(a, b, "{label}: non-deterministic outcome for {name_a}");
        }
    }
}

/// Semantic sentinel: a pure arithmetic probe must HALT with the exact value,
/// anchoring correctness beyond the aggregate census. `11129e` = PUSH1 PUSH2 ADD.
#[test]
fn arithmetic_sentinel_halts_with_exact_value() {
    let outcome = run_one("11129e", None);
    assert_eq!(outcome.state, "HALT");
    assert!(outcome.fault.is_none());
    assert!(outcome.harness_error.is_none());

    let mut engine = ExecutionEngine::new(None);
    engine
        .load_script(
            Script::new_relaxed(Hex::try_decode("11129e").unwrap()),
            -1,
            0,
        )
        .expect("load sentinel");
    engine.execute();
    assert!(matches!(engine.state(), VmState::Halt));
    let stack: Vec<_> = engine.result_stack().iter().collect();
    assert_eq!(stack.len(), 1, "sentinel leaves one result");
    assert_eq!(
        stack[0].as_integer().expect("integer result"),
        num_bigint::BigInt::from(3),
        "PUSH1 PUSH2 ADD must equal 3"
    );
}
