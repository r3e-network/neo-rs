//! Integration tests verifying JSON-RPC handler registration order and metadata.

use neo_rpc_server::{RpcServerBlockchain, RpcServerWallet};

#[test]
fn blockchain_handler_registration_preserves_order_and_public_metadata() {
    let handlers = RpcServerBlockchain::register_handlers();
    let names: Vec<&str> = handlers
        .iter()
        .map(|handler| handler.descriptor().name.as_str())
        .collect();

    assert_eq!(
        names,
        [
            "getbestblockhash",
            "getblockcount",
            "getblockheadercount",
            "getblockhash",
            "getblock",
            "getblockheader",
            "getrawmempool",
            "getrawtransaction",
            "getcontractstate",
            "getstorage",
            "findstorage",
            "getnativecontracts",
            "getnextblockvalidators",
            "getcandidates",
            "gettransactionheight",
            "getcommittee",
            "experimental_gettransactionstatus",
            "experimental_getfeeinfo",
            "experimental_validaterawtransaction",
        ]
    );
    assert!(
        handlers
            .iter()
            .all(|handler| !handler.descriptor().requires_auth())
    );
}

#[test]
fn wallet_handler_registration_preserves_protected_metadata() {
    let handlers = RpcServerWallet::register_handlers();
    let names: Vec<&str> = handlers
        .iter()
        .map(|handler| handler.descriptor().name.as_str())
        .collect();

    assert_eq!(
        names,
        [
            "closewallet",
            "dumpprivkey",
            "getnewaddress",
            "getwalletbalance",
            "getwalletunclaimedgas",
            "importprivkey",
            "listaddress",
            "openwallet",
            "calculatenetworkfee",
            "sendfrom",
            "sendtoaddress",
            "sendmany",
            "canceltransaction",
            "sign",
            "signmsg",
            "experimental_agentpolicyregister",
            "experimental_agentpolicyrevoke",
            "experimental_agentpolicyevaluate",
            "experimental_agentpolicyaudit",
            "verifymsg",
        ]
    );
    assert!(handlers.iter().all(|handler| {
        if matches!(
            handler.descriptor().name.as_str(),
            "calculatenetworkfee" | "verifymsg"
        ) {
            !handler.descriptor().requires_auth()
        } else {
            handler.descriptor().requires_auth()
        }
    }));
}
