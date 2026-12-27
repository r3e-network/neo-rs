//! A fixed, unauthenticated Neo3Scan client. The caller owns local signing and
//! approval. Pasted packets must never be forwarded to the submission path.
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

const API: &str = "https://www.neo3scan.com/api/multisig";
const PAGE: u32 = 25;
const MAX_OFFSET: u32 = 10_000;
const INVALID: &str = "Invalid Neo3Scan proposal response";
const UNAVAILABLE: &str = "Neo3Scan is unavailable. No signature was submitted";
const INVALID_PACKET: &str = "Expected a locally approved Neo3Scan signature packet";

pub(super) fn network_name(network: u32) -> Result<&'static str, String> {
    match network {
        MAINNET_MAGIC => Ok("mainnet"),
        TESTNET_MAGIC => Ok("testnet"),
        _ => Err("Neo3Scan supports N3 MainNet and TestNet only".into()),
    }
}

fn client() -> Result<Client, String> {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(concat!("neo-rs/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| UNAVAILABLE.into())
}

async fn read_json(mut response: Response, limit: usize) -> Result<Value, String> {
    if response
        .headers()
        .get("x-multisig-preview")
        .is_some_and(|v| v == "1")
    {
        return Err("Neo3Scan is serving preview data".into());
    }
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(INVALID.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UNAVAILABLE)? {
        if chunk.len() > limit - bytes.len() {
            return Err(INVALID.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| INVALID.into())
}

async fn get(path: &str, limit: usize) -> Result<Value, String> {
    let response = client()?
        .get(format!("{API}/requests{path}"))
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await
        .map_err(|_| UNAVAILABLE)?;
    match response.status() {
        StatusCode::OK => read_json(response, limit).await,
        StatusCode::NOT_FOUND => Err("Neo3Scan proposal not found on this network".into()),
        StatusCode::TOO_MANY_REQUESTS => Err("Neo3Scan rate limit reached".into()),
        _ => Err(UNAVAILABLE.into()),
    }
}

// PostgreSQL integer for request IDs. Child records may serialize it as text.
fn request_id(value: &Value) -> Option<u32> {
    let id = if let Some(s) = value.as_str() {
        if s.starts_with('0') || !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()?
    } else {
        u32::try_from(value.as_u64()?).ok()?
    };
    (1..=i32::MAX as u32).contains(&id).then_some(id)
}

fn check_row(row: &Value, network: u32) -> Result<u32, String> {
    let expected = network_name(network)?;
    let params = &row["params"];
    if (row["network"].is_null() && row["network_mode"].is_null())
        || [
            &row["network"],
            &row["network_mode"],
            &row["networkMode"],
            &params["network"],
        ]
        .iter()
        .any(|name| !name.is_null() && name.as_str() != Some(expected))
        || [&row["network_magic"], &params["network_magic"]]
            .iter()
            .any(|magic| !magic.is_null() && magic.as_u64() != Some(u64::from(network)))
    {
        return Err("Neo3Scan proposal network mismatch".into());
    }
    request_id(&row["id"]).ok_or_else(|| INVALID.into())
}

fn official(row: &Value) -> bool {
    let params = &row["params"];
    params["governance_mode"] == "official"
        && matches!(params["lab_mode"], Value::Null | Value::Bool(false))
}

fn proposals(rows: &Value, network: u32, offset: u32) -> Result<Value, String> {
    let page = rows.as_array().ok_or(INVALID)?;
    if page.len() > PAGE as usize + 1 {
        return Err(INVALID.into());
    }
    let mut proposals = Vec::new();
    for row in page.iter().take(PAGE as usize) {
        let id = check_row(row, network)?;
        if !official(row) {
            continue; // The same endpoint also lists unrelated custom and lab multisigs.
        }
        let hash = row["params"]["hash"].as_str().ok_or(INVALID)?;
        let hash = hash.strip_prefix("0x").unwrap_or(hash);
        if !hex(hash, 64) {
            return Err(INVALID.into());
        }
        let required = row["signers_required"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or(INVALID)?;
        let collected = row["signatures"].as_array().ok_or(INVALID)?.len();
        let title: String = row["title"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(256)
            .collect();
        let status = row["status"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 32)
            .ok_or(INVALID)?;
        proposals.push(json!({
            "id": id, "title": title, "status": status, "signers_required": required,
            "signatures_collected": collected, "hash": format!("0x{}", hash.to_ascii_lowercase()),
        }));
    }
    // Pagination is over upstream rows, even when this page has no council entries.
    let next = (page.len() > PAGE as usize && offset + PAGE <= MAX_OFFSET).then_some(offset + PAGE);
    Ok(json!({"network": network_name(network)?, "proposals": proposals, "next_offset": next}))
}

pub(super) async fn list(network: u32, offset: u32) -> Result<Value, String> {
    let name = network_name(network)?;
    if offset > MAX_OFFSET {
        return Err("Invalid Neo3Scan page offset".into());
    }
    let path = format!("?network={name}&limit={}&offset={offset}", PAGE + 1);
    proposals(&get(&path, 2 * 1024 * 1024).await?, network, offset)
}

fn check_detail(mut row: Value, network: u32, id: u32) -> Result<Value, String> {
    if check_row(&row, network)? != id || !official(&row) {
        return Err("Expected the selected official Neo3Scan council proposal".into());
    }
    row["id"] = json!(id);
    Ok(row)
}

pub(super) async fn detail(network: u32, id: u32) -> Result<Value, String> {
    let name = network_name(network)?;
    if !(1..=i32::MAX as u32).contains(&id) {
        return Err("Invalid Neo3Scan request ID".into());
    }
    let row = get(&format!("/{id}?network={name}"), 1024 * 1024).await?;
    check_detail(row, network, id)
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn packet_id(body: &Value) -> Result<u32, String> {
    let id = request_id(&body["request_id"]).ok_or(INVALID_PACKET)?;
    let address = body["signer_address"].as_str().ok_or(INVALID_PACKET)?;
    let signature = body["signature"].as_str().ok_or(INVALID_PACKET)?;
    let key = body["public_key"].as_str().ok_or(INVALID_PACKET)?;
    // Only the seven fields from the local wallet may leave the node.
    if body.as_object().map(serde_json::Map::len) != Some(7)
        || body["request_id"] != id
        || body["overwrite"] != false
        || address.len() != 34
        || !address.bytes().all(|b| b.is_ascii_alphanumeric())
        || !hex(signature, 128)
        || !hex(key, 66)
        || body["invocation_script"] != format!("0c40{signature}")
        || body["verification_script"] != format!("0c21{key}4156e7b327")
    {
        return Err(INVALID_PACKET.into());
    }
    Ok(id)
}

// Neon Account.contract.script is Base64. The governance API normalizes
// that text to lowercase on its stored row. Never use the normalized text to
// reconstruct an N3 witness, which must retain the exact original bytes.
fn site_packet(body: &Value) -> Result<(u32, Value), String> {
    let id = packet_id(body)?;
    let script = neo_cryptography::Hex::try_decode(
        body["verification_script"].as_str().ok_or(INVALID_PACKET)?,
    )
    .map_err(|_| INVALID_PACKET)?;
    let mut remote = body.clone();
    remote["verification_script"] = Value::String(neo_cryptography::Base64::encode(&script));
    Ok((id, remote))
}

fn result(id: u32, status: &str, message: &str) -> Value {
    json!({"request_id": id, "status": status, "message": message})
}

fn duplicate(id: u32) -> Value {
    result(
        id,
        "duplicate",
        "This member already signed. Check the existing signature on Neo3Scan. Do not retry.",
    )
}

fn unknown(id: u32) -> Value {
    result(
        id,
        "unknown",
        "Delivery is uncertain. Check this member's signature on Neo3Scan before any further action. Do not retry.",
    )
}

fn preflight(
    row: &Value,
    body: &Value,
    id: u32,
    revalidate: impl FnOnce(&Value) -> Result<(), String>,
) -> Result<Option<Value>, String> {
    if row["status"] != "PENDING"
        || !matches!(
            row["metadata"]["offchain_packet_only"],
            Value::Null | Value::Bool(false)
        )
        || !row["broadcast_at"].is_null()
        || !row["broadcast_tx_hash"].is_null()
        || !row["params"]["broadcast_witness"].is_null()
        || !row["metadata"]["broadcast_witness"].is_null()
        || !row["params"]["unsigned_tx"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    {
        return Err(
            "This proposal is not open for on-chain signing. No signature was submitted".into(),
        );
    }
    let signatures = row["signatures"].as_array().ok_or(INVALID)?;
    for entry in signatures {
        if !entry["signer_address"].is_string()
            || (!entry["request_id"].is_null() && request_id(&entry["request_id"]) != Some(id))
        {
            return Err(INVALID.into());
        }
        if entry["signer_address"] == body["signer_address"]
            || entry["public_key"] == body["public_key"]
        {
            return Ok(Some(duplicate(id)));
        }
    }
    // Verify the current transaction, council, expiry and local approval again
    // after the last read. Neither the listing nor params.hash is proof.
    revalidate(row)?;
    Ok(None)
}

async fn acknowledgment(response: Response, body: &Value, id: u32) -> Value {
    match response.status() {
        StatusCode::OK | StatusCode::CREATED => {
            if let Ok(ack) = read_json(response, 16 * 1024).await
                && request_id(&ack["request_id"]) == Some(id)
                && ack["id"].as_u64().is_some_and(|n| n > 0)
                && [
                    "signer_address",
                    "signature",
                    "public_key",
                    "invocation_script",
                ]
                .iter()
                .all(|key| ack[*key] == body[*key])
                && let Some(script) = body["verification_script"].as_str()
                && let Some(returned) = ack["verification_script"].as_str()
                && (returned == script
                    || (!returned.bytes().any(|b| b.is_ascii_uppercase())
                        && returned.eq_ignore_ascii_case(script)))
            {
                result(
                    id,
                    "submitted",
                    "Neo3Scan acknowledged this signature. No transaction was broadcast by this node.",
                )
            } else {
                unknown(id)
            }
        }
        StatusCode::CONFLICT => duplicate(id),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED => {
            result(
                id,
                "manual",
                "Neo3Scan requires its own page. Copy your signature and complete the review on the original Neo3Scan proposal.",
            )
        }
        StatusCode::BAD_REQUEST
        | StatusCode::NOT_FOUND
        | StatusCode::UNPROCESSABLE_ENTITY
        | StatusCode::TOO_MANY_REQUESTS => result(
            id,
            "rejected",
            "Neo3Scan declined this signature. Review the original proposal and signer before continuing.",
        ),
        _ => unknown(id),
    }
}

/// Only called after explicit approval of a fresh locally generated signature.
/// No browser credentials, Origin or Referer. The native page may be required.
pub(super) async fn submit(
    network: u32,
    body: &Value,
    revalidate: impl FnOnce(&Value) -> Result<(), String>,
) -> Result<Value, String> {
    let (id, remote) = site_packet(body)?;
    let row = detail(network, id).await?;
    if let Some(existing) = preflight(&row, body, id, revalidate)? {
        return Ok(existing);
    }
    let sent = client()?
        .post(format!("{API}/signatures"))
        .timeout(Duration::from_secs(20))
        .json(&remote)
        .send()
        .await;
    Ok(match sent {
        Ok(response) => acknowledgment(response, &remote, id).await,
        Err(_) => unknown(id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal() -> Value {
        json!({
            "network": "mainnet", "id": 91, "title": "Test", "status": "PENDING",
            "signers_required": 11, "signatures": [],
            "params": {"hash": "a".repeat(64), "network_magic": MAINNET_MAGIC,
                "governance_mode": "official", "unsigned_tx": "00"}
        })
    }

    // Synthetic shape only. No private material and no live requests.
    fn packet() -> Value {
        let key = format!("02{}", "a".repeat(64));
        let signature = "b".repeat(128);
        json!({
            "request_id": 91, "overwrite": false, "signer_address": "N".repeat(34),
            "signature": signature, "public_key": key,
            "invocation_script": format!("0c40{signature}"),
            "verification_script": format!("0c21{key}4156e7b327")
        })
    }

    fn response(status: u16, value: &Value) -> Response {
        axum::http::Response::builder()
            .status(status)
            .body(value.to_string())
            .unwrap()
            .into()
    }

    #[test]
    fn projected_pages_keep_upstream_offset_and_bind_network_and_id() {
        let mut lab = proposal();
        lab["params"]["governance_mode"] = json!("lab");
        let mut rows = vec![lab.clone(); PAGE as usize + 1];
        rows[0] = proposal();
        rows[0]["signatures"] = json!([{"id": 2, "signer_address": "test"}]);
        let page = proposals(&Value::Array(rows), MAINNET_MAGIC, 25).unwrap();
        assert_eq!(page["next_offset"], 50);
        assert_eq!(page["proposals"].as_array().unwrap().len(), 1);
        assert_eq!(page["proposals"][0]["signatures_collected"], 1);
        assert!(page["proposals"][0].get("params").is_none());
        assert!(proposals(&json!([]), TESTNET_MAGIC, 0).unwrap()["next_offset"].is_null());
        assert!(proposals(&json!({}), MAINNET_MAGIC, 0).is_err());
        assert!(check_detail(lab, MAINNET_MAGIC, 91).is_err());
        assert!(check_detail(proposal(), MAINNET_MAGIC, 92).is_err());
        assert!(check_detail(proposal(), TESTNET_MAGIC, 91).is_err());
        assert!(network_name(42).is_err());
        let mut numeric = proposal();
        numeric["id"] = json!("91");
        assert_eq!(check_detail(numeric, MAINNET_MAGIC, 91).unwrap()["id"], 91);
        let mut row = proposal();
        row["network_mode"] = json!("testnet");
        assert!(check_detail(row, MAINNET_MAGIC, 91).is_err());
        let mut row = proposal();
        row["params"]["network_magic"] = json!(TESTNET_MAGIC);
        assert!(check_detail(row, MAINNET_MAGIC, 91).is_err());
        for bad in [json!(0), json!("01"), json!(-1), json!(2147483648u32)] {
            assert!(request_id(&bad).is_none());
        }
    }

    #[test]
    fn signature_requires_latest_pending_proposal_and_local_approval() {
        let body = packet();
        assert_eq!(packet_id(&body).unwrap(), 91);
        for (key, value) in [
            ("overwrite", json!(true)),
            ("witness", json!({})),
            ("public_key", json!("changed")),
        ] {
            let mut bad = body.clone();
            bad[key] = value;
            assert!(packet_id(&bad).is_err());
        }
        for field in ["status", "broadcast_tx_hash", "broadcast_at"] {
            let mut row = proposal();
            row[field] = json!("EXECUTED");
            assert!(preflight(&row, &body, 91, |_| unreachable!()).is_err());
        }
        let mut row = proposal();
        row["metadata"] = json!({"offchain_packet_only":true});
        assert!(preflight(&row, &body, 91, |_| unreachable!()).is_err());
        let mut row = proposal();
        row["signatures"] = json!([{"signer_address":body["signer_address"]}]);
        let duplicate = preflight(&row, &body, 91, |_| unreachable!())
            .unwrap()
            .unwrap();
        assert_eq!(duplicate["status"], "duplicate");
        assert!(
            preflight(&proposal(), &body, 91, |fresh| {
                assert_eq!(fresh["params"]["unsigned_tx"], "00");
                Err("Transaction changed".into())
            })
            .is_err()
        );
        assert!(
            preflight(&proposal(), &body, 91, |_| Ok(()))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn receipt_requires_a_matching_inserted_row() {
        let local = packet();
        let (id, body) = site_packet(&local).unwrap();
        assert_eq!(id, 91);
        let script = body["verification_script"].as_str().unwrap();
        let bytes = neo_cryptography::Base64::try_decode(script).unwrap();
        assert_eq!(
            neo_cryptography::Hex::encode(bytes),
            local["verification_script"]
        );
        assert_eq!(body["invocation_script"], local["invocation_script"]);
        assert_eq!(body["signature"], local["signature"]);
        let mut ack = body.clone();
        ack["id"] = json!(10);
        ack["request_id"] = json!("91");
        for code in [200, 201] {
            assert_eq!(
                acknowledgment(response(code, &ack), &body, 91).await["status"],
                "submitted"
            );
        }
        ack["verification_script"] = json!(script.to_ascii_lowercase());
        assert_eq!(
            acknowledgment(response(201, &ack), &body, 91).await["status"],
            "submitted"
        );
        let mut mismatch = ack.clone();
        mismatch["verification_script"] = json!(script.to_ascii_uppercase());
        assert_eq!(
            acknowledgment(response(201, &mismatch), &body, 91).await["status"],
            "unknown"
        );
        for key in [
            "id",
            "request_id",
            "signer_address",
            "signature",
            "public_key",
            "invocation_script",
            "verification_script",
        ] {
            let mut bad = ack.clone();
            bad[key] = Value::Null;
            assert_eq!(
                acknowledgment(response(201, &bad), &body, 91).await["status"],
                "unknown"
            );
        }
        for (code, expected) in [
            (204, "unknown"),
            (307, "unknown"),
            (400, "rejected"),
            (403, "manual"),
            (409, "duplicate"),
            (503, "unknown"),
        ] {
            let outcome = acknowledgment(response(code, &body), &body, 91).await;
            assert_eq!(outcome["status"], expected);
            assert!(outcome.get("signature").is_none());
        }
        let preview: Response = axum::http::Response::builder()
            .header("X-Multisig-Preview", "1")
            .body("[]")
            .unwrap()
            .into();
        assert!(read_json(preview, 2).await.is_err());
        assert!(read_json(response(200, &proposal()), 2).await.is_err());
    }
}
