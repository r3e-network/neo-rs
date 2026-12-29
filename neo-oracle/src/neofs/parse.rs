//! NeoFS oracle URI parsing, delegating ID and range validation to `neo-neofs`.

use super::{NeoFsCommand, NeoFsRange, NeoFsRequest};
use neo_neofs::{
    ContainerId, ObjectId, UriCommand, parse_neofs_uri, range::parse_range, resolve_command,
};

pub(super) fn parse_neofs_request(url: &str) -> Result<NeoFsRequest, String> {
    let (scheme, suffix) = url
        .split_once(':')
        .ok_or_else(|| "Invalid neofs url".to_string())?;
    if !scheme.eq_ignore_ascii_case("neofs") {
        return Err("Invalid neofs url".to_string());
    }
    let mut path = suffix;
    if let Some((before, _)) = path.split_once('?') {
        path = before;
    }
    if let Some((before, _)) = path.split_once('#') {
        path = before;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() < 2 || segments[0].is_empty() || segments[1].is_empty() {
        return Err("Invalid neofs url".to_string());
    }

    let container = ContainerId::from_base58(segments[0])
        .map_err(|_| "invalid neofs container id".to_string())?;
    let object =
        ObjectId::from_base58(segments[1]).map_err(|_| "invalid neofs object id".to_string())?;

    if segments.len() == 2 {
        return Ok(NeoFsRequest {
            container,
            object,
            command: NeoFsCommand::Payload,
        });
    }

    let command = match segments[2] {
        "range" => {
            let range_raw = segments
                .get(3)
                .ok_or_else(|| "missing object range (expected 'Offset|Length')".to_string())?;
            NeoFsCommand::Range(parse_neofs_range(range_raw)?)
        }
        "header" => NeoFsCommand::Header,
        "hash" => {
            let range = match segments.get(3) {
                Some(raw) => Some(parse_neofs_range(raw)?),
                None => None,
            };
            NeoFsCommand::Hash(range)
        }
        _ => return Err("invalid command".to_string()),
    };

    Ok(NeoFsRequest {
        container,
        object,
        command,
    })
}

pub(super) fn parse_neofs_range(raw: &str) -> Result<NeoFsRange, String> {
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| "object range is invalid (expected 'Offset|Length')".to_string())?;
    let (offset, length) = parse_range(&decoded)
        .map_err(|_| "object range is invalid (expected 'Offset|Length')".to_string())?;
    Ok(NeoFsRange { offset, length })
}

/// Fallback for the neo-go `neofs:` URI dialect, served by `neo-neofs`
/// (`parseNeoFSURL` plus `GetWithClient` command dispatch).
pub(super) fn parse_neofs_request_neogo(url: &str) -> Result<NeoFsRequest, String> {
    let parsed = parse_neofs_uri(url).map_err(|err| err.to_string())?;
    let command = match resolve_command(&parsed.rest).map_err(|err| err.to_string())? {
        UriCommand::Payload => NeoFsCommand::Payload,
        UriCommand::Header => NeoFsCommand::Header,
        UriCommand::Range { offset, length } => NeoFsCommand::Range(NeoFsRange { offset, length }),
        UriCommand::Hash { range } => {
            NeoFsCommand::Hash(range.map(|(offset, length)| NeoFsRange { offset, length }))
        }
    };
    Ok(NeoFsRequest {
        container: parsed.address.container,
        object: parsed.address.object,
        command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_neofs_request_rejects_wrong_scheme() {
        let err = parse_neofs_request(
            "https:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk",
        );
        assert!(err.is_err());
        assert!(
            parse_neofs_request(
                "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk",
            )
            .is_ok()
        );
    }
}
