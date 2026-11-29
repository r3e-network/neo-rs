//! Shared request-assembly plumbing for the NeoFS gRPC transports.
//!
//! Every gRPC request follows the same signing gauntlet: build the request
//! meta header from the auth material, sign body and meta into the request
//! verification header, then assemble `{ body, meta_header, verify_header }`.
//! Streaming responses additionally re-validate every streamed message
//! against the response signature chain. Keeping those steps in one owner
//! prevents a transport variant from skipping a check.

use super::super::super::NeoFsAuth;
use super::super::super::proto::neofs_v2;
use super::super::auth::{build_neofs_meta_header, build_neofs_request_verification_header};
use neo_wallets::KeyPair;
use prost::Message;

/// Builds the signed `(meta, verify)` header pair for a NeoFS request body.
pub(super) fn build_signed_request_headers<B: Message>(
    auth: &NeoFsAuth,
    body: &B,
    oracle_key: &KeyPair,
) -> Result<
    (
        neofs_v2::session::RequestMetaHeader,
        neofs_v2::session::RequestVerificationHeader,
    ),
    String,
> {
    let meta = build_neofs_meta_header(auth)?;
    let verify = build_neofs_request_verification_header(body, &meta, oracle_key)?;
    Ok((meta, verify))
}

/// Drives a NeoFS gRPC object stream to completion.
///
/// For every streamed message the macro takes the response body, validates
/// the response signature chain and status via [`validate_neofs_response`],
/// and hands the body to `$handle`, whose `Result<(), OracleResponseCode>`
/// error aborts the collection. The expression evaluates to
/// `Result<(), OracleResponseCode>`: transport, signature, and handler
/// failures all surface as the recorded error code. Paths are written out in
/// full because the macro expands in sibling modules with their own imports.
macro_rules! collect_neofs_stream {
    ($stream:expr, |$body:ident| $handle:expr) => {{
        loop {
            match $stream.message().await {
                Ok(Some(mut item)) => {
                    let Some($body) = item.body.take() else {
                        break Err(neo_primitives::OracleResponseCode::Error);
                    };
                    if super::super::verify::validate_neofs_response(
                        &$body,
                        item.meta_header.as_ref(),
                        item.verify_header.as_ref(),
                    )
                    .is_err()
                    {
                        break Err(neo_primitives::OracleResponseCode::Error);
                    }
                    match $handle {
                        Ok(()) => {}
                        Err(code) => break Err(code),
                    }
                }
                Ok(None) => break Ok(()),
                Err(_) => break Err(neo_primitives::OracleResponseCode::Error),
            }
        }
    }};
}
pub(crate) use collect_neofs_stream;
