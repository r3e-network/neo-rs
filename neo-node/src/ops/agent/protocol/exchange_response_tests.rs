use super::*;
use axum::body::Body;
use neo_rpc_server::admin::api::AgentAccess;

const RANGE: &str = "neo_get_block_transfers_range";
const OTHER: &str = "neo_get_node_status";

struct Page {
    access: AgentAccess,
    value: Value,
}

impl Tools for Page {
    fn access(&self) -> &AgentAccess {
        &self.access
    }

    fn catalog(&self, _: AgentScope) -> Result<Vec<Value>, &'static str> {
        Ok(vec![json!({"name":RANGE}), json!({"name":OTHER})])
    }

    async fn call(&self, _: AgentScope, _: &str, _: Value) -> Result<Value, Value> {
        Ok(self.value.clone())
    }
}

// Size the final response, including the twice-escaped text and request ID.
// The page alone still fits the exchange serializer's budget in both cases.
async fn dispatch(name: &str, id: Value, modern: bool, extra: usize) -> (usize, Value) {
    let mut page = json!({"blocks":["\\\"",""]});
    let mut result = json!({"isError":false,"content":[{"type":"text","text":page.to_string()}]});
    if modern {
        result["resultType"] = json!("complete");
    }
    let overhead = json!({"id":id,"jsonrpc":"2.0","result":result})
        .to_string()
        .len();
    page["blocks"][1] = json!("x".repeat(MAX_RESPONSE + extra - overhead));
    assert!(json!(page.to_string()).to_string().len() < MAX_RESPONSE);

    let token = "r".repeat(32);
    let endpoint = Endpoint {
        server: Arc::new(Page {
            access: AgentAccess::new(Default::default(), &token, None, None).unwrap(),
            value: page,
        }),
        slots: Arc::new(tokio::sync::Semaphore::new(1)),
        host: "127.0.0.1:49342".to_owned(),
    };
    let mut request = axum::http::Request::post("/mcp")
        .header("host", endpoint.host.as_str())
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json");
    let mut params = json!({"name":name,"arguments":{}});
    if modern {
        request = request
            .header(VERSION_HEADER, MODERN)
            .header("mcp-method", "tools/call")
            .header("mcp-name", name);
        params["_meta"] = json!({(VERSION_KEY):MODERN,
            "io.modelcontextprotocol/clientInfo":{}, "io.modelcontextprotocol/clientCapabilities":{}});
    }
    let body = json!({"id":id,"jsonrpc":"2.0","method":"tools/call","params":params});
    let response = endpoint
        .dispatch(request.body(Body::from(body.to_string())).unwrap())
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), MAX_RESPONSE).await.unwrap();
    let reply: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["id"], id);
    assert_eq!(reply["jsonrpc"], "2.0");
    (bytes.len(), reply)
}

#[tokio::test]
async fn exchange_limit_preserves_the_complete_page_and_request_id() {
    for (id, modern) in [(json!(17), false), (json!("\n".repeat(512)), true)] {
        let (size, reply) = dispatch(RANGE, id, modern, 0).await;
        assert_eq!(size, MAX_RESPONSE);
        let result = &reply["result"];
        assert_eq!(result["isError"], false);
        assert!(result.get("structuredContent").is_none());
        let page: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(page["blocks"][1].as_str().unwrap().len() > MAX_RESPONSE / 2);
    }
}

#[tokio::test]
async fn exchange_envelope_overflow_reports_a_tool_error_not_busy() {
    for (id, modern) in [(json!(17), false), (json!("\n".repeat(512)), true)] {
        let (size, reply) = dispatch(RANGE, id, modern, 1).await;
        assert!(size < MAX_RESPONSE);
        assert!(reply.get("error").is_none(), "{reply}");
        let result = &reply["result"];
        assert_eq!(result["isError"], true);
        assert_eq!(
            result.get("resultType").and_then(Value::as_str),
            modern.then_some("complete")
        );
        let error: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(error["rpc_code"], -32050);
        assert_eq!(error["reason"], "result_too_large");
        assert_eq!(result["structuredContent"], error);
    }
}

#[tokio::test]
async fn oversized_non_exchange_result_keeps_the_jsonrpc_error() {
    let (_, reply) = dispatch(OTHER, json!("3"), true, 1).await;
    assert_eq!(reply["error"]["code"], -32000);
    assert!(reply.get("result").is_none());
}
