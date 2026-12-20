//! C#-parity JSON rendering of NeoFS HTTP and gRPC object headers.

#[cfg(feature = "neofs-grpc")]
use super::json_session::{neofs_json_session_token, neofs_json_session_token_v2};
#[cfg(feature = "neofs-grpc")]
use super::neofs_v2;
use neo_cryptography::{Base58, Base64, Hex};
use neo_neofs::{ContainerId, ObjectId};

pub(super) fn push_json_field(output: &mut String, first: &mut bool, name: &str, value: &str) {
    if !*first {
        output.push_str(", ");
    } else {
        *first = false;
    }
    output.push('"');
    output.push_str(name);
    output.push_str("\": ");
    output.push_str(value);
}

pub(super) fn finish_json(out: &mut String, first: bool) {
    if first {
        out.clear();
        out.push_str("{}");
    } else {
        out.push_str(" }");
    }
}

pub(super) fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

pub(super) fn json_u64_string(value: u64) -> String {
    json_string(&value.to_string())
}

fn neofs_attribute_entry_json(key: &str, value: &str) -> String {
    let mut entry = String::from("{ ");
    let mut first = true;
    if !key.is_empty() {
        push_json_field(&mut entry, &mut first, "key", &json_string(key));
    }
    if !value.is_empty() {
        push_json_field(&mut entry, &mut first, "value", &json_string(value));
    }
    finish_json(&mut entry, first);
    entry
}

pub(super) fn normalize_neofs_hex_header(value: &str) -> String {
    let trimmed = value.trim();
    let normalized = trimmed.strip_prefix("0x").unwrap_or(trimmed);
    if is_hex(normalized) {
        return normalized.to_string();
    }
    if let Ok(decoded) = Base64::try_decode(normalized)
        && !decoded.is_empty()
    {
        return Hex::encode(decoded);
    }
    trimmed.to_string()
}

fn is_hex(value: &str) -> bool {
    !value.is_empty()
        && value.len().is_multiple_of(2)
        && value.bytes().all(|b: u8| b.is_ascii_hexdigit())
}

fn header_str(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(std::string::ToString::to_string)
}

fn owner_base64_from_base58(value: &str) -> Option<String> {
    let decoded = Base58::decode(value).ok()?;
    (decoded.len() == 25).then(|| Base64::encode(decoded))
}

fn build_neofs_attribute_list(
    headers: &reqwest::header::HeaderMap,
) -> Option<Vec<(String, String)>> {
    if let Some(value) = header_str(headers, "X-Attributes")
        && let Ok(attrs) = serde_json::from_str::<std::collections::HashMap<String, String>>(&value)
    {
        if attrs.is_empty() {
            return None;
        }
        let mut list = attrs.into_iter().collect::<Vec<_>>();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        return Some(list);
    }

    const PREFIX: &str = "x-attribute-";
    let mut attrs = Vec::new();
    for (name, value) in headers {
        if let Some(key) = name.as_str().strip_prefix(PREFIX)
            && let Ok(value) = value.to_str()
        {
            attrs.push((key.to_string(), value.to_string()));
        }
    }
    if attrs.is_empty() {
        None
    } else {
        attrs.sort_by(|a, b| a.0.cmp(&b.0));
        Some(attrs)
    }
}

fn build_neofs_attribute_json(attributes: &[(String, String)]) -> String {
    let mut json = String::from("[ ");
    for (idx, (key, value)) in attributes.iter().enumerate() {
        if idx > 0 {
            json.push_str(", ");
        }
        json.push_str(&neofs_attribute_entry_json(key, value));
    }
    json.push_str(" ]");
    json
}

