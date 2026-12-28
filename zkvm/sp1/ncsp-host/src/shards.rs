//! Offline composition of SP1 proofs for canonical subtrees of a signed NCSP.
//! The verifier derives every interval, prefix and expected journal from its
//! own inspected stream. A single fragment never certifies the checkpoint.

mod plan;
#[cfg(test)]
mod tests;

use super::*;
use plan::Plan;
use std::io::BufReader;

const GUEST: Elf = include_elf!("neo-zk-ncsp-shard-guest");

#[derive(Subcommand)]
pub(super) enum Command {
    /// Print the independently pinnable program key for NCSF v1.
    Vkey,
    /// Derive the exact layout from local state. Does not verify any proofs.
    Plan {
        #[command(flatten)]
        input: Input,
        /// Also rebuild every subtree natively and check the aggregate root.
        #[arg(long)]
        native: bool,
        /// List zero-based shard numbers and their row counts and depths.
        #[arg(long)]
        details: bool,
    },
    /// Prove missing shards locally on CPU. Verify matching existing files to resume.
    Prove {
        #[command(flatten)]
        input: Input,
        #[command(flatten)]
        proofs: Proofs,
        /// Process only one shard. This does not verify the full state.
        #[arg(long)]
        index: Option<usize>,
    },
    /// Require every proof, combine their subroots and match the pinned root.
    Verify {
        #[command(flatten)]
        input: Input,
        #[command(flatten)]
        proofs: Proofs,
        /// Explicit experiment only. Rebuild missing parts natively. Reports partial coverage.
        #[arg(long)]
        native_rest: bool,
    },
}

#[derive(Args)]
pub(super) struct Input {
    /// Local NCSR emitted by neo-node ncsp inspect --state-stream.
    #[arg(long)]
    stream: PathBuf,
    /// Fresh local inspection of the signed package, never provided by the prover.
    #[arg(long)]
    report: PathBuf,
    /// Maximum rows per subtree, identical for all participants.
    #[arg(long, default_value_t = 8192)]
    rows_per_shard: usize,
    #[command(flatten)]
    anchor: Anchor,
}

#[derive(Args)]
pub(super) struct Proofs {
    /// Dedicated directory with part-NNNNNN.proof files.
    #[arg(long)]
    proofs: PathBuf,
    /// NCSF guest program key from an independently trusted build.
    #[arg(long)]
    expected_vkey: String,
}

fn check_source(plan: &Plan, anchor: &Anchor, report: &Value) -> Result<()> {
    anchor.check_checkpoint(&plan.header)?;
    let h = &report["history"];
    let state = &report["contract_state"];
    let height = u32::from_le_bytes(plan.header[44..48].try_into()?);
    let root = UInt256::from(<[u8; 32]>::try_from(&plan.header[80..112])?);
    ensure!(
        report["schema"] == "neo-rs.ncsp.inspect.v1"
            && h["version"] == 4
            && report["checks"]["records_checked"] == true
            && report["checks"]["operator_signature"] == "ML-DSA-65"
            && report["genesis"] == anchor.genesis.to_string()
            && h["network"] == anchor.network
            && h["height"] == height
            && h["block_hash"] == anchor.block_hash.to_string()
            && h["state_root"] == root.to_string(),
        "NCSR checkpoint differs from local NCSP inspection"
    );
    ensure!(
        state["rows"] == plan.rows && state["sha256"] == hex::encode(plan.digest),
        "NCSR rows differ from local NCSP inspection"
    );
    Ok(())
}

fn summary(plan: &Plan, details: bool) -> Value {
    let mut out = json!({
        "scope": SCOPE,
        "height": u32::from_le_bytes(plan.header[44..48].try_into().expect("fixed NCSR header")),
        "rows": plan.rows, "state_sha256": hex::encode(plan.digest),
        "shards": plan.shards.len(), "verified": false, "root_checked": false,
        "proven_rows": 0, "verified_shards": 0,
    });
    if details {
        out["parts"] = Value::Array(
            plan.shards
                .iter()
                .enumerate()
                .map(|(i, s)| json!({"index":i, "rows":s.rows, "prefix_nibbles":s.depth}))
                .collect(),
        );
    }
    out
}

fn check_root(plan: &Plan, roots: &[UInt256], out: &mut Value) -> Result<()> {
    let actual = plan.root(roots)?;
    ensure!(
        actual.to_array() == plan.header[80..112],
        "recombined MPT root mismatch"
    );
    out["state_root"] = json!(actual.to_string());
    out["root_checked"] = json!(true);
    Ok(())
}

fn native_root(shard: &plan::Shard, file: &mut File) -> Result<UInt256> {
    let journal =
        neo_zk_ncsp_shard_guest::prove_shard(&shard.frame(file)?).map_err(anyhow::Error::msg)?;
    shard.check(&journal)
}

