//! The neo-go URI dialect fallback (ported `neo-fs` crate): oracle
//! requests produced by neo-go nodes must resolve exactly like
//! `pkg/services/helpers/neofs.parseNeoFSURL` does. The IDs and URL forms
//! below are gate-verified recordings of the Go reference (rust-anything
//! `record`/`diff`, 1180/1180 cases matching).

use super::super::super::NeoFsCommand;
use super::super::super::parse::parse_neofs_request_neogo;

/// Container ID recorded from the Go reference.
const CONTAINER: &str = "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc";
/// Object ID recorded from the Go reference.
const OBJECT: &str = "3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk";

#[test]
fn parses_payload_and_trailing_slash_payload() {
    // Both forms record identically in neo-go; the C#-parity parser
    // rejects the trailing slash, so this exercises the fallback.
    for url in [
        format!("neofs:{CONTAINER}/{OBJECT}"),
        format!("neofs:{CONTAINER}/{OBJECT}/"),
    ] {
        let request = parse_neofs_request_neogo(&url).expect("parse payload");
        assert_eq!(request.container, CONTAINER);
        assert_eq!(request.object, OBJECT);
        assert!(matches!(request.command, NeoFsCommand::Payload));
    }
}

#[test]
fn parses_range_header_and_hash() {
    let request = parse_neofs_request_neogo(&format!("neofs:{CONTAINER}/{OBJECT}/range/13|87"))
        .expect("parse range");
    match request.command {
        NeoFsCommand::Range(range) => {
            assert_eq!(range.offset, 13);
            assert_eq!(range.length, 87);
        }
        _ => panic!("expected range command"),
    }

    let header = parse_neofs_request_neogo(&format!("neofs:{CONTAINER}/{OBJECT}/header"))
        .expect("parse header");
    assert!(matches!(header.command, NeoFsCommand::Header));

    let hash =
        parse_neofs_request_neogo(&format!("neofs:{CONTAINER}/{OBJECT}/hash")).expect("parse hash");
    match hash.command {
        NeoFsCommand::Hash(None) => {}
        _ => panic!("expected hash without range"),
    }

    let hash_range = parse_neofs_request_neogo(&format!("neofs:{CONTAINER}/{OBJECT}/hash/100|200"))
        .expect("parse hash range");
    match hash_range.command {
        NeoFsCommand::Hash(Some(range)) => {
            assert_eq!(range.offset, 100);
            assert_eq!(range.length, 200);
        }
        _ => panic!("expected hash with range"),
    }
}

#[test]
fn rejects_unknown_commands_like_neo_go() {
    let err = parse_neofs_request_neogo(&format!("neofs:{CONTAINER}/{OBJECT}/badcmd"))
        .expect_err("unknown command must fail");
    assert!(err.contains("invalid command"), "unexpected error: {err}");
}

#[test]
fn rejects_authority_urls_like_neo_go() {
    let err = parse_neofs_request_neogo(&format!("neofs://{CONTAINER}/{OBJECT}"))
        .expect_err("authority form must fail");
    assert!(
        err.contains("object ID is missing from URI"),
        "unexpected error: {err}"
    );
}

#[test]
fn rejects_malformed_ranges_like_neo_go() {
    // The neo-go dialect treats the opaque part raw: no percent-decoding,
    // and both range halves must pass Go's strconv.ParseUint rules.
    for url in [
        format!("neofs:{CONTAINER}/{OBJECT}/range/10%7C20"),
        format!("neofs:{CONTAINER}/{OBJECT}/range/+1|2"),
        format!("neofs:{CONTAINER}/{OBJECT}/range/1|2|3"),
    ] {
        let err = parse_neofs_request_neogo(&url).expect_err("malformed range must fail");
        assert!(
            err.contains("object range is invalid"),
            "unexpected error: {err}"
        );
    }
}
