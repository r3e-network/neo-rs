use super::{NeoFsCommand, NeoFsRange, NeoFsRequest, decode_raw_base58};

pub(super) fn parse_neofs_request(url: &str) -> Result<NeoFsRequest, String> {
    let (_, suffix) = url
        .split_once(':')
        .ok_or_else(|| "Invalid neofs url".to_string())?;
    let mut path = suffix;
    if let Some((before, _)) = path.split_once('?') {
        path = before;
    }
    if let Some((before, _)) = path.split_once('#') {
        path = before;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() < 2 {
        return Err("Invalid neofs url".to_string());
    }

    let container = segments[0].to_string();
    let object = segments[1].to_string();
    if container.is_empty() || object.is_empty() {
        return Err("Invalid neofs url".to_string());
    }
    validate_neofs_id(&container, "container")?;
    validate_neofs_id(&object, "object")?;

    if segments.len() == 2 {
        return Ok(NeoFsRequest {
            container,
            object,
            command: NeoFsCommand::Payload,
        });
    }

    let command = segments[2];
    let command = match command {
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
    let (offset_str, length_str) = decoded
        .split_once('|')
        .ok_or_else(|| "object range is invalid (expected 'Offset|Length')".to_string())?;
    let offset = offset_str
        .parse::<u64>()
        .map_err(|_| "object range is invalid (expected 'Offset|Length')".to_string())?;
    let length = length_str
        .parse::<u64>()
        .map_err(|_| "object range is invalid (expected 'Offset|Length')".to_string())?;
    Ok(NeoFsRange { offset, length })
}

fn validate_neofs_id(value: &str, kind: &str) -> Result<(), String> {
    if decode_raw_base58(value, Some(32)).is_none() {
        return Err(format!("invalid neofs {kind} id"));
    }
    Ok(())
}

/// Fallback for the neo-go `neofs:` URI dialect, served by the ported
/// `neo-fs` crate (`parseNeoFSURL` plus the `GetWithClient` command
/// dispatch). The C#-parity parser above covers the URLs C# oracle nodes
/// produce; neo-go additionally accepts a few forms (e.g. the
/// trailing-slash payload request `neofs:<cid>/<oid>/`), treats the
/// opaque part raw (no percent-decoding of ranges) and applies full
/// `net/url` handling to query and fragment, so requests produced by
/// neo-go nodes must resolve through its dialect too.
pub(super) fn parse_neofs_request_neogo(url: &str) -> Result<NeoFsRequest, String> {
    let parsed = crate::state_service::oracle::neofs_client::parse_neofs_uri(url)
        .map_err(|err| err.to_string())?;
    let command = match crate::state_service::oracle::neofs_client::resolve_command(&parsed.rest)
        .map_err(|err| err.to_string())?
    {
        crate::state_service::oracle::neofs_client::UriCommand::Payload => NeoFsCommand::Payload,
        crate::state_service::oracle::neofs_client::UriCommand::Header => NeoFsCommand::Header,
        crate::state_service::oracle::neofs_client::UriCommand::Range { offset, length } => {
            NeoFsCommand::Range(NeoFsRange { offset, length })
        }
        crate::state_service::oracle::neofs_client::UriCommand::Hash { range } => {
            NeoFsCommand::Hash(range.map(|(offset, length)| NeoFsRange { offset, length }))
        }
    };
    Ok(NeoFsRequest {
        container: parsed.address.container.to_base58(),
        object: parsed.address.object.to_base58(),
        command,
    })
}
