//! Integration tests validating Neo N3 protocol presets and hardforks.

use neo_cryptography::ECPoint;
use neo_cryptography::Hex;
use neo_primitives::{Hardfork, constants};
use neo_protocol::hardfork::HardforkManager;
use neo_protocol::protocol_settings::ProtocolSettings;
use std::io::{self, Cursor, Read, Write};
use std::time::Duration;
use tempfile::NamedTempFile;

fn create_hf_settings(hf: &str) -> String {
    format!(
        r#"{{
    "ProtocolConfiguration": {{
        "Network": 860833102,
        "AddressVersion": 53,
        "MillisecondsPerBlock": 15000,
        "MaxTransactionsPerBlock": 512,
        "MemoryPoolMaxTransactions": 50000,
        "MaxTraceableBlocks": 2102400,
        "Hardforks": {{
{hf}
        }},
        "InitialGasDistribution": 5200000000000000,
        "ValidatorsCount": 7,
        "StandbyCommittee": [
            "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
            "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
            "03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
            "02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
            "024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
            "02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
            "02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
            "023a36c72844610b4d34d1968662424011bf783ca9d984efa19a20babf5582f3fe",
            "03708b860c1de5d87f5b151a12c2a99feebd2e8b315ee8e7cf8aa19692a9e18379",
            "03c6aa6e12638b36e88adc1ccdceac4db9929575c3e03576c617c49cce7114a050",
            "03204223f8c86b8cd5c89ef12e4f0dbb314172e9241e30c9ef2293790793537cf0",
            "02a62c915cf19c7f19a50ec217e79fac2439bbaad658493de0c7d8ffa92ab0aa62",
            "03409f31f0d66bdc2f70a9730b66fe186658f84a8018204db01c106edc36553cd0",
            "0288342b141c30dc8ffcde0204929bb46aed5756b41ef4a56778d15ada8f0c6654",
            "020f2887f41474cfeb11fd262e982051c1541418137c02a0f4961af911045de639",
            "0222038884bbd1d8ff109ed3bdef3542e768eef76c1247aea8bc8171f532928c30",
            "03d281b42002647f0113f36c7b8efb30db66078dfaaa9ab3ff76d043a98d512fde",
            "02504acbc1f4b3bdad1d86d6e1a08603771db135a73e61c9d565ae06a1938cd2ad",
            "0226933336f1b75baa42d42b71d9091508b638046d19abd67f4e119bf64a7cfb4d",
            "03cdcea66032b82f5c30450e381e5295cae85c5e6943af716cc6b646352a6067dc",
            "02cd5a5547119e24feaa7c2a0f37b8c9366216bab7054de0065c9be42084003c8a"
        ],
        "SeedList": [
            "seed1.neo.org:10333",
            "seed2.neo.org:10333",
            "seed3.neo.org:10333",
            "seed4.neo.org:10333",
            "seed5.neo.org:10333"
        ]
    }}
}}"#
    )
}

fn load_settings(json: &str) -> Result<ProtocolSettings, String> {
    let mut file = NamedTempFile::new().expect("temp file");
    file.write_all(json.as_bytes()).expect("write config");
    ProtocolSettings::load(
        file.path()
            .to_str()
            .expect("temp file path should be valid UTF-8"),
    )
}

fn stream_settings(json: &str) -> Result<ProtocolSettings, String> {
    ProtocolSettings::load_from_stream(&mut json.as_bytes())
}

#[test]
fn hardfork_test_b_and_not_a() {
    let json = create_hf_settings("\"HF_Basilisk\": 4120000");
    let settings = load_settings(&json).expect("settings");

    assert_eq!(settings.hardforks[&Hardfork::HfAspidochelone], 0);
    assert_eq!(settings.hardforks[&Hardfork::HfBasilisk], 4_120_000);

    assert!(settings.is_hardfork_enabled(Hardfork::HfAspidochelone, 0));
    assert!(settings.is_hardfork_enabled(Hardfork::HfAspidochelone, 10));
    assert!(!settings.is_hardfork_enabled(Hardfork::HfBasilisk, 0));
    assert!(!settings.is_hardfork_enabled(Hardfork::HfBasilisk, 10));
    assert!(settings.is_hardfork_enabled(Hardfork::HfBasilisk, 4_120_000));
}