fn load(input: &Input) -> Result<(File, Plan)> {
    let file = File::open(&input.stream)?;
    let report = serde_json::from_slice(&limited(File::open(&input.report)?, 64 * 1024)?)?;
    let plan = Plan::read(
        BufReader::with_capacity(256 * 1024, &file),
        input.rows_per_shard,
    )?;
    check_source(&plan, &input.anchor, &report)?;
    Ok((file, plan))
}

pub(super) fn run(command: Command) -> Result<Value> {
    if let Command::Plan {
        input,
        native,
        details,
    } = command
    {
        let (mut file, plan) = load(&input)?;
        let mut out = summary(&plan, details);
        if native {
            let roots = plan
                .shards
                .iter()
                .map(|s| native_root(s, &mut file))
                .collect::<Result<Vec<_>>>()?;
            check_root(&plan, &roots, &mut out)?;
            out["native_rows"] = json!(plan.rows);
        }
        return Ok(out);
    }

    let client = ProverClient::builder().light().build();
    let pk = client.setup(GUEST)?;
    let key = pk.verifying_key();
    let vkey = key.bytes32();
    let (input, proofs, prove, index, native_rest) = match command {
        Command::Vkey => return Ok(json!({"program":"NCSF/v1","vkey":vkey,"verified":false})),
        Command::Prove {
            input,
            proofs,
            index,
        } => (input, proofs, true, index, false),
        Command::Verify {
            input,
            proofs,
            native_rest,
        } => (input, proofs, false, None, native_rest),
        Command::Plan { .. } => unreachable!(),
    };
    ensure!(
        vkey.eq_ignore_ascii_case(proofs.expected_vkey.trim()),
        "SP1 shard program key mismatch"
    );
    let (mut file, plan) = load(&input)?;
    ensure!(
        index.is_none_or(|i| i < plan.shards.len()),
        "shard index out of range"
    );
    if prove {
        std::fs::create_dir_all(&proofs.proofs)?;
    }
    let mut out = summary(&plan, false);
    let mut cpu = None;
    let mut roots = Vec::with_capacity(plan.shards.len());
    let mut proven = 0u64;
    let mut verified = 0usize;
    let mut generated = 0;
    for (i, shard) in plan.shards.iter().enumerate() {
        if index.is_some_and(|requested| requested != i) {
            continue;
        }
        let dest = proofs.proofs.join(format!("part-{i:06}.proof"));
        let existing = dest.try_exists()?;
        let proof: SP1ProofWithPublicValues = if existing {
            proof_codec()
                .deserialize(&limited(File::open(&dest)?, MAX_PROOF)?)
                .with_context(|| format!("decode proof for shard {i}"))?
        } else if prove {
            eprintln!(
                "Proving shard {i} of {} ({} rows)",
                plan.shards.len(),
                shard.rows
            );
            let prover = cpu.get_or_insert_with(|| ProverClient::builder().cpu().build());
            let mut stdin = SP1Stdin::new();
            stdin.write_vec(shard.frame(&mut file)?);
            prover.prove(&pk, stdin).compressed().run()?
        } else if native_rest {
            // Check every supplied proof first. An empty directory or an
            // invalid receipt should never trigger a full native rebuild.
            roots.push(None);
            continue;
        } else {
            anyhow::bail!("missing proof for shard {i}");
        };
        let root = shard
            .check(proof.public_values.as_slice())
            .with_context(|| format!("shard {i}"))?;
        client
            .verify(&proof, key, None)
            .with_context(|| format!("SP1 shard {i} did not verify"))?;
        if !existing {
            write_proof(&dest, &proof)?;
            generated += 1;
        }
        roots.push(Some(root));
        proven += shard.rows as u64;
        verified += 1;
    }
    ensure!(verified > 0, "no proofs verified");
    out["vkey"] = json!(vkey);
    out["proven_rows"] = json!(proven);
    out["generated_shards"] = json!(generated);
    out["verified_shards"] = json!(verified);
    if let Some(i) = index {
        out["scope"] = json!("contract_state_shard_only");
        out["index"] = json!(i);
        out["subroot"] = json!(roots[0].context("missing proven subtree")?.to_string());
    } else {
        let roots = roots
            .into_iter()
            .zip(&plan.shards)
            .map(|(root, shard)| match root {
                Some(root) => Ok(root),
                None => native_root(shard, &mut file),
            })
            .collect::<Result<Vec<_>>>()?;
        check_root(&plan, &roots, &mut out)?;
        out["native_rows"] = json!(plan.rows - proven);
        out["verified"] = json!(verified == plan.shards.len() && proven == plan.rows);
    }
    Ok(out)
}
