#![allow(dead_code, unused_imports)]
use super::cors::verify_basic_auth;
use super::handlers::process_body;
use super::*;
use crate::middleware::{RateLimitCheckResult, RateLimitTier};
use crate::rpc_method_attribute::RpcMethodDescriptor;
use crate::rpc_server::RpcHandler;
use crate::rpc_server_blockchain::RpcServerBlockchain;
use crate::rpc_server_node::RpcServerNode;
use crate::rpc_server_settings::RpcServerConfig;
use neo_cryptography::Base64;
use neo_protocol::ProtocolSettings;
use neo_wallets::KeyPair;
use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use warp::http::header::{ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_ORIGIN, VARY};

use crate::test_support::{build_signed_transaction, persist_transaction_record, test_system};

fn build_test_routes(
    settings: RpcServerConfig,
) -> impl Filter<Extract = (HttpResponse,), Error = warp::Rejection> + Clone {
    let handle: Weak<RwLock<RpcServer>> = Weak::new();
    let disabled: Arc<HashSet<String>> = Arc::new(HashSet::new());
    let auth: Arc<Option<BasicAuth>> = Arc::new(None);
    build_rpc_routes(handle, disabled, auth, settings)
}

fn build_filters_with_handlers() -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(RpcServerNode::register_handlers());

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

fn build_filters_with_panic_handler() -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(vec![RpcHandler::new(
        RpcMethodDescriptor::new("panic"),
        Arc::new(|_, _| panic!("boom")),
    )]);

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

fn build_filters_with_counting_handler(
    invocations: Arc<AtomicUsize>,
) -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(vec![RpcHandler::new(
        RpcMethodDescriptor::new("ping"),
        Arc::new(move |_, _| {
            invocations.fetch_add(1, Ordering::SeqCst);
            Ok(Value::Null)
        }),
    )]);

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

fn build_filters_with_auth(
    auth: Arc<Option<BasicAuth>>,
    include_wallet: bool,
) -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(RpcServerNode::register_handlers());
    if include_wallet {
        server.register_handlers(crate::rpc_server_wallet::RpcServerWallet::register_handlers());
    }

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth,
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

/// Registers a public `ping` and a protected `secret`, each counting how often
/// its handler body actually runs.
fn build_server_with_protected_counter(
    public_calls: Arc<AtomicUsize>,
    protected_calls: Arc<AtomicUsize>,
) -> Arc<RwLock<RpcServer>> {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(vec![
        RpcHandler::new(
            RpcMethodDescriptor::new("ping"),
            Arc::new(move |_, _| {
                public_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Value::String("pong".to_string()))
            }),
        ),
        RpcHandler::new(
            RpcMethodDescriptor::new_protected("secret"),
            Arc::new(move |_, _| {
                protected_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Value::String("classified".to_string()))
            }),
        ),
    ]);
    Arc::new(RwLock::new(server))
}

fn filters_for(server: &Arc<RwLock<RpcServer>>, auth: Option<BasicAuth>) -> RpcFilters {
    RpcFilters {
        server: Arc::downgrade(server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(auth),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    }
}

fn routes_for(
    server: &Arc<RwLock<RpcServer>>,
    auth: Option<BasicAuth>,
) -> impl Filter<Extract = (HttpResponse,), Error = warp::Rejection> + Clone + use<> {
    build_rpc_routes(
        Arc::downgrade(server),
        Arc::new(HashSet::new()),
        Arc::new(auth),
        RpcServerConfig::default(),
    )
}

fn test_credentials() -> BasicAuth {
    BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    }
}

fn basic_header(user: &str, pass: &str) -> String {
    format!("Basic {}", Base64::encode(format!("{user}:{pass}")))
}

fn error_code(response: &Value) -> Option<i64> {
    response
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64)
}

const ACCESS_DENIED: i64 = -600;

/// `depth` arrays, one inside the other.
#[cfg(feature = "jsonrpsee-server")]
fn nested_arrays(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

mod part_1;
mod part_2;