#[test]
fn hardfork_test_a_and_not_b() {
    let json = create_hf_settings("\"HF_Aspidochelone\": 0");
    let settings = load_settings(&json).expect("settings");

    assert_eq!(settings.hardforks[&Hardfork::HfAspidochelone], 0);
    assert!(!settings.hardforks.contains_key(&Hardfork::HfBasilisk));

    assert!(settings.is_hardfork_enabled(Hardfork::HfAspidochelone, 0));
    assert!(settings.is_hardfork_enabled(Hardfork::HfAspidochelone, 10));
    assert!(!settings.is_hardfork_enabled(Hardfork::HfBasilisk, 0));
    assert!(!settings.is_hardfork_enabled(Hardfork::HfBasilisk, 10));
    assert!(!settings.is_hardfork_enabled(Hardfork::HfBasilisk, 4_120_000));
}

#[test]
fn hardfork_test_none() {
    let json = create_hf_settings("");
    let settings = load_settings(&json).expect("settings");

    assert_eq!(settings.hardforks[&Hardfork::HfAspidochelone], 0);
    assert_eq!(settings.hardforks[&Hardfork::HfBasilisk], 0);

    assert!(settings.is_hardfork_enabled(Hardfork::HfAspidochelone, 0));
    assert!(settings.is_hardfork_enabled(Hardfork::HfAspidochelone, 10));
    assert!(settings.is_hardfork_enabled(Hardfork::HfBasilisk, 0));
    assert!(settings.is_hardfork_enabled(Hardfork::HfBasilisk, 10));
    assert!(settings.is_hardfork_enabled(Hardfork::HfFaun, 10));
    assert!(settings.is_hardfork_enabled(Hardfork::HfGorgon, 10));
}

#[test]
fn hardfork_test_a_more_than_b() {
    let json = create_hf_settings("\"HF_Aspidochelone\": 4120001, \"HF_Basilisk\": 4120000");
    let result = load_settings(&json);
    assert!(result.is_err(), "Expected hardfork order validation error");
}

#[test]
fn fallback_settings_and_empty_manager_have_distinct_activation_semantics() {
    let settings = ProtocolSettings::default_settings();
    assert_eq!(ProtocolSettings::default(), settings);
    assert_eq!(settings.network, 0);
    assert_eq!(settings.address_version, constants::ADDRESS_VERSION);
    assert!(settings.standby_committee.is_empty());
    assert!(settings.seed_list.is_empty());
    assert_eq!(settings.validators_count, 0);
    assert_eq!(settings.milliseconds_per_block, 15_000);
    assert_eq!(settings.max_transactions_per_block, 512);
    assert_eq!(settings.max_block_size, constants::MAX_BLOCK_SIZE as u32);
    assert_eq!(settings.max_valid_until_block_increment, 5_760);
    assert_eq!(settings.memory_pool_max_transactions, 50_000);
    assert_eq!(
        settings.max_traceable_blocks,
        constants::MAX_TRACEABLE_BLOCKS
    );
    assert_eq!(
        settings.initial_gas_distribution,
        constants::INITIAL_GAS_DISTRIBUTION
    );
    // C# v3.11.2 `EnsureOmmitedHardforks` only normalizes the config-managed
    // hardforks (through `LastConfigManagedHardfork` = HF_Huyao); later forks
    // are Policy-activated on chain and stay unconfigured by default.
    let config_managed = Hardfork::ALL
        .iter()
        .filter(|fork| fork.is_config_managed())
        .count();
    assert_eq!(settings.hardforks.len(), config_managed);

    for manager in [HardforkManager::new(), HardforkManager::default()] {
        assert!(manager.get_hardforks().is_empty());
        for &fork in &Hardfork::ALL {
            if fork.is_config_managed() {
                assert_eq!(settings.hardforks.get(&fork), Some(&0));
                assert!(settings.is_hardfork_defined(fork));
                assert!(settings.is_hardfork_enabled(fork, 0));
                assert!(settings.is_hardfork_enabled(fork, u32::MAX));
            } else {
                assert_eq!(settings.hardforks.get(&fork), None);
                assert!(!settings.is_hardfork_defined(fork));
                assert!(!settings.is_hardfork_enabled(fork, 0));
                assert!(!settings.is_hardfork_enabled(fork, u32::MAX));
            }
            assert!(!manager.is_enabled(fork, 0));
            assert!(!manager.is_enabled(fork, u32::MAX));
        }
    }
}

