//! OpenAPI v3.1 specification and `/llms.txt` descriptor for `neo-rpc-server`.

use serde_json::{Value, json};

/// Runtime capability flags controlling what `/openapi.json` and `/llms.txt` advertise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiscoveryCapabilities {
    /// Whether `POST /mcp` and `/llms.txt` are mounted (also requires `feature = "mcp"`).
    pub mcp: bool,
    /// Whether non-standard `experimental_*` RPC methods are registered.
    pub experimental: bool,
    /// Whether `DeferredRelayService` (`getdeferredtransactioncount` / `senddeferredtransaction`) is active.
    pub deferred_relay: bool,
}

impl DiscoveryCapabilities {
    /// Full capability set used by standalone doc/test helpers.
    #[must_use]
    pub const fn all_compiled() -> Self {
        Self {
            mcp: cfg!(feature = "mcp"),
            experimental: true,
            deferred_relay: true,
        }
    }

    #[must_use]
    fn mcp_active(self) -> bool {
        cfg!(feature = "mcp") && self.mcp
    }
}

/// Builds the canonical OpenAPI v3.1 specification describing the node's
/// active HTTP/JSON-RPC, StateService proof, WebSocket, and optional MCP surfaces.
#[must_use]
pub fn openapi_spec(node_version: &str) -> Value {
    openapi_spec_for(node_version, DiscoveryCapabilities::all_compiled())
}

