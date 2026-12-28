//! Independent RPC evidence for the tip and, when needed, a distinct cutoff.
//!
//! Production NCSP import compares each requested anchor against independently
//! served `getstateroot` and `getblockhash` results. Signed roots are verified
//! later against the imported state-validator set.

use super::format::EpochRootAnchor;
use anyhow::{Context, Result, bail};
use neo_cryptography::Base64;
use neo_primitives::UInt256;
use neo_protocol::witness::Witness;
use serde_json::{Value, json};
use std::thread;
use std::time::Duration;

/// Environment variable listing comma-separated RPC URLs used as external tip anchors.
pub(crate) const STATE_ROOT_RPC_ENV: &str = "NEO_NCSP_STATE_ROOT_RPC";
/// Fallback endpoint list already used by live state-root reference checks.
pub(crate) const REFERENCE_ROOTS_RPC_ENV: &str = "NEO_REFERENCE_ROOTS_RPC";

const MAX_RPC_RESPONSE_BYTES: usize = 1024 * 1024;

/// One independently fetched tip state root.
#[derive(Debug, Clone)]
pub(crate) struct ExternalTipAnchor {
    pub(crate) endpoint: String,
    pub(crate) root_hash: UInt256,
    pub(crate) block_hash: UInt256,
    pub(crate) witness: Option<Witness>,
}

/// Reads configured RPC endpoints. Empty means no external fetch.
pub(crate) fn configured_rpc_endpoints() -> Result<Vec<String>> {
    let raw = std::env::var(STATE_ROOT_RPC_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var(REFERENCE_ROOTS_RPC_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    let Some(raw) = raw else {
        if cfg!(test) {
            return Ok(Vec::new());
        }
        return Ok(crate::sync::ncsp::published_trust::default_state_root_rpc_endpoints());
    };
    let endpoints: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if endpoints.is_empty() {
        bail!("{STATE_ROOT_RPC_ENV} must contain at least one RPC endpoint");
    }
    Ok(endpoints)
}

/// Require agreement on both commitments before decoding state or writing
/// anything. Witness validation still runs against the validator set at the
/// corresponding height, not the current chain or the other anchor.
pub(super) fn fetch_matching_anchors(
    expected: &EpochRootAnchor,
    block_hash: UInt256,
) -> Result<Vec<ExternalTipAnchor>> {
    let anchors = fetch_external_tip_anchors(expected.height)?;
    if cfg!(test) && anchors.is_empty() {
        // Offline unit fixtures use synthetic chains without reference RPCs.
        return Ok(anchors);
    }
    require_matching_anchors(&anchors, expected.height, expected.root_hash, block_hash)?;
    Ok(anchors)
}

/// Fetches state roots and block hashes from every configured endpoint.
fn fetch_external_tip_anchors(height: u32) -> Result<Vec<ExternalTipAnchor>> {
    let endpoints = configured_rpc_endpoints()?;
    if endpoints.is_empty() {
        if cfg!(test) {
            return Ok(Vec::new());
        }
        bail!(
            "NCSP import requires {STATE_ROOT_RPC_ENV} or {REFERENCE_ROOTS_RPC_ENV} to check independent state roots"
        );
    }
    thread::Builder::new()
        .name("ncsp-external-roots".into())
        .spawn(move || fetch_external_tip_anchors_blocking(&endpoints, height))
        .context("spawn external state-root fetch")?
        .join()
        .map_err(|_| anyhow::anyhow!("external state-root fetch thread panicked"))?
}

fn fetch_external_tip_anchors_blocking(
    endpoints: &[String],
    height: u32,
) -> Result<Vec<ExternalTipAnchor>> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build external state-root RPC client")?;
    let mut anchors = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        anchors.push(fetch_one_tip_anchor(&client, endpoint, height)?);
    }
    Ok(anchors)
}

