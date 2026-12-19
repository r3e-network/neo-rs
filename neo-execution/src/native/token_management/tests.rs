//! Unit tests for TokenManagement state projections and Boolean argument
//! conversion.
//!
//! Migrated from `neo-core/src/smart_contract/native/token_management/tests.rs`.
//! The state-projection test bodies are unchanged; `use super::*` continues to
//! pull the state types (`TokenState`, `AccountState`, `NFTState`, `TokenType`),
//! `UInt160`, and `BigInt` into scope from the parent `token_management` module.
//! The `mintable` tests at the end of the file invoke `create` and
//! `createNonFungible` through `invoke_method` and read the stored token state.

use super::*;
use neo_primitives::TriggerType;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::StackValue;
use std::sync::Arc;

fn sample_uint160(seed: u8) -> UInt160 {
    UInt160::from_bytes(&[seed; 20]).expect("valid UInt160")
}

/// Builds an engine with TokenManagement attached to that engine only; the
/// contract is deliberately absent from the standard registry.
fn make_engine() -> ApplicationEngine {
    let settings = ProtocolSettings::default();
    let genesis = crate::genesis::create_genesis_block(&settings);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        Some(genesis),
        settings,
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine.register_native_contract(Arc::new(TokenManagement::new()));
    engine
}

/// Raw `mintable` argument bytes paired with the Boolean Neo derives from them.
fn mintable_cases() -> Vec<(&'static str, Vec<u8>, bool)> {
    vec![
        ("empty", vec![], false),
        ("Integer(0)", vec![0], false),
        ("two zero bytes", vec![0, 0], false),
        ("Integer(1)", vec![1], true),
        ("Integer(256)", vec![0, 1], true),
        ("Integer(-1)", BigInt::from(-1).to_signed_bytes_le(), true),
        (
            "Integer(-256)",
            BigInt::from(-256).to_signed_bytes_le(),
            true,
        ),
    ]
}

/// Reads back the token state persisted by a create call that returned `result`.
fn stored_token_state(
    contract: &TokenManagement,
    engine: &ApplicationEngine,
    result: &[u8],
) -> TokenState {
    let asset_id = UInt160::from_bytes(result).expect("asset id");
    contract
        .get_token_state(engine, &asset_id)
        .expect("read token state")
        .expect("token state stored")
}

#[test]
fn token_state_projects_to_stack_value() {
    let owner = sample_uint160(1);
    let state = TokenState {
        token_type: TokenType::NonFungible,
        owner,
        name: "Token".to_string(),
        symbol: "TKN".to_string(),
        decimals: 8,
        total_supply: BigInt::from(123_456),
        max_supply: BigInt::from(999_999),
        mintable_address: Some(owner),
    };

    assert_eq!(
        state.to_stack_value(),
        StackValue::Struct(vec![
            StackValue::Integer(1),
            StackValue::ByteString(owner.to_bytes()),
            StackValue::ByteString(b"Token".to_vec()),
            StackValue::ByteString(b"TKN".to_vec()),
            StackValue::Integer(8),
            StackValue::BigInteger(BigInt::from(123_456).to_signed_bytes_le()),
            StackValue::BigInteger(BigInt::from(999_999).to_signed_bytes_le()),
            StackValue::Boolean(true),
        ])
    );
}

#[test]
fn token_state_reads_stack_value() {
    let owner = sample_uint160(2);
    let mut state = TokenState::default();

    state
        .from_stack_value(StackValue::Struct(vec![
            StackValue::Integer(0),
            StackValue::ByteString(owner.to_bytes()),
            StackValue::ByteString(b"Name".to_vec()),
            StackValue::ByteString(b"SYM".to_vec()),
            StackValue::Integer(9),
            StackValue::BigInteger(BigInt::from(42).to_signed_bytes_le()),
            StackValue::BigInteger(BigInt::from(84).to_signed_bytes_le()),
            StackValue::Boolean(true),
        ]))
        .expect("parse token state");

    assert_eq!(state.token_type, TokenType::Fungible);
    assert_eq!(state.owner, owner);
    assert_eq!(state.name, "Name");
    assert_eq!(state.symbol, "SYM");
    assert_eq!(state.decimals, 9);
    assert_eq!(state.total_supply, BigInt::from(42));
    assert_eq!(state.max_supply, BigInt::from(84));
    assert_eq!(state.mintable_address, Some(owner));
}

#[test]
fn account_state_projects_to_stack_value() {
    let state = AccountState::with_balance(BigInt::from(77));

    assert_eq!(
        state.to_stack_value(),
        StackValue::Struct(vec![StackValue::BigInteger(
            BigInt::from(77).to_signed_bytes_le()
        )])
    );
}

