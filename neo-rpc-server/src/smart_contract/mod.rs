//! Smart contract RPC endpoints (`RpcServer.SmartContract.cs` parity subset).

mod contract_verify;
pub(crate) mod helpers;
pub(crate) mod invocation;
mod iterators;
mod unclaimed_gas;

#[cfg(test)]
mod tests;

use crate::rpc_server::RpcHandler;

/// RPC handler provider for smart-contract invocation and iterator traversal methods.
#[derive(Debug)]
pub struct RpcServerSmartContract;

impl RpcServerSmartContract {
    /// Registers the smart-contract RPC handlers.
    ///
    /// # Security
    /// No handler in this module signs, so none is registered as protected.
    /// `invokefunction`/`invokescript` are read-only simulation and are
    /// wallet-free; `invokecontractverify` only runs a `verify` script against
    /// supplied witnesses. Any future method that builds a transaction or
    /// produces a witness must not live here: it belongs in the wallet module,
    /// behind `rpc_handlers![protected; ...]` and the unified signer service.
    pub fn register_handlers() -> Vec<RpcHandler> {
        let mut handlers = super::rpc_handlers![
            "invokefunction" => invocation::invoke_function,
            "invokescript" => invocation::invoke_script,
            "invokecontractverify" => contract_verify::invoke_contract_verify,
            "traverseiterator" => iterators::traverse_iterator,
            "terminatesession" => iterators::terminate_session,
            "getunclaimedgas" => unclaimed_gas::get_unclaimed_gas,
            "experimental_debugtracescript" => invocation::debug_trace_script,
        ];
        handlers.extend(super::rpc_handlers![protected;
            "experimental_agentsimulatetransaction" => invocation::agent_simulate_transaction,
        ]);
        handlers
    }
}
