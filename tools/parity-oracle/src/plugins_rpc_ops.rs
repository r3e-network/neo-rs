//! `ApplicationLogs` + `TokensTracker` plugin RPC differential handler.

use crate::rpc_ops::build_blocks_from_req;
use crate::build_settings;
use neo_rpc_server::application_logs::{ApplicationLogsService, ApplicationLogsSettings};
use neo_rpc_server::tokens_tracker::{TokensTracker, TokensTrackerService, TokensTrackerSettings};
use neo_rpc_server::{RpcServer, RpcServerApplicationLogs, RpcServerConfig, RpcServerTokensTracker};
use neo_storage::persistence::Store;
use neo_storage::persistence::providers::MemoryStore;
use neo_system::ExecutionMode;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::runtime::Runtime;

pub(crate) fn handle_plugins_rpc_batch(req: &Value, rt: &Runtime) -> Value {
    let hardfork = req
        .get("hardfork")
        .and_then(Value::as_str)
        .unwrap_or("huyao");
    let (settings, _) = match build_settings(hardfork) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    let _guard = rt.enter();
    let system = match neo_system::NeoSystem::new_with_state_service_deferring_genesis(
        settings.clone(),
        None,
        None,
        None,
    ) {
        Ok(s) => s,
        Err(e) => return json!({ "harness_error": format!("NeoSystem deferring genesis: {e}") }),
    };

    let logs_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let logs_settings = ApplicationLogsSettings {
        network: settings.network,
        max_stack_size: 65_535,
        debug: false,
        ..ApplicationLogsSettings::default()
    };
    let logs_service = Arc::new(ApplicationLogsService::new(logs_settings, logs_store));
    if let Err(e) = system.add_service::<ApplicationLogsService, _>(Arc::clone(&logs_service)) {
        let _ = rt.block_on(system.shutdown());
        return json!({ "harness_error": format!("add ApplicationLogsService: {e}") });
    }
    let _ = system.register_committing_handler(
        Arc::clone(&logs_service) as Arc<dyn neo_system::events::handlers::CommittingHandler + Send + Sync>,
    );
    let _ = system.register_committed_handler(
        Arc::clone(&logs_service) as Arc<dyn neo_system::events::handlers::CommittedHandler + Send + Sync>,
    );

    let tokens_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let tokens_settings = TokensTrackerSettings {
        network: settings.network,
        enabled_trackers: vec!["NEP-17".to_string(), "NEP-11".to_string()],
        track_history: true,
        max_results: 1000,
        ..TokensTrackerSettings::default()
    };
    let tracker = Arc::new(TokensTracker::new(
        tokens_settings.clone(),
        Arc::clone(&tokens_store),
        Arc::clone(&system),
    ));
    let _ = system.register_committing_handler(
        Arc::clone(&tracker) as Arc<dyn neo_system::events::handlers::CommittingHandler + Send + Sync>,
    );
    let _ = system.register_committed_handler(
        Arc::clone(&tracker) as Arc<dyn neo_system::events::handlers::CommittedHandler + Send + Sync>,
    );
    let tokens_service = Arc::new(TokensTrackerService::new(tokens_settings, tokens_store));
    if let Err(e) = system.add_service::<TokensTrackerService, _>(Arc::clone(&tokens_service)) {
        let _ = rt.block_on(system.shutdown());
        return json!({ "harness_error": format!("add TokensTrackerService: {e}") });
    }

    if let Err(e) = system.persist_genesis_if_absent() {
        let _ = rt.block_on(system.shutdown());
        return json!({ "harness_error": format!("persist_genesis_if_absent: {e}") });
    }

    let genesis_hash = system.genesis_block().hash();
    let mut per_block_json = vec![json!({
        "index": 0,
        "hash": genesis_hash.to_string(),
    })];

    let built_blocks = match build_blocks_from_req(req, genesis_hash, &settings) {
        Ok(b) => b,
        Err(e) => {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": e });
        }
    };
    for (pb, eb) in built_blocks {
        let h = pb.index();
        let b_hash = pb.hash().to_string();
        if let Err(e) = system.persist_block_with_execution_mode(eb, ExecutionMode::Auto) {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": format!("persist_block {h}: {e}") });
        }
        per_block_json.push(json!({
            "index": h,
            "hash": b_hash,
        }));
    }

    let mut rpc_config = RpcServerConfig {
        network: settings.network,
        max_gas_invoke: 20_000_000_000,
        ..RpcServerConfig::default()
    };
    rpc_config.max_requests_per_second = 0;

    let mut server = RpcServer::new(Arc::clone(&system), rpc_config);
    server.register_handlers(RpcServerApplicationLogs::register_handlers());
    server.register_handlers(RpcServerTokensTracker::register_handlers());

    let mut responses = Vec::new();
    if let Some(calls) = req.get("calls").and_then(Value::as_array) {
        for (idx, call) in calls.iter().enumerate() {
            let method = call.get("method").and_then(Value::as_str).unwrap_or("");
            let params: Vec<Value> = call
                .get("params")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            responses.push(server.dispatch_jsonrpc_call(Some(json!(idx + 1)), method, &params));
        }
    }

    server.dispose();
    if let Err(e) = rt.block_on(system.shutdown()) {
        return json!({ "harness_error": format!("NeoSystem shutdown: {e}") });
    }
    json!({
        "per_block": per_block_json,
        "responses": responses,
    })
}