/// Builds the OpenAPI v3.1 specification tailored to the active runtime capabilities
/// so default normal nodes never advertise disabled routes or non-standard RPCs.
#[must_use]
pub fn openapi_spec_for(node_version: &str, caps: DiscoveryCapabilities) -> Value {
    let mcp_active = caps.mcp_active();
    let info_desc = if mcp_active {
        "Neo N3 JSON-RPC 2.0, StateService proofs, WebSocket event streaming, and read-only MCP gateway."
    } else {
        "Neo N3 JSON-RPC 2.0, StateService proofs, and WebSocket event streaming."
    };
    let mut rpc_desc = String::from(
        "Standard Neo N3 RPC methods (getblockcount, getblock, getrawtransaction, invokescript, getproof, verifyproof, getstate, findstates, sendrawtransaction)",
    );
    if caps.deferred_relay {
        rpc_desc.push_str(
            ", DeferredRelay escrow (getdeferredtransactioncount, senddeferredtransaction [auth])",
        );
    }
    if caps.experimental {
        rpc_desc.push_str(
            ", and extensions (experimental_debugtracescript, experimental_debugtracetransaction, experimental_debugtraceblock, experimental_agentsimulatetransaction [auth], experimental_getstoragewithproof, experimental_getblockapplicationlogs, experimental_getblocktransfers, experimental_getblocktransfersrange, experimental_gettransactionstatus, experimental_getfeeinfo, experimental_validaterawtransaction, experimental_getbatchnep17balances, experimental_agentpolicyregister [auth], experimental_agentpolicyrevoke [auth], experimental_agentpolicyevaluate [auth], experimental_agentpolicyaudit [auth])",
        );
    }
    rpc_desc.push('.');
    let mut spec = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "neo-rs Node API",
            "version": node_version,
            "description": info_desc
        },
        "paths": {
            "/": {
                "post": {
                    "summary": "JSON-RPC 2.0 endpoint",
                    "description": rpc_desc,
                    "responses": {
                        "200": { "description": "JSON-RPC 2.0 response envelope" }
                    }
                }
            },
            "/api/v1/height": {
                "get": {
                    "summary": "RESTful read-only chain height (delegates to getblockcount)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/version": {
                "get": {
                    "summary": "RESTful node version (delegates to getversion)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/stateheight": {
                "get": {
                    "summary": "RESTful StateService height (delegates to getstateheight)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/mempool": {
                "get": {
                    "summary": "RESTful mempool transaction hashes (delegates to getrawmempool)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/fees": {
                "get": {
                    "summary": "On-chain Policy fee parameters, ValidUntilBlock recommendation, and live mempool fee-per-byte percentiles",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/reconcile/balances": {
                "post": {
                    "summary": "Single-snapshot batch NEP-17 balance reconciliation for up to 200 addresses",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["addresses"],
                                    "properties": {
                                        "addresses": {
                                            "type": "array",
                                            "minItems": 1,
                                            "maxItems": 200,
                                            "items": { "type": "string" }
                                        }
                                    }
                                }
                            }
                        }
                    },
                    "responses": {
                        "200": { "description": "JSON-RPC 2.0 response envelope" },
                        "411": { "description": "Content-Length header required" },
                        "413": { "description": "Request body exceeds 64 KiB limit" }
                    }
                }
            },
            "/api/v1/peers": {
                "get": {
                    "summary": "RESTful connected peer count (delegates to getconnectioncount)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/committee": {
                "get": {
                    "summary": "RESTful current committee public keys (delegates to getcommittee)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/validators": {
                "get": {
                    "summary": "RESTful next-block validators (delegates to getnextblockvalidators)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/contracts/{hash}": {
                "get": {
                    "summary": "RESTful contract state lookup (delegates to getcontractstate)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/blocks/transfers": {
                "get": {
                    "summary": "Atomic HALT-only canonical NEP-17 and NEP-11 transfer scan across an inclusive block height range (up to 64 blocks) with optional comma-separated listed-asset whitelist, address, and on-chain manifest standard verification filters",
                    "parameters": [
                        { "name": "from", "in": "query", "required": true, "schema": { "type": "integer", "minimum": 0 } },
                        { "name": "to", "in": "query", "required": true, "schema": { "type": "integer", "minimum": 0 } },
                        { "name": "asset", "in": "query", "required": false, "description": "Single UInt160 or comma-separated allowlist (max 64 assets)", "schema": { "type": "string" } },
                        { "name": "address", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "verified_only", "in": "query", "required": false, "description": "When true, drop Transfer notifications from contracts that do not declare NEP-17/NEP-11 in their on-chain manifest", "schema": { "type": "boolean" } }
                    ],
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/blocks/{id}": {
                "get": {
                    "summary": "RESTful verbose block lookup by height or hash (delegates to getblock)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/blocks/{id}/applicationlogs": {
                "get": {
                    "summary": "Atomic block and transaction ApplicationLogs bundle from one snapshot pair",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/blocks/{id}/transfers": {
                "get": {
                    "summary": "Atomic HALT-only canonical NEP-17 and NEP-11 transfer events for deposit scanning (with anti-spoofing manifest standard verification)",
                    "parameters": [
                        { "name": "asset", "in": "query", "required": false, "description": "Single UInt160 or comma-separated allowlist (max 64 assets)", "schema": { "type": "string" } },
                        { "name": "address", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "verified_only", "in": "query", "required": false, "schema": { "type": "boolean" } }
                    ],
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/transactions/validate": {
                "post": {
                    "summary": "Pre-broadcast read-only withdrawal transaction validation (firewall, consensus verification, and optional VM dry-run without mutating mempool or broadcasting)",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["tx"],
                                    "properties": {
                                        "tx": { "type": "string", "description": "Base64-encoded signed Neo N3 transaction" },
                                        "simulate": { "type": "boolean", "default": true, "description": "Run read-only VM Application dry-run and verify system_fee >= gasconsumed" }
                                    }
                                }
                            }
                        }
                    },
                    "responses": {
                        "200": { "description": "JSON-RPC 2.0 response envelope with validation and dry-run result" },
                        "411": { "description": "Missing Content-Length or Transfer-Encoding rejected" },
                        "413": { "description": "Request body exceeds 192 KiB limit" }
                    }
                }
            },
            "/api/v1/transactions/{hash}": {
                "get": {
                    "summary": "RESTful verbose transaction lookup (delegates to getrawtransaction)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/transactions/{hash}/status": {
                "get": {
                    "summary": "Unified transaction lifecycle status across ledger, mempool, rejection cache, and rebroadcast tracker",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/api/v1/transactions/{hash}/receipt": {
                "get": {
                    "summary": "Read a committed transaction receipt without changing local rebroadcast tracking",
                    "description": "A confirmed receipt reports inclusion, confirmations, transaction availability and execution evidence. Check vmstate and execution_evidence separately. A null vmstate is unresolved. not_found means there is no receipt in this node's ledger and says nothing about the mempool.",
                    "parameters": [
                        { "name": "hash", "in": "path", "required": true, "schema": { "type": "string" }, "description": "Hexadecimal transaction hash (UInt256)" }
                    ],
                    "responses": {
                        "200": { "description": "JSON-RPC 2.0 envelope with a confirmed or not_found result, or an RPC error" },
                        "401": { "description": "Missing or invalid RPC credentials" }
                    }
                }
            },
            "/api/v1/applicationlog/{hash}": {
                "get": {
                    "summary": "RESTful application log lookup (delegates to getapplicationlog)",
                    "responses": { "200": { "description": "JSON-RPC 2.0 response envelope" } }
                }
            },
            "/ws": {
                "get": {
                    "summary": "WebSocket real-time subscription stream",
                    "description": "Streams block_added, transaction_added, transaction_removed, and notification events with optional from_block ring-buffer replay.",
                    "responses": {
                        "101": { "description": "Switching Protocols to WebSocket" }
                    }
                }
            },
            "/mcp": {
                "post": {
                    "summary": "Model Context Protocol (MCP) JSON-RPC 2.0 endpoint",
                    "description": "Read-only AI-Agent gateway exposing semantic chain queries (neo_get_block_count, neo_get_node_status, neo_wrap_untrusted_text, neo_format_nep17_amount, neo_decode_address_or_hash) with untrusted_onchain_data taint isolation.",
                    "responses": {
                        "200": { "description": "MCP JSON-RPC 2.0 response" }
                    }
                }
            },
            "/openapi.json": {
                "get": {
                    "summary": "OpenAPI v3.1 schema document",
                    "responses": {
                        "200": { "description": "OpenAPI JSON specification" }
                    }
                }
            },
            "/llms.txt": {
                "get": {
                    "summary": "Machine-readable LLM discovery index",
                    "responses": {
                        "200": { "description": "Plain-text capability summary" }
                    }
                }
            }
        }
    });
    if !mcp_active && let Some(paths) = spec.get_mut("paths").and_then(Value::as_object_mut) {
        paths.remove("/mcp");
        paths.remove("/llms.txt");
    }
    spec
}

/// Returns the plain-text `/llms.txt` capability guide for AI agents.
#[must_use]
pub fn llms_txt(node_version: &str) -> String {
    llms_txt_for(node_version, DiscoveryCapabilities::all_compiled())
}

/// Returns `/llms.txt` tailored to the active runtime capabilities.
#[must_use]
pub fn llms_txt_for(node_version: &str, caps: DiscoveryCapabilities) -> String {
    let mut rpc_methods = String::from(
        "`getblockcount`, `getblock`, `getstateheight`, `getproof`, `verifyproof`, `invokescript`",
    );
    if caps.deferred_relay {
        rpc_methods.push_str(", `getdeferredtransactioncount`, `senddeferredtransaction` [auth]");
    }
    if caps.experimental {
        rpc_methods.push_str(
            ", `experimental_debugtracescript`, `experimental_debugtracetransaction`, `experimental_debugtraceblock`, `experimental_agentsimulatetransaction` [auth], `experimental_getstoragewithproof`, `experimental_getblockapplicationlogs`, `experimental_getblocktransfers`, `experimental_getblocktransfersrange`, `experimental_gettransactionstatus`, `experimental_getfeeinfo`, `experimental_validaterawtransaction`, `experimental_getbatchnep17balances`, `experimental_agentpolicyregister` [auth], `experimental_agentpolicyrevoke` [auth], `experimental_agentpolicyevaluate` [auth], `experimental_agentpolicyaudit` [auth]",
        );
    }
    let mcp_line = if caps.mcp_active() {
        "- POST `/mcp` : Read-only Model Context Protocol server (`neo_get_block_count`, `neo_get_node_status`, `neo_wrap_untrusted_text`, `neo_format_nep17_amount`, `neo_decode_address_or_hash`; taint-isolated `untrusted_onchain_data` responses; zero signing tools; also available via `neo-node mcp --rpc <URL>` over `stdio`)\n"
    } else {
        ""
    };
    format!(
        "# neo-rs ({node_version})\n\
         \n\
         > High-performance Neo N3 full node compatible with official Neo C# v3.11.6.\n\
         \n\
         ## Endpoints\n\
         - POST `/` : Neo N3 JSON-RPC 2.0 ({rpc_methods})\n\
         - GET  `/api/v1/*` : Read-only RESTful gateway (`height`, `version`, `stateheight`, `mempool`, `fees`, `peers`, `committee`, `validators`, `contracts/{{hash}}`, `blocks/transfers`, `blocks/{{id}}`, `blocks/{{id}}/applicationlogs`, `blocks/{{id}}/transfers`, `transactions/{{hash}}`, `transactions/{{hash}}/status`, `transactions/{{hash}}/receipt`, `applicationlog/{{hash}}`, POST `reconcile/balances`, POST `transactions/validate`)\n\
         - GET  `/ws` : WebSocket event stream (`block_added`, `transaction_added`, `transaction_removed`, `notification`)\n\
         {mcp_line}\
         - GET  `/openapi.json` : OpenAPI v3.1 document\n\
         \n\
         ## Security Notice\n\
         On-chain strings (contract names, NFT metadata, remarks, runtime logs) are untrusted input wrapped in `untrusted_onchain_data` envelopes.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openapi_and_llms_txt_respect_runtime_capabilities() {
        let default_spec = openapi_spec_for("1.0.0", DiscoveryCapabilities::default());
        assert_eq!(default_spec["openapi"], "3.1.0");
        assert!(default_spec["paths"]["/mcp"].is_null());
        assert!(default_spec["paths"]["/llms.txt"].is_null());
        let default_desc = default_spec["paths"]["/"]["post"]["description"]
            .as_str()
            .unwrap();
        assert!(!default_desc.contains("experimental_"));
        assert!(!default_desc.contains("deferredtransaction"));
        let default_llms = llms_txt_for("1.0.0", DiscoveryCapabilities::default());
        assert!(!default_llms.contains("/mcp"));
        assert!(!default_llms.contains("experimental_"));
        assert!(!default_llms.contains("deferredtransaction"));
    }

    #[test]
    fn openapi_and_llms_txt_describe_core_endpoints() {
        let spec = openapi_spec("1.0.0");
        assert_eq!(spec["openapi"], "3.1.0");
        assert_eq!(spec["paths"]["/mcp"].is_object(), cfg!(feature = "mcp"));
        assert!(spec["paths"]["/openapi.json"].is_object());
        assert!(spec["paths"]["/api/v1/height"].is_object());
        assert!(spec["paths"]["/api/v1/committee"].is_object());
        assert!(spec["paths"]["/api/v1/validators"].is_object());
        assert!(spec["paths"]["/api/v1/contracts/{hash}"].is_object());
        assert!(spec["paths"]["/api/v1/fees"].is_object());
        assert!(spec["paths"]["/api/v1/reconcile/balances"].is_object());
        assert!(spec["paths"]["/api/v1/blocks/transfers"].is_object());
        assert!(spec["paths"]["/api/v1/blocks/{id}"].is_object());
        assert!(spec["paths"]["/api/v1/blocks/{id}/applicationlogs"].is_object());
        assert!(spec["paths"]["/api/v1/blocks/{id}/transfers"].is_object());
        assert!(spec["paths"]["/api/v1/transactions/{hash}/status"].is_object());
        assert!(spec["paths"]["/api/v1/transactions/{hash}/receipt"]["get"].is_object());
        assert!(spec["paths"]["/api/v1/transactions/validate"].is_object());
        assert!(
            spec["paths"]["/"]["post"]["description"]
                .as_str()
                .unwrap()
                .contains("experimental_validaterawtransaction")
        );
        let txt = llms_txt("1.0.0");
        assert!(txt.contains("untrusted_onchain_data"));
        assert_eq!(txt.contains("/mcp"), cfg!(feature = "mcp"));
        assert_eq!(txt.contains("neo-node mcp --rpc"), cfg!(feature = "mcp"));
        assert_eq!(txt.contains("neo_get_node_status"), cfg!(feature = "mcp"));
        assert!(txt.contains("/api/v1/*"));
        assert!(txt.contains("committee"));
        assert!(txt.contains("validators"));
        assert!(txt.contains("contracts/{hash}"));
        assert!(txt.contains("transactions/{hash}/receipt"));
        assert!(txt.contains("experimental_getstoragewithproof"));
        assert!(txt.contains("experimental_agentsimulatetransaction"));
        assert!(txt.contains("experimental_validaterawtransaction"));
        assert!(txt.contains("experimental_agentpolicyregister"));
        assert!(txt.contains("experimental_agentpolicyevaluate"));
        assert!(txt.contains("experimental_agentpolicyaudit"));
        assert!(txt.contains("experimental_debugtracescript"));
        assert!(txt.contains("experimental_debugtracetransaction"));
        assert!(txt.contains("experimental_debugtraceblock"));
        assert!(txt.contains("transaction_removed"));
        assert!(txt.contains("notification"));
    }
}
