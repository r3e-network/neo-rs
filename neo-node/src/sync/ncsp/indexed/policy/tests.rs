use super::*;
use serde_json::{Value, json};
use std::fs;

fn policy() -> Value {
    json!({
        "schema":SCHEMA, "root_authority":"pinned_checkpoint", "network":123,
        "genesis":format!("0x{}", "11".repeat(32)), "height":19, "block_hash":format!("0x{}", "22".repeat(32)),
        "state_root":format!("0x{}", "33".repeat(32)), "package_sha256":"44".repeat(32),
        "operator_key_sha256":"55".repeat(32), "expected_indexes":{"application_logs":"66".repeat(32)}
    })
}

#[test]
fn local_policy_requires_all_pins_and_rejects_ambiguous_or_overlong_json() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("policy.json");
    let v = policy();
    let mut settings = FastSyncSection {
        trust_indexes: true,
        package_sha256: Some([0x44; 32]),
        trusted_state_root: Some(format!("19:{}", v["state_root"].as_str().unwrap())),
        ncsp_policy: Some("policy.json".into()),
        ..Default::default()
    };
    let load = |settings: &FastSyncSection| Policy::load(settings, temp.path());
    assert!(load(&settings).is_err());
    let check = |value: &Value| {
        fs::write(&path, value.to_string()).unwrap();
        load(&settings)
    };
    assert!(check(&v).unwrap().is_some());
    for name in v.as_object().unwrap().keys() {
        let mut bad = v.clone();
        bad.as_object_mut().unwrap().remove(name);
        assert!(check(&bad).is_err(), "{name}");
    }
    for (name, value) in [
        ("schema", json!("neo-rs.ncsp.policy.v2")),
        ("root_authority", json!("auto")),
        ("height", json!(18)),
        ("height", json!(0)),
        ("height", json!(u64::MAX)),
        ("genesis", json!("0x00")),
        ("block_hash", json!(format!("0x{}", "00".repeat(32)))),
        ("state_root", json!(v["block_hash"])),
        ("package_sha256", json!("44".repeat(31))),
        ("operator_key_sha256", json!("AB".repeat(32))),
        ("expected_indexes", json!({"other":"11".repeat(32)})),
        ("expected_indexes", json!({"tokens_tracker":"unknown"})),
        ("host", json!("/usr/bin/verifier")),
        ("sp1", Value::Null),
    ] {
        let mut bad = v.clone();
        bad[name] = value;
        assert!(check(&bad).is_err(), "{name}");
    }
    for bytes in [
        v.to_string()
            .replacen('{', "{\"root_authority\":\"state_validator\",", 1),
        v.to_string().replace(
            "\"expected_indexes\":{",
            &format!(
                "\"expected_indexes\":{{\"application_logs\":\"{}\",",
                "33".repeat(32)
            ),
        ),
        v.to_string() + &" ".repeat(MAX_BYTES as usize),
    ] {
        fs::write(&path, bytes).unwrap();
        assert!(load(&settings).is_err());
    }
    fs::write(&path, v.to_string()).unwrap();
    settings.package_sha256 = Some([0xab; 32]);
    assert!(load(&settings).is_err());
    settings.ncsp_policy = None;
    assert!(load(&settings).unwrap().is_none());
}

#[test]
fn proof_policy_cannot_silently_drop_required_proofs() {
    let temp = tempfile::tempdir().unwrap();
    let settings = FastSyncSection {
        trust_indexes: true,
        package_sha256: Some([0x44; 32]),
        trusted_state_root: Some(format!("19:0x{}", "33".repeat(32))),
        ncsp_policy: Some("policy.json".into()),
        ..Default::default()
    };
    let input = |proof: Value| {
        let mut v = policy();
        v["sp1"] = proof;
        fs::write(temp.path().join("policy.json"), v.to_string()).unwrap();
        Policy::load(&settings, temp.path())
    };
    let mut base =
        json!({"verifier_sha256":"77".repeat(32),"expected_vkey":format!("0x{}", "ab".repeat(32))});
    assert!(input(base.clone()).is_err());
    base["proof"] = json!("a.proof");
    let single = input(base.clone()).unwrap().unwrap();
    assert!(single.proof_required());
    assert!(single.check_proof(None).is_err());
    for (key, value) in [
        ("verifier_sha256", json!("00".repeat(32))),
        ("expected_vkey", json!("ab".repeat(32))),
        ("proof", json!("")),
        ("proof", Value::Null),
        ("proofs", json!("dir")),
        ("rows_per_shard", json!(1)),
        ("native_rest", json!(true)),
        ("command", json!("prove")),
    ] {
        let mut bad = base.clone();
        bad[key] = value;
        assert!(input(bad).is_err(), "{key}");
    }
    base.as_object_mut().unwrap().remove("proof");
    base["proofs"] = json!("parts");
    assert!(input(base.clone()).is_err());
    for (limit, valid) in [
        (0, false),
        (1, true),
        (8192, true),
        (8193, false),
        (u64::MAX, false),
    ] {
        base["rows_per_shard"] = json!(limit);
        assert_eq!(input(base.clone()).is_ok(), valid);
    }
}
