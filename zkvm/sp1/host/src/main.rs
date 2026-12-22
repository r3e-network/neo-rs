//! Host driver to execute, prove, and cryptographically verify `zkNeo`
//! stateless Neo N3 MPT + NeoVM transitions inside the SP1 zkVM.

use clap::{Parser, ValueEnum};
use neo_primitives::UInt256;
use neo_zk_guest::mpt::{MptNode, WitnessNodeStore, empty_root_hash, put_node, to_nibbles};
use neo_zk_guest::vm::{VM_STATE_HALT, execute_script};
use neo_zk_guest::{
    AnyZkPublicJournal, StateMutation, WitnessFrame, ZkGuestInput, ZkTxExecution,
    decode_guest_input, encode_batch_input, encode_guest_input, encode_guest_input_v2,
    prove_any_transition,
};
use sp1_sdk::{
    Elf, HashableKey, ProvingKey, SP1ProofWithPublicValues, SP1Stdin,
    blocking::{ProveRequest, Prover, ProverClient},
    include_elf,
};
use std::path::PathBuf;
use std::time::Instant;

/// SP1 guest ELF compiled by `build.rs` via `sp1-build`.
const NEO_ZK_ELF: Elf = include_elf!("neo-zk-sp1-guest");

#[derive(Copy, Clone, Debug, ValueEnum)]
enum ProofMode {
    Core,
    Compressed,
}

#[derive(Parser, Debug)]
#[command(name = "neo-zk-sp1-host")]
struct Args {
    /// Print the verifying key hash (`bytes32` hex) for the compiled guest ELF and exit.
    #[arg(long)]
    vkey: bool,

    /// Execute inside SP1 zkVM (report cycles and validate journal, no proof).
    #[arg(long)]
    execute: bool,

    /// Generate and cryptographically verify a real SP1 STARK proof.
    #[arg(long)]
    prove: bool,

    /// Proof system mode (`core` shard STARKs or `compressed` single recursive STARK).
    #[arg(long, value_enum, default_value_t = ProofMode::Core)]
    mode: ProofMode,

    /// Also verify tampered witnesses, trailing bytes, and gas/root mismatches fail closed.
    #[arg(long)]
    check_tamper: bool,

    /// Optional path to a raw `NZKI` (v1/v2) or `NZKB` input frame; uses the built-in
    /// Neo N3 v2 fixture (MPT + in-circuit NeoVM script) when omitted.
    #[arg(long)]
    input: Option<PathBuf>,

    /// Optional list of `NZKI` block files to pack into an `NZKB` v1 chained batch frame.
    #[arg(long, num_args = 1..)]
    chain: Option<Vec<PathBuf>>,

    /// Optional hex-encoded expected post-state root (32 bytes) asserted against the journal.
    #[arg(long)]
    expected_post_root: Option<String>,

    /// Optional output path to save the generated SP1 proof bundle.
    #[arg(long)]
    save_proof: Option<PathBuf>,

    /// Verify a previously saved proof bundle against the guest verifying key.
    #[arg(long)]
    verify_proof: Option<PathBuf>,

    /// Optional expected verifying key hash (`bytes32` hex) enforced during `--verify-proof`.
    #[arg(long)]
    expected_vkey: Option<String>,

    /// Optional path to expected raw public journal bytes asserted against `proof.public_values`.
    #[arg(long)]
    expected_journal: Option<PathBuf>,
}

fn collect_bodies(node: &MptNode, out: &mut Vec<Vec<u8>>) {
    let (body, _) = node.encode_and_hash().expect("encode node");
    if !body.is_empty() {
        out.push(body);
    }
    match node {
        MptNode::Branch(children) => {
            for child in children.iter() {
                if !child.is_empty() {
                    collect_bodies(child, out);
                }
            }
        }
        MptNode::Extension { next, .. } => collect_bodies(next, out),
        _ => {}
    }
}

