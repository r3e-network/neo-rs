use super::*;
use crate::sync::ncsp::indexed::commitment::StateDigest;
use serde_json::{Value, json};

fn plan(shards: bool) -> (Policy, StateDigest, Value) {
    let vkey = format!("0x{}", "12".repeat(32));
    let mut sp1 = json!({"verifier_sha256":"34".repeat(32),"expected_vkey":vkey});
    let root = format!("0x{}", "56".repeat(32));
    let mut verdict = json!({"scope":"contract_state_only","verified":true,"vkey":vkey});
    let state = StateDigest {
        rows: 59,
        sha256: "aa".repeat(32),
        journal: Some("07".repeat(152)),
    };
    if shards {
        sp1["proofs"] = json!("parts");
        sp1["rows_per_shard"] = json!(58);
        verdict.as_object_mut().unwrap().extend(json!({
            "height":3,"state_root":root,"root_checked":true,"rows":59,"state_sha256":state.sha256,
            "shards":2,"verified_shards":2,"proven_rows":59,"generated_shards":0,"native_rows":0
        }).as_object().unwrap().clone());
    } else {
        sp1["proof"] = json!("part.proof");
        verdict["journal"] = json!(state.journal);
        verdict["setup_ms"] = json!(42);
        verdict["verify_ms"] = json!(15);
    }
    let policy = serde_json::from_value(json!({
        "schema":super::super::SCHEMA, "root_authority":"pinned_checkpoint", "network":123,
        "genesis":format!("0x{}", "99".repeat(32)), "height":3, "block_hash":format!("0x{}", "ab".repeat(32)),
        "state_root":root, "package_sha256":"cd".repeat(32), "operator_key_sha256":"ee".repeat(32),
        "expected_indexes":{}, "sp1":sp1
    })).unwrap();
    (policy, state, verdict)
}

#[test]
fn only_complete_pinned_sp1_receipts_are_accepted() {
    for shards in [false, true] {
        let (policy, state, verdict) = plan(shards);
        let required = policy.sp1.as_ref().unwrap();
        let check = |v: &Value| {
            required.verdict(
                &serde_json::to_vec(v).unwrap(),
                &state,
                &policy,
                shards.then_some(2),
            )
        };
        let proof = check(&verdict).unwrap();
        assert_eq!(proof.proven_rows, state.rows);
        assert_eq!(proof.verified_shards, shards.then_some(2));
        required.check_proof(&proof).unwrap();
        let other = plan(!shards).0;
        assert!(other.sp1.unwrap().check_proof(&proof).is_err());
        for (field, value) in [
            ("verified", json!(false)),
            ("verified", json!(1)),
            ("unknown", json!(null)),
            ("vkey", json!(format!("0x{}", "ab".repeat(32)))),
            ("scope", json!("contract_state_shard_only")),
            ("scope", json!("full_execution")),
            ("journal", json!("00".repeat(152))),
            ("index", json!(0)),
            ("generated_shards", json!(1)),
            ("native_rows", json!(1)),
            ("prove_ms", json!(123)),
            ("shards", json!(1)),
            ("verified_shards", json!(1)),
            ("proven_rows", json!(58)),
            ("rows", json!(60)),
            ("state_sha256", json!("bb".repeat(32))),
            ("height", json!(4)),
            ("state_root", json!(policy.block_hash)),
            ("root_checked", json!(false)),
        ] {
            let mut invalid = verdict.clone();
            invalid[field] = value;
            assert!(check(&invalid).is_err(), "{shards} {field}");
        }
        for name in verdict.as_object().unwrap().keys() {
            let mut invalid = verdict.clone();
            invalid.as_object_mut().unwrap().remove(name);
            assert!(check(&invalid).is_err(), "{name}");
        }
        let duplicate = verdict.to_string().replacen('{', "{\"verified\":false,", 1);
        assert!(
            required
                .verdict(duplicate.as_bytes(), &state, &policy, shards.then_some(2))
                .is_err()
        );
    }
}

#[test]
fn shard_inputs_are_contiguous_regular_nonempty_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    assert!(shard_count(path).is_err());
    fs::write(path.join("part-000001.proof"), [1]).unwrap();
    assert!(shard_count(path).is_err());
    let first = path.join("part-000000.proof");
    fs::write(&first, []).unwrap();
    assert!(shard_count(path).is_err());
    fs::write(&first, [1]).unwrap();
    assert_eq!(shard_count(path).unwrap(), 2);
    fs::write(path.join("extra.proof"), [1]).unwrap();
    assert!(shard_count(path).is_err());
    assert!(check_file(path).is_err());
}
