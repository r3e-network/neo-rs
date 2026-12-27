//! Stateless MCP over HTTP. Only POST is served. No sessions, GET streams,
//! proxy headers, browser origins, client callbacks or open RPC dispatch.
use super::Tools;
use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use neo_cryptography::Base64;
use neo_rpc_server::{
    admin::api::{AgentDenied, AgentScope},
    mcp::McpRequest,
};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, time::Duration};

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
const VERSIONS: [&str; 5] = [MODERN, LEGACY, "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_HEADER: &str = "mcp-protocol-version";
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const MAX_REQUEST: usize = 256 * 1024;
const MAX_RESPONSE: usize = 1024 * 1024;

struct Endpoint<S> {
    server: Arc<S>,
    slots: Arc<tokio::sync::Semaphore>,
    host: String,
}

pub(super) fn router<S: Tools>(server: S, bind: SocketAddr) -> Router {
    Router::new()
        .route("/mcp", post(handle::<S>))
        .with_state(Arc::new(Endpoint {
            server: Arc::new(server),
            slots: Arc::new(tokio::sync::Semaphore::new(4)),
            host: bind.to_string(),
        }))
}

fn one<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn limited(wait: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, wait.max(1).to_string())],
    )
        .into_response()
}

async fn handle<S: Tools>(State(endpoint): State<Arc<Endpoint<S>>>, req: Request) -> Response {
    let mut response = endpoint.dispatch(req).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Local HTTP/1 clients may write the JSON after their headers. Closing the
/// connection with that write pending can hide the rejection behind a reset.
/// Discard only a bounded, already announced body. Never invite a new upload,
/// parse a rejected payload or tie up an Agent worker while doing so.
async fn reject(req: Request, response: impl IntoResponse) -> Response {
    use http_body_util::{BodyExt, Limited};

    let length =
        one(req.headers(), header::CONTENT_LENGTH.as_str()).and_then(|v| v.parse::<usize>().ok());
    if let Some(length @ 1..=MAX_REQUEST) = length
        && !req.headers().contains_key(header::EXPECT)
    {
        let mut body = Limited::new(req.into_body(), length);
        let _ = tokio::time::timeout(Duration::from_millis(250), async {
            while let Some(Ok(_)) = body.frame().await {}
        })
        .await;
    }
    response.into_response()
}

impl<S: Tools> Endpoint<S> {
    async fn dispatch(&self, req: Request) -> Response {
        let headers = req.headers();
        if one(headers, "host") != Some(self.host.as_str())
            || headers.contains_key(header::ORIGIN)
            || headers.contains_key(header::COOKIE)
            || headers.contains_key("forwarded")
            || headers.contains_key("x-forwarded-for")
        {
            return reject(req, StatusCode::FORBIDDEN).await;
        }
        let presented = one(headers, "authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        let scope = match self.server.access().authorize(presented) {
            Ok(scope) => scope,
            Err(AgentDenied::Limited(wait)) => return reject(req, limited(wait)).await,
            Err(AgentDenied::Forbidden) => return reject(req, StatusCode::FORBIDDEN).await,
            Err(AgentDenied::Unauthorized) => {
                let response = (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, "Bearer")],
                );
                return reject(req, response).await;
            }
        };
        if !one(headers, "content-type").is_some_and(|v| {
            v.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/json")
        }) || headers.contains_key(header::CONTENT_ENCODING)
        {
            return reject(req, StatusCode::UNSUPPORTED_MEDIA_TYPE).await;
        }
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            return reject(req, limited(1)).await;
        };
        let (head, body) = req.into_parts();
        let bytes =
            match tokio::time::timeout(Duration::from_secs(5), to_bytes(body, MAX_REQUEST)).await {
                Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
                Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
                Ok(Ok(bytes)) => bytes,
            };
        let request = match serde_json::from_slice::<McpRequest>(&bytes) {
            Ok(value) if valid(&value) => value,
            Err(e) if e.is_syntax() || e.is_eof() => {
                return error(
                    StatusCode::BAD_REQUEST,
                    &Value::Null,
                    -32700,
                    "invalid JSON",
                );
            }
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    &Value::Null,
                    -32600,
                    "invalid MCP request",
                );
            }
        };
        if !self.server.access().allows(scope) {
            return StatusCode::FORBIDDEN.into_response();
        }
        let id = request.id.as_ref().unwrap_or(&Value::Null);
        let modern = match protocol(&head.headers, &request) {
            Ok(modern) => modern,
            Err(-32022) => {
                return wire(
                    StatusCode::BAD_REQUEST,
                    id,
                    json!({"error":{
                        "code":-32022, "message":"Unsupported protocol version", "data":{"supported":VERSIONS}
                    }}),
                );
            }
            Err(code) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    id,
                    code,
                    "MCP header and request metadata mismatch",
                );
            }
        };
        if request.id.is_none() {
            return if request.method == "notifications/initialized" {
                StatusCode::ACCEPTED.into_response()
            } else {
                StatusCode::BAD_REQUEST.into_response()
            };
        }
        let info = json!({"name":"neo-node-agent","version":env!("CARGO_PKG_VERSION"),
            "readOnly":scope == AgentScope::Read});
        let mut successful_tool = None;
        let result = match request.method.as_str() {
            "ping" => json!({}),
            "initialize" if !modern => {
                let version = request.params["protocolVersion"]
                    .as_str()
                    .filter(|v| VERSIONS[1..].contains(v))
                    .unwrap_or(LEGACY);
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":info})
            }
            "server/discover" => json!({"resultType":"complete","supportedVersions":VERSIONS,
                "capabilities":{"tools":{}},"_meta":{"io.modelcontextprotocol/serverInfo":info}}),
            "tools/list" => {
                let Ok(tools) = self.server.catalog(scope) else {
                    return limited(1);
                };
                // Catalogs depend on both the credential and live policy.
                // MCP 2026-07-28 requires cache metadata even for a zero TTL.
                if modern {
                    json!({"tools":tools, "cacheScope":"private", "ttlMs":0})
                } else {
                    json!({"tools":tools})
                }
            }
            "tools/call" => {
                let name = request.params["name"].as_str().unwrap_or_default();
                match self.server.available(scope, name) {
                    None => return limited(1),
                    Some(false) => {
                        return error(StatusCode::OK, id, -32602, "unknown or unavailable tool");
                    }
                    Some(true) => {}
                }
                let args = request
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !args
                    .as_object()
                    .is_some_and(|map| map.values().all(|v| !v.is_null()))
                {
                    return error(
                        StatusCode::OK,
                        id,
                        -32602,
                        "tool arguments must be an object without null values",
                    );
                }

                // A client disconnect cannot free capacity while a blocking
                // query, local admission check or its audit is still running.
                let operation = name.to_owned();
                let server = self.server.clone();
                let call = tokio::spawn(async move {
                    let _guard = permit;
                    server.call(scope, &operation, args).await
                });
                let (failed, value) = match call.await {
                    Ok(Ok(val)) => (false, val),
                    Ok(Err(err)) => (true, err),
                    Err(_) => {
                        return error(
                            StatusCode::OK,
                            id,
                            -32603,
                            "outcome unknown, check node state before retrying",
                        );
                    }
                };
                successful_tool = (!failed).then_some(name);
                tool_result(failed, value)
            }
            _ => {
                return error(
                    if modern {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::OK
                    },
                    id,
                    -32601,
                    "method not found",
                );
            }
        };
        let encode = |mut result: Value| {
            if modern && request.method != "ping" {
                result["resultType"] = json!("complete");
            }
            envelope(id, json!({"result":result}))
        };
        let mut output = encode(result);
        // A page can fit the exchange budget until the request ID and MCP
        // metadata are included. Keep the same diagnostic at either limit.
        if output.len() > MAX_RESPONSE
            && successful_tool.is_some_and(super::agent_exchange::is_exchange_tool)
        {
            let error = super::exchange_failure(super::agent_exchange::RESULT_TOO_LARGE);
            output = encode(tool_result(true, error));
        }
        wire_body(StatusCode::OK, id, output)
    }
}

