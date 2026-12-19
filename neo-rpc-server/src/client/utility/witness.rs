use neo_cryptography::Base64;
use neo_protocol::witness::Witness;
use neo_protocol::witness::Witness as PayloadWitness;
use serde_json::{Map, Value};

use super::parsing::parse_base64_token;

pub(super) fn witness_from_json(json: &Map<String, Value>) -> Result<Witness, String> {
    let (invocation_bytes, verification_bytes) = parse_witness_scripts(json)?;

    Ok(Witness::new_with_scripts(
        invocation_bytes,
        verification_bytes,
    ))
}

pub(crate) fn payload_witness_from_json(
    json: &Map<String, Value>,
) -> Result<PayloadWitness, String> {
    let (invocation_bytes, verification_bytes) = parse_witness_scripts(json)?;
    Ok(PayloadWitness::new_with_scripts(
        invocation_bytes,
        verification_bytes,
    ))
}

pub(crate) fn scripts_to_witness_json(
    invocation: &[u8],
    verification: &[u8],
) -> serde_json::Map<String, Value> {
    let mut json = Map::new();
    json.insert(
        "invocation".to_string(),
        Value::String(Base64::encode(invocation)),
    );
    json.insert(
        "verification".to_string(),
        Value::String(Base64::encode(verification)),
    );
    json
}

pub(crate) fn witness_to_json(
    witness: &neo_protocol::witness::Witness,
) -> serde_json::Map<String, Value> {
    scripts_to_witness_json(witness.invocation_script(), witness.verification_script())
}

pub(crate) fn payload_witness_to_json(witness: &PayloadWitness) -> serde_json::Map<String, Value> {
    scripts_to_witness_json(witness.invocation_script(), witness.verification_script())
}

fn parse_witness_scripts(json: &Map<String, Value>) -> Result<(Vec<u8>, Vec<u8>), String> {
    let invocation = json.get("invocation").ok_or("Missing 'invocation' field")?;
    let verification = json
        .get("verification")
        .ok_or("Missing 'verification' field")?;

    let invocation_bytes = parse_base64_token(invocation, "invocation")?;
    let verification_bytes = parse_base64_token(verification, "verification")?;

    Ok((invocation_bytes, verification_bytes))
}
