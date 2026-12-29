#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::{Args, EXIT_OK, EXIT_USAGE, EXIT_VERIFICATION_FAILED, OpenMode, run, run_cli};
use clap::Parser;
use neo_primitives::UInt256;
use neo_system::state_service::StateRoot;
use neo_system::state_service::record_schema;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[test]
fn cli_exit_codes_follow_the_verdict() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    write_database(&db, &seeds(0, 3, 1), Some(3));

    let matching = tmp.path().join("matching.jsonl");
    write_reference(&matching, &seeds(0, 3, 1));
    assert_eq!(
        run_cli(args(&db, &matching, &tmp.path().join("ok.json"))),
        EXIT_OK,
        "a fully matching sweep exits 0"
    );

    let mut rows = seeds(0, 3, 1);
    rows[2].1 = hash_for(2, 6);
    let mismatched = tmp.path().join("mismatched.jsonl");
    write_reference(&mismatched, &rows);
    assert_eq!(
        run_cli(args(&db, &mismatched, &tmp.path().join("bad.json"))),
        EXIT_VERIFICATION_FAILED,
        "a mismatch exits 1"
    );

    let mut empty_db = args(Path::new(""), &matching, &tmp.path().join("usage.json"));
    empty_db.db = PathBuf::new();
    assert_eq!(
        run_cli(empty_db),
        EXIT_USAGE,
        "refused arguments exit 2 without opening anything"
    );
}

#[test]
fn no_mutation_options_or_empty_paths_are_accepted() {
    let parsed = Args::try_parse_from([
        "state-root-sweep",
        "--db",
        "db",
        "--reference",
        "reference.jsonl",
        "--output",
        "result.json",
        "--write",
    ]);
    assert!(parsed.is_err(), "a mutation flag must not exist");
    let flags = [
        "--repair",
        "--flush",
        "--compact",
        "--checkpoint",
        "--migrate",
        "--delete",
    ];
    for flag in flags {
        let parsed = Args::try_parse_from([
            "state-root-sweep",
            "--db",
            "db",
            "--reference",
            "reference.jsonl",
            "--output",
            "result.json",
            flag,
        ]);
        assert!(parsed.is_err(), "{flag} must not be accepted");
    }

    let parsed = Args::try_parse_from([
        "state-root-sweep",
        "--db",
        "db",
        "--reference",
        "reference.jsonl",
        "--output",
        "result.json",
    ])
    .expect("minimal invocation parses");
    assert!(
        parsed.stop_on_first_mismatch,
        "stop-on-first-mismatch defaults to true"
    );

    let tmp = fixture();
    let reference = tmp.path().join("reference.jsonl");
    write_reference(&reference, &seeds(0, 0, 1));
    let mut empty_db = args(Path::new(""), &reference, &tmp.path().join("result.json"));
    empty_db.db = PathBuf::new();
    let error = run(&empty_db).expect_err("an empty --db is refused");
    assert!(format!("{error:#}").contains("--db must not be empty"));
}

#[test]
fn resume_writes_progress_and_cleans_up_on_a_clean_pass() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let result = run(&run_args).expect("sweep runs");
    assert_eq!(result.exit_code, EXIT_OK);
    let json = report(&output);
    assert_eq!(json["resume"], serde_json::Value::Null);
    assert!(
        !run_args.progress_path().exists(),
        "a clean pass removes the side-car it wrote"
    );
}

#[test]
fn resume_continues_from_the_recorded_height() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");
    let progress = progress_path(&output);

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    // The interrupted run stopped after height 3 having compared heights
    // 0..=3 (all matching) and left a truncated final line behind.
    write_reference_lines(
        &progress,
        &[
            progress_line(&db, &reference, 0, 1, 2, 2),
            progress_line(&db, &reference, 0, 3, 4, 4),
            "truncated-line".to_owned(),
        ],
    );

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let result = run(&run_args).expect("sweep runs");
    assert_eq!(result.exit_code, EXIT_OK);

    let json = report(&output);
    // 4 heights from the side-car plus heights 4..=8 from this run.
    assert_eq!(json["comparison"]["compared_heights"], 9);
    assert_eq!(json["comparison"]["matches"], 9);
    assert_eq!(json["comparison"]["mismatches"], 0);
    assert_eq!(json["requested"]["total_heights"], 9);
    assert_eq!(json["resume"]["resumed_from"], 4);
    assert_eq!(json["resume"]["prior_height"], 3);
    assert_eq!(json["resume"]["prior_compared"], 4);
    assert_eq!(json["resume"]["removed"], true);
    assert!(
        !progress.exists(),
        "the resumed clean pass removes the side-car"
    );
}