fn tool_result(failed: bool, value: Value) -> Value {
    let text = value.to_string();
    let mut body = json!({"isError":failed,"content":[{"type":"text","text":text}]});
    // Preserve text and the structured object for small results
    // without copying a large page twice on the wire.
    if value.is_object() && text.len() <= MAX_RESPONSE / 4 {
        body["structuredContent"] = value;
    }
    body
}

fn valid(r: &McpRequest) -> bool {
    r.jsonrpc == "2.0"
        && (r.params.is_object() || r.params.is_null())
        && r.id.as_ref().is_none_or(|id| {
            id.is_i64() || id.is_u64() || id.as_str().is_some_and(|v| v.len() <= 512)
        })
}

fn name_matches(header: &str, name: &str) -> bool {
    if let Some(encoded) = header
        .strip_prefix("=?base64?")
        .and_then(|s| s.strip_suffix("?="))
    {
        Base64::decode(encoded).is_ok_and(|b| b == name.as_bytes())
    } else {
        header == name
    }
}

fn protocol(headers: &HeaderMap, request: &McpRequest) -> Result<bool, i32> {
    const MISMATCH: i32 = -32020;
    let version = one(headers, VERSION_HEADER);
    let meta = &request.params["_meta"];
    let declared = meta[VERSION_KEY].as_str();
    if (headers.contains_key(VERSION_HEADER) && version.is_none())
        || (meta.get(VERSION_KEY).is_some() && (declared.is_none() || declared != version))
    {
        return Err(MISMATCH);
    }
    if version.is_some_and(|v| !VERSIONS.contains(&v)) {
        return Err(-32022);
    }
    if version != Some(MODERN) {
        return Ok(false);
    }
    if version != declared
        || one(headers, "mcp-method") != Some(request.method.as_str())
        || !meta["io.modelcontextprotocol/clientInfo"].is_object()
        || !meta["io.modelcontextprotocol/clientCapabilities"].is_object()
    {
        return Err(MISMATCH);
    }
    if request.method == "tools/call"
        && !one(headers, "mcp-name")
            .zip(request.params["name"].as_str())
            .is_some_and(|(h, n)| name_matches(h, n))
    {
        return Err(MISMATCH);
    }
    Ok(true)
}

fn error(status: StatusCode, id: &Value, code: i32, message: &str) -> Response {
    wire(status, id, json!({"error":{"code":code,"message":message}}))
}

fn envelope(id: &Value, mut reply: Value) -> String {
    reply["jsonrpc"] = json!("2.0");
    reply["id"] = id.clone();
    reply.to_string()
}

fn wire(status: StatusCode, id: &Value, reply: Value) -> Response {
    wire_body(status, id, envelope(id, reply))
}

fn wire_body(status: StatusCode, id: &Value, mut output: String) -> Response {
    if output.len() > MAX_RESPONSE {
        output = json!({"jsonrpc":"2.0","id":id,"error":{
            "code":-32000,"message":"result exceeds 1 MiB, narrow the query"
        }})
        .to_string();
    }
    (status, [(header::CONTENT_TYPE, "application/json")], output).into_response()
}

#[cfg(test)]
mod denial_tests;
#[cfg(test)]
mod exchange_response_tests;