pub(super) fn build_neofs_header_payload(headers: &reqwest::header::HeaderMap) -> String {
    let mut payload = String::from("{ ");
    let mut first = true;

    if let Some(value) = header_str(headers, "X-Object-Id")
        && let Ok(oid) = ObjectId::from_base58(&value)
    {
        let b64 = Base64::encode(oid.as_bytes());
        let object_id = format!("{{ \"value\": {} }}", json_string(&b64));
        push_json_field(&mut payload, &mut first, "objectID", &object_id);
    }

    if let Some(header_payload) = build_neofs_header_proto(headers) {
        push_json_field(&mut payload, &mut first, "header", &header_payload);
    }

    finish_json(&mut payload, first);
    payload
}

fn build_neofs_header_proto(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let mut header = String::from("{ ");
    let mut first = true;

    if let Some(value) = header_str(headers, "X-Container-Id")
        && let Ok(cid) = ContainerId::from_base58(&value)
    {
        let b64 = Base64::encode(cid.as_bytes());
        let container_id = format!("{{ \"value\": {} }}", json_string(&b64));
        push_json_field(&mut header, &mut first, "containerID", &container_id);
    }

    if let Some(value) = header_str(headers, "X-Owner-Id")
        && let Some(b64) = owner_base64_from_base58(&value)
    {
        let owner_id = format!("{{ \"value\": {} }}", json_string(&b64));
        push_json_field(&mut header, &mut first, "ownerID", &owner_id);
    }

    if let Some(length) =
        header_str(headers, "Content-Length").and_then(|value| value.parse::<u64>().ok())
        && length != 0
    {
        push_json_field(
            &mut header,
            &mut first,
            "payloadLength",
            &json_u64_string(length),
        );
    }

    if let Some(attributes) = build_neofs_attribute_list(headers) {
        let attrs_json = build_neofs_attribute_json(&attributes);
        push_json_field(&mut header, &mut first, "attributes", &attrs_json);
    }

    finish_json(&mut header, first);
    Some(header)
}

#[cfg(feature = "neofs-grpc")]
fn neofs_json_bytes_value(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        Some("{}".to_string())
    } else {
        let value = Base64::encode(bytes);
        Some(format!("{{ \"value\": {} }}", json_string(&value)))
    }
}

#[cfg(feature = "neofs-grpc")]
pub(super) fn neofs_json_object_id(id: &neofs_v2::refs::ObjectId) -> Option<String> {
    neofs_json_bytes_value(&id.value)
}

#[cfg(feature = "neofs-grpc")]
pub(super) fn neofs_json_container_id(id: &neofs_v2::refs::ContainerId) -> Option<String> {
    neofs_json_bytes_value(&id.value)
}

#[cfg(feature = "neofs-grpc")]
pub(super) fn neofs_json_owner_id(id: &neofs_v2::refs::OwnerId) -> Option<String> {
    neofs_json_bytes_value(&id.value)
}

#[cfg(feature = "neofs-grpc")]
pub(super) fn neofs_json_version(version: &neofs_v2::refs::Version) -> String {
    let mut out = String::from("{ ");
    let mut first = true;

    if version.major != 0 {
        push_json_field(&mut out, &mut first, "major", &version.major.to_string());
    }
    if version.minor != 0 {
        push_json_field(&mut out, &mut first, "minor", &version.minor.to_string());
    }

    finish_json(&mut out, first);
    out
}

#[cfg(feature = "neofs-grpc")]
pub(super) fn neofs_json_signature(sig: &neofs_v2::refs::Signature) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if !sig.key.is_empty() {
        let key = Base64::encode(&sig.key);
        push_json_field(&mut out, &mut first, "key", &json_string(&key));
    }
    if !sig.sign.is_empty() {
        let sign = Base64::encode(&sig.sign);
        push_json_field(&mut out, &mut first, "signature", &json_string(&sign));
    }
    if sig.scheme != 0 {
        let scheme = match neofs_v2::refs::SignatureScheme::try_from(sig.scheme) {
            Ok(neofs_v2::refs::SignatureScheme::EcdsaSha512) => json_string("ECDSA_SHA512"),
            Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256) => {
                json_string("ECDSA_RFC6979_SHA256")
            }
            Ok(neofs_v2::refs::SignatureScheme::EcdsaRfc6979Sha256WalletConnect) => {
                json_string("ECDSA_RFC6979_SHA256_WALLET_CONNECT")
            }
            Ok(neofs_v2::refs::SignatureScheme::N3) => json_string("N3"),
            Err(_) => sig.scheme.to_string(),
        };
        push_json_field(&mut out, &mut first, "scheme", &scheme);
    }

    finish_json(&mut out, first);
    Some(out)
}

