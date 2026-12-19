// Copyright (c) 2024 R3E Network
// This file is part of the neo-rs project
// Licensed under the MIT License

//! Fuzz target for NeoFS object range parsing.
//!
//! This fuzzer targets `neo_system::state_service::oracle::neofs_client::range::parse_range` (a port of neo-go's
//! `parseRange`, with `strconv.ParseUint` semantics) to find crash or panic
//! inputs in the `"<offset>|<length>"` wire form: separator handling, sign
//! prefixes, overflow, and non-digit bytes must always resolve to an error,
//! never a panic.

#![no_main]

use libfuzzer_sys::fuzz_target;
use neo_system::state_service::oracle::neofs_client::range::parse_range;

fuzz_target!(|data: &[u8]| {
    // The parser operates on UTF-8 strings; invalid UTF-8 cannot reach it,
    // so skip those inputs instead of fabricating a lossy variant.
    let Ok(raw) = std::str::from_utf8(data) else {
        return;
    };

    // The result only matters in that parsing must never panic: the values
    // are plain integers with no further code to exercise.
    let _ = parse_range(raw);
});
