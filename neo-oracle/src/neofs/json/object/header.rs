//! C#-parity JSON rendering of a NeoFS object `Header`.
//!
//! The id encoders live in [`super::ids`] and the field writer in
//! [`super::super::helpers`]; both are shared with the session-token renderers,
//! so this module re-uses them instead of keeping private copies.

use super::super::super::proto::neofs_v2;
use super::super::helpers::{
    finish_json, json_string, json_u64_string, neofs_attribute_entry_json, push_json_field,
};
use super::super::session::{neofs_json_session_token, neofs_json_session_token_v2};
use super::ids::{neofs_json_container_id, neofs_json_object_id, neofs_json_owner_id};
use super::signature::neofs_json_signature;
use super::version::neofs_json_version;
use std::convert::TryFrom;

pub(crate) fn build_neofs_grpc_header_json(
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

pub(crate) fn neofs_json_header(header: &neofs_v2::object::Header) -> Option<String> {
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

fn neofs_json_split(split: &neofs_v2::object::header::Split) -> Option<String> {
    use neo_cryptography::Base64;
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

fn neofs_json_checksum(checksum: &neofs_v2::refs::Checksum) -> Option<String> {
    use neo_cryptography::Base64;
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