fn fetch_one_tip_anchor(
    client: &reqwest::blocking::Client,
    endpoint: &str,
    height: u32,
) -> Result<ExternalTipAnchor> {
    let root_payload = post_rpc(
        client,
        endpoint,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getstateroot",
            "params": [height],
        }),
    )?;
    let (root_hash, witness) = parse_state_root_result(&root_payload, height)
        .with_context(|| format!("parse getstateroot({height}) from {endpoint}"))?;
    let hash_payload = post_rpc(
        client,
        endpoint,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "getblockhash",
            "params": [height],
        }),
    )?;
    let block_hash = parse_block_hash_result(&hash_payload)
        .with_context(|| format!("parse getblockhash({height}) from {endpoint}"))?;
    Ok(ExternalTipAnchor {
        endpoint: endpoint.to_string(),
        root_hash,
        block_hash,
        witness,
    })
}

fn post_rpc(client: &reqwest::blocking::Client, endpoint: &str, body: Value) -> Result<Value> {
    use std::io::Read as _;

    let response = client
        .post(endpoint)
        .json(&body)
        .send()
        .with_context(|| format!("query {endpoint}"))?
        .error_for_status()
        .with_context(|| format!("RPC HTTP error from {endpoint}"))?;
    if let Some(len) = response.content_length()
        && len > MAX_RPC_RESPONSE_BYTES as u64
    {
        bail!("RPC response from {endpoint} exceeds {MAX_RPC_RESPONSE_BYTES} bytes");
    }
    let mut bytes = Vec::new();
    response
        .take((MAX_RPC_RESPONSE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read RPC response from {endpoint}"))?;
    if bytes.len() > MAX_RPC_RESPONSE_BYTES {
        bail!("RPC response from {endpoint} exceeds {MAX_RPC_RESPONSE_BYTES} bytes");
    }
    serde_json::from_slice(&bytes).with_context(|| format!("decode JSON from {endpoint}"))
}

pub(crate) fn parse_state_root_result(
    payload: &Value,
    height: u32,
) -> Result<(UInt256, Option<Witness>)> {
    if let Some(error) = payload.get("error") {
        bail!("getstateroot RPC error: {error}");
    }
    let result = payload
        .get("result")
        .filter(|result| !result.is_null())
        .context("getstateroot result is missing")?;
    let index = result
        .get("index")
        .and_then(Value::as_u64)
        .context("getstateroot result has no index")?;
    if index != u64::from(height) {
        bail!("getstateroot index {index} does not match requested height {height}");
    }
    let root = result
        .get("roothash")
        .and_then(Value::as_str)
        .context("getstateroot result has no roothash")?;
    let root_hash = UInt256::parse(root).map_err(|e| anyhow::anyhow!("invalid roothash: {e}"))?;
    // Reconstructing a witness against the current version must never
    // silently reinterpret a different wire version.
    let current = neo_system::state_service::StateRoot::new_current(height, root_hash);
    if let Some(version) = result.get("version")
        && version.as_u64() != Some(u64::from(current.version))
    {
        bail!("unsupported getstateroot version at height {height}");
    }
    let witness = match result.get("witnesses") {
        None => None,
        Some(Value::Array(items)) => match items.as_slice() {
            [] => None,
            [one] => Some(parse_witness(one)?),
            _ => bail!("getstateroot must contain at most one witness at height {height}"),
        },
        Some(_) => bail!("getstateroot witnesses must be an array at height {height}"),
    };
    Ok((root_hash, witness))
}

fn parse_block_hash_result(payload: &Value) -> Result<UInt256> {
    if let Some(error) = payload.get("error") {
        bail!("getblockhash RPC error: {error}");
    }
    let hash = payload
        .get("result")
        .and_then(Value::as_str)
        .context("getblockhash result is missing")?;
    UInt256::parse(hash).map_err(|e| anyhow::anyhow!("invalid block hash: {e}"))
}

fn parse_witness(value: &Value) -> Result<Witness> {
    let invocation = value
        .get("invocation")
        .and_then(Value::as_str)
        .context("state-root witness has no invocation script")?;
    let verification = value
        .get("verification")
        .and_then(Value::as_str)
        .context("state-root witness has no verification script")?;
    let invocation = Base64::decode(invocation)
        .map_err(|e| anyhow::anyhow!("decode state-root invocation script: {e}"))?;
    let verification = Base64::decode(verification)
        .map_err(|e| anyhow::anyhow!("decode state-root verification script: {e}"))?;
    Ok(Witness::new_with_scripts(invocation, verification))
}

/// Requires every fetched anchor to match the package tip root and hash.
fn require_matching_anchors(
    anchors: &[ExternalTipAnchor],
    height: u32,
    root_hash: UInt256,
    block_hash: UInt256,
) -> Result<()> {
    if anchors.is_empty() {
        bail!("NCSP import fetched no external anchors at height {height}");
    }
    let mut signed = 0usize;
    for anchor in anchors {
        if anchor.root_hash != root_hash {
            bail!(
                "external state root from {} at height {height} is {}, package root is {root_hash}",
                anchor.endpoint,
                anchor.root_hash
            );
        }
        if anchor.block_hash != block_hash {
            bail!(
                "external block hash from {} at height {height} is {}, package hash is {block_hash}",
                anchor.endpoint,
                anchor.block_hash
            );
        }
        if anchor.witness.is_some() {
            signed += 1;
        }
    }
    if signed == 0 {
        bail!("no configured RPC returned a state-validator witness for getstateroot({height})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_anchor_needs_full_agreement_and_a_witness() {
        let root = UInt256::from([1; 32]);
        let block = UInt256::from([2; 32]);
        let unsigned = ExternalTipAnchor {
            endpoint: "a".to_string(),
            root_hash: root,
            block_hash: block,
            witness: None,
        };
        let signed = ExternalTipAnchor {
            endpoint: "b".to_string(),
            witness: Some(Witness::new_with_scripts(vec![1], vec![2])),
            ..unsigned.clone()
        };
        let check =
            |anchors: &[ExternalTipAnchor]| require_matching_anchors(anchors, 17, root, block);
        assert!(check(&[]).is_err());
        assert!(check(std::slice::from_ref(&unsigned)).is_err());
        check(&[unsigned.clone(), signed.clone()]).unwrap();
        for other in [
            ExternalTipAnchor {
                block_hash: root,
                ..unsigned.clone()
            },
            ExternalTipAnchor {
                root_hash: block,
                ..unsigned
            },
        ] {
            let err = check(&[signed.clone(), other]).unwrap_err();
            assert!(err.to_string().contains("height 17"));
        }
    }

    #[test]
    fn malformed_witness_sets_cannot_look_like_unsigned_roots() {
        let root = UInt256::from([7; 32]);
        let witness = json!({"invocation":"AQ==","verification":"Ag=="});
        let mut payload = json!({"result":{
            "index":42,"version":0,"roothash":root.to_string(),"witnesses":[witness.clone()]
        }});
        let parsed = parse_state_root_result(&payload, 42).unwrap();
        assert!(parsed.1.is_some());
        for bad in [
            json!({}),
            json!(null),
            json!([witness.clone(), witness]),
            json!([{}]),
        ] {
            payload["result"]["witnesses"] = bad;
            assert!(parse_state_root_result(&payload, 42).is_err());
        }
        payload["result"]["witnesses"] = json!([]);
        payload["result"]["version"] = json!(1);
        assert!(parse_state_root_result(&payload, 42).is_err());
    }

    #[test]
    fn external_state_root_parser_requires_matching_height_and_optional_witness() {
        let root = UInt256::parse(&format!("0x{}", "11".repeat(32))).unwrap();
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "index": 42,
                "roothash": root.to_string(),
                "witnesses": []
            }
        });
        let (parsed, witness) = parse_state_root_result(&payload, 42).expect("parse");
        assert_eq!(parsed, root);
        assert!(witness.is_none());
        assert!(parse_state_root_result(&payload, 41).is_err());
    }
}