/// Builds a canonical `NZKI` v2 fixture covering:
/// - In-circuit NeoVM execution (`PUSH1; PUSH1; ADD; RET` + loop summing 1..=5)
/// - Extension node over a 3-way branch + slot-16 prefix leaf
/// - Non-collapse deletion, prefix leaf deletion, and value overwrite
fn build_default_input() -> ZkGuestInput {
    let mut store = WitnessNodeStore::default();
    let mut root = MptNode::Empty;
    let initial = [
        (vec![0xAA, 0xBB, 0x01], vec![0x01]),
        (vec![0xAA, 0xBB, 0x02], vec![0x02]),
        (vec![0xAA, 0xBB, 0x03], vec![0x03]),
        (vec![0xAA, 0xBB], vec![0x04]),
    ];
    for (k, v) in initial {
        let nib = to_nibbles(&k).expect("nibbles");
        put_node(&mut store, &mut root, &nib, v, 0).expect("seed put");
    }
    let pre_state_root = root.hash().expect("pre root");
    let mut nodes = Vec::new();
    collect_bodies(&root, &mut nodes);

    let add_script = vec![0x11, 0x11, 0x9E, 0x40];
    let add_res = execute_script(&add_script, 30, 1_000_000).expect("add script");
    let loop_script = vec![
        0x57, 0x02, 0x00, 0x10, 0x70, 0x11, 0x71, 0x68, 0x69, 0x9E, 0x70, 0x69, 0x9C, 0x71, 0x69,
        0x15, 0x32, 0xF7, 0x68, 0x40,
    ];
    let loop_res = execute_script(&loop_script, 30, 1_000_000).expect("loop script");

    ZkGuestInput {
        block_hash: UInt256::from([0x42; 32]),
        exec_fee_factor: 30,
        witness: WitnessFrame {
            pre_state_root,
            nodes,
            ledger_entries: Vec::new(),
        },
        tx_executions: vec![
            ZkTxExecution {
                tx_hash: UInt256::from([0x01; 32]),
                gas_limit_datoshi: 1_000_000,
                script: add_script,
                expected_vm_state: VM_STATE_HALT,
                expected_gas_femto: add_res.gas_consumed_femto,
            },
            ZkTxExecution {
                tx_hash: UInt256::from([0x02; 32]),
                gas_limit_datoshi: 1_000_000,
                script: loop_script,
                expected_vm_state: VM_STATE_HALT,
                expected_gas_femto: loop_res.gas_consumed_femto,
            },
        ],
        mutations: vec![
            StateMutation {
                key: vec![0xAA, 0xBB, 0x01],
                value: None,
            },
            StateMutation {
                key: vec![0xAA, 0xBB],
                value: None,
            },
            StateMutation {
                key: vec![0xAA, 0xBB, 0x02],
                value: Some(vec![0x20, 0x21]),
            },
        ],
    }
}

