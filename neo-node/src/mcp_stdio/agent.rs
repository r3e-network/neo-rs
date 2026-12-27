//! Stateless bridge to the node's dedicated loopback Agent MCP endpoint.
use super::{McpRequest, read_bounded_line, write_json_line};
use crate::startup::services::read_labeled_secret_file;
use anyhow::{Context, Result, ensure};
use reqwest::{
    Client, Request, Response, StatusCode, Url,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue},
};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

const MAX_REQUEST: usize = 256 * 1024;
const MAX_RESPONSE: usize = 1024 * 1024;
// Allow the node's eight-second admission wait to return its own outcome.
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct Failure(i32, &'static str);

impl Failure {
    fn response(self, id: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"error":{"code":self.0,"message":self.1}})
    }
}

const INVALID: Failure = Failure(-32600, "Invalid MCP request");
const BAD_HEADER: Failure = Failure(-32602, "Invalid MCP protocol version or tool name");
const BAD_REPLY: Failure = Failure(
    -32000,
    "Invalid agent response. Check state before retrying.",
);
const FAILED: Failure = Failure(-32000, "Agent request failed. Check state before retrying.");

fn endpoint(raw: &str) -> Result<SocketAddr> {
    // Parse the literal socket before URL normalization can turn a hostname,
    // abbreviated IPv4 address or a different path into an accepted URL.
    raw.strip_prefix("http://")
        .and_then(|s| s.strip_suffix("/mcp"))
        .filter(|s| !s.contains('%'))
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|addr| addr.ip().is_loopback() && addr.port() != 0)
        .context("--agent-url requires http://<loopback IP>:<port>/mcp")
}

fn authorization(token: &str) -> Result<HeaderValue> {
    ensure!(
        (32..=128).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()),
        "agent token must contain 32 to 128 visible ASCII characters without spaces"
    );
    let bearer = Zeroizing::new(format!("Bearer {token}"));
    let mut header = HeaderValue::from_bytes(bearer.as_bytes()).context("invalid agent token")?;
    header.set_sensitive(true);
    Ok(header)
}

struct Agent {
    client: Client,
    url: Url,
    host: HeaderValue,
    auth: HeaderValue,
}

impl Agent {
    fn new(addr: SocketAddr, auth: HeaderValue) -> Result<Self> {
        // The listener compares Host with its full socket address. URL
        // normalization and the HTTP client's default Host omit port 80.
        let authority = addr.to_string();
        let host = HeaderValue::from_bytes(authority.as_bytes())?;
        let url = Url::parse(&format!("http://{authority}/mcp"))?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_gzip()
            .build()
            .context("failed to build agent HTTP client")?;
        Ok(Self {
            client,
            url,
            host,
            auth,
        })
    }

    fn request(&self, req: &McpRequest, body: Vec<u8>) -> Result<Request, Failure> {
        let mut post = self
            .client
            .post(self.url.clone())
            .header(HOST, self.host.clone())
            .header(AUTHORIZATION, self.auth.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(body);
        if let Some(version) = req.params["_meta"].get("io.modelcontextprotocol/protocolVersion") {
            let version = header_text(version)?;
            post = post.header("mcp-protocol-version", version);
            if version == "2026-07-28" {
                post = post.header("mcp-method", req.method.as_str());
                if req.method == "tools/call" {
                    post = post.header("mcp-name", header_text(&req.params["name"])?);
                }
            }
        }
        post.build().map_err(|_| BAD_HEADER)
    }

    async fn forward(&self, req: &McpRequest, body: Vec<u8>) -> Result<Value, Failure> {
        let request = self.request(req, body)?;
        receive(self.client.execute(request), req.id.as_ref()).await
    }
}

fn header_text(value: &Value) -> Result<&str, Failure> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(BAD_HEADER)
}

// Mirror the local endpoint's negotiation errors without relaying any
// free-form HTTP error details. Only the version dates are machine input.
fn protocol_error(status: StatusCode, reply: &Value) -> Result<Value, Failure> {
    let code = reply["error"]["code"].as_i64().ok_or(BAD_REPLY)?;
    let message = match (status, code) {
        (StatusCode::BAD_REQUEST, -32020) => "MCP header and request metadata mismatch",
        (StatusCode::BAD_REQUEST, -32022) => "Unsupported protocol version",
        (StatusCode::NOT_FOUND, -32601) => "method not found",
        _ => return Err(FAILED),
    };
    let mut out = json!({"jsonrpc":"2.0","id":reply["id"],"error":{"code":code,"message":message}});
    if code == -32022 {
        let versions = reply["error"]["data"]["supported"]
            .as_array()
            .ok_or(BAD_REPLY)?;
        if !(1..=32).contains(&versions.len())
            || !versions.iter().all(|v| {
                v.as_str()
                    .is_some_and(|s| s.len() == 10 && s.parse::<chrono::NaiveDate>().is_ok())
            })
        {
            return Err(BAD_REPLY);
        }
        out["error"]["data"] = json!({"supported":versions});
    }
    Ok(out)
}

