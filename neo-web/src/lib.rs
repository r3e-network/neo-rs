//! Browser light client for neo-rs, built for `wasm32-unknown-unknown`.
//!
//! The module runs [neo-light-client] inside a web page: it verifies block
//! headers and state proofs, and builds and signs NEP-17 transfers without a
//! node. It does not sync the chain and does not trust anything the light
//! client would not trust; see the trust model in [neo-light-client].
//!
//! # Interface
//!
//! The page talks to the module through three C functions and JSON:
//!
//! * `neo_web_alloc(len)` reserves `len` bytes for a request,
//! * `neo_web_call(ptr, len)` runs the request and returns a buffer laid out
//!   as a `u32` little-endian length followed by a UTF-8 JSON response,
//! * `neo_web_free(ptr, len)` releases a buffer of `len` bytes obtained from
//!   this module.
//!
//! A request is a JSON object with a `method` field, e.g.
//! `{"method":"chain_tip","chain":0}`. The response is either
//! `{"ok": ...}` or `{"error": {"code", "message"}}`. See `web/neo-web.js` for
//! a loader and `web/index.html` for a complete page.
//!
//! # Randomness
//!
//! `wasm32-unknown-unknown` has no entropy source of its own, so the page must
//! provide `neo_web_random(ptr, len)` in the import object under `env`,
//! returning 0 on success. It backs key generation (`account_create`) and the
//! transaction nonce.
//!
//! # Methods
//!
//! | Method | Parameters | Result |
//! | --- | --- | --- |
//! | `account_create` | | `{privateKey, publicKey, scriptHash, address, wif}` |
//! | `account_import` | `privateKey` (hex) or `wif` | `{publicKey, scriptHash, address}` |
//! | `script_hash` | `account` (address or `0x…`) | `{scriptHash}` |
//! | `chain_open` | optional `anchor` (base64 header), optional `stateValidators` (hex public keys) | `{chain, index, hash}` |
//! | `chain_add_header` | `chain`, `header` (base64) | `{index, hash}` of the new tip |
//! | `chain_tip` | `chain` | `{index, hash}` |
//! | `chain_close` | `chain` | `{closed}` |
//! | `proof_verify` | `root`, `proof` (base64) | `{value}` (base64 of the proven value) |
//! | `state_root_verify` | `chain`, `stateRoot` (the `getstateroot` result) | `{root}` |
//! | `balance` | `chain`, `stateRoot`, `proof` (base64), `contract`, `account` | `{balance}` (decimal string), `{value}` |
//! | `transfer_build` | `asset`, `sender`, `recipient`, `amount`, `systemFee`, `networkFee`, `validUntilBlock`; optional `privateKey` or `wif` of the sender | `{transaction, hash, script}` (base64; the transaction is the unsigned wire form); with a key also `skeleton`, the signed form with a placeholder witness, for `calculatenetworkfee` |
//! | `transfer_sign` | `transaction`, `privateKey` or `wif` | `{transaction, hash}` (signed wire form) |
//!
//! Every method accepts `"network": "mainnet"` (the default) or `"testnet"`.
//! Accounts, assets and roots are `0x…` hex; `account` fields also take
//! addresses. Amounts are integers in the smallest unit, fees are in datoshi.
//!
//! A state root is accepted only with the signature of a quorum of the state
//! validators given to `chain_open` (`RoleManagement.getDesignatedByRole`), so
//! `balance` is as trustworthy as the header chain and those keys.

#![deny(unsafe_code)]
use std::slice;

mod api;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[allow(unsafe_code)]
mod host_random {
    //! Entropy supplied by the page.
    use core::num::NonZeroU32;
    use getrandom::Error;

    // The page supplies the function in the `env` import object.
    #[link(wasm_import_module = "env")]
    unsafe extern "C" {
        /// Fills `len` bytes at `ptr`; returns 0 on success.
        fn neo_web_random(ptr: *mut u8, len: usize) -> u8;
    }

    // getrandom 0.4 calls this symbol with a possibly uninitialized buffer.
    // Pass it directly to Web Crypto without constructing a Rust reference.
    #[unsafe(no_mangle)]
    unsafe extern "Rust" fn __getrandom_v03_custom(
        dest: *mut u8,
        len: usize,
    ) -> Result<(), getrandom_04::Error> {
        // SAFETY: getrandom supplies a writable buffer of len bytes. The host
        // fills the entire buffer before returning success.
        if unsafe { neo_web_random(dest, len) } == 0 {
            Ok(())
        } else {
            Err(getrandom_04::Error::new_custom(1))
        }
    }

    pub(crate) fn fill(dest: &mut [u8]) -> Result<(), Error> {
        // SAFETY: the host writes at most `dest.len()` bytes into `dest`.
        if unsafe { neo_web_random(dest.as_mut_ptr(), dest.len()) } == 0 {
            Ok(())
        } else {
            Err(Error::from(
                NonZeroU32::new(1).expect("non-zero error code"),
            ))
        }
    }
}