#[test]
fn resume_past_the_end_reports_a_clean_pass() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    // The cursor is 8 and the interrupted run already verified height 8.
    write_reference_lines(
        &progress_path(&output),
        &[progress_line(&db, &reference, 0, 8, 9, 9)],
    );

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let result = run(&run_args).expect("sweep runs");
    assert_eq!(result.exit_code, EXIT_OK);

    let json = report(&output);
    assert_eq!(json["verdict"], "pass");
    assert_eq!(json["comparison"]["compared_heights"], 9);
    assert_eq!(json["comparison"]["sweep_complete"], true);
    // Nothing was left to compare: no segment ran in this invocation.
    assert_eq!(json["resume"]["resumed_from"], serde_json::Value::Null);
    assert_eq!(json["resume"]["prior_height"], 8);
    assert_eq!(json["resume"]["removed"], true);
}

#[test]
fn resume_refuses_a_side_car_that_recorded_problems() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    let mut record: serde_json::Value =
        serde_json::from_str(&progress_line(&db, &reference, 0, 3, 4, 3)).expect("progress record");
    record["mismatches"] = serde_json::json!(1);
    std::fs::write(progress_path(&output), format!("{record}\n")).expect("write side-car");

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let error = run(&run_args).expect_err("a side-car with problems is refused");
    assert!(format!("{error:#}").contains("rerun without --resume"));
    assert!(!output.exists(), "a refusal never writes the result file");
}

#[test]
fn resume_refuses_a_side_car_written_for_another_database_or_reference() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let other_db = tmp.path().join("other-db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_database(&other_db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    write_reference_lines(
        &progress_path(&output),
        &[progress_line(&db, &reference, 0, 3, 4, 4)],
    );

    let mut foreign_db = args(&other_db, &reference, &output);
    foreign_db.resume = true;
    let error = run(&foreign_db).expect_err("a foreign database is refused");
    assert!(format!("{error:#}").contains("was written for database"));

    // Same database, changed reference bytes: provenance no longer matches.
    write_reference(&reference, &seeds(0, 7, 1));
    let mut changed_reference = args(&db, &reference, &output);
    changed_reference.resume = true;
    let error = run(&changed_reference).expect_err("a changed reference is refused");
    assert!(format!("{error:#}").contains("no longer matches"));
}

#[test]
fn resume_refuses_when_start_height_differs() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    write_reference_lines(
        &progress_path(&output),
        &[progress_line(&db, &reference, 0, 3, 4, 4)],
    );

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    run_args.start_height = 1;
    let error = run(&run_args).expect_err("a different start height is refused");
    assert!(format!("{error:#}").contains("--start-height"));
}

#[test]
fn side_car_path_does_not_collide_across_output_extensions() {
    assert_eq!(
        progress_path(Path::new("result.json")),
        PathBuf::from("result.json.progress.jsonl")
    );
    assert_ne!(
        progress_path(Path::new("result")),
        progress_path(Path::new("result.json"))
    );
}