#[cfg(feature = "neofs-grpc")]
pub(super) fn build_neofs_grpc_header_json(
    object_id: Option<&neofs_v2::refs::ObjectId>,
    signature: Option<&neofs_v2::refs::Signature>,
    header: &neofs_v2::object::Header,
) -> String {
    let mut payload = String::from("{ ");
    let mut first = true;

    if let Some(id_json) = object_id.and_then(neofs_json_object_id) {
        push_json_field(&mut payload, &mut first, "objectID", &id_json);
    }
    if let Some(sig_json) = signature.and_then(neofs_json_signature) {
        push_json_field(&mut payload, &mut first, "signature", &sig_json);
    }
    if let Some(header_json) = neofs_json_header(header) {
        push_json_field(&mut payload, &mut first, "header", &header_json);
    }

    finish_json(&mut payload, first);
    payload
}

#[cfg(feature = "neofs-grpc")]
pub(super) fn neofs_json_header(header: &neofs_v2::object::Header) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if let Some(version) = header.version.as_ref() {
        push_json_field(
            &mut out,
            &mut first,
            "version",
            &neofs_json_version(version),
        );
    }

    if let Some(container) = header.container_id.as_ref()
        && let Some(json) = neofs_json_container_id(container)
    {
        push_json_field(&mut out, &mut first, "containerID", &json);
    }

    if let Some(owner) = header.owner_id.as_ref()
        && let Some(json) = neofs_json_owner_id(owner)
    {
        push_json_field(&mut out, &mut first, "ownerID", &json);
    }

    if header.creation_epoch != 0 {
        push_json_field(
            &mut out,
            &mut first,
            "creationEpoch",
            &json_u64_string(header.creation_epoch),
        );
    }

    if header.payload_length != 0 {
        push_json_field(
            &mut out,
            &mut first,
            "payloadLength",
            &json_u64_string(header.payload_length),
        );
    }

    if let Some(hash) = header.payload_hash.as_ref()
        && let Some(json) = neofs_json_checksum(hash)
    {
        push_json_field(&mut out, &mut first, "payloadHash", &json);
    }

    match neofs_v2::object::ObjectType::try_from(header.object_type) {
        Ok(neofs_v2::object::ObjectType::Regular) => {}
        Ok(neofs_v2::object::ObjectType::Tombstone) => {
            push_json_field(
                &mut out,
                &mut first,
                "objectType",
                &json_string("TOMBSTONE"),
            );
        }
        Ok(neofs_v2::object::ObjectType::StorageGroup) => {
            push_json_field(
                &mut out,
                &mut first,
                "objectType",
                &json_string("STORAGE_GROUP"),
            );
        }
        Ok(neofs_v2::object::ObjectType::Lock) => {
            push_json_field(&mut out, &mut first, "objectType", &json_string("LOCK"));
        }
        Ok(neofs_v2::object::ObjectType::Link) => {
            push_json_field(&mut out, &mut first, "objectType", &json_string("LINK"));
        }
        Err(_) => {
            push_json_field(
                &mut out,
                &mut first,
                "objectType",
                &header.object_type.to_string(),
            );
        }
    }

    if let Some(homomorphic) = header.homomorphic_hash.as_ref()
        && let Some(json) = neofs_json_checksum(homomorphic)
    {
        push_json_field(&mut out, &mut first, "homomorphicHash", &json);
    }

    if let Some(session_token) = header
        .session_token
        .as_ref()
        .and_then(neofs_json_session_token)
    {
        push_json_field(&mut out, &mut first, "sessionToken", &session_token);
    }

    if !header.attributes.is_empty() {
        let mut attrs_json = String::from("[ ");
        for (idx, attr) in header.attributes.iter().enumerate() {
            if idx > 0 {
                attrs_json.push_str(", ");
            }
            attrs_json.push_str(&neofs_attribute_entry_json(&attr.key, &attr.value));
        }
        attrs_json.push_str(" ]");
        push_json_field(&mut out, &mut first, "attributes", &attrs_json);
    }

    if let Some(split) = header.split.as_deref().and_then(neofs_json_split) {
        push_json_field(&mut out, &mut first, "split", &split);
    }

    if let Some(session_token_v2) = header
        .session_token_v2
        .as_ref()
        .and_then(neofs_json_session_token_v2)
    {
        push_json_field(&mut out, &mut first, "sessionTokenV2", &session_token_v2);
    }

    finish_json(&mut out, first);
    Some(out)
}