// Cover connection, headers and the full streamed body with one deadline.
// A failure never triggers a second request.
async fn receive(
    response: impl Future<Output = reqwest::Result<Response>>,
    id: Option<&Value>,
) -> Result<Value, Failure> {
    tokio::time::timeout(TIMEOUT, async {
        let mut response = response.await.map_err(|_| FAILED)?;
        let status = response.status();
        match status {
            StatusCode::ACCEPTED if id.is_none() => return Ok(Value::Null),
            StatusCode::OK | StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND if id.is_some() => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(Failure(-32001, "Agent access denied"));
            }
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(Failure(-32000, "Agent rate limit reached"));
            }
            _ => return Err(FAILED),
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            return Err(BAD_REPLY);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| FAILED)? {
            if chunk.len() > MAX_RESPONSE - bytes.len() {
                return Err(BAD_REPLY);
            }
            bytes.extend_from_slice(&chunk);
        }
        let reply: Value = serde_json::from_slice(&bytes).map_err(|_| BAD_REPLY)?;
        let valid_payload = match (reply.get("result"), reply.get("error")) {
            (Some(result), None) => result.is_object(),
            (None, Some(error)) => error["code"].is_i64() && error["message"].is_string(),
            _ => false,
        };
        if reply["jsonrpc"] != "2.0"
            || reply.get("id") != id
            || reply.get("method").is_some()
            || !valid_payload
        {
            return Err(BAD_REPLY);
        }
        if status != StatusCode::OK {
            return protocol_error(status, &reply);
        }
        Ok(reply)
    })
    .await
    .map_err(|_| Failure(-32000, "Agent timed out. Check state before retrying."))?
}

fn serve_lines(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    mut forward: impl FnMut(&McpRequest, Vec<u8>) -> Result<Value, Failure>,
) -> Result<()> {
    while let Some((mut raw, oversized)) = read_bounded_line(reader, MAX_REQUEST + 2)? {
        // Both LF and CRLF delimiters are outside the HTTP body budget.
        if raw.last() == Some(&b'\n') {
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
        }
        if oversized || raw.len() > MAX_REQUEST {
            let err = Failure(-32600, "Agent request exceeds 256 KiB");
            write_json_line(writer, &err.response(Value::Null))?;
            continue;
        }
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let req: McpRequest = match serde_json::from_slice(&raw) {
            Ok(req) => req,
            Err(e) => {
                let err = if e.is_data() {
                    INVALID
                } else {
                    Failure(-32700, "Malformed JSON")
                };
                write_json_line(writer, &err.response(Value::Null))?;
                continue;
            }
        };
        let valid = req.jsonrpc == "2.0" && (req.params.is_object() || req.params.is_null());
        let Some(id) = req.id.as_ref() else {
            // No id means no stdout response, including on transport failures.
            // Never execute a tool without a client waiting for its outcome.
            if valid && req.method == "notifications/initialized" {
                let _ = forward(&req, raw);
            }
            continue;
        };
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            write_json_line(writer, &INVALID.response(Value::Null))?;
            continue;
        }
        let result = match req.method.as_str() {
            _ if !valid => Err(INVALID),
            "initialize" | "server/discover" | "ping" | "tools/list" | "tools/call" => {
                forward(&req, raw)
            }
            _ => Err(Failure(-32601, "Method not found")),
        };
        let reply = result.unwrap_or_else(|err| err.response(id.clone()));
        write_json_line(writer, &reply)?;
    }
    Ok(())
}

/// Forward newline-delimited MCP to one explicit local node. No Web login or
/// node RPC credential is needed or forwarded.
pub(crate) async fn run_agent_stdio(agent_url: &str, token_file: &Path) -> Result<()> {
    let addr = endpoint(agent_url)?;
    let auth = authorization(&read_labeled_secret_file(token_file, "agent token")?)?;
    let agent = Agent::new(addr, auth)?;
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        serve_lines(
            &mut std::io::stdin().lock(),
            &mut std::io::stdout().lock(),
            |req, body| handle.block_on(agent.forward(req, body)),
        )
    })
    .await
    .context("Agent MCP stdio task panicked")?
}
