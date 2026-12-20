//! C#-parity JSON rendering of NeoFS v1 and v2 session tokens.

use super::json::{
    finish_json, json_string, json_u64_string, neofs_json_container_id, neofs_json_object_id,
    neofs_json_owner_id, neofs_json_signature, push_json_field,
};
use super::neofs_v2;
use neo_cryptography::Base64;

fn token_lifetime_json(exp: u64, nbf: u64, iat: u64) -> String {
    let mut out = String::from("{ ");
    let mut first = true;

    if exp != 0 {
        push_json_field(&mut out, &mut first, "exp", &json_u64_string(exp));
    }
    if nbf != 0 {
        push_json_field(&mut out, &mut first, "nbf", &json_u64_string(nbf));
    }
    if iat != 0 {
        push_json_field(&mut out, &mut first, "iat", &json_u64_string(iat));
    }

    finish_json(&mut out, first);
    out
}

fn neofs_object_session_verb_name(value: i32) -> String {
    match value {
        0 => json_string("VERB_UNSPECIFIED"),
        1 => json_string("PUT"),
        2 => json_string("GET"),
        3 => json_string("HEAD"),
        4 => json_string("SEARCH"),
        5 => json_string("DELETE"),
        6 => json_string("RANGE"),
        7 => json_string("RANGEHASH"),
        _ => value.to_string(),
    }
}

fn neofs_container_session_verb_name(value: i32) -> String {
    match value {
        0 => json_string("VERB_UNSPECIFIED"),
        1 => json_string("PUT"),
        2 => json_string("DELETE"),
        3 => json_string("SETEACL"),
        4 => json_string("SETATTRIBUTE"),
        5 => json_string("REMOVEATTRIBUTE"),
        _ => value.to_string(),
    }
}

fn neofs_session_verb_name_v2(value: i32) -> String {
    match value {
        0 => json_string("VERB_UNSPECIFIED"),
        1 => json_string("OBJECT_PUT"),
        2 => json_string("OBJECT_GET"),
        3 => json_string("OBJECT_HEAD"),
        4 => json_string("OBJECT_SEARCH"),
        5 => json_string("OBJECT_DELETE"),
        6 => json_string("OBJECT_RANGE"),
        7 => json_string("OBJECT_RANGEHASH"),
        8 => json_string("CONTAINER_PUT"),
        9 => json_string("CONTAINER_DELETE"),
        10 => json_string("CONTAINER_SETEACL"),
        11 => json_string("CONTAINER_SETATTRIBUTE"),
        12 => json_string("CONTAINER_REMOVEATTRIBUTE"),
        _ => value.to_string(),
    }
}

fn neofs_json_object_session_target(
    target: &neofs_v2::session::object_session_context::Target,
) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if let Some(container) = target.container.as_ref().and_then(neofs_json_container_id) {
        push_json_field(&mut out, &mut first, "containerID", &container);
    }
    if let Some(object) = target.objects.first().and_then(neofs_json_object_id) {
        push_json_field(&mut out, &mut first, "objectID", &object);
    }

    finish_json(&mut out, first);
    Some(out)
}

fn neofs_json_object_session_context(
    context: &neofs_v2::session::ObjectSessionContext,
) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if context.verb != 0 {
        let verb = neofs_object_session_verb_name(context.verb);
        push_json_field(&mut out, &mut first, "verb", &verb);
    }
    if let Some(target) = context.target.as_ref() {
        let json = neofs_json_object_session_target(target).unwrap_or_else(|| "{}".to_string());
        push_json_field(&mut out, &mut first, "address", &json);
    }

    finish_json(&mut out, first);
    Some(out)
}

fn neofs_json_container_session_context(
    context: &neofs_v2::session::ContainerSessionContext,
) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if context.verb != 0 {
        let verb = neofs_container_session_verb_name(context.verb);
        push_json_field(&mut out, &mut first, "verb", &verb);
    }
    if context.wildcard {
        push_json_field(&mut out, &mut first, "wildcard", "true");
    }
    if let Some(container) = context
        .container_id
        .as_ref()
        .and_then(neofs_json_container_id)
    {
        push_json_field(&mut out, &mut first, "containerID", &container);
    }

    finish_json(&mut out, first);
    Some(out)
}

fn neofs_json_session_token_body(
    body: &neofs_v2::session::session_token::Body,
) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if !body.id.is_empty() {
        let id_b64 = Base64::encode(&body.id);
        push_json_field(&mut out, &mut first, "id", &json_string(&id_b64));
    }
    if let Some(owner) = body.owner_id.as_ref().and_then(neofs_json_owner_id) {
        push_json_field(&mut out, &mut first, "ownerID", &owner);
    }
    if let Some(lifetime) = body
        .lifetime
        .as_ref()
        .map(|lifetime| token_lifetime_json(lifetime.exp, lifetime.nbf, lifetime.iat))
    {
        push_json_field(&mut out, &mut first, "lifetime", &lifetime);
    }
    if !body.session_key.is_empty() {
        let key_b64 = Base64::encode(&body.session_key);
        push_json_field(&mut out, &mut first, "sessionKey", &json_string(&key_b64));
    }
    if let Some(context) = body.context.as_ref() {
        match context {
            neofs_v2::session::session_token::body::Context::Object(object) => {
                let json =
                    neofs_json_object_session_context(object).unwrap_or_else(|| "{}".to_string());
                push_json_field(&mut out, &mut first, "object", &json);
            }
            neofs_v2::session::session_token::body::Context::Container(container) => {
                let json = neofs_json_container_session_context(container)
                    .unwrap_or_else(|| "{}".to_string());
                push_json_field(&mut out, &mut first, "container", &json);
            }
        }
    }

    finish_json(&mut out, first);
    Some(out)
}