/// Three hops over one side-car. The first record lacks its trailing newline
/// (a crash mid-write); each later run must append after it, keep one cumulative
/// total and stop on the anomaly it was interrupted for.
#[test]
fn resume_keeps_cumulative_totals_across_several_interrupted_runs() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");
    let progress = progress_path(&output);

    write_reference(&reference, &seeds(0, 10, 1));
    // Hop 1: heights 8..=10 have no local record yet.
    write_database(&db, &seeds(0, 7, 1), Some(10));
    let torn = progress_line(&db, &reference, 0, 3, 4, 4);
    std::fs::write(&progress, &torn).expect("write torn side-car");

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    run_args.progress_every = 4;
    let result = run(&run_args).expect("first hop runs");
    assert_eq!(result.exit_code, EXIT_VERIFICATION_FAILED);
    assert_eq!(result.comparison.missing_local, 3);
    let records = progress_records(&progress);
    assert_eq!(records.len(), 2, "the torn record is kept and extended");
    assert_eq!(
        records[0],
        serde_json::from_str::<serde_json::Value>(&torn).expect("torn record")
    );
    assert_eq!(records[1]["height"], 7);
    assert_eq!(
        records[1]["compared"], 8,
        "4 from the side-car + 4 this hop"
    );
    assert_eq!(records[1]["matches"], 8);

    // Hop 2: height 8 was written meanwhile, height 10 is still missing.
    write_database(&db, &seeds(0, 9, 1), Some(10));
    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    run_args.progress_every = 2;
    let result = run(&run_args).expect("second hop runs");
    assert_eq!(result.exit_code, EXIT_VERIFICATION_FAILED);
    assert_eq!(result.comparison.missing_local, 1);
    let records = progress_records(&progress);
    assert_eq!(records.len(), 3);
    assert_eq!(records[2]["height"], 9);
    assert_eq!(
        records[2]["compared"], 10,
        "8 from the side-car + 2 this hop"
    );
    assert_eq!(records[2]["matches"], 10);

    // Hop 3: the range is complete; the clean pass folds in both earlier hops.
    write_database(&db, &seeds(0, 10, 1), Some(10));
    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let result = run(&run_args).expect("third hop runs");
    assert_eq!(result.exit_code, EXIT_OK);
    let json = report(&output);
    assert_eq!(json["comparison"]["compared_heights"], 11);
    assert_eq!(json["comparison"]["matches"], 11);
    assert_eq!(json["requested"]["total_heights"], 11);
    assert_eq!(json["resume"]["prior_height"], 9);
    assert_eq!(json["resume"]["prior_compared"], 10);
    assert_eq!(json["resume"]["resumed_from"], 10);
    assert_eq!(json["resume"]["removed"], true);
    assert!(!progress.exists(), "the clean pass removes the side-car");
}

#[test]
fn resume_treats_an_empty_side_car_as_a_fresh_start() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    // A run that stopped before its first cadence boundary leaves this behind.
    std::fs::write(progress_path(&output), "").expect("write empty side-car");

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let result = run(&run_args).expect("sweep runs");
    assert_eq!(result.exit_code, EXIT_OK);
    let json = report(&output);
    assert_eq!(json["comparison"]["compared_heights"], 9);
    assert_eq!(json["resume"], serde_json::Value::Null);
    assert!(!progress_path(&output).exists());
}

#[test]
fn resume_refuses_an_inconsistent_side_car() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    // Totals no anomaly-free run could have written for height 3.
    write_reference_lines(
        &progress_path(&output),
        &[progress_line(&db, &reference, 0, 3, 99, 99)],
    );

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let error = run(&run_args).expect_err("an inconsistent side-car is refused");
    assert!(format!("{error:#}").contains("is inconsistent"));
    assert!(!output.exists(), "a refusal never writes the result file");
}

#[test]
fn resume_refuses_a_side_car_above_the_resolved_end() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    write_database(&db, &seeds(0, 8, 1), Some(8));
    write_reference(&reference, &seeds(0, 8, 1));
    write_reference_lines(
        &progress_path(&output),
        &[progress_line(&db, &reference, 0, 8, 9, 9)],
    );

    // An explicit --end-height below the recorded height is a usage error,
    // reported in the error report the CLI always leaves behind.
    let mut narrow = args(&db, &reference, &output);
    narrow.resume = true;
    narrow.end_height = Some(5);
    assert_eq!(
        run_cli(narrow),
        EXIT_USAGE,
        "refused before any database is opened"
    );
    let json = report(&output);
    assert_eq!(json["verdict"], "error");
    assert_eq!(json["exit_code"], EXIT_USAGE);
    assert!(
        json["error"]
            .as_str()
            .is_some_and(|message| message.contains("above the resolved end height"))
    );
    assert!(
        progress_path(&output).exists(),
        "a refusal keeps the side-car for a rerun with the original arguments"
    );

    // The same height derived from the local cursor is refused as well.
    let shorter_db = tmp.path().join("shorter-db");
    write_database(&shorter_db, &seeds(0, 5, 1), Some(5));
    let other_output = tmp.path().join("other.json");
    write_reference_lines(
        &progress_path(&other_output),
        &[progress_line(&shorter_db, &reference, 0, 8, 9, 9)],
    );
    let mut cursor_bound = args(&shorter_db, &reference, &other_output);
    cursor_bound.resume = true;
    let error = run(&cursor_bound).expect_err("a cursor below the record is refused");
    assert!(format!("{error:#}").contains("above the resolved end height"));
    assert!(!other_output.exists());
}

