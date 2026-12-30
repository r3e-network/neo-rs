//! JSON requests served to the page.
//!
//! A request is a JSON object with a `method` field; the response is either
//! `{"ok": ...}` or `{"error": {"code", "message"}}`. Integers that can exceed
//! the JSON safe range (amounts, balances) travel as decimal strings.

use neo_cryptography::Base64;
use neo_cryptography::ECPoint;
use neo_cryptography::Hex;
use neo_light_client::{ChainError, Fees, HeaderChain, StateError, TransactionError};
use neo_light_client::{decode_header, state, transaction};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256, Verifiable};
use neo_protocol::payloads::{Transaction, Witness};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::{MAX_INVOCATION_SCRIPT, MAX_VERIFICATION_SCRIPT};
use neo_wallets::{Helper, KeyPair, WalletError};
use num_bigint::BigInt;
use serde_json::{Value, json};
use std::sync::{Mutex, PoisonError};
use zeroize::Zeroizing;

/// Maximum concurrent chains opened by a browser host.
const MAX_CHAINS: usize = 64;

/// Maximum decimal digits accepted for an unsigned `BigInt` request field.
const MAX_BIGINT_DIGITS: usize = 128;

/// Maximum state validator public keys accepted in `chain_open` (matches Neo's multisig cap).
const MAX_STATE_VALIDATORS: usize = 1024;

/// Chains opened by the page, by handle.
static CHAINS: Mutex<Vec<Option<HeaderChain>>> = Mutex::new(Vec::new());

/// Runs one request and returns the JSON response.
pub(crate) fn handle(request: &[u8]) -> Vec<u8> {
    let response = std::str::from_utf8(request)
        .map_err(|_| ApiError::new("invalid_request", "request must be UTF-8 JSON"))
        .and_then(|text| {
            serde_json::from_str::<Value>(text)
                .map_err(|_| ApiError::new("invalid_request", "request must be a JSON object"))
        })
        .and_then(|request| dispatch(&request));
    match &response {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": { "code": error.code, "message": error.message } }),
    }
    .to_string()
    .into_bytes()
}

fn dispatch(request: &Value) -> Result<Value, ApiError> {
    match field(request, "method")? {
        "account_create" => account_create(request),
        "account_import" => account_import(request),
        "script_hash" => script_hash(request),
        "chain_open" => chain_open(request),
        "chain_add_header" => chain_add_header(request),
        "chain_tip" => chain_tip(request),
        "chain_close" => chain_close(request),
        "proof_verify" => proof_verify(request),
        "state_root_verify" => state_root_verify(request),
        "balance" => balance(request),
        "transfer_build" => transfer_build(request),
        "transfer_sign" => transfer_sign(request),
        other => Err(ApiError::new(
            "invalid_request",
            format!("unknown method {other}"),
        )),
    }
}

fn account_create(request: &Value) -> Result<Value, ApiError> {
    let settings = settings(request)?;
    let key = KeyPair::generate()?;
    let mut account = account(&key, &settings);
    account["privateKey"] = json!(format!("0x{}", Hex::encode(key.private_key())));
    account["wif"] = json!(key.to_wif());
    Ok(account)
}

/// Imports a key from `privateKey` (hex) or `wif`; the key is not echoed back.
fn account_import(request: &Value) -> Result<Value, ApiError> {
    let settings = settings(request)?;
    let key = key_from(request)?;
    Ok(account(&key, &settings))
}

fn account(key: &KeyPair, settings: &ProtocolSettings) -> Value {
    json!({
        "publicKey": format!("0x{}", Hex::encode(key.compressed_public_key())),
        "scriptHash": key.get_script_hash().to_string(),
        "address": Helper::to_address(&key.get_script_hash(), settings.address_version),
    })
}

/// The script hash of an account given as an address (or already as `0x…`),
/// e.g. to ask an RPC peer for the proof of an account without holding its key.
fn script_hash(request: &Value) -> Result<Value, ApiError> {
    let script_hash = uint160(field(request, "account")?, &settings(request)?)?;
    Ok(json!({ "scriptHash": script_hash.to_string() }))
}