#[test]
fn account_state_reads_stack_value() {
    let mut state = AccountState::default();

    state
        .from_stack_value(StackValue::Struct(vec![StackValue::BigInteger(
            BigInt::from(88).to_signed_bytes_le(),
        )]))
        .expect("parse account state");

    assert_eq!(state.balance, BigInt::from(88));
}

#[test]
fn nft_state_projects_to_stack_value() {
    let asset_id = sample_uint160(3);
    let owner = sample_uint160(4);
    let state = NFTState {
        asset_id,
        owner,
        properties: vec![(b"name".to_vec(), b"value".to_vec())],
    };

    assert_eq!(
        state.to_stack_value(),
        StackValue::Struct(vec![
            StackValue::ByteString(asset_id.to_bytes()),
            StackValue::ByteString(owner.to_bytes()),
            StackValue::Array(vec![StackValue::Struct(vec![
                StackValue::ByteString(b"name".to_vec()),
                StackValue::ByteString(b"value".to_vec()),
            ])]),
        ])
    );
}

#[test]
fn nft_state_reads_stack_value() {
    let asset_id = sample_uint160(5);
    let owner = sample_uint160(6);
    let mut state = NFTState::default();

    state
        .from_stack_value(StackValue::Struct(vec![
            StackValue::ByteString(asset_id.to_bytes()),
            StackValue::ByteString(owner.to_bytes()),
            StackValue::Array(vec![
                StackValue::Struct(vec![
                    StackValue::ByteString(b"color".to_vec()),
                    StackValue::ByteString(b"blue".to_vec()),
                ]),
                StackValue::Boolean(true),
            ]),
        ]))
        .expect("parse nft state");

    assert_eq!(state.asset_id, asset_id);
    assert_eq!(state.owner, owner);
    assert_eq!(
        state.properties,
        vec![(b"color".to_vec(), b"blue".to_vec())]
    );
}

#[test]
fn token_state_default() {
    let state = TokenState::default();
    assert_eq!(state.token_type, TokenType::Fungible);
    assert_eq!(state.total_supply, BigInt::from(0));
}

#[test]
fn account_state_new() {
    let state = AccountState::new();
    assert_eq!(state.balance, BigInt::from(0));
}

#[test]
fn nft_state_new() {
    let nft = NFTState::new();
    assert!(nft.properties.is_empty());
}

fn make_engine_with_caller(caller: UInt160) -> ApplicationEngine {
    let mut engine = make_engine();
    engine
        .load_script_with_state(vec![0x40], -1, 0, |state| {
            state.call_flags = neo_primitives::CallFlags::ALL;
            state.script_hash = Some(caller);
            state.calling_script_hash = Some(caller);
        })
        .expect("load caller context");
    engine
}

#[test]
fn create_reads_mintable_as_neo_boolean() {
    let contract = TokenManagement::new();
    let owner = sample_uint160(7);

    for (label, mintable, expected) in mintable_cases() {
        let mut engine = make_engine_with_caller(owner);
        let args = vec![
            vec![0],
            owner.to_bytes(),
            b"Token".to_vec(),
            b"TKN".to_vec(),
            vec![8],
            vec![],
            mintable,
        ];

        let result = contract
            .invoke_method(&mut engine, "create", &args)
            .unwrap_or_else(|err| panic!("create with mintable {label}: {err}"));
        let state = stored_token_state(&contract, &engine, &result);

        assert_eq!(state.token_type, TokenType::Fungible, "mintable {label}");
        assert_eq!(
            state.mintable_address,
            expected.then_some(owner),
            "mintable {label}"
        );
    }
}

#[test]
fn create_non_fungible_reads_mintable_as_neo_boolean() {
    let contract = TokenManagement::new();
    let owner = sample_uint160(8);

    for (label, mintable, expected) in mintable_cases() {
        let mut engine = make_engine_with_caller(owner);
        let args = vec![
            owner.to_bytes(),
            b"Collectible".to_vec(),
            b"NFT".to_vec(),
            mintable,
        ];

        let result = contract
            .invoke_method(&mut engine, "createNonFungible", &args)
            .unwrap_or_else(|err| panic!("createNonFungible with mintable {label}: {err}"));
        let state = stored_token_state(&contract, &engine, &result);

        assert_eq!(state.token_type, TokenType::NonFungible, "mintable {label}");
        assert_eq!(
            state.mintable_address,
            expected.then_some(owner),
            "mintable {label}"
        );
    }
}

