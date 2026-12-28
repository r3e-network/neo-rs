use super::*;
use neo_zk_guest::mpt::{MptNode, WitnessNodeStore, put_node};
use std::collections::BTreeMap;
use std::io::Cursor;

fn stream(entries: BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut data = b"NCSR\x01\0\0\0".to_vec();
    data.extend(7u32.to_le_bytes());
    data.extend([3; 32]);
    data.extend(15u32.to_le_bytes());
    data.extend([8; 32]);
    data.extend([0; 32]);
    data.extend((entries.len() as u64).to_le_bytes());
    let mut root = MptNode::Empty;
    let mut store = WitnessNodeStore::default();
    for (key, value) in entries {
        data.extend((key.len() as u32).to_le_bytes());
        data.extend((value.len() as u32).to_le_bytes());
        data.extend_from_slice(&key);
        data.extend_from_slice(&value);
        let path: Vec<_> = key.iter().flat_map(|b| [b >> 4, b & 15]).collect();
        put_node(&mut store, &mut root, &path, value, 0).unwrap();
    }
    data[80..112].copy_from_slice(&root.hash().unwrap().to_array());
    data
}

fn fixture() -> Vec<u8> {
    let mut rows = BTreeMap::new();
    for prefix in [0x01, 0x02, 0x0f, 0xf3] {
        let id = [prefix, 0, 0, 0];
        rows.insert(id.to_vec(), vec![]);
        for suffix in [0, 1, 2, 0x40, 0x41, 0x4f, 0xff] {
            let mut key = id.to_vec();
            key.push(suffix);
            rows.insert(key.clone(), vec![0; usize::from(suffix)]);
            key.resize(80, 0);
            for last in [0x87, 0x88, 0xf9] {
                key.push(last);
                rows.insert(key.clone(), vec![prefix, last]);
                key.pop();
            }
        }
    }
    stream(rows)
}

fn prove_native(bytes: &[u8], limit: usize) -> (Plan, Vec<UInt256>) {
    let plan = Plan::read(bytes, limit).unwrap();
    let mut file = Cursor::new(bytes);
    let mut roots = Vec::new();
    let mut restored = Vec::new();
    for part in &plan.shards {
        let frame = part.frame(&mut file).unwrap();
        restored.extend_from_slice(&frame[124..]);
        assert!(frame.len() <= 8 * 1024 * 1024 && part.rows <= limit);
        let journal = neo_zk_ncsp_shard_guest::prove_shard(&frame).unwrap();
        roots.push(part.check(&journal).unwrap());
        assert!(part.check(&journal[..187]).is_err());
        let mut wrong = journal;
        wrong[124] ^= 1;
        assert!(part.check(&wrong).is_err());
    }
    assert_eq!(&restored, &bytes[120..]);
    let mut out = summary(&plan, false);
    check_root(&plan, &roots, &mut out).unwrap();
    assert_eq!(out["root_checked"], true);
    assert_eq!(out["verified"], false);
    (plan, roots)
}

#[test]
fn every_row_limit_recombines_branch_values_and_odd_paths() {
    let bytes = fixture();
    for limit in 1..=119 {
        let (plan, mut roots) = prove_native(&bytes, limit);
        assert!(plan.root(&roots[1..]).is_err());
        // Distinct full keys can end in identical empty value leaves.
        // Their journals still differ. Swap unequal subroots here.
        if let Some(other) = roots.iter().position(|h| *h != roots[0]) {
            roots.swap(0, other);
            assert!(check_root(&plan, &roots, &mut json!({})).is_err());
        }
    }
}

#[test]
fn frame_byte_limit_splits_before_the_requested_row_limit() {
    let data = stream(
        (0..66u8)
            .map(|i| (vec![1, 2, 3, 4, i], vec![i; 131_076]))
            .collect(),
    );
    let (plan, _) = prove_native(&data, 8192);
    assert!(plan.shards.len() > 1);
}

#[test]
fn row_limit_is_enforced_even_for_empty_values() {
    let data = stream(
        (0..8193u32)
            .map(|i| ([7u32.to_le_bytes(), i.to_be_bytes()].concat(), Vec::new()))
            .collect(),
    );
    let (plan, _) = prove_native(&data, 8192);
    assert!(plan.shards.len() > 1);
}

#[test]
fn prefix_value_rows_cannot_be_moved_omitted_or_added() {
    let mut bytes = fixture();
    for limit in [0, 8193] {
        assert!(Plan::read(bytes.as_slice(), limit).is_err());
    }
    let (plan, _) = prove_native(&bytes, 1);
    assert!(plan.shards.iter().any(|s| s.depth == 161));
    assert!(plan.shards.iter().any(|s| s.depth == 8));
    let mut f = Cursor::new(&bytes);
    let frame = plan.shards[0].frame(&mut f).unwrap();
    let receipt = neo_zk_ncsp_shard_guest::prove_shard(&frame).unwrap();
    assert!(plan.shards[1].check(&receipt).is_err());
    assert!(Plan::read(&bytes[..bytes.len() - 1], 1).is_err());
    bytes.push(7);
    assert!(Plan::read(bytes.as_slice(), 1).is_err());
    bytes.pop();
    bytes[128] = 0xff;
    assert!(Plan::read(bytes.as_slice(), 1).is_err());
    assert!(plan.shards[0].frame(&mut Cursor::new(bytes)).is_err());
}

#[test]
fn report_must_be_for_this_state_and_height() {
    let bytes = fixture();
    let plan = Plan::read(bytes.as_slice(), 17).unwrap();
    let root = UInt256::from(<[u8; 32]>::try_from(&bytes[80..112]).unwrap());
    let anchor = Anchor {
        network: 7,
        genesis: UInt256::from([3; 32]),
        block_hash: UInt256::from([8; 32]),
        trusted_state_root: format!("15:{root}"),
    };
    let mut report = json!({
        "schema":"neo-rs.ncsp.inspect.v1","genesis":anchor.genesis.to_string(),
        "history":{"version":4,"network":7,"height":15,"state_root":root.to_string(),"block_hash":anchor.block_hash.to_string()},
        "checks":{"records_checked":true,"operator_signature":"ML-DSA-65"},
        "contract_state":{"rows":plan.rows,"sha256":hex::encode(plan.digest)},
    });
    check_source(&plan, &anchor, &report).unwrap();
    report["history"]["height"] = json!(14);
    assert!(check_source(&plan, &anchor, &report).is_err());
    report["history"]["height"] = json!(15);
    report["contract_state"]["rows"] = json!(plan.rows - 1);
    assert!(check_source(&plan, &anchor, &report).is_err());
    report["contract_state"]["rows"] = json!(plan.rows);
    report["contract_state"]["sha256"] = json!("88".repeat(32));
    assert!(check_source(&plan, &anchor, &report).is_err());
}