/// Opens a chain, at `anchor` or at genesis, and returns its handle.
///
/// `stateValidators` names the public keys designated for `Role::StateValidator`
/// (`getDesignatedByRole`): they sign the state roots that `balance` and
/// `state_root_verify` check, and the headers do not reveal them. A chain
/// opened without them verifies headers only.
fn chain_open(request: &Value) -> Result<Value, ApiError> {
    let settings = settings(request)?;
    // Without a trusted header the chain starts at genesis. An `anchor`
    // header is trusted as given: it is a checkpoint the caller vouches for.
    let mut chain = match text(request, "anchor")? {
        Some(anchor) => {
            let header = decode_header(&base64_field(anchor, "anchor")?)?;
            match text(request, "verificationScript")? {
                Some(script_b64) => HeaderChain::with_committee_script(
                    header,
                    settings,
                    base64_field(script_b64, "verificationScript")?,
                )?,
                None => match request.get("committeeValidators") {
                    Some(keys) if !keys.is_null() => {
                        let validators = public_keys(keys, "committeeValidators")?;
                        if validators.is_empty() {
                            return Err(ApiError::new(
                                "invalid_request",
                                "committeeValidators must not be empty",
                            ));
                        }
                        let script = neo_protocol::contract_scripts::Contract::try_create_multi_sig_redeem_script(
                            neo_primitives::consensus::required_signatures(validators.len()),
                            &validators,
                        )
                        .map_err(|msg| ApiError::new("invalid_request", msg))?;
                        HeaderChain::with_committee_script(header, settings, script)?
                    }
                    _ => HeaderChain::new(header, settings)?,
                },
            }
        }
        None => HeaderChain::genesis(&settings)?,
    };
    if let Some(keys) = request.get("stateValidators").filter(|v| !v.is_null()) {
        chain.set_state_validators(&public_keys(keys, "stateValidators")?)?;
    }
    let tip = chain.tip().clone();
    let mut chains = lock_chains();
    let handle = chains
        .iter()
        .position(Option::is_none)
        .unwrap_or(chains.len());
    if handle >= MAX_CHAINS {
        return Err(ApiError::new(
            "limit_exceeded",
            "maximum open header chains reached",
        ));
    }
    if handle < chains.len() {
        chains[handle] = Some(chain);
    } else {
        chains.push(Some(chain));
    }
    Ok(json!({ "chain": handle, "index": tip.index, "hash": tip.hash.to_string() }))
}

fn chain_add_header(request: &Value) -> Result<Value, ApiError> {
    let header = decode_header(&base64_field(field(request, "header")?, "header")?)?;
    with_chain(request, |chain| {
        chain.add_header(header)?;
        Ok(tip(chain))
    })
}

fn chain_tip(request: &Value) -> Result<Value, ApiError> {
    with_chain(request, |chain| Ok(tip(chain)))
}

fn chain_close(request: &Value) -> Result<Value, ApiError> {
    let handle = unsigned(request, "chain")?;
    let mut chains = lock_chains();
    let slot = usize::try_from(handle)
        .ok()
        .and_then(|handle| chains.get_mut(handle));
    match slot {
        Some(slot @ Some(_)) => {
            *slot = None;
            Ok(json!({ "closed": handle }))
        }
        _ => Err(unknown_chain(handle)),
    }
}

fn tip(chain: &HeaderChain) -> Value {
    let tip = chain.tip();
    json!({ "index": tip.index, "hash": tip.hash.to_string() })
}

fn proof_verify(request: &Value) -> Result<Value, ApiError> {
    let root = uint256(request, "root")?;
    let value = state::verify_proof(&root, &base64_field(field(request, "proof")?, "proof")?)?;
    Ok(json!({ "value": Base64::encode(value) }))
}

/// Checks the validator signature of a state root (`stateRoot`, the object
/// `getstateroot` returns) against the chain and returns the verified root.
fn state_root_verify(request: &Value) -> Result<Value, ApiError> {
    let root = state_root(request)?;
    with_chain(request, |chain| {
        chain.verify_state_root(&root).map_err(ApiError::from)
    })?;
    Ok(json!({ "root": root.root_hash.to_string() }))
}