// Must be registered once, by the final binary.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
getrandom::register_custom_getrandom!(host_random::fill);

const MAX_WEB_ALLOC_BYTES: usize = 16 * 1024 * 1024;

/// Reserves `len` bytes for a request.
///
/// # Safety
///
/// The caller writes at most `len` bytes to the returned pointer and passes
/// the pointer with the same `len` to [`neo_web_call`].
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn neo_web_alloc(len: usize) -> *mut u8 {
    if len > MAX_WEB_ALLOC_BYTES {
        return core::ptr::null_mut();
    }
    // Use `Box<[u8]>` so the exact allocation layout matches `neo_web_free`
    // (avoiding `Vec` over-capacity UB in `Vec::from_raw_parts(ptr, len, len)`).
    let mut boxed: Box<[u8]> = vec![0u8; len].into_boxed_slice();
    let pointer = boxed.as_mut_ptr();
    core::mem::forget(boxed);
    pointer
}

/// Runs the request at `ptr` and returns a `[u32 length][JSON]` buffer.
///
/// # Safety
///
/// `ptr` must point to `len` initialized bytes, or be null for an empty
/// request. The caller releases the result with [`neo_web_free`], passing
/// `4 + length`.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn neo_web_call(ptr: *const u8, len: usize) -> *mut u8 {
    let request = if ptr.is_null() {
        &[][..]
    } else if len > MAX_WEB_ALLOC_BYTES {
        return core::ptr::null_mut();
    } else {
        // SAFETY: Caller contract guarantees `ptr` is valid for `len` initialized bytes.
        unsafe { slice::from_raw_parts(ptr, len) }
    };
    let response = api::handle(request);
    let length = u32::try_from(response.len()).unwrap_or(u32::MAX);
    let written = usize::try_from(length).expect("u32 fits in usize");
    let Some(total) = 4usize.checked_add(written) else {
        return core::ptr::null_mut();
    };
    let mut buffer = Vec::with_capacity(total);
    buffer.extend_from_slice(&length.to_le_bytes());
    buffer.extend_from_slice(&response[..written]);
    let mut boxed = buffer.into_boxed_slice();
    let pointer = boxed.as_mut_ptr();
    core::mem::forget(boxed);
    pointer
}

/// Releases a buffer of `len` bytes obtained from this module.
///
/// # Safety
///
/// `ptr` must come from [`neo_web_alloc`] or [`neo_web_call`] with the same
/// `len`, and must not be used again afterwards.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn neo_web_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        // SAFETY: `neo_web_alloc` and `neo_web_call` both forget a `Box<[u8]>` of length `len`.
        drop(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, len)) });
    }
}

#[cfg(test)]
#[allow(unsafe_code)]
mod ffi_tests {
    use super::*;

    #[test]
    fn alloc_call_and_free_roundtrip_with_exact_boxed_slice_layout() {
        let req = br#"{"method":"unknown_probe"}"#;
        // SAFETY: `neo_web_alloc` returns a writable buffer of `req.len()` bytes.
        let in_ptr = unsafe { neo_web_alloc(req.len()) };
        assert!(!in_ptr.is_null());
        // SAFETY: `in_ptr` is non-null and writable for `req.len()` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(req.as_ptr(), in_ptr, req.len());
        }
        // SAFETY: `in_ptr` holds `req.len()` initialized bytes.
        let out_ptr = unsafe { neo_web_call(in_ptr, req.len()) };
        assert!(!out_ptr.is_null());
        // SAFETY: `in_ptr` was allocated with `neo_web_alloc(req.len())`.
        unsafe { neo_web_free(in_ptr, req.len()) };

        // SAFETY: `neo_web_call` returns a buffer starting with a 4-byte LE length prefix.
        let len_bytes = unsafe { slice::from_raw_parts(out_ptr, 4) };
        let body_len =
            u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        // SAFETY: `neo_web_call` initialized `4 + body_len` bytes starting at `out_ptr`.
        let body = unsafe { slice::from_raw_parts(out_ptr.add(4), body_len) };
        assert!(body.starts_with(br#"{"error":"#));
        // SAFETY: `out_ptr` has the exact boxed-slice layout of length `4 + body_len`.
        unsafe { neo_web_free(out_ptr, 4 + body_len) };

        // Zero-length allocation/free must remain sound.
        // SAFETY: `neo_web_alloc(0)` returns a valid dangling pointer for zero-sized slice.
        let empty = unsafe { neo_web_alloc(0) };
        // SAFETY: `empty` was returned by `neo_web_alloc(0)`.
        unsafe { neo_web_free(empty, 0) };
    }
}
