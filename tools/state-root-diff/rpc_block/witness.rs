use neo_protocol::witness::Witness;
use serde_json::{Map, Value};

use super::parsing::parse_base64_token;

pub(super) fn witness_from_json(json: &Map<String, Value>) -> Result<Witness, String> {
    let (invocation_bytes, verification_bytes) = parse_witness_scripts(json)?;
    Ok(Witness::new_with_scripts(
        invocation_bytes,
        verification_bytes,
    ))
}

pub(crate) fn payload_witness_from_json(json: &Map<String, Value>) -> Result<Witness, String> {
    witness_from_json(json)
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