fn hex_slice(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn print_journal_fields(prefix: &str, journal: AnyZkPublicJournal) {
    match journal {
        AnyZkPublicJournal::V1(j) => println!(
            "{prefix} journal=v1 pre={} post={} block={} mutations={} resolved_nodes={}",
            hex_slice(j.pre_state_root.as_ref()),
            hex_slice(j.post_state_root.as_ref()),
            hex_slice(j.block_hash.as_ref()),
            j.mutation_count,
            j.resolved_nodes_count,
        ),
        AnyZkPublicJournal::V2(j) => println!(
            "{prefix} journal=v2 mode={} blocks={} txs={} total_gas_femto={} pre={} post={} last_block={} tx_exec_root={} mutations={} resolved_nodes={}",
            j.mode,
            j.block_count,
            j.tx_count,
            j.total_gas_femto,
            hex_slice(j.pre_state_root.as_ref()),
            hex_slice(j.post_state_root.as_ref()),
            hex_slice(j.last_block_hash.as_ref()),
            hex_slice(j.tx_exec_root.as_ref()),
            j.mutation_count,
            j.resolved_nodes_count,
        ),
    }
}

fn journal_post_root(journal: AnyZkPublicJournal) -> UInt256 {
    match journal {
        AnyZkPublicJournal::V1(j) => j.post_state_root,
        AnyZkPublicJournal::V2(j) => j.post_state_root,
    }
}

fn main() {
    sp1_sdk::utils::setup_logger();
    let args = Args::parse();

    if args.vkey {
        let client = ProverClient::from_env();
        let pk = client.setup(NEO_ZK_ELF).expect("setup elf");
        println!("vkey={}", pk.verifying_key().bytes32());
        return;
    }

    if let Some(proof_path) = &args.verify_proof {
        let client = ProverClient::from_env();
        let pk = client.setup(NEO_ZK_ELF).expect("setup elf");
        let vk_hex = pk.verifying_key().bytes32();
        if let Some(exp_vk) = &args.expected_vkey
            && vk_hex.to_ascii_lowercase() != exp_vk.trim().to_ascii_lowercase()
        {
            eprintln!("verifying key mismatch: expected {}, got {vk_hex}", exp_vk.trim());
            std::process::exit(3);
        }
        let proof = SP1ProofWithPublicValues::load(proof_path).expect("load proof");
        let t_verify = Instant::now();
        client
            .verify(&proof, pk.verifying_key(), None)
            .expect("proof verification failed");
        let verify_ms = t_verify.elapsed().as_millis();
        if let Some(exp_journal_path) = &args.expected_journal {
            let expected_journal =
                std::fs::read(exp_journal_path).expect("read --expected-journal file");
            if proof.public_values.as_slice() != expected_journal.as_slice() {
                eprintln!(
                    "public journal mismatch: proof contains {} bytes, expected {} bytes from {}",
                    proof.public_values.as_slice().len(),
                    expected_journal.len(),
                    exp_journal_path.display()
                );
                std::process::exit(4);
            }
        }
        let journal =
            AnyZkPublicJournal::decode(proof.public_values.as_slice()).expect("decode journal");
        print_journal_fields(
            &format!("verified_proof=true verify_ms={verify_ms} vkey={vk_hex}"),
            journal,
        );
        return;
    }

    if args.execute == args.prove {
        eprintln!("Specify exactly one of --vkey, --execute, --prove, or --verify-proof <path>");
        std::process::exit(2);
    }

    let raw_input = if let Some(paths) = &args.chain {
        let frames: Vec<Vec<u8>> = paths
            .iter()
            .map(|p| std::fs::read(p).expect("read --chain file"))
            .collect();
        encode_batch_input(&frames).expect("encode NZKB batch")
    } else if let Some(path) = &args.input {
        std::fs::read(path).expect("read --input file")
    } else {
        let fixture = build_default_input();
        encode_guest_input_v2(&fixture).expect("encode v2 fixture")
    };

    // Host-side reference result (pure no_std guest crate running on CPU).
    let expected_journal_bytes =
        prove_any_transition(&raw_input).expect("host reference transition");
    let expected = AnyZkPublicJournal::decode(&expected_journal_bytes).expect("decode expected");
    let expected_post = journal_post_root(expected);
    assert_ne!(expected_post, empty_root_hash());
    if let Some(exp_hex) = &args.expected_post_root {
        let actual_hex = hex_slice(expected_post.as_ref());
        assert_eq!(
            actual_hex,
            exp_hex.trim().to_ascii_lowercase(),
            "journal post_state_root mismatch against expected Neo full-node root"
        );
    }

    let client = ProverClient::from_env();
    let mut stdin = SP1Stdin::new();
    stdin.write_vec(raw_input.clone());

    if args.execute {
        let t0 = Instant::now();
        let (output, report) = client
            .execute(NEO_ZK_ELF, stdin)
            .run()
            .expect("SP1 execute failed");
        let elapsed = t0.elapsed();
        assert_eq!(report.exit_code, 0, "SP1 guest exited nonzero");
        assert_eq!(output.as_slice(), expected_journal_bytes.as_slice());
        print_journal_fields(
            &format!(
                "mode=execute ok=true cycles={} elapsed_ms={}",
                report.total_instruction_count(),
                elapsed.as_millis()
            ),
            expected,
        );
        println!("syscalls={:?}", report.syscall_counts);
    } else {
        let t_setup = Instant::now();
        let pk = client.setup(NEO_ZK_ELF).expect("SP1 setup failed");
        let setup_ms = t_setup.elapsed().as_millis();
        let vk_hex = pk.verifying_key().bytes32();

        let t_prove = Instant::now();
        let proof = match args.mode {
            ProofMode::Core => client.prove(&pk, stdin).core().run(),
            ProofMode::Compressed => client.prove(&pk, stdin).compressed().run(),
        }
        .expect("SP1 prove failed");
        let prove_ms = t_prove.elapsed().as_millis();

        let t_verify = Instant::now();
        client
            .verify(&proof, pk.verifying_key(), None)
            .expect("SP1 proof verification failed");
        let verify_ms = t_verify.elapsed().as_millis();

        assert_eq!(
            proof.public_values.as_slice(),
            expected_journal_bytes.as_slice()
        );
        if let Some(path) = &args.save_proof {
            proof.save(path).expect("save proof");
        }
        let mode_str = match args.mode {
            ProofMode::Core => "core",
            ProofMode::Compressed => "compressed",
        };
        print_journal_fields(
            &format!(
                "mode=prove({mode_str}) ok=true verified=true vkey={vk_hex} setup_ms={setup_ms} prove_ms={prove_ms} verify_ms={verify_ms}"
            ),
            expected,
        );
    }

    if args.check_tamper {
        let check_rejected = |stdin: SP1Stdin, label: &str| {
            let res = client.execute(NEO_ZK_ELF, stdin).run();
            match res {
                Err(_) => {}
                Ok((pv, report)) => {
                    assert_ne!(report.exit_code, 0, "{label} must exit nonzero in SP1 guest");
                    assert!(
                        pv.as_slice().is_empty(),
                        "{label} must not commit public journal"
                    );
                }
            }
        };

        // 1. Trailing byte must exit nonzero without committing public values.
        let mut trailing_wire = raw_input.clone();
        trailing_wire.push(0x00);
        let mut trailing_stdin = SP1Stdin::new();
        trailing_stdin.write_vec(trailing_wire);
        check_rejected(trailing_stdin, "trailing byte");

        if raw_input.starts_with(b"NZKI") {
            let mut decoded = decode_guest_input(&raw_input).expect("decode for tamper");
            // 2. Corrupting a witness node body must fail closed.
            if !decoded.witness.nodes.is_empty() {
                let mut bad_node = decoded.clone();
                bad_node.witness.nodes[0][0] ^= 0xFF;
                let wire = if raw_input[4] == 2 {
                    encode_guest_input_v2(&bad_node)
                } else {
                    encode_guest_input(&bad_node)
                }
                .expect("re-encode bad node");
                let mut s = SP1Stdin::new();
                s.write_vec(wire);
                check_rejected(s, "tampered witness node");
            }
            // 3. For v2 frames, claiming wrong gas must fail closed.
            if raw_input[4] == 2 && !decoded.tx_executions.is_empty() {
                let mut bad_gas = decoded.clone();
                bad_gas.tx_executions[0].expected_gas_femto += 1;
                let wire = encode_guest_input_v2(&bad_gas).expect("re-encode bad gas");
                let mut s = SP1Stdin::new();
                s.write_vec(wire);
                check_rejected(s, "mismatched vm gas");
            }
            // 4. Flipping a mutation value byte yields a strictly different post_state_root.
            if let Some(val) = decoded
                .mutations
                .iter_mut()
                .rev()
                .find_map(|m| m.value.as_mut())
            {
                if let Some(b) = val.last_mut() {
                    *b ^= 0xFF;
                } else {
                    val.push(0x01);
                }
                let mutated_wire = if raw_input[4] == 2 {
                    encode_guest_input_v2(&decoded)
                } else {
                    encode_guest_input(&decoded)
                }
                .expect("re-encode mutated value");
                let mut mutated_stdin = SP1Stdin::new();
                mutated_stdin.write_vec(mutated_wire);
                let (mut_out, mut_report) = client
                    .execute(NEO_ZK_ELF, mutated_stdin)
                    .run()
                    .expect("mutated value transition executes");
                assert_eq!(mut_report.exit_code, 0);
                let mut_journal =
                    AnyZkPublicJournal::decode(mut_out.as_slice()).expect("decode mut journal");
                assert_ne!(
                    journal_post_root(mut_journal),
                    expected_post,
                    "mutated value must change post_state_root"
                );
            }
        }
        println!("tamper_checks_passed=true");
    }
}