pub(super) fn neofs_json_session_token(token: &neofs_v2::session::SessionToken) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if let Some(body) = token.body.as_ref().and_then(neofs_json_session_token_body) {
        push_json_field(&mut out, &mut first, "body", &body);
    }
    if let Some(signature) = token.signature.as_ref().and_then(neofs_json_signature) {
        push_json_field(&mut out, &mut first, "signature", &signature);
    }

    finish_json(&mut out, first);
    Some(out)
}

fn neofs_json_session_context_v2(context: &neofs_v2::session::SessionContextV2) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if let Some(container) = context.container.as_ref().and_then(neofs_json_container_id) {
        push_json_field(&mut out, &mut first, "container", &container);
    }
    if !context.verbs.is_empty() {
        let mut verbs_json = String::from("[ ");
        for (idx, verb) in context.verbs.iter().enumerate() {
            if idx > 0 {
                verbs_json.push_str(", ");
            }
            verbs_json.push_str(&neofs_session_verb_name_v2(*verb));
        }
        verbs_json.push_str(" ]");
        push_json_field(&mut out, &mut first, "verbs", &verbs_json);
    }

    finish_json(&mut out, first);
    Some(out)
}

fn neofs_json_session_target(target: &neofs_v2::session::Target) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if let Some(identifier) = target.identifier.as_ref() {
        match identifier {
            neofs_v2::session::target::Identifier::OwnerId(owner) => {
                if let Some(owner_json) = neofs_json_owner_id(owner) {
                    push_json_field(&mut out, &mut first, "ownerID", &owner_json);
                }
            }
            neofs_v2::session::target::Identifier::NnsName(name) => {
                push_json_field(&mut out, &mut first, "nnsName", &json_string(name));
            }
        }
    }

    finish_json(&mut out, first);
    Some(out)
}

fn neofs_json_session_token_v2_body(
    body: &neofs_v2::session::session_token_v2::Body,
) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if body.version != 0 {
        push_json_field(&mut out, &mut first, "version", &body.version.to_string());
    }
    if body.nonce != 0 {
        push_json_field(&mut out, &mut first, "nonce", &body.nonce.to_string());
    }
    if let Some(issuer) = body.issuer.as_ref().and_then(neofs_json_owner_id) {
        push_json_field(&mut out, &mut first, "issuer", &issuer);
    }
    if !body.subjects.is_empty() {
        let mut subjects_json = String::from("[ ");
        for (idx, subject) in body.subjects.iter().enumerate() {
            if idx > 0 {
                subjects_json.push_str(", ");
            }
            if let Some(subject_json) = neofs_json_session_target(subject) {
                subjects_json.push_str(&subject_json);
            } else {
                subjects_json.push_str("{}");
            }
        }
        subjects_json.push_str(" ]");
        push_json_field(&mut out, &mut first, "subjects", &subjects_json);
    }
    if let Some(lifetime) = body
        .lifetime
        .as_ref()
        .map(|lifetime| token_lifetime_json(lifetime.exp, lifetime.nbf, lifetime.iat))
    {
        push_json_field(&mut out, &mut first, "lifetime", &lifetime);
    }
    if !body.contexts.is_empty() {
        let mut contexts_json = String::from("[ ");
        for (idx, context) in body.contexts.iter().enumerate() {
            if idx > 0 {
                contexts_json.push_str(", ");
            }
            if let Some(context_json) = neofs_json_session_context_v2(context) {
                contexts_json.push_str(&context_json);
            } else {
                contexts_json.push_str("{}");
            }
        }
        contexts_json.push_str(" ]");
        push_json_field(&mut out, &mut first, "contexts", &contexts_json);
    }
    if body.r#final {
        push_json_field(&mut out, &mut first, "final", "true");
    }

    finish_json(&mut out, first);
    Some(out)
}

pub(super) fn neofs_json_session_token_v2(
    token: &neofs_v2::session::SessionTokenV2,
) -> Option<String> {
    let mut out = String::from("{ ");
    let mut first = true;

    if let Some(body) = token
        .body
        .as_ref()
        .and_then(neofs_json_session_token_v2_body)
    {
        push_json_field(&mut out, &mut first, "body", &body);
    }
    if let Some(signature) = token.signature.as_ref().and_then(neofs_json_signature) {
        push_json_field(&mut out, &mut first, "signature", &signature);
    }
    if let Some(origin) = token.origin.as_ref() {
        let json = neofs_json_session_token_v2(origin.as_ref()).unwrap_or_else(|| "{}".to_string());
        push_json_field(&mut out, &mut first, "origin", &json);
    }

    finish_json(&mut out, first);
    Some(out)
}
