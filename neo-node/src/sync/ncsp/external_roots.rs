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
use neo_system::snapshot_history::SnapshotRootAuthority;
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
    rpc_endpoints(false)
}

fn rpc_endpoints(explicit: bool) -> Result<Vec<String>> {
    let raw = std::env::var(STATE_ROOT_RPC_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var(REFERENCE_ROOTS_RPC_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    let Some(raw) = raw else {
        if explicit {
            bail!(
                "NCSP policy requires explicit {STATE_ROOT_RPC_ENV} or {REFERENCE_ROOTS_RPC_ENV} for this checkpoint"
            );
        }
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
    let anchors = fetch_external_tip_anchors(expected.height, configured_rpc_endpoints()?)?;
    if cfg!(test) && anchors.is_empty() {
        // Offline unit fixtures use synthetic chains without reference RPCs.
        return Ok(anchors);
    }
    require_matching_anchors(&anchors, expected.height, expected.root_hash, block_hash)?;
    Ok(anchors)
}

/// An explicit receiver policy can authorize an independently replayed
/// checkpoint. Count distinct RPC hosts, never paths or ports on one host.
/// The operator is responsible for choosing independent providers.
pub(super) fn fetch_policy_anchors(
    expected: &EpochRootAnchor,
    block_hash: UInt256,
    authority: SnapshotRootAuthority,
    network: u32,
) -> Result<(Vec<ExternalTipAnchor>, u32)> {
    // The built-in list is for witnessed MainNet checkpoints. It cannot
    // choose independent providers for an operator's separate trust decision.
    let explicit = authority == SnapshotRootAuthority::PinnedCheckpoint
        || network != neo_primitives::constants::MAINNET_MAGIC;
    let anchors = fetch_external_tip_anchors(expected.height, rpc_endpoints(explicit)?)?;
    let origins = check_policy_anchors(&anchors, expected, block_hash, authority)?;
    Ok((anchors, origins))
}

fn check_policy_anchors(
    anchors: &[ExternalTipAnchor],
    expected: &EpochRootAnchor,
    block_hash: UInt256,
    authority: SnapshotRootAuthority,
) -> Result<u32> {
    use std::collections::BTreeSet;
    use url::{Host, Url};
    if authority == SnapshotRootAuthority::StateValidator {
        require_matching_anchors(anchors, expected.height, expected.root_hash, block_hash)?;
    } else {
        check_commitments(anchors, expected.height, expected.root_hash, block_hash)?;
    }
    let mut hosts = BTreeSet::new();
    for anchor in anchors {
        let url = Url::parse(&anchor.endpoint).context("invalid NCSP reference RPC URL")?;
        let host = match url.host().context("missing NCSP reference RPC host")? {
            Host::Domain(domain) => domain.trim_end_matches('.').to_ascii_lowercase(),
            Host::Ipv4(v4) => v4.to_string(),
            Host::Ipv6(v6) => std::net::IpAddr::V6(v6).to_canonical().to_string(),
        };
        if host.is_empty() || !matches!(url.scheme(), "https" | "http") {
            bail!("invalid NCSP reference RPC host");
        }
        hosts.insert(host);
    }
    if authority == SnapshotRootAuthority::PinnedCheckpoint && hosts.len() < 2 {
        bail!(
            "NCSP pinned_checkpoint requires matching responses from at least two distinct RPC hosts in {STATE_ROOT_RPC_ENV}"
        );
    }
    Ok(u32::try_from(hosts.len())?)
}

/// Fetches state roots and block hashes from every configured endpoint.
fn fetch_external_tip_anchors(
    height: u32,
    endpoints: Vec<String>,
) -> Result<Vec<ExternalTipAnchor>> {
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
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build external state-root RPC client")?;
    fetch_providers(endpoints, |endpoint| {
        fetch_one_tip_anchor(&client, endpoint, height)
    })
}

fn fetch_providers(
    endpoints: &[String],
    fetch: impl Fn(&str) -> Result<ExternalTipAnchor> + Sync,
) -> Result<Vec<ExternalTipAnchor>> {
    use rayon::prelude::*;

    // Blocking HTTP work must not occupy the global CPU pool or the Tokio
    // runtime. A single provider only needs the outer fetch thread.
    const MAX_CONCURRENT_PROVIDERS: usize = 4;
    if endpoints.len() < 2 {
        return endpoints.iter().map(|endpoint| fetch(endpoint)).collect();
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("ncsp-rpc-{i}"))
        .num_threads(endpoints.len().min(MAX_CONCURRENT_PROVIDERS))
        .build()
        .context("start NCSP reference RPC workers")?;
    // Collect in configuration order before propagating errors. An early
    // success never wins over an unavailable or conflicting provider.
    let replies: Vec<_> = pool.install(|| {
        endpoints
            .par_iter()
            .map(|endpoint| fetch(endpoint))
            .collect()
    });
    replies.into_iter().collect()
}

fn fetch_one_tip_anchor(
    client: &reqwest::blocking::Client,
    endpoint: &str,
    height: u32,
) -> Result<ExternalTipAnchor> {
    // Provider URLs can contain credentials, project identifiers or keys.
    // Retain only the scheme, host and port in errors and local evidence.
    let origin = url::Url::parse(endpoint)
        .context("invalid NCSP reference RPC URL")?
        .origin()
        .ascii_serialization();
    let root_payload = post_rpc(
        client,
        endpoint,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getstateroot",
            "params": [height],
        }),
    )
    .with_context(|| format!("request getstateroot({height}) from {origin}"))?;
    let (root_hash, witness) = parse_state_root_result(&root_payload, height)
        .with_context(|| format!("parse getstateroot({height}) from {origin}"))?;
    let hash_payload = post_rpc(
        client,
        endpoint,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "getblockhash",
            "params": [height],
        }),
    )
    .with_context(|| format!("request getblockhash({height}) from {origin}"))?;
    let block_hash = parse_block_hash_result(&hash_payload)
        .with_context(|| format!("parse getblockhash({height}) from {origin}"))?;
    Ok(ExternalTipAnchor {
        endpoint: origin,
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
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(reqwest::Error::without_url)
        .context("query NCSP reference RPC")?;
    if let Some(len) = response.content_length()
        && len > MAX_RPC_RESPONSE_BYTES as u64
    {
        bail!("RPC response exceeds {MAX_RPC_RESPONSE_BYTES} bytes");
    }
    let mut bytes = Vec::new();
    response
        .take((MAX_RPC_RESPONSE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .context("read NCSP reference RPC response")?;
    if bytes.len() > MAX_RPC_RESPONSE_BYTES {
        bail!("RPC response exceeds {MAX_RPC_RESPONSE_BYTES} bytes");
    }
    serde_json::from_slice(&bytes).context("decode NCSP reference RPC response")
}

// Provider error bodies can echo project tokens and URLs. Operators only
// need the method, origin and numeric code to identify a failed request.
fn check_rpc_status(payload: &Value, method: &str) -> Result<()> {
    if let Some(error) = payload.get("error") {
        if let Some(code) = error.get("code").and_then(Value::as_i64) {
            bail!("{method} RPC error (code {code})");
        }
        bail!("{method} RPC error");
    }
    Ok(())
}

pub(crate) fn parse_state_root_result(
    payload: &Value,
    height: u32,
) -> Result<(UInt256, Option<Witness>)> {
    check_rpc_status(payload, "getstateroot")?;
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
    check_rpc_status(payload, "getblockhash")?;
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
    check_commitments(anchors, height, root_hash, block_hash)?;
    if !anchors.iter().any(|a| a.witness.is_some()) {
        bail!("no configured RPC returned a state-validator witness for getstateroot({height})");
    }
    Ok(())
}

fn check_commitments(
    anchors: &[ExternalTipAnchor],
    height: u32,
    root_hash: UInt256,
    block_hash: UInt256,
) -> Result<()> {
    if anchors.is_empty() {
        bail!("NCSP import fetched no external anchors at height {height}");
    }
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_providers_overlap_and_keep_input_order() {
        use parking_lot::{Condvar, Mutex};

        let endpoints = ["slow", "fast"].map(String::from);
        let ready = Mutex::new(false);
        let available = Condvar::new();
        let anchors = fetch_providers(&endpoints, |endpoint| {
            let mut signalled = ready.lock();
            if endpoint == "fast" {
                *signalled = true;
                available.notify_one();
            } else if !*signalled
                && available
                    .wait_for(&mut signalled, Duration::from_secs(3))
                    .timed_out()
            {
                bail!("second provider could not run while the first was waiting");
            }
            Ok(ExternalTipAnchor {
                endpoint: endpoint.into(),
                root_hash: UInt256::from([3; 32]),
                block_hash: UInt256::from([4; 32]),
                witness: None,
            })
        })
        .unwrap();
        assert_eq!(anchors[0].endpoint, "slow");
        assert_eq!(anchors[1].endpoint, "fast");
        let failed = fetch_providers(&endpoints, |endpoint| {
            if endpoint == "fast" {
                bail!("provider failed");
            }
            Ok(anchors[0].clone())
        });
        assert_eq!(failed.unwrap_err().to_string(), "provider failed");
    }

    #[test]
    fn rpc_error_diagnostics_keep_code_but_drop_provider_payloads() {
        for error in [
            json!({"code":-100,"message":"opaque-token","data":"opaque-token"}),
            json!("opaque-token"),
        ] {
            let payload = json!({"error":error});
            for message in [
                parse_state_root_result(&payload, 42)
                    .unwrap_err()
                    .to_string(),
                parse_block_hash_result(&payload).unwrap_err().to_string(),
            ] {
                assert!(message.contains("RPC error"));
                assert!(!message.contains("opaque-token"));
                assert_eq!(message.contains("-100"), error.is_object());
            }
        }
    }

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
    fn checkpoint_authority_needs_independent_hosts_and_unanimous_commitments() {
        use SnapshotRootAuthority::{PinnedCheckpoint, StateValidator};
        let expected = EpochRootAnchor {
            height: 19,
            root_hash: UInt256::from([1; 32]),
            witness: None,
        };
        let hash = UInt256::from([2; 32]);
        let one = ExternalTipAnchor {
            endpoint: "https://one.example/first".into(),
            root_hash: expected.root_hash,
            block_hash: hash,
            witness: None,
        };
        let mut two = ExternalTipAnchor {
            endpoint: "https://two.example:443".into(),
            ..one.clone()
        };
        let check = |a: &[ExternalTipAnchor], authority| {
            check_policy_anchors(a, &expected, hash, authority)
        };
        for authority in [PinnedCheckpoint, StateValidator] {
            assert!(check(&[], authority).is_err());
            assert!(check(std::slice::from_ref(&one), authority).is_err());
        }
        assert!(check(&[one.clone(), two.clone()], StateValidator).is_err());
        assert_eq!(
            check(&[one.clone(), two.clone()], PinnedCheckpoint).unwrap(),
            2
        );
        for (a, b) in [
            (
                "https://ONE.example.:8080/second",
                "http://one.example/first",
            ),
            ("http://127.0.0.1:10332", "http://[::ffff:127.0.0.1]:20332"),
        ] {
            let dupes = [a, b].map(|url| ExternalTipAnchor {
                endpoint: url.into(),
                ..one.clone()
            });
            assert!(check(&dupes, PinnedCheckpoint).is_err());
        }
        two.witness = Some(Witness::new_with_scripts(vec![1], vec![2]));
        assert_eq!(
            check(std::slice::from_ref(&two), StateValidator).unwrap(),
            1
        );
        assert!(check(std::slice::from_ref(&two), PinnedCheckpoint).is_err());
        for mismatch in [
            ExternalTipAnchor {
                root_hash: hash,
                ..two.clone()
            },
            ExternalTipAnchor {
                block_hash: expected.root_hash,
                ..two
            },
        ] {
            assert!(check(&[one.clone(), mismatch], PinnedCheckpoint).is_err());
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
