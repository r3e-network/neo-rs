/// Neo address parameter representation.
pub mod address;
/// Block index or hash parameter representation.
pub mod block_hash_or_index;
/// Contract ID, hash, or name parameter representation.
pub mod contract_name_or_hash_or_id;
/// Bundled signers and witnesses parameter representation.
pub mod signers_and_witnesses;

use crate::rpc_exception::RpcException;
use crate::rpc_helpers::invalid_params;
pub use address::Address;
pub use block_hash_or_index::BlockHashOrIndex;
pub use contract_name_or_hash_or_id::ContractNameOrHashOrId;
use serde_json::Value;
pub use signers_and_witnesses::SignersAndWitnesses;

/// Parses the first parameter of `params` as an identifier of type `T`: an
/// integer accepted by `from_id`, or text accepted by `from_text`. `kind` names
/// the identifier in the error messages (`"block hash or index"`) and `id` its
/// integer form (`"index"`).
pub(crate) fn parse_identifier<T>(
    params: &[Value],
    method: &str,
    kind: &str,
    id: &str,
    from_id: fn(i64) -> Option<T>,
    from_text: fn(&str) -> Option<T>,
) -> Result<T, RpcException> {
    let token = params
        .first()
        .ok_or_else(|| invalid_params(format!("{method} requires at least one parameter")))?;
    match token {
        Value::Number(number) => number
            .as_i64()
            .and_then(from_id)
            .ok_or_else(|| invalid_params(format!("{method} {id} out of range"))),
        Value::String(text) => from_text(text)
            .ok_or_else(|| invalid_params(format!("{method} expects {kind}, got '{text}'"))),
        _ => Err(invalid_params(format!("{method} expects {kind}"))),
    }
}