#[test]
fn manager_registration_replaces_heights_and_preserves_inclusive_boundaries() {
    let mut manager = HardforkManager::new();
    manager.register(Hardfork::HfHuyao, u32::MAX);
    assert!(!manager.is_enabled(Hardfork::HfHuyao, u32::MAX - 1));
    assert!(manager.is_enabled(Hardfork::HfHuyao, u32::MAX));
    manager.register(Hardfork::HfHuyao, 0);
    assert_eq!(manager.get_hardforks().len(), 1);
    assert_eq!(manager.get_hardforks().get(&Hardfork::HfHuyao), Some(&0));
    assert!(manager.is_enabled(Hardfork::HfHuyao, 0));
    assert!(!manager.is_enabled(Hardfork::HfGorgon, u32::MAX));
}

#[test]
fn manager_enumeration_is_the_primitive_authority() {
    assert_eq!(HardforkManager::all(), &Hardfork::ALL);
    let canonical: Hardfork = neo_protocol::hardfork::Hardfork::HfHuyao;
    assert_eq!(canonical, Hardfork::HfHuyao);
}

#[test]
fn network_settings_and_managers_use_shared_config_without_changing_key_bytes() {
    // Golden values mirror the embedded mainnet/testnet configuration source
    // (the former neo-config crate, now the private `config` module of
    // neo-protocol), so the parity checks survive without crate internals.
    let mainnet_keys = [
        "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
        "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
        "03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
        "02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
        "024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
        "02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
        "02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
        "023a36c72844610b4d34d1968662424011bf783ca9d984efa19a20babf5582f3fe",
        "03708b860c1de5d87f5b151a12c2a99feebd2e8b315ee8e7cf8aa19692a9e18379",
        "03c6aa6e12638b36e88adc1ccdceac4db9929575c3e03576c617c49cce7114a050",
        "03204223f8c86b8cd5c89ef12e4f0dbb314172e9241e30c9ef2293790793537cf0",
        "02a62c915cf19c7f19a50ec217e79fac2439bbaad658493de0c7d8ffa92ab0aa62",
        "03409f31f0d66bdc2f70a9730b66fe186658f84a8018204db01c106edc36553cd0",
        "0288342b141c30dc8ffcde0204929bb46aed5756b41ef4a56778d15ada8f0c6654",
        "020f2887f41474cfeb11fd262e982051c1541418137c02a0f4961af911045de639",
        "0222038884bbd1d8ff109ed3bdef3542e768eef76c1247aea8bc8171f532928c30",
        "03d281b42002647f0113f36c7b8efb30db66078dfaaa9ab3ff76d043a98d512fde",
        "02504acbc1f4b3bdad1d86d6e1a08603771db135a73e61c9d565ae06a1938cd2ad",
        "0226933336f1b75baa42d42b71d9091508b638046d19abd67f4e119bf64a7cfb4d",
        "03cdcea66032b82f5c30450e381e5295cae85c5e6943af716cc6b646352a6067dc",
        "02cd5a5547119e24feaa7c2a0f37b8c9366216bab7054de0065c9be42084003c8a",
    ];
    let testnet_keys = [
        "023e9b32ea89b94d066e649b124fd50e396ee91369e8e2a6ae1b11c170d022256d",
        "03009b7540e10f2562e5fd8fac9eaec25166a58b26e412348ff5a86927bfac22a2",
        "02ba2c70f5996f357a43198705859fae2cfea13e1172962800772b3d588a9d4abd",
        "03408dcd416396f64783ac587ea1e1593c57d9fea880c8a6a1920e92a259477806",
        "02a7834be9b32e2981d157cb5bbd3acb42cfd11ea5c3b10224d7a44e98c5910f1b",
        "0214baf0ceea3a66f17e7e1e839ea25fd8bed6cd82e6bb6e68250189065f44ff01",
        "030205e9cefaea5a1dfc580af20c8d5aa2468bb0148f1a5e4605fc622c80e604ba",
        "025831cee3708e87d78211bec0d1bfee9f4c85ae784762f042e7f31c0d40c329b8",
        "02cf9dc6e85d581480d91e88e8cbeaa0c153a046e89ded08b4cefd851e1d7325b5",
        "03840415b0a0fcf066bcc3dc92d8349ebd33a6ab1402ef649bae00e5d9f5840828",
        "026328aae34f149853430f526ecaa9cf9c8d78a4ea82d08bdf63dd03c4d0693be6",
        "02c69a8d084ee7319cfecf5161ff257aa2d1f53e79bf6c6f164cff5d94675c38b3",
        "0207da870cedb777fceff948641021714ec815110ca111ccc7a54c168e065bda70",
        "035056669864feea401d8c31e447fb82dd29f342a9476cfd449584ce2a6165e4d7",
        "0370c75c54445565df62cfe2e76fbec4ba00d1298867972213530cae6d418da636",
        "03957af9e77282ae3263544b7b2458903624adc3f5dee303957cb6570524a5f254",
        "03d84d22b8753cf225d263a3a782a4e16ca72ef323cfde04977c74f14873ab1e4c",
        "02147c1b1d5728e1954958daff2f88ee2fa50a06890a8a9db3fa9e972b66ae559f",
        "03c609bea5a4825908027e4ab217e7efc06e311f19ecad9d417089f14927a173d5",
        "0231edee3978d46c335e851c76059166eb8878516f459e085c0dd092f0f1d51c21",
        "03184b018d6b2bc093e535519732b3fd3f7551c8cffaf4621dd5a0b89482ca66c9",
    ];
    for (settings, manager, network, keys, seeds, heights) in [
        (
            ProtocolSettings::mainnet(),
            HardforkManager::mainnet(),
            860_833_102u32,
            mainnet_keys.as_slice(),
            [
                "seed1.neo.org:10333",
                "seed2.neo.org:10333",
                "seed3.neo.org:10333",
                "seed4.neo.org:10333",
                "seed5.neo.org:10333",
            ],
            vec![
                (Hardfork::HfAspidochelone, 1_730_000u32),
                (Hardfork::HfBasilisk, 4_120_000),
                (Hardfork::HfCockatrice, 5_450_000),
                (Hardfork::HfDomovoi, 5_570_000),
                (Hardfork::HfEchidna, 7_300_000),
                (Hardfork::HfFaun, 8_800_000),
                (Hardfork::HfGorgon, 12_020_000),
            ],
        ),
        (
            ProtocolSettings::testnet(),
            HardforkManager::testnet(),
            894_710_606u32,
            testnet_keys.as_slice(),
            [
                "seed1t5.neo.org:20333",
                "seed2t5.neo.org:20333",
                "seed3t5.neo.org:20333",
                "seed4t5.neo.org:20333",
                "seed5t5.neo.org:20333",
            ],
            vec![
                (Hardfork::HfAspidochelone, 210_000u32),
                (Hardfork::HfBasilisk, 2_680_000),
                (Hardfork::HfCockatrice, 3_967_000),
                (Hardfork::HfDomovoi, 4_144_000),
                (Hardfork::HfEchidna, 5_870_000),
                (Hardfork::HfFaun, 12_960_000),
                (Hardfork::HfGorgon, 17_960_000),
                (Hardfork::HfHuyao, 21_560_000),
            ],
        ),
    ] {
        assert_eq!(settings.network, network);
        assert_eq!(settings.address_version, 53);
        assert_eq!(settings.validators_count, 7);
        assert_eq!(settings.milliseconds_per_block, 15_000);
        assert_eq!(settings.time_per_block(), Duration::from_millis(15_000));
        assert_eq!(settings.max_valid_until_block_increment, 5_760);
        let expected_max_transactions = if network == 894_710_606 { 5_000 } else { 200 };
        assert_eq!(
            settings.max_transactions_per_block,
            expected_max_transactions
        );
        assert_eq!(settings.max_block_size, constants::MAX_BLOCK_SIZE as u32);
        assert_eq!(settings.memory_pool_max_transactions, 50_000);
        assert_eq!(settings.max_traceable_blocks, 2_102_400);
        assert_eq!(settings.initial_gas_distribution, 5_200_000_000_000_000);
        assert_eq!(settings.seed_list, seeds);
        assert_eq!(settings.committee_members_count(), keys.len());
        for (point, encoded) in settings.standby_committee.iter().zip(keys) {
            assert_eq!(
                point.to_bytes(),
                Hex::try_decode(encoded).expect("config public key")
            );
        }

        for (fork, height) in &heights {
            assert_eq!(settings.hardforks.get(fork), Some(height));
            assert_eq!(manager.get_hardforks().get(fork), Some(height));
            assert!(settings.is_hardfork_defined(*fork));
            assert!(settings.is_hardfork_enabled(*fork, *height));
            assert!(manager.is_enabled(*fork, *height));
            if *height > 0 {
                assert!(!settings.is_hardfork_enabled(*fork, *height - 1));
                assert!(!manager.is_enabled(*fork, *height - 1));
            }
        }
        assert_eq!(settings.hardforks.len(), heights.len());
        assert_eq!(manager.get_hardforks().len(), heights.len());
        // Huyao is the last config-managed hardfork: MainNet seeds still run
        // 3.10.x without it, so it must stay undefined there.
        if network == 860_833_102 {
            assert!(!settings.is_hardfork_defined(Hardfork::HfHuyao));
            assert!(!settings.is_hardfork_enabled(Hardfork::HfHuyao, u32::MAX));
            assert!(!manager.is_enabled(Hardfork::HfHuyao, u32::MAX));
        }
    }
}