#[cfg(feature = "neofs-grpc")]
fn neofs_json_split(split: &neofs_v2::object::header::Split) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if let Some(parent) = split.parent.as_ref().and_then(neofs_json_object_id) {
        push_json_field(&mut out, &mut first, "parent", &parent);
    }
    if let Some(previous) = split.previous.as_ref().and_then(neofs_json_object_id) {
        push_json_field(&mut out, &mut first, "previous", &previous);
    }
    if let Some(parent_sig) = split
        .parent_signature
        .as_ref()
        .and_then(neofs_json_signature)
    {
        push_json_field(&mut out, &mut first, "parentSignature", &parent_sig);
    }
    if let Some(parent_header) = split.parent_header.as_deref().and_then(neofs_json_header) {
        push_json_field(&mut out, &mut first, "parentHeader", &parent_header);
    }
    if !split.children.is_empty() {
        let mut children_json = String::from("[ ");
        let mut child_first = true;
        for child in &split.children {
            if let Some(child_json) = neofs_json_object_id(child) {
                if !child_first {
                    children_json.push_str(", ");
                } else {
                    child_first = false;
                }
                children_json.push_str(&child_json);
            }
        }
        children_json.push_str(" ]");
        push_json_field(&mut out, &mut first, "children", &children_json);
    }
    if !split.split_id.is_empty() {
        let split_id_b64 = Base64::encode(&split.split_id);
        push_json_field(&mut out, &mut first, "splitID", &json_string(&split_id_b64));
    }
    if let Some(first_part) = split.first.as_ref().and_then(neofs_json_object_id) {
        push_json_field(&mut out, &mut first, "first", &first_part);
    }

    finish_json(&mut out, first);
    Some(out)
}

#[cfg(feature = "neofs-grpc")]
fn neofs_json_checksum(checksum: &neofs_v2::refs::Checksum) -> Option<String> {
    let sum = Base64::encode(&checksum.sum);
    let mut out = String::from("{ ");
    let mut first = true;
    if checksum.r#type != 0 {
        match neofs_v2::refs::ChecksumType::try_from(checksum.r#type) {
            Ok(neofs_v2::refs::ChecksumType::Tz) => {
                push_json_field(&mut out, &mut first, "type", &json_string("TZ"));
            }
            Ok(neofs_v2::refs::ChecksumType::Sha256) => {
                push_json_field(&mut out, &mut first, "type", &json_string("SHA256"));
            }
            _ => {
                push_json_field(&mut out, &mut first, "type", &checksum.r#type.to_string());
            }
        }
    }
    if !checksum.sum.is_empty() {
        push_json_field(&mut out, &mut first, "sum", &json_string(&sum));
    }
    finish_json(&mut out, first);
    Some(out)
}