/// Reads a NEP-17 balance out of a proof.
///
/// `contract` is the 4-byte `i32` contract id that prefixes storage keys in
/// the state trie (`-5` is NEO). The state root (`stateRoot`) is verified
/// against the chain before the proof is checked under it.
fn balance(request: &Value) -> Result<Value, ApiError> {
    let settings = settings(request)?;
    let root = state_root(request)?;
    let proof = base64_field(field(request, "proof")?, "proof")?;
    let contract = contract(request)?;
    let account = uint160(field(request, "account")?, &settings)?;
    let value = with_chain(request, |chain| {
        chain.verify_state_root(&root)?;
        state::verify_storage_proof(
            &root.root_hash,
            &proof,
            &contract,
            &state::nep17_balance_key(&account),
        )
        .map_err(ApiError::from)
    })?;
    let balance = state::decode_balance(&value)?;
    Ok(json!({ "balance": balance.to_string(), "value": Base64::encode(value) }))
}

/// A state root in the form `getstateroot` returns it.
fn state_root(request: &Value) -> Result<state::StateRoot, ApiError> {
    let root = request
        .get("stateRoot")
        .filter(|value| value.is_object())
        .ok_or_else(|| ApiError::new("invalid_request", "stateRoot is required"))?;
    let version = u8::try_from(unsigned(root, "version")?)
        .map_err(|_| ApiError::new("invalid_request", "version is out of range"))?;
    let index = u32::try_from(unsigned(root, "index")?)
        .map_err(|_| ApiError::new("invalid_request", "index is out of range"))?;
    let root_hash = UInt256::parse(field(root, "roothash")?).map_err(ApiError::from)?;

    let witnesses = root
        .get("witnesses")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::new("invalid_request", "witnesses must be an array"))?;
    let witness = match witnesses.as_slice() {
        [] => None,
        [witness] => {
            let invocation = base64_field(field(witness, "invocation")?, "invocation")?;
            let verification = base64_field(field(witness, "verification")?, "verification")?;
            if invocation.len() > MAX_INVOCATION_SCRIPT
                || verification.len() > MAX_VERIFICATION_SCRIPT
            {
                return Err(ApiError::new(
                    "invalid_request",
                    "state root witness script exceeds protocol limit",
                ));
            }
            Some(Witness::new_with_scripts(invocation, verification))
        }
        _ => {
            return Err(ApiError::new(
                "invalid_request",
                "a state root carries at most one witness",
            ));
        }
    };
    Ok(state::StateRoot::new(version, index, root_hash, witness))
}

/// With the sender's key (`wif` or `privateKey`) the response also carries
/// `skeleton`: the same transaction in its signed form, with a placeholder
/// witness of the sender, the form an RPC peer prices (`calculatenetworkfee`).
fn transfer_build(request: &Value) -> Result<Value, ApiError> {
    let settings = settings(request)?;
    let mut tx = transaction::build_transfer(
        &uint160(field(request, "asset")?, &settings)?,
        &uint160(field(request, "sender")?, &settings)?,
        &uint160(field(request, "recipient")?, &settings)?,
        &big_int(request, "amount")?,
        Fees {
            system_fee: integer(request, "systemFee")?,
            network_fee: integer(request, "networkFee")?,
        },
        u32::try_from(unsigned(request, "validUntilBlock")?)
            .map_err(|_| ApiError::new("invalid_request", "validUntilBlock is too large"))?,
    )?;
    let (wire, hash) = encode_transaction(&tx, false)?;
    // The script on its own lets the page ask the RPC peer what it costs
    // (`invokescript`) before committing to the fees.
    let mut built = json!({
        "transaction": wire,
        "hash": hash,
        "script": Base64::encode(tx.script()),
    });
    if let Some(key) = optional_key(request)? {
        transaction::stamp(&mut tx, &key)?;
        built["skeleton"] = json!(encode_transaction(&tx, true)?.0);
    }
    Ok(built)
}

fn transfer_sign(request: &Value) -> Result<Value, ApiError> {
    let settings = settings(request)?;
    let key = key_from(request)?;
    // The transaction arrives in its unsigned form, with no witness;
    // `deserialize` expects one witness per signer.
    let mut tx = decode_unsigned_transaction(&base64_field(
        field(request, "transaction")?,
        "transaction",
    )?)?;
    transaction::sign(&mut tx, &key, settings.network)?;
    let (wire, hash) = encode_transaction(&tx, true)?;
    Ok(json!({ "transaction": wire, "hash": hash }))
}