#[test]
fn standby_validators_preserve_owned_points_order_and_legacy_truncation() {
    let mut settings = ProtocolSettings::mainnet();
    settings.validators_count = 2;
    let validators: Vec<ECPoint> = settings.standby_validators();
    assert_eq!(validators, settings.standby_committee[..2]);
    let original = validators[0].to_bytes();
    settings.standby_committee.clear();
    assert_eq!(validators[0].to_bytes(), original);

    let mut settings = ProtocolSettings::testnet();
    settings.validators_count = 0;
    assert!(settings.standby_validators().is_empty());
    settings.validators_count = i32::MAX;
    assert_eq!(settings.standby_validators(), settings.standby_committee);
    // Preserve the existing signed-to-usize behavior; migration is not validation hardening.
    settings.validators_count = -1;
    assert_eq!(settings.standby_validators(), settings.standby_committee);
}

#[test]
fn time_per_block_retains_milliseconds_and_full_u32_range() {
    let mut settings = ProtocolSettings::default();
    for milliseconds in [0, 1, 3_000, 15_000, u32::MAX] {
        settings.milliseconds_per_block = milliseconds;
        let duration: Duration = settings.time_per_block();
        assert_eq!(duration, Duration::from_millis(milliseconds as u64));
    }
}

#[test]
fn stream_empty_whitespace_null_and_empty_objects_use_fallback_not_mainnet() {
    for json in [
        "",
        " \t\r\n",
        "null",
        "{}",
        r#"{"ProtocolConfiguration":{}}"#,
    ] {
        assert_eq!(
            stream_settings(json).expect("fallback"),
            ProtocolSettings::default()
        );
    }
    // A null nested section was not the same as a null top-level document.
    assert!(stream_settings(r#"{"ProtocolConfiguration":null}"#).is_err());
}

#[test]
fn stream_nested_section_takes_precedence_and_fields_keep_legacy_widths() {
    let settings = stream_settings(
        r#"{
        "Network": 999,
        "ProtocolConfiguration": {
            "Network": 42, "AddressVersion": 255, "ValidatorsCount": -1,
            "MillisecondsPerBlock": 4294967295, "MaxTransactionsPerBlock": 4294967295,
            "MaxValidUntilBlockIncrement": 4294967295, "MemoryPoolMaxTransactions": -2,
            "MaxTraceableBlocks": 4294967295, "InitialGasDistribution": 18446744073709551615,
            "SeedList": ["example.invalid:20333"], "MaxBlockSize": 1, "Unknown": true
        }
    }"#,
    )
    .expect("nested configuration");
    assert_eq!(settings.network, 42);
    assert_eq!(settings.address_version, u8::MAX);
    assert_eq!(settings.validators_count, -1);
    assert_eq!(settings.milliseconds_per_block, u32::MAX);
    assert_eq!(settings.max_transactions_per_block, u32::MAX);
    assert_eq!(settings.max_valid_until_block_increment, u32::MAX);
    assert_eq!(settings.memory_pool_max_transactions, -2);
    assert_eq!(settings.max_traceable_blocks, u32::MAX);
    assert_eq!(settings.initial_gas_distribution, u64::MAX);
    assert_eq!(settings.seed_list, ["example.invalid:20333"]);
    // MaxBlockSize was not a loadable JSON field; unknown fields remain ignored.
    assert_eq!(settings.max_block_size, constants::MAX_BLOCK_SIZE as u32);
}

#[test]
fn stream_raw_and_nested_configuration_match_file_loading() {
    let json = create_hf_settings("\"HF_Basilisk\": 4120000");
    let file_settings = load_settings(&json).expect("file settings");
    assert_eq!(
        stream_settings(&json).expect("stream settings"),
        file_settings
    );
    let document: serde_json::Value = serde_json::from_str(&json).expect("JSON");
    let raw = serde_json::to_string(&document["ProtocolConfiguration"]).expect("raw JSON");
    assert_eq!(stream_settings(&raw).expect("raw settings"), file_settings);
}

#[test]
fn stream_reads_current_position_and_exhausted_reuse_returns_fallback() {
    let bytes = b"skip{\"Network\":42}";
    let mut stream = Cursor::new(bytes);
    stream.set_position(4);
    assert_eq!(
        ProtocolSettings::load_from_stream(&mut stream)
            .expect("settings")
            .network,
        42
    );
    assert_eq!(stream.position(), bytes.len() as u64);
    assert_eq!(
        ProtocolSettings::load_from_stream(&mut stream).expect("exhausted"),
        ProtocolSettings::default()
    );
}

struct OneByteReader<'a>(&'a [u8]);

