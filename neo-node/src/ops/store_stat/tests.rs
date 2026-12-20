use super::*;

use neo_execution::PREFIX_ACCOUNT;
use neo_execution::native::{GasToken, NativeContract};

/// A key of the ledger's table `prefix`.
fn ledger_key(prefix: u8, tail: u8) -> Vec<u8> {
    let mut key = LedgerContract::ID.to_le_bytes().to_vec();
    key.extend([prefix, tail]);
    key
}

#[test]
fn tables_are_named_after_the_contract_and_its_key_prefix() {
    let natives = native_contract_names();

    // The ledger's four tables are known to the node.
    for (prefix, expected) in [
        (PREFIX_BLOCK, "LedgerContract.Blocks"),
        (PREFIX_BLOCK_HASH, "LedgerContract.Block hashes"),
        (PREFIX_TRANSACTION, "LedgerContract.Transactions"),
        (PREFIX_CURRENT_BLOCK, "LedgerContract.Current block"),
    ] {
        assert_eq!(table_name(&ledger_key(prefix, 1), true, &natives), expected);
    }

    // Any other native contract: its name and the key prefix.
    let mut key = LedgerContract::ID.to_le_bytes().to_vec();
    key.push(0x7F);
    assert_eq!(table_name(&key, true, &natives), "LedgerContract.0x7f");
    let mut gas = GasToken::new().id().to_le_bytes().to_vec();
    gas.push(PREFIX_ACCOUNT);
    assert_eq!(
        table_name(&gas, true, &natives),
        format!("GasToken.0x{PREFIX_ACCOUNT:02x}")
    );

    // A deployed contract is named after its id and the key prefix.
    let mut deployed = 7_i32.to_le_bytes().to_vec();
    deployed.push(0x41);
    assert_eq!(table_name(&deployed, true, &natives), "Contract 7 0x41");

    // The state service keeps its records in the chain store under an id of
    // its own, and names its record groups.
    let trie = record_schema::trie_node_key(&[0xF0]).to_array().to_vec();
    assert_eq!(
        table_name(&trie[..TABLE_PREFIX_LEN], true, &natives),
        "State service.State trie nodes"
    );
    assert_eq!(
        table_name(&record_schema::state_root_record_prefix(), true, &natives),
        "State service.State roots"
    );
    let mut other = record_schema::namespace_id().to_le_bytes().to_vec();
    other.push(0x7F);
    assert_eq!(table_name(&other, true, &natives), "State service.0x7f");

    // Anything else keeps its key prefix: an id that is no native contract
    // of this node (-100), a store that does not key by contract id, a short
    // key.
    let unknown = [0x9C, 0xFF, 0xFF, 0xFF, 0x05];
    assert_eq!(table_name(&unknown, true, &natives), "9cffffff05");
    assert_eq!(
        table_name(&ledger_key(PREFIX_BLOCK, 1), false, &natives),
        "fcffffff0501",
        "a derived store keeps the whole key prefix it was given"
    );
    assert_eq!(table_name(&[0x01, 0x02], true, &natives), "0102");
}

#[test]
fn bytes_are_shown_in_binary_units() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1023), "1023 B");
    assert_eq!(format_bytes(1024), "1.0 KiB");
    assert_eq!(format_bytes(1536), "1.5 KiB");
    assert_eq!(format_bytes(3 << 30), "3.0 GiB");
    assert_eq!(format_bytes(1 << 40), "1.0 TiB");
}

#[test]
fn directory_bytes_sum_the_files_below_a_path() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    assert_eq!(directory_bytes(tmp.path()), Some(0), "an empty tree");
    fs::write(tmp.path().join("a"), [0xAA; 10]).expect("file");
    fs::create_dir(tmp.path().join("sub")).expect("dir");
    fs::write(tmp.path().join("sub").join("b"), [0xBB; 5]).expect("file");
    assert_eq!(directory_bytes(tmp.path()), Some(15));
    assert_eq!(
        directory_bytes(&tmp.path().join("missing")),
        None,
        "a path that cannot be read has no size"
    );
}

#[test]
fn report_shares_are_relative_to_the_store() {
    let report = StoreSizesReport {
        stores: vec![StoreReport {
            name: "Data".to_string(),
            path: "Data".to_string(),
            disk_bytes: None,
            mdbx_bytes: Some(2048),
            static_bytes: Some(4096),
            entries: 3,
            bytes: 3000,
            tables: vec![
                StoreTable {
                    name: "LedgerContract.Blocks".to_string(),
                    prefix: "fcffffff05".to_string(),
                    entries: 2,
                    bytes: 2000,
                },
                StoreTable {
                    name: "9cffffff05".to_string(),
                    prefix: "9cffffff05".to_string(),
                    entries: 1,
                    bytes: 1000,
                },
            ],
        }],
        elapsed_ms: 7,
    };
    let text = format_report(&report);
    assert!(
        text.contains("Data (Data): an unknown size on disk, 3 entries"),
        "{text}"
    );
    assert!(
        text.contains("tiers: mdbx=2.0 KiB, static=4.0 KiB"),
        "{text}"
    );
    assert!(text.contains("LedgerContract.Blocks"), "{text}");
    assert!(text.contains("66.7%"), "{text}");
    assert!(text.contains("33.3%"), "{text}");
}