#[test]
fn token_management_rejects_unauthorized_calls_and_cross_type_mint() {
    let contract = TokenManagement::new();
    let owner = sample_uint160(9);
    let attacker = sample_uint160(10);
    let recipient = sample_uint160(11);

    // Zero / unauthorized caller cannot create token for owner.
    let mut unauth_engine = make_engine();
    assert!(
        contract
            .invoke_method(
                &mut unauth_engine,
                "createNonFungible",
                &[owner.to_bytes(), b"Art".to_vec(), b"ART".to_vec(), vec![0]],
            )
            .is_err()
    );

    // Owner creates non-mintable NFT.
    let mut owner_engine = make_engine_with_caller(owner);
    let non_mintable_id = contract
        .invoke_method(
            &mut owner_engine,
            "createNonFungible",
            &[
                owner.to_bytes(),
                b"FixedArt".to_vec(),
                b"FIX".to_vec(),
                vec![0],
            ],
        )
        .expect("create non-mintable nft");
    assert!(
        contract
            .invoke_method(
                &mut owner_engine,
                "mintNFT",
                &[non_mintable_id.clone(), recipient.to_bytes()],
            )
            .is_err(),
        "non-mintable NFT must reject mintNFT"
    );

    // Owner creates mintable NFT; fungible mint must reject NFT asset.
    let nft_asset_id = contract
        .invoke_method(
            &mut owner_engine,
            "createNonFungible",
            &[
                owner.to_bytes(),
                b"MintableArt".to_vec(),
                b"MNT".to_vec(),
                vec![1],
            ],
        )
        .expect("create mintable nft");
    assert!(
        contract
            .invoke_method(
                &mut owner_engine,
                "mint",
                &[nft_asset_id.clone(), attacker.to_bytes(), vec![5]],
            )
            .is_err(),
        "fungible mint must reject NFT asset"
    );

    let nft_id = contract
        .invoke_method(
            &mut owner_engine,
            "mintNFT",
            &[nft_asset_id, recipient.to_bytes()],
        )
        .expect("mintNFT");

    // Zero calling script hash cannot burn or transfer someone else's NFT.
    let mut zero_caller_engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::clone(&owner_engine.snapshot_cache()),
        None,
        ProtocolSettings::default(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("zero caller engine");
    zero_caller_engine.register_native_contract(Arc::new(TokenManagement::new()));
    assert!(
        contract
            .invoke_method(
                &mut zero_caller_engine,
                "burnNFT",
                std::slice::from_ref(&nft_id)
            )
            .is_err(),
        "zero calling hash must not bypass burnNFT owner check"
    );
    assert_eq!(
        contract
            .invoke_method(
                &mut zero_caller_engine,
                "transferNFT",
                &[
                    nft_id,
                    recipient.to_bytes(),
                    attacker.to_bytes(),
                    Vec::new()
                ],
            )
            .expect("transferNFT returns false without witness"),
        vec![0]
    );
}

#[test]
fn token_management_rejects_invalid_token_type_and_validates_zero_transfer() {
    let contract = TokenManagement::new();
    let owner = sample_uint160(12);
    let attacker = sample_uint160(13);
    let mut engine = make_engine_with_caller(owner);

    // 256 encodes as [0x00, 0x01]; must not silently pass as TokenType::Fungible (0).
    let invalid_type = BigInt::from(256).to_signed_bytes_le();
    assert!(
        contract
            .invoke_method(
                &mut engine,
                "create",
                &[
                    invalid_type,
                    owner.to_bytes(),
                    b"BadToken".to_vec(),
                    b"BAD".to_vec(),
                    vec![8],
                    vec![1],
                    Vec::new(),
                ],
            )
            .is_err()
    );

    // Zero-amount transfer on nonexistent asset must fail, and unauthorized caller
    // must return false before zero-amount short-circuit.
    let fake_asset = sample_uint160(99);
    assert!(
        contract
            .invoke_method(
                &mut engine,
                "transfer",
                &[
                    fake_asset.to_bytes(),
                    owner.to_bytes(),
                    attacker.to_bytes(),
                    Vec::new(),
                    Vec::new(),
                ],
            )
            .is_err()
    );

    let asset_id = contract
        .invoke_method(
            &mut engine,
            "create",
            &[
                Vec::new(),
                owner.to_bytes(),
                b"ZeroCheck".to_vec(),
                b"ZCHK".to_vec(),
                vec![8],
                vec![1],
                Vec::new(),
            ],
        )
        .expect("create fungible");
    assert_eq!(
        contract
            .invoke_method(
                &mut engine,
                "transfer",
                &[
                    asset_id.clone(),
                    attacker.to_bytes(),
                    owner.to_bytes(),
                    Vec::new(),
                    Vec::new(),
                ],
            )
            .expect("unauthorized zero transfer"),
        vec![0]
    );
    assert_eq!(
        contract
            .invoke_method(
                &mut engine,
                "transfer",
                &[
                    asset_id,
                    owner.to_bytes(),
                    attacker.to_bytes(),
                    Vec::new(),
                    Vec::new(),
                ],
            )
            .expect("authorized zero transfer"),
        vec![1]
    );
}