#[test]
fn resume_without_an_end_height_ends_at_the_recorded_height() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");

    // No cursor and no --end-height: nothing names an end height but the
    // reference itself, which holds no row above the recorded one.
    write_database(&db, &seeds(0, 8, 1), None);
    write_reference(&reference, &seeds(0, 8, 1));
    write_reference_lines(
        &progress_path(&output),
        &[progress_line(&db, &reference, 0, 8, 9, 9)],
    );

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    let result = run(&run_args).expect("sweep runs");
    assert_eq!(result.exit_code, EXIT_OK);
    let json = report(&output);
    assert_eq!(json["verdict"], "pass");
    assert_eq!(json["requested"]["end_height"], 8);
    assert_eq!(json["requested"]["end_height_source"], "resume_point");
    assert_eq!(json["comparison"]["compared_heights"], 9);
    assert_eq!(json["requested"]["total_heights"], 9);
}

#[test]
fn resume_skips_progress_log_on_conflicting_duplicates() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");
    write_database(&db, &seeds(0, 4, 1), Some(4));
    let mut rows = seeds(0, 4, 1);
    rows.push((2, hash_for(2, 99)));
    write_reference(&reference, &rows);

    let mut run_args = args(&db, &reference, &output);
    run_args.resume = true;
    run_args.progress_every = 1;
    let res = run(&run_args).expect("sweep runs");
    assert_eq!(res.exit_code, EXIT_VERIFICATION_FAILED);
    assert!(
        !progress_path(&output).exists(),
        "conflicting reference must not produce a resumable progress sidecar"
    );

    let mut dup_val: serde_json::Value =
        serde_json::from_str(&progress_line(&db, &reference, 0, 2, 3, 3)).expect("json line");
    dup_val["duplicate_conflicting"] = serde_json::json!(1);
    write_reference_lines(&progress_path(&output), &[dup_val.to_string()]);
    let err = run_args
        .load_resume_point()
        .expect_err("sidecar with duplicate_conflicting must be rejected");
    assert!(format!("{err:#}").contains("duplicate_conflicting"));
}

#[test]
fn stops_at_end_height_before_trailing_malformed_key() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");
    write_database(&db, &seeds(0, 4, 1), Some(4));
    let mut bad_key = record_schema::state_root_record_key(4).to_array();
    bad_key.push(0x00);
    write_raw_value(&db, bad_key, vec![0xaa, 0xbb]);
    write_reference(&reference, &seeds(0, 4, 1));

    let run_args = args(&db, &reference, &output);
    let res = run(&run_args).expect("sweep runs");
    assert_eq!(res.exit_code, EXIT_OK);
    let json = report(&output);
    assert_eq!(json["comparison"]["decode_errors"], 0);
    assert_eq!(json["comparison"]["compared_heights"], 5);
}

#[test]
fn resume_and_missing_end_ignore_out_of_range_malformed_keys() {
    let tmp = fixture();
    let db = tmp.path().join("db");
    let reference = tmp.path().join("reference.jsonl");
    let output = tmp.path().join("result.json");
    write_database(&db, &seeds(0, 6, 1), Some(6));
    let mut bad_low = record_schema::state_root_record_key(4).to_array();
    bad_low.push(0x00);
    write_raw_value(&db, bad_low, vec![0xaa]);
    write_reference(&reference, &seeds(0, 6, 1));
    let mut run_args = args(&db, &reference, &output);
    run_args.start_height = 5;
    run_args.end_height = Some(6);
    let res = run(&run_args).expect("sweep runs");
    assert_eq!(res.exit_code, EXIT_OK);
    let json = report(&output);
    assert_eq!(json["comparison"]["decode_errors"], 0);
    assert_eq!(json["comparison"]["compared_heights"], 2);

    let db2 = tmp.path().join("db2");
    let ref2 = tmp.path().join("ref2.jsonl");
    let out2 = tmp.path().join("out2.json");
    write_database(&db2, &seeds(0, 3, 1), Some(4));
    let mut bad_high = record_schema::state_root_record_key(4).to_array();
    bad_high.push(0x00);
    write_raw_value(&db2, bad_high, vec![0xbb]);
    write_reference(&ref2, &seeds(0, 4, 1));
    let mut args2 = args(&db2, &ref2, &out2);
    args2.end_height = Some(4);
    let _ = run(&args2).expect("sweep runs");
    let json2 = report(&out2);
    assert_eq!(json2["comparison"]["decode_errors"], 0);
    assert_eq!(json2["comparison"]["missing_local"], 1);
}