impl Read for OneByteReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = buffer.len().min(1);
        self.0.read(&mut buffer[..count])
    }
}

#[test]
fn stream_accepts_short_reads_without_seek() {
    let mut reader = OneByteReader(br#"{"Network":42}"#);
    assert_eq!(
        ProtocolSettings::load_from_stream(&mut reader)
            .expect("short reader")
            .network,
        42
    );
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("injected read failure"))
    }
}

#[test]
fn stream_read_and_json_error_messages_are_preserved() {
    assert_eq!(
        ProtocolSettings::load_from_stream(&mut FailingReader).unwrap_err(),
        "Failed to read protocol settings stream: injected read failure"
    );
    for json in ["{", "{} trailing", "\u{feff}{}"] {
        assert!(
            stream_settings(json)
                .unwrap_err()
                .starts_with("Invalid protocol settings JSON: ")
        );
    }
    for json in [
        r#"{"Network":-1}"#,
        r#"{"AddressVersion":256}"#,
        r#"{"MillisecondsPerBlock":4294967296}"#,
        r#"{"InitialGasDistribution":-1}"#,
    ] {
        assert!(
            stream_settings(json).is_err(),
            "invalid field must fail: {json}"
        );
    }
}

#[test]
fn hardfork_interior_gap_and_decreasing_heights_keep_exact_errors() {
    assert_eq!(
        stream_settings(r#"{"Hardforks":{"HF_Aspidochelone":0,"HF_Cockatrice":5}}"#).unwrap_err(),
        "Hardfork HfCockatrice is configured while HfBasilisk is missing. Configure every hardfork sequentially."
    );
    assert_eq!(
        stream_settings(r#"{"Hardforks":{"HF_Aspidochelone":2,"HF_Basilisk":1}}"#).unwrap_err(),
        "Hardfork HfBasilisk activates at block 1, which is before previously configured height 2."
    );
}

#[test]
fn hardfork_normalization_fills_only_leading_omissions_not_trailing_forks() {
    let settings =
        stream_settings(r#"{"Hardforks":{"HF_Cockatrice":100}}"#).expect("leading omissions");
    assert_eq!(settings.hardforks.len(), 3);
    for fork in [Hardfork::HfAspidochelone, Hardfork::HfBasilisk] {
        assert_eq!(settings.hardforks.get(&fork), Some(&0));
        assert!(settings.is_hardfork_enabled(fork, 0));
    }
    assert!(settings.is_hardfork_defined(Hardfork::HfCockatrice));
    assert!(!settings.is_hardfork_enabled(Hardfork::HfCockatrice, 99));
    assert!(settings.is_hardfork_enabled(Hardfork::HfCockatrice, 100));
    for &fork in &Hardfork::ALL[3..] {
        assert!(!settings.is_hardfork_defined(fork));
        assert!(!settings.is_hardfork_enabled(fork, u32::MAX));
    }
}

#[test]
fn hardfork_equal_heights_and_u32_max_activation_are_inclusive() {
    let settings = stream_settings(
        r#"{"Hardforks":{"HF_Aspidochelone":4294967295,"HF_Basilisk":4294967295}}"#,
    )
    .expect("equal heights");
    for fork in [Hardfork::HfAspidochelone, Hardfork::HfBasilisk] {
        assert!(!settings.is_hardfork_enabled(fork, u32::MAX - 1));
        assert!(settings.is_hardfork_enabled(fork, u32::MAX));
        assert!(settings.is_hardfork_defined(fork));
    }
    assert!(!settings.is_hardfork_defined(Hardfork::HfCockatrice));
    assert!(!settings.is_hardfork_enabled(Hardfork::HfCockatrice, u32::MAX));
}

#[test]
fn hardfork_names_use_primitive_aliases_and_unknown_name_error() {
    let settings =
        stream_settings(r#"{"Hardforks":{" asp ":0,"bAsIlIsK":10}}"#).expect("primitive aliases");
    assert_eq!(settings.hardforks.get(&Hardfork::HfAspidochelone), Some(&0));
    assert_eq!(settings.hardforks.get(&Hardfork::HfBasilisk), Some(&10));
    assert_eq!(
        stream_settings(r#"{"Hardforks":{"Future":1}}"#).unwrap_err(),
        "Future: Unknown hardfork: 'Future'"
    );
}

#[test]
fn committee_hex_normalization_preserves_order_and_encoded_bytes() {
    // The first two MainNet standby committee keys of the embedded config source.
    let keys = [
        "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
        "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
    ];
    let raw = serde_json::json!({"StandbyCommittee": [
        format!(" 0x{} ", keys[0]), "", "  ", format!("0X{}", keys[1])
    ]});
    let settings = stream_settings(&raw.to_string()).expect("normalized keys");
    assert_eq!(settings.committee_members_count(), 2);
    for (point, key) in settings.standby_committee.iter().zip(&keys[..2]) {
        assert_eq!(point.to_bytes(), Hex::try_decode(key).expect("key bytes"));
    }
}

#[test]
fn committee_hex_and_point_errors_remain_string_errors() {
    assert!(
        stream_settings(r#"{"StandbyCommittee":["not hex"]}"#)
            .unwrap_err()
            .starts_with("Invalid ECPoint hex 'not hex': ")
    );
    let expected = ECPoint::from_bytes(&[1]).unwrap_err().to_string();
    assert_eq!(
        stream_settings(r#"{"StandbyCommittee":["01"]}"#).unwrap_err(),
        expected
    );
}

#[test]
fn missing_file_returns_fallback_and_absolute_discovery_prefers_requested_root() {
    let directory = tempfile::tempdir().expect("temp directory");
    let missing = directory.path().join("missing-protocol-settings.json");
    assert_eq!(
        ProtocolSettings::load(missing.to_str().expect("path")).expect("missing file"),
        ProtocolSettings::default()
    );
    assert_eq!(
        ProtocolSettings::find_file(
            "missing-protocol-settings.json",
            directory.path().to_str().expect("directory")
        ),
        None
    );

    let mut file = NamedTempFile::new_in(directory.path()).expect("temp file");
    file.write_all(br#"{"Network":42}"#).expect("write");
    let name = file
        .path()
        .file_name()
        .expect("name")
        .to_str()
        .expect("UTF-8 name");
    let resolved: Option<String> =
        ProtocolSettings::find_file(name, directory.path().to_str().expect("directory"));
    assert_eq!(resolved.as_deref(), file.path().to_str());
    assert_eq!(
        ProtocolSettings::load(resolved.as_deref().expect("resolved file"))
            .expect("file")
            .network,
        42
    );
}

#[test]
fn file_discovery_uses_executable_relative_roots_and_fallback_without_changing_cwd() {
    let executable = std::env::current_exe().expect("executable");
    let name = executable
        .file_name()
        .expect("name")
        .to_str()
        .expect("UTF-8 name");
    let directory = tempfile::tempdir().expect("temp directory");
    let cwd = std::env::current_dir().expect("working directory");
    let relative = executable
        .parent()
        .expect("executable root")
        .join(".")
        .join(name);
    assert_eq!(
        ProtocolSettings::find_file(name, "."),
        Some(relative.to_string_lossy().to_string())
    );
    assert_eq!(
        ProtocolSettings::find_file(name, directory.path().to_str().expect("directory")),
        Some(executable.to_string_lossy().to_string())
    );
    assert_eq!(std::env::current_dir().expect("working directory"), cwd);
}
