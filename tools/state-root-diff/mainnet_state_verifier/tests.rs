use super::offline::OfflineBlockSource;
use super::*;

#[test]
fn batch_durability_is_explicit_and_defaults_to_per_block_sync() {
    let default_args = Args::try_parse_from(["mainnet-state-verifier"]).unwrap();
    assert!(!default_args.batch_durable);
    let batch_args = Args::try_parse_from(["mainnet-state-verifier", "--batch-durable"]).unwrap();
    assert!(batch_args.batch_durable);
}

#[test]
fn cache_ab_and_fresh_audit_are_explicit_opt_ins() {
    let default_args = Args::try_parse_from(["mainnet-state-verifier"]).unwrap();
    assert!(!default_args.disable_mpt_node_cache);
    assert!(!default_args.new_audit_at_checkpoint);
    let experiment = Args::try_parse_from([
        "mainnet-state-verifier",
        "--disable-mpt-node-cache",
        "--new-audit-at-checkpoint",
    ])
    .unwrap();
    assert!(experiment.disable_mpt_node_cache);
    assert!(experiment.new_audit_at_checkpoint);
}

#[test]
fn process_memory_monitor_observes_current_process() {
    let mut monitor = ProcessMemoryMonitor::new().expect("current-process monitor");
    monitor.sample().expect("second RSS sample");
    let profile = monitor.profile();
    assert!(profile.initial_rss_bytes > 0);
    assert!(profile.final_rss_bytes > 0);
    assert!(profile.peak_rss_bytes >= profile.initial_rss_bytes);
    assert!(profile.peak_rss_bytes >= profile.final_rss_bytes);
    assert_eq!(profile.samples, 2);
}