/// Serializes a transaction and returns its wire form and hash.
///
/// A transaction without witnesses goes out in the unsigned form, which ends
/// after the script; [`transaction::sign`] takes exactly that form back.
fn encode_transaction(tx: &Transaction, signed: bool) -> Result<(String, String), ApiError> {
    let mut writer = BinaryWriter::new();
    if signed {
        tx.serialize(&mut writer)?;
    } else {
        tx.serialize_unsigned(&mut writer)?;
    }
    Ok((
        Base64::encode(writer.into_bytes()),
        Verifiable::hash(tx)?.to_string(),
    ))
}

fn decode_unsigned_transaction(bytes: &[u8]) -> Result<Transaction, ApiError> {
    let mut reader = MemoryReader::new(bytes);
    let tx = Transaction::deserialize_unsigned(&mut reader)?;
    if reader.position() != bytes.len() {
        return Err(ApiError::new(
            "invalid_request",
            "trailing bytes after the unsigned transaction",
        ));
    }
    Ok(tx)
}

fn key_from(request: &Value) -> Result<KeyPair, ApiError> {
    optional_key(request)?
        .ok_or_else(|| ApiError::new("invalid_request", "a private key or WIF is required"))
}

/// The key of a request that carries one (`wif` or `privateKey`).
fn optional_key(request: &Value) -> Result<Option<KeyPair>, ApiError> {
    if let Some(wif) = text(request, "wif")? {
        return KeyPair::from_wif(wif).map(Some).map_err(ApiError::from);
    }
    match text(request, "privateKey")? {
        Some(private_key) => Hex::try_decode(private_key.trim_start_matches("0x"))
            .map(Zeroizing::new)
            .map_err(|_| ApiError::new("invalid_request", "privateKey must be hex"))
            .and_then(|bytes| KeyPair::from_private_key(bytes.as_slice()).map_err(ApiError::from))
            .map(Some),
        None => Ok(None),
    }
}

fn with_chain<T>(
    request: &Value,
    action: impl FnOnce(&mut HeaderChain) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    let handle = unsigned(request, "chain")?;
    let mut chains = lock_chains();
    let Some(Some(chain)) = usize::try_from(handle)
        .ok()
        .and_then(|handle| chains.get_mut(handle))
    else {
        return Err(unknown_chain(handle));
    };
    action(chain)
}

fn lock_chains() -> std::sync::MutexGuard<'static, Vec<Option<HeaderChain>>> {
    CHAINS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unknown_chain(handle: u64) -> ApiError {
    ApiError::new("invalid_request", format!("chain {handle} is not open"))
}

fn settings(request: &Value) -> Result<ProtocolSettings, ApiError> {
    match text(request, "network")? {
        None | Some("mainnet") => Ok(ProtocolSettings::mainnet()),
        Some("testnet") => Ok(ProtocolSettings::testnet()),
        Some(other) => Err(ApiError::new(
            "invalid_request",
            format!("unknown network {other}"),
        )),
    }
}

/// The contract prefix of a storage key: the 4-byte `i32` contract id
/// assigned when the contract was deployed (`-5` is NEO).
fn contract(request: &Value) -> Result<Vec<u8>, ApiError> {
    let contract = request
        .get("contract")
        .ok_or_else(|| ApiError::new("invalid_request", "contract is required"))?;
    if let Some(id) = contract.as_i64() {
        return i32::try_from(id)
            .map(|id| id.to_le_bytes().to_vec())
            .map_err(|_| ApiError::new("invalid_request", "contract id is out of range"));
    }
    if contract.is_string() {
        return Err(ApiError::new(
            "invalid_request",
            "contract must be a 4-byte i32 contract id; Neo N3 storage proof keys are prefixed by numeric contract id rather than 20-byte script hash",
        ));
    }
    Err(ApiError::new(
        "invalid_request",
        "contract must be a 4-byte i32 contract id",
    ))
}

/// The public keys of an array of hex strings (`0x…` or bare).
fn public_keys(value: &Value, name: &str) -> Result<Vec<ECPoint>, ApiError> {
    let keys = value.as_array().ok_or_else(|| {
        ApiError::new(
            "invalid_request",
            format!("{name} must be an array of public keys"),
        )
    })?;
    if keys.len() > MAX_STATE_VALIDATORS {
        return Err(ApiError::new(
            "invalid_request",
            format!("{name} exceeds maximum of {MAX_STATE_VALIDATORS} keys"),
        ));
    }
    keys.iter()
        .map(|key| {
            let invalid = || ApiError::new("invalid_request", "public keys must be hex");
            let bytes = key
                .as_str()
                .and_then(|key| Hex::try_decode(key.trim_start_matches("0x")).ok())
                .ok_or_else(invalid)?;
            ECPoint::decode_secp256r1(&bytes).map_err(ApiError::from)
        })
        .collect()
}

