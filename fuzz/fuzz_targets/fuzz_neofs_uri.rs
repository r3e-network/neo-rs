// Copyright (c) 2024 R3E Network
// This file is part of the neo-rs project
// Licensed under the MIT License

//! Fuzz target for `neofs:` URI parsing.
//!
//! This fuzzer targets `neo_system::state_service::oracle::neofs_client::parse_neofs_uri` (a port of neo-go's
//! `parseNeoFSURL` plus the `net/url.Parse` parity layer) to find crash or
//! panic inputs in the scheme/opaque/authority branches, Base58 ID decoding,
//! and fragment validation. Malformed oracle `neofs:` URIs must always
//! resolve to an error, never a panic.

#![no_main]

use libfuzzer_sys::fuzz_target;
use neo_system::state_service::oracle::neofs_client::uri::{parse_neofs_uri, resolve_command};

fuzz_target!(|data: &[u8]| {
    // The parser operates on UTF-8 strings; invalid UTF-8 cannot reach it,
    // so skip those inputs instead of fabricating a lossy variant.
    let Ok(raw) = std::str::from_utf8(data) else {
        return;
    };

    // Attempt to parse the URI. We expect success or an error,
    // but it should never panic.
    if let Ok(parsed) = parse_neofs_uri(raw) {
        // Exercise the command dispatch over the residual path: `range` and
        // `hash` route back into the range parser.
        let _ = resolve_command(&parsed.rest);
    }
});