#[test]
fn batch_parser_accepts_out_of_order_responses() {
    let expected = HashMap::from([
        (1, ("block".to_owned(), "getblock" as &'static str)),
        (2, ("root".to_owned(), "getstateroot" as &'static str)),
    ]);
    let payload = json!([
        {"jsonrpc":"2.0", "id":2, "result":{"index":0}},
        {"jsonrpc":"2.0", "id":1, "result":"block"}
    ]);
    let values = parse_batch_response(payload, &expected).expect("valid batch");
    assert_eq!(values.get("block").and_then(Value::as_str), Some("block"));
    assert_eq!(
        values
            .get("root")
            .and_then(|root| root.get("index"))
            .and_then(Value::as_u64),
        Some(0)
    );
}

#[test]
fn batch_parser_rejects_missing_duplicate_unknown_and_rpc_errors() {
    let expected = HashMap::from([(1, ("one".to_owned(), "getblock" as &'static str))]);
    for payload in [
        json!([]),
        json!([{"jsonrpc":"2.0", "id":2, "result":null}]),
        json!([{"jsonrpc":"2.0", "id":1, "error":{"code":-1,"message":"bad"}}]),
    ] {
        assert!(parse_batch_response(payload, &expected).is_err());
    }
    let expected = HashMap::from([(1, ("one".to_owned(), "getblock" as &'static str))]);
    let duplicate = json!([
        {"jsonrpc":"2.0", "id":1, "result":1},
        {"jsonrpc":"2.0", "id":1, "result":2}
    ]);
    assert!(parse_batch_response(duplicate, &expected).is_err());
}

#[test]
fn audit_resume_requires_the_exact_store_watermark() {
    let hash = UInt256::parse("0x1f4d1defa46faa5e7b9b8d3f79a06bec777d7c26c4aa5f6f5899a291daa87c15")
        .expect("hash");
    let root = UInt256::parse("0x58a5157b7e99eeabf631291f1747ec8eb12ab89461cda888492b17a301de81e8")
        .expect("root");
    let checkpoint = neo_validator::state::VerifiedPoint {
        height: 7,
        block_hash: hash,
        state_root: root,
    };
    let record = AuditRecord {
        height: 7,
        block_hash: hash.to_string(),
        state_root: root.to_string(),
        transaction_count: 2,
        receipts_verified: true,
        receipt_count: 4,
        offline_block_offset: None,
        offline_next_offset: None,
    };
    let mut file = tempfile::NamedTempFile::new().expect("audit file");
    serde_json::to_writer(file.as_file_mut(), &record).expect("write audit");
    // Appending the next record directly here would join two JSON objects.
    assert!(validate_audit_resume(file.as_file_mut(), Some(&checkpoint), true).is_err());
    file.as_file_mut().write_all(b"\n").expect("write newline");
    file.as_file_mut().flush().expect("flush audit");
    validate_audit_resume(file.as_file_mut(), Some(&checkpoint), true).expect("matching resume");
    assert!(validate_audit_resume(file.as_file_mut(), Some(&checkpoint), false).is_err());
    assert!(validate_audit_resume(file.as_file_mut(), None, true).is_err());

    let mut wrong_checkpoint = checkpoint.clone();
    wrong_checkpoint.height = 8;
    assert!(validate_audit_resume(file.as_file_mut(), Some(&wrong_checkpoint), true).is_err());
    assert!(validate_audit_resume_mode(file.as_file_mut(), Some(&checkpoint), true, true).is_err());
    let mut empty = tempfile::NamedTempFile::new().expect("empty audit");
    assert!(validate_audit_resume_mode(empty.as_file_mut(), None, true, true).is_err());
    validate_audit_resume_mode(empty.as_file_mut(), Some(&checkpoint), true, true)
        .expect("explicit fresh audit at a verified checkpoint");
    assert!(validate_audit_resume(empty.as_file_mut(), Some(&wrong_checkpoint), true).is_err());
}

fn sample_receipts() -> Vec<ExecutionReceipt> {
    vec![
        ExecutionReceipt {
            trigger: "OnPersist".to_owned(),
            vm_state: "HALT".to_owned(),
            gas_consumed: 0,
            has_exception: false,
        },
        ExecutionReceipt {
            trigger: "Application".to_owned(),
            vm_state: "FAULT".to_owned(),
            gas_consumed: 123_456,
            has_exception: true,
        },
    ]
}

#[test]
fn application_log_parser_is_strict_and_preserves_receipt_fields() {
    let hash = UInt256::parse("0x1f4d1defa46faa5e7b9b8d3f79a06bec777d7c26c4aa5f6f5899a291daa87c15")
        .expect("hash");
    let log = json!({
        "blockhash": hash.to_string(),
        "executions": [
            {"trigger":"OnPersist", "vmstate":"HALT", "gasconsumed":"0", "exception":null},
            {"trigger":"Application", "vmstate":"FAULT", "gasconsumed":123456, "exception":"failed"}
        ]
    });
    assert_eq!(
        parse_application_log(&log, hash).expect("valid application log"),
        sample_receipts()
    );
    let mut wrong_hash = log.clone();
    wrong_hash["blockhash"] = json!(UInt256::zero().to_string());
    assert!(parse_application_log(&wrong_hash, hash).is_err());
    assert!(parse_application_log(&json!({"blockhash":hash.to_string()}), hash).is_err());
    let mut invalid_exception = log.clone();
    invalid_exception["executions"][0]["exception"] = json!({"message":"failed"});
    assert!(parse_application_log(&invalid_exception, hash).is_err());
    let mut invalid_gas = log;
    invalid_gas["executions"][0]["gasconsumed"] = json!("not-a-number");
    assert!(parse_application_log(&invalid_gas, hash).is_err());
}

#[test]
fn receipt_comparison_rejects_field_order_count_and_availability_differences() {
    let expected = sample_receipts();
    assert_eq!(
        compare_execution_receipts(7, Some(&expected), Some(&expected))
            .expect("identical receipts"),
        2
    );
    for index in 0..expected.len() {
        for field in 0..4 {
            let mut different = expected.clone();
            match field {
                0 => different[index].trigger.push_str("Changed"),
                1 => different[index].vm_state = "NONE".to_owned(),
                2 => different[index].gas_consumed += 1,
                _ => different[index].has_exception = !different[index].has_exception,
            }
            assert!(compare_execution_receipts(7, Some(&expected), Some(&different)).is_err());
        }
    }
    let mut reversed = expected.clone();
    reversed.reverse();
    assert!(compare_execution_receipts(7, Some(&expected), Some(&reversed)).is_err());
    assert!(compare_execution_receipts(7, Some(&expected), Some(&expected[..1])).is_err());
    assert!(compare_execution_receipts(7, None, Some(&expected)).is_err());
    assert!(compare_execution_receipts(7, Some(&expected), None).is_err());
}

#[test]
fn upstream_receipt_disagreement_and_missing_logs_are_rejected() {
    let hash = UInt256::zero();
    let make_evidence = |executions| UpstreamEvidence {
        height: 7,
        raw_block: vec![1, 2, 3],
        state_root: hash,
        executions,
    };
    let primary = make_evidence(Some(sample_receipts()));
    let secondary = make_evidence(Some(sample_receipts()));
    assert!(compare_evidence(primary, secondary).is_ok());
    let primary = make_evidence(Some(sample_receipts()));
    let mut different = sample_receipts();
    different[1].gas_consumed += 1;
    let secondary = make_evidence(Some(different));
    assert!(compare_evidence(primary, secondary).is_err());
    let primary = make_evidence(Some(sample_receipts()));
    let secondary = make_evidence(None);
    assert!(compare_evidence(primary, secondary).is_err());
}

#[test]
fn offline_reference_gate_fails_closed_on_mismatch_missing_and_gaps() {
    use super::offline_run::ReferenceGate;
    let dir = tempfile::tempdir().unwrap();
    let roots = [
        neo_primitives::UInt256::from([1_u8; 32]),
        neo_primitives::UInt256::from([2_u8; 32]),
        neo_primitives::UInt256::from([3_u8; 32]),
    ];
    let path = dir.path().join("reference.jsonl");
    let text = format!(
        "{{\"height\":2,\"roothash\":\"{}\"}}\n{{\"height\":0,\"roothash\":\"{}\"}}\n{{\"height\":1,\"roothash\":\"{}\"}}\n",
        roots[2], roots[0], roots[1]
    );
    std::fs::write(&path, text).unwrap();
    let mut gate = ReferenceGate::build(&path, 0, 2, dir.path()).unwrap();
    assert!(gate.verify(0, roots[0]).is_ok());
    assert!(gate.verify(2, roots[2]).is_err());

    let mut gate = ReferenceGate::build(&path, 0, 2, dir.path()).unwrap();
    assert!(gate.verify(0, roots[1]).is_err());

    let gap_path = dir.path().join("gap.jsonl");
    std::fs::write(
        &gap_path,
        format!(
            "{{\"height\":0,\"roothash\":\"{}\"}}\n{{\"height\":2,\"roothash\":\"{}\"}}\n",
            roots[0], roots[2]
        ),
    )
    .unwrap();
    assert!(ReferenceGate::build(&gap_path, 0, 2, dir.path()).is_err());

    let conflict_path = dir.path().join("conflict.jsonl");
    std::fs::write(
        &conflict_path,
        format!(
            "{{\"height\":0,\"roothash\":\"{}\"}}\n{{\"height\":0,\"roothash\":\"{}\"}}\n{{\"height\":1,\"roothash\":\"{}\"}}\n",
            roots[0], roots[1], roots[1]
        ),
    )
    .unwrap();
    assert!(ReferenceGate::build(&conflict_path, 0, 1, dir.path()).is_err());
}

fn write_test_package(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().expect("offline package");
    file.as_file_mut().write_all(bytes).expect("write package");
    file.as_file_mut().flush().expect("flush package");
    file
}

fn genesis_package() -> (tempfile::NamedTempFile, Vec<u8>, u64) {
    let raw = general_purpose::STANDARD.decode("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACI6hnvVQEAAB2sK3wAAAAAAAAAAABrEj3YvscYZIhSu8eFleNTagWPnwEAAREA").expect("genesis Base64");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&raw);
    let next_offset = bytes.len() as u64;
    (write_test_package(&bytes), raw, next_offset)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_reference_replay_uses_and_reports_the_selected_mode() {
    let (package, _, _) = genesis_package();
    for mode in ["auto", "verify", "canonical"] {
        let dir = tempfile::tempdir().unwrap();
        let roots = dir.path().join("roots.jsonl");
        std::fs::write(&roots, concat!(
            r#"{"height":0,"roothash":"0x58a5157b7e99eeabf631291f1747ec8eb12ab89461cda888492b17a301de81e8"}"#,
            "\n"
        )).unwrap();
        let data_path = dir.path().join("store");
        let audit_path = dir.path().join("verified.jsonl");
        let args = Args::try_parse_from([
            "mainnet-state-verifier",
            "--offline-package",
            package.path().to_str().unwrap(),
            "--data-path",
            data_path.to_str().unwrap(),
            "--audit-path",
            audit_path.to_str().unwrap(),
            "--reference-roots",
            roots.to_str().unwrap(),
            "--execution-mode",
            mode,
        ])
        .unwrap();
        run_offline(args, package.path()).await.unwrap();
        let summary: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("last-run.json")).unwrap())
                .unwrap();
        assert_eq!(summary["execution_mode"], mode);
        assert_eq!(summary["reference_roots_compared"], 1);
        assert_eq!(summary["verified_through"], 0);
        assert_eq!(summary["complete_for_target"], true);
        assert_eq!(summary["receipts_verified"], false);
    }
}

#[test]
fn offline_import_batches_are_opt_in_and_exclusive() {
    assert!(Args::try_parse_from(["verifier", "--offline-block-batch"]).is_err());
    assert!(
        Args::try_parse_from([
            "verifier",
            "--offline-package",
            "chain.0.acc",
            "--offline-block-batch",
            "--disable-empty-block-batch",
        ])
        .is_err()
    );
    assert!(
        !Args::try_parse_from(["verifier", "--offline-package", "chain.0.acc"])
            .unwrap()
            .offline_block_batch
    );
}

fn mixed_package() -> tempfile::NamedTempFile {
    use neo_primitives::{WitnessScope, codec::SerializableExtensions};
    use neo_protocol::payloads::{Header, Signer, Transaction, Witness};
    let (_, raw, _) = genesis_package();
    let mut last = decode_block(&raw, 0).unwrap();
    let mut bytes = [0_u32.to_le_bytes(), 7_u32.to_le_bytes()].concat();
    bytes.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&raw);
    for height in 1..=6 {
        let mut header = Header::new();
        header.set_index(height);
        header.set_timestamp(last.timestamp() + 15_000);
        header.set_prev_hash(last.hash());
        header.set_next_consensus(*last.header.next_consensus());
        let mut block = Block::from_parts(header, Vec::new());
        if height % 3 == 2 {
            let mut tx = Transaction::new();
            tx.set_nonce(height);
            tx.set_system_fee(100_000);
            tx.set_valid_until_block(20);
            tx.set_signers(vec![Signer::new(
                *last.header.next_consensus(),
                WitnessScope::NONE,
            )]);
            tx.set_witnesses(vec![Witness::new()]);
            tx.set_script(vec![neo_vm::OpCode::RET.byte()]);
            block.transactions.push(tx);
            block.rebuild_merkle_root();
        }
        let raw = block.to_array().unwrap();
        bytes.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&raw);
        last = block;
    }
    write_test_package(&bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_durable_batch_publishes_no_partial_audit() {
    let package = mixed_package();
    let dir = tempfile::tempdir().unwrap();
    let data_path = dir.path().join("store");
    let audit_path = dir.path().join("verified.jsonl");
    let roots = dir.path().join("roots.jsonl");
    fs::write(&roots, format!(
        "{}\n{}\n",
        json!({"height":0, "roothash":"0x58a5157b7e99eeabf631291f1747ec8eb12ab89461cda888492b17a301de81e8"}),
        json!({"height":1, "roothash": UInt256::zero().to_string()}),
    )).unwrap();
    let args = Args::try_parse_from([
        "verifier",
        "--offline-package",
        package.path().to_str().unwrap(),
        "--data-path",
        data_path.to_str().unwrap(),
        "--audit-path",
        audit_path.to_str().unwrap(),
        "--reference-roots",
        roots.to_str().unwrap(),
        "--batch-durable",
        "--end",
        "1",
    ])
    .unwrap();
    let error = run_offline(args, package.path()).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("state root mismatch at height 1"),
        "{error:#}"
    );
    assert!(fs::read(&audit_path).unwrap().is_empty());
    assert!(!dir.path().join("last-run.json").exists());
    // Execution can have committed even when the reference comparison fails.
    // A fresh opener must see that checkpoint, never a published verification.
    let reopened = NeoExecutor::open(ProtocolSettings::mainnet(), &data_path).unwrap();
    assert_eq!(reopened.height().unwrap(), Some(1));
    reopened.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_import_and_serial_execution_have_identical_audits_after_resume() {
    let package = mixed_package();
    let mut audits = Vec::new();
    for flag in ["--disable-empty-block-batch", "--offline-block-batch"] {
        let dir = tempfile::tempdir().unwrap();
        let data_path = dir.path().join("store");
        let audit_path = dir.path().join("verified.jsonl");
        for end in ["3", "6"] {
            let args = Args::try_parse_from([
                "verifier",
                "--offline-package",
                package.path().to_str().unwrap(),
                "--data-path",
                data_path.to_str().unwrap(),
                "--audit-path",
                audit_path.to_str().unwrap(),
                "--execution-mode",
                "auto",
                "--end",
                end,
                flag,
            ])
            .unwrap();
            run_offline(args, package.path()).await.unwrap();
        }
        let summary: Value =
            serde_json::from_slice(&fs::read(dir.path().join("last-run.json")).unwrap()).unwrap();
        assert_eq!(summary["initial_height"], 3);
        assert_eq!(summary["verified_through"], 6);
        assert_eq!(
            summary["offline_block_batch"],
            flag == "--offline-block-batch"
        );
        let audit = fs::read_to_string(audit_path).unwrap();
        assert_eq!(audit.lines().count(), 7);
        assert_eq!(audit.matches(r#""transaction_count":1"#).count(), 2);
        if flag == "--offline-block-batch" {
            let audit_path = dir.path().join("verified.jsonl");
            fs::write(&audit_path, audit.trim_end()).unwrap();
            let args = Args::try_parse_from([
                "verifier",
                "--offline-package",
                package.path().to_str().unwrap(),
                "--data-path",
                data_path.to_str().unwrap(),
                "--audit-path",
                audit_path.to_str().unwrap(),
                "--repair-offline-audit",
            ])
            .unwrap();
            repair_offline_audit(&args, package.path()).unwrap();
            assert_eq!(fs::read_to_string(&audit_path).unwrap(), audit);
            assert_eq!(
                fs::read_to_string(dir.path().join("verified.jsonl.pre-repair-6")).unwrap(),
                audit.trim_end()
            );
        }
        audits.push(audit);
    }
    assert_eq!(audits[0], audits[1]);
}

#[test]
fn offline_package_reader_matches_neo_cli_layout_and_resume_offsets() {
    let (package, raw, next_offset) = genesis_package();
    let mut source = OfflineBlockSource::open(package.path()).expect("open package");
    assert_eq!(source.start, 0);
    assert_eq!(source.end, 0);
    let batch = source.read_batch(0, 0).expect("read genesis");
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].raw, raw);
    assert_eq!(batch[0].block_offset, 8);
    assert_eq!(batch[0].next_offset, next_offset);
    assert!(source.read_one().is_err());

    let mut source = OfflineBlockSource::open(package.path()).expect("reopen package");
    let checkpoint = neo_validator::state::VerifiedPoint {
        height: 0,
        block_hash: decode_block(&raw, 0).expect("genesis").hash(),
        state_root: UInt256::zero(),
    };
    let record = AuditRecord {
        height: 0,
        block_hash: checkpoint.block_hash.to_string(),
        state_root: checkpoint.state_root.to_string(),
        transaction_count: 0,
        receipts_verified: false,
        receipt_count: 0,
        offline_block_offset: Some(8),
        offline_next_offset: Some(next_offset),
    };
    source.resume(&checkpoint, &record).expect("exact resume");
    let mut wrong_record = record;
    wrong_record.offline_next_offset = Some(next_offset + 1);
    assert!(source.resume(&checkpoint, &wrong_record).is_err());
}

#[test]
fn offline_package_reader_rejects_bad_headers_truncation_and_trailing_bytes() {
    let (package, raw, _) = genesis_package();
    let mut bytes = std::fs::read(package.path()).expect("package bytes");
    bytes[0] = 1;
    let wrong_start = write_test_package(&bytes);
    assert!(OfflineBlockSource::open(wrong_start.path()).is_err());

    let mut bytes = std::fs::read(package.path()).expect("package bytes");
    bytes[4] = 2;
    let missing_block = write_test_package(&bytes);
    let mut source = OfflineBlockSource::open(missing_block.path()).expect("open count");
    assert!(source.read_batch(0, 1).is_err());

    let mut bytes = std::fs::read(package.path()).expect("package bytes");
    bytes.truncate(bytes.len() - 1);
    let truncated = write_test_package(&bytes);
    let mut source = OfflineBlockSource::open(truncated.path()).expect("open truncated");
    assert!(source.read_one().is_err());

    let mut bytes = std::fs::read(package.path()).expect("package bytes");
    bytes.push(0);
    let trailing = write_test_package(&bytes);
    let mut source = OfflineBlockSource::open(trailing.path()).expect("open trailing");
    assert!(source.read_one().is_err());

    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    let empty_block = write_test_package(&bytes);
    let mut source = OfflineBlockSource::open(empty_block.path()).expect("open empty");
    assert!(source.read_one().is_err());
    assert!(!raw.is_empty());
}

#[test]
fn genesis_raw_block_is_strictly_decoded_and_hashed() {
    let raw = general_purpose::STANDARD.decode("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACI6hnvVQEAAB2sK3wAAAAAAAAAAABrEj3YvscYZIhSu8eFleNTagWPnwEAAREA").expect("genesis Base64");
    let block = decode_block(&raw, 0).expect("genesis block");
    assert_eq!(
        block.hash().to_string(),
        "0x1f4d1defa46faa5e7b9b8d3f79a06bec777d7c26c4aa5f6f5899a291daa87c15"
    );
    assert!(decode_block(&raw, 1).is_err());
    let mut trailing = raw;
    trailing.push(0);
    assert!(decode_block(&trailing, 0).is_err());
}

#[test]
fn offline_receipt_samples_are_explicit_and_never_silently_skipped() {
    use super::receipt_samples::Samples;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("samples.jsonl");
    let log = json!({"height":1, "transactions":[{"txid":UInt256::zero().to_string()}]});
    for text in [
        String::new(),
        "{}".to_string(),
        json!({"height":1}).to_string(),
        format!("{log}\n{log}"),
        format!("{log}\n{}", json!({"height":0,"block_log":{}})),
    ] {
        fs::write(&path, text).unwrap();
        assert!(Samples::load(&path, 0, 1).is_err());
    }
    fs::write(&path, log.to_string()).unwrap();
    assert!(Samples::load(&path, 0, 0).is_err());
    assert!(Samples::load(&path, 0, 1).unwrap().finish().is_err());
    assert!(Args::try_parse_from(["verifier", "--receipt-samples", "x"]).is_err());
    assert!(Args::try_parse_from(["verifier", "--receipt-archive", "x"]).is_err());
    for conflict in [
        "--verify-receipts",
        "--repair-offline-audit",
        "--offline-run-seconds=1",
        "--new-audit-at-checkpoint",
        "--receipt-archive=archive.jsonl",
    ] {
        assert!(
            Args::try_parse_from([
                "verifier",
                "--offline-package",
                "chain.0.acc",
                "--receipt-samples",
                "logs.jsonl",
                conflict
            ])
            .is_err()
        );
        if !conflict.starts_with("--receipt-archive=") {
            assert!(
                Args::try_parse_from([
                    "verifier",
                    "--offline-package",
                    "chain.0.acc",
                    "--receipt-archive",
                    "archive.jsonl",
                    conflict
                ])
                .is_err()
            );
        }
    }
}

#[test]
fn receipt_archive_rejects_invalid_boundaries_before_first_execution() {
    use super::receipt_samples::Samples;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.jsonl");
    for input in [
        "",
        "\n",
        r#"{"height":1,"block_log":{}}"#,
        r#"{"height":0,"transactions":[]}"#,
    ] {
        fs::write(&path, input).unwrap();
        assert!(Samples::archive(&path, 0, 0).is_err());
    }
    let row = r#"{"height":4294967295,"block_log":{}}"#;
    fs::write(&path, row).unwrap();
    assert!(
        Samples::archive(&path, u32::MAX, u32::MAX)
            .unwrap()
            .finish()
            .is_err()
    );
    fs::write(&path, format!("{row}\n{row}")).unwrap();
    assert!(Samples::archive(&path, u32::MAX, u32::MAX).is_err());
    // A single unbounded input line must not exhaust memory during replay.
    let mut file = File::create(&path).unwrap();
    file.write_all(row.as_bytes()).unwrap();
    file.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(file);
    let error = Samples::archive(&path, u32::MAX, u32::MAX).err().unwrap();
    assert!(error.to_string().contains("exceeds 16 MiB"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_import_isolates_sampled_heights_and_rejects_wrong_receipts() {
    use super::offline::OfflineBlockSource;
    let package = mixed_package();
    let mut source = OfflineBlockSource::open(package.path()).unwrap();
    let blocks = source
        .read_batch(0, 6)
        .unwrap()
        .into_iter()
        .map(|item| decode_block(&item.raw, item.height).unwrap())
        .collect::<Vec<_>>();
    let system = |h: usize| {
        json!({"height":h,"block_log":{
            "blockhash":blocks[h].hash().to_string(),
            "executions":[
                {"trigger":"OnPersist","vmstate":"HALT","gasconsumed":"0","exception":null},
                {"trigger":"PostPersist","vmstate":"HALT","gasconsumed":"0","exception":null}
            ]
        }})
    };
    let transaction = |h: usize| {
        json!({"height":h,"transactions":[{
            "txid":blocks[h].transactions[0].hash().to_string(),
            "executions":[{"trigger":"Application","vmstate":"HALT","gasconsumed":"0","exception":null}]
        }]})
    };
    for case in [
        "match",
        "gas",
        "txid",
        "block",
        "duplicate",
        "archive",
        "archive_gap",
        "archive_short",
        "archive_extra",
        "archive_missing_tx",
        "archive_missing_system",
        "archive_wrong_status",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let samples = dir.path().join("samples.jsonl");
        let archive = case.starts_with("archive");
        let mut logs: Vec<_> = if archive {
            (0..=6)
                .map(|h| {
                    let mut log = system(h);
                    if !blocks[h].transactions.is_empty() {
                        log["transactions"] = transaction(h)["transactions"].take();
                    }
                    log
                })
                .collect()
        } else {
            vec![system(1), transaction(2), transaction(5), system(6)]
        };
        match case {
            "archive_gap" => {
                logs.remove(1);
            }
            "archive_short" => {
                logs.pop();
            }
            "archive_extra" => logs.push(system(6)),
            "archive_missing_tx" => logs[5]["transactions"] = json!([]),
            "archive_missing_system" => logs[5]["block_log"] = Value::Null,
            "archive_wrong_status" => {
                logs[2]["transactions"][0]["executions"][0]["vmstate"] = json!("FAULT");
            }
            "gas" => logs[2]["transactions"][0]["executions"][0]["gasconsumed"] = json!("1"),
            "txid" => {
                logs[2]["transactions"][0]["txid"] = logs[1]["transactions"][0]["txid"].clone();
            }
            "block" => {
                logs[3]["block_log"]["blockhash"] = logs[0]["block_log"]["blockhash"].clone();
            }
            "duplicate" => {
                logs[2]["transactions"] =
                    json!([logs[2]["transactions"][0], logs[2]["transactions"][0]]);
            }
            _ => {}
        }
        fs::write(
            &samples,
            logs.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let data = dir.path().join("store");
        let audit = dir.path().join("verified.jsonl");
        let args = Args::try_parse_from([
            "verifier",
            "--offline-package",
            package.path().to_str().unwrap(),
            "--data-path",
            data.to_str().unwrap(),
            "--audit-path",
            audit.to_str().unwrap(),
            if archive {
                "--receipt-archive"
            } else {
                "--receipt-samples"
            },
            samples.to_str().unwrap(),
            "--batch-durable",
            "--offline-block-batch",
        ])
        .unwrap();
        let result = run_offline(args, package.path()).await;
        let summary = dir.path().join("last-run.json");
        if matches!(case, "match" | "archive") {
            result.unwrap();
            let value: Value = serde_json::from_slice(&fs::read(summary).unwrap()).unwrap();
            if archive {
                assert_eq!(
                    value["receipt_archive_compared"],
                    json!({"heights":7,"system_receipts":14,"transaction_receipts":2})
                );
                assert!(value.get("receipt_samples_compared").is_none());
            } else {
                assert_eq!(
                    value["receipt_samples_compared"],
                    json!({"heights":4,"system_receipts":4,"transaction_receipts":2})
                );
                assert!(value.get("receipt_archive_compared").is_none());
            }
            assert_eq!(value["receipts_verified"], false);
            assert_eq!(fs::read_to_string(&audit).unwrap().lines().count(), 7);
        } else {
            let err = result.unwrap_err();
            assert!(
                format!("{err:#}").contains(match case {
                    "archive_gap" | "archive_missing_system" => "expected a complete block log",
                    "archive_short" => "missing receipt archive row",
                    "archive_extra" => "receipt archive contains data after target",
                    "archive_missing_tx" => "receipt archive transaction count differs",
                    "gas" | "archive_wrong_status" => "transaction receipt differs",
                    "block" => "another block",
                    _ => "missing, duplicate or out-of-order",
                }),
                "{err:#}"
            );
            assert!(!summary.exists());
            assert!(fs::read(&audit).unwrap().is_empty());
        }
    }
}