fn text<'a>(request: &'a Value, name: &str) -> Result<Option<&'a str>, ApiError> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(ApiError::new(
            "invalid_request",
            format!("{name} must be a string"),
        )),
    }
}

fn field<'a>(request: &'a Value, name: &str) -> Result<&'a str, ApiError> {
    text(request, name)?
        .ok_or_else(|| ApiError::new("invalid_request", format!("{name} is required")))
}

fn base64_field(text: &str, name: &str) -> Result<Vec<u8>, ApiError> {
    Base64::decode(text)
        .map_err(|_| ApiError::new("invalid_request", format!("{name} must be base64")))
}

/// A script hash, as `0x…` or as an address.
fn uint160(text: &str, settings: &ProtocolSettings) -> Result<UInt160, ApiError> {
    if text.starts_with("0x") {
        return UInt160::parse(text).map_err(ApiError::from);
    }
    Helper::to_script_hash(text, settings.address_version)
        .map_err(|message| ApiError::new("invalid_request", message))
}

fn uint256(request: &Value, name: &str) -> Result<UInt256, ApiError> {
    UInt256::parse(field(request, name)?).map_err(ApiError::from)
}

fn unsigned(request: &Value, name: &str) -> Result<u64, ApiError> {
    request
        .get(name)
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .ok_or_else(|| {
            ApiError::new(
                "invalid_request",
                format!("{name} must be a non-negative integer"),
            )
        })
}

/// A non-negative integer of any size, as a number or a decimal string.
fn big_int(request: &Value, name: &str) -> Result<BigInt, ApiError> {
    let text = match request.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(value @ Value::Number(_)) => value.to_string(),
        _ => {
            return Err(ApiError::new(
                "invalid_request",
                format!("{name} must be an integer"),
            ));
        }
    };
    if text.len() > MAX_BIGINT_DIGITS {
        return Err(ApiError::new(
            "invalid_request",
            format!("{name} exceeds maximum decimal length"),
        ));
    }
    BigInt::parse_bytes(text.as_bytes(), 10)
        .filter(|value| value.sign() != num_bigint::Sign::Minus)
        .ok_or_else(|| {
            ApiError::new(
                "invalid_request",
                format!("{name} must be a non-negative integer"),
            )
        })
}

/// A fee in datoshi (1e-8 GAS), as a number or a decimal string.
fn integer(request: &Value, name: &str) -> Result<i64, ApiError> {
    let invalid = || ApiError::new("invalid_request", format!("{name} must be an integer"));
    match request.get(name) {
        Some(Value::String(text)) => text.parse::<i64>().map_err(|_| invalid()),
        Some(value @ Value::Number(_)) => value.as_i64().ok_or_else(invalid),
        _ => Err(invalid()),
    }
}

struct ApiError {
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<ChainError> for ApiError {
    fn from(error: ChainError) -> Self {
        match error {
            ChainError::Io(error) => Self::from(error),
            other => Self::new("chain", other.to_string()),
        }
    }
}

impl From<StateError> for ApiError {
    fn from(error: StateError) -> Self {
        Self::new("state", error.to_string())
    }
}

impl From<TransactionError> for ApiError {
    fn from(error: TransactionError) -> Self {
        Self::new("transaction", error.to_string())
    }
}

impl From<WalletError> for ApiError {
    fn from(error: WalletError) -> Self {
        Self::new("wallet", error.to_string())
    }
}

impl From<neo_primitives::codec::IoError> for ApiError {
    fn from(error: neo_primitives::codec::IoError) -> Self {
        Self::new("io", error.to_string())
    }
}

impl From<neo_primitives::PrimitiveError> for ApiError {
    fn from(error: neo_primitives::PrimitiveError) -> Self {
        Self::new("invalid_request", error.to_string())
    }
}

impl From<neo_cryptography::CryptoError> for ApiError {
    fn from(error: neo_cryptography::CryptoError) -> Self {
        Self::new("invalid_request", error.to_string())
    }
}
