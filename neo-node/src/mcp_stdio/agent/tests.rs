use super::*;
use std::future::ready;
use std::io::Cursor;

const LOOPBACK: &str = "http://127.0.0.1:49342/mcp";

#[test]
fn endpoint_requires_a_literal_loopback_socket_and_exact_path() {
    for valid in [LOOPBACK, "http://127.0.0.2:1/mcp", "http://[::1]:65535/mcp"] {
        assert_eq!(format!("http://{}/mcp", endpoint(valid).unwrap()), valid);
    }
    for invalid in [
        "https://127.0.0.1:49342/mcp",
        "http://localhost:49342/mcp",
        "http://127.1:49342/mcp",
        "http://0.0.0.0:49342/mcp",
        "http://[::]:49342/mcp",
        "http://[::1%1]:49342/mcp",
        "http://127.0.0.1:0/mcp",
        "http://127.0.0.1/mcp",
        "http://user@127.0.0.1:49342/mcp",
        "http://127.0.0.1:49342/./mcp",
        "http://127.0.0.1:49342/mcp?x=1",
        "http://127.0.0.1:49342/mcp#fragment",
    ] {
        assert!(endpoint(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn host_includes_the_explicit_loopback_port_even_on_http_default() {
    let msg = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
    let parsed = serde_json::from_value(msg.clone()).unwrap();
    let auth = authorization(&"a".repeat(32)).unwrap();
    for authority in ["127.0.0.1:80", "[::1]:80", "127.0.0.1:49342", "[::1]:65535"] {
        let addr = endpoint(&format!("http://{authority}/mcp")).unwrap();
        let request = Agent::new(addr, auth.clone())
            .unwrap()
            .request(&parsed, serde_json::to_vec(&msg).unwrap())
            .unwrap();
        assert_eq!(
            request.headers().get("host").and_then(|v| v.to_str().ok()),
            Some(authority)
        );
        assert_eq!(request.url().port_or_known_default(), Some(addr.port()));
    }
}

#[test]
fn token_bounds_and_mcp_headers() {
    let token = "a".repeat(32);
    assert!(authorization(&"!".repeat(128)).is_ok());
    for invalid in [
        "x".repeat(31),
        "x".repeat(129),
        format!("{token} "),
        format!("{token}é"),
    ] {
        assert!(
            !authorization(&invalid)
                .unwrap_err()
                .to_string()
                .contains(&invalid)
        );
    }

    let agent = Agent::new(endpoint(LOOPBACK).unwrap(), authorization(&token).unwrap()).unwrap();
    let mut msg = json!({
        "jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"neo_get_node_status","arguments":{}}
    });
    let build = |msg: &Value| {
        agent.request(
            &serde_json::from_value(msg.clone()).unwrap(),
            serde_json::to_vec(msg).unwrap(),
        )
    };
    let legacy = build(&msg).unwrap();
    assert_eq!(legacy.method(), reqwest::Method::POST);
    assert_eq!(legacy.url().as_str(), LOOPBACK);
    assert_eq!(legacy.headers()[CONTENT_TYPE], "application/json");
    assert_eq!(
        legacy.headers()[ACCEPT],
        "application/json, text/event-stream"
    );
    assert!(legacy.headers()[AUTHORIZATION].is_sensitive());
    assert_eq!(
        legacy.headers()[AUTHORIZATION].to_str().unwrap(),
        format!("Bearer {token}")
    );
    assert!(!legacy.headers().contains_key("mcp-protocol-version"));
    assert!(legacy.headers().get("mcp-session-id").is_none());

    let key = "io.modelcontextprotocol/protocolVersion";
    msg["params"]["_meta"][key] = json!("2026-07-28");
    let call = build(&msg).unwrap();
    assert_eq!(call.headers()["mcp-protocol-version"], "2026-07-28");
    assert_eq!(call.headers()["mcp-method"], "tools/call");
    assert_eq!(call.headers()["mcp-name"], "neo_get_node_status");
    assert_eq!(
        call.body().unwrap().as_bytes().unwrap(),
        serde_json::to_vec(&msg).unwrap()
    );
    msg["params"]["_meta"][key] = json!("2025-11-25");
    assert_eq!(
        build(&msg).unwrap().headers()["mcp-protocol-version"],
        "2025-11-25"
    );
    msg["params"]["_meta"][key] = json!(42);
    assert!(build(&msg).is_err());
}

#[test]
fn only_supported_calls_are_forwarded_once_and_notifications_stay_silent() {
    let raw = concat!(
        "bad JSON\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\"}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"id\":null}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"id\":1.25}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"other\",\"id\":4}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"id\":\"1\"}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"server/discover\",\"id\":2}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":0}"
    );
    let mut calls = Vec::new();
    let mut out = Vec::new();
    serve_lines(&mut Cursor::new(raw), &mut out, |req, _| {
        calls.push(req.method.clone());
        if req.method == "tools/call" || req.id.is_none() {
            return Err(FAILED);
        }
        Ok(json!({"jsonrpc":"2.0","id":req.id,"result":{}}))
    })
    .unwrap();
    assert_eq!(
        calls,
        [
            "notifications/initialized",
            "tools/call",
            "server/discover",
            "ping"
        ]
    );
    let rows = output_lines(&out);
    assert_eq!(rows.len(), 7);
    for (row, code) in rows.iter().zip([-32700, -32600, -32600, -32601, -32000]) {
        assert_eq!(row["error"]["code"], code);
    }
    assert_eq!(rows[4]["id"], "1");
    assert_eq!(rows[5]["id"], 2);
    assert_eq!(rows[6]["id"], 0);
}

#[test]
fn request_bound_excludes_the_line_ending_and_recovers_after_overflow() {
    let mut body = br#"{"jsonrpc":"2.0","method":"tools/list","id":7}"#.to_vec();
    body.resize(MAX_REQUEST, b' ');
    let input = [body.as_slice(), b" \r\n", &body, b"\r\n"].concat();
    let mut calls = 0;
    let mut out = Vec::new();
    serve_lines(&mut Cursor::new(input), &mut out, |_, raw| {
        assert_eq!(raw, body);
        calls += 1;
        Ok(json!({"jsonrpc":"2.0","id":7,"result":{}}))
    })
    .unwrap();
    assert_eq!(calls, 1);
    let rows = output_lines(&out);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["error"]["code"], -32600);
    assert_eq!(rows[1]["id"], 7);
}

fn output_lines(out: &[u8]) -> Vec<Value> {
    std::str::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn response(status: StatusCode, body: impl Into<reqwest::Body>) -> reqwest::Result<Response> {
    let body: reqwest::Body = body.into();
    Ok(axum::http::Response::builder()
        .status(status)
        .body(body)
        .unwrap()
        .into())
}

#[tokio::test]
async fn one_matching_response_or_an_empty_notification_ack() {
    let id = json!("7");
    for reply in [
        json!({"jsonrpc":"2.0","id":"7","result":{"tools":[]}}),
        json!({"jsonrpc":"2.0","id":"7","error":{"code":-32602,"message":"bad input"}}),
    ] {
        assert_eq!(
            receive(
                ready(response(StatusCode::OK, reply.to_string())),
                Some(&id)
            )
            .await
            .unwrap(),
            reply
        );
    }
    for invalid in [
        "not JSON",
        r#"{"jsonrpc":"2.0","id":7,"result":{}}"#,
        r#"{"jsonrpc":"1.0","id":"7","result":{}}"#,
        r#"{"jsonrpc":"2.0","id":"7","result":{},"error":null}"#,
        r#"{"jsonrpc":"2.0","id":"7","error":{"code":-1}}"#,
        r#"{"jsonrpc":"2.0","id":"7","result":{}}{}"#,
    ] {
        assert!(
            receive(ready(response(StatusCode::OK, invalid)), Some(&id))
                .await
                .is_err()
        );
    }
    for status in [
        StatusCode::ACCEPTED,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::BAD_GATEWAY,
    ] {
        let err = receive(ready(response(status, "private detail")), Some(&id))
            .await
            .unwrap_err();
        assert!(
            !err.response(id.clone())
                .to_string()
                .contains("private detail")
        );
    }
    assert!(
        receive(ready(response(StatusCode::ACCEPTED, "")), None)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn only_matching_agent_protocol_errors_survive_http_failure() {
    let id = json!("discover");
    let versions = json!(["2026-07-28", "2025-11-25"]);
    let error = |code: i32| {
        json!({
            "jsonrpc":"2.0", "id":id, "detail":"private",
            "error":{"code":code,"message":"private","data":{"supported":versions,"detail":"private"}}
        })
    };
    for (status, code) in [
        (StatusCode::BAD_REQUEST, -32020),
        (StatusCode::BAD_REQUEST, -32022),
        (StatusCode::NOT_FOUND, -32601),
    ] {
        let reply = receive(ready(response(status, error(code).to_string())), Some(&id))
            .await
            .unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"]["code"], code);
        assert!(!reply.to_string().contains("private"));
        if code == -32022 {
            assert_eq!(reply["error"]["data"], json!({"supported":versions}));
        } else {
            assert!(reply["error"].get("data").is_none());
        }
    }
    let mut mismatched = error(-32020);
    mismatched["id"] = json!("previous");
    let mut bad_versions = error(-32022);
    bad_versions["error"]["data"]["supported"] = json!(["private"]);
    for (status, body) in [
        (StatusCode::BAD_REQUEST, mismatched),
        (StatusCode::BAD_REQUEST, bad_versions),
        (StatusCode::BAD_REQUEST, error(-32601)),
        (StatusCode::NOT_FOUND, error(-32022)),
        (StatusCode::FORBIDDEN, error(-32020)),
        (
            StatusCode::NOT_FOUND,
            json!({"jsonrpc":"2.0","id":id,"result":{}}),
        ),
    ] {
        assert!(
            receive(ready(response(status, body.to_string())), Some(&id))
                .await
                .is_err()
        );
    }
    let mut oversized = error(-32020).to_string();
    oversized.push_str(&" ".repeat(MAX_RESPONSE));
    assert!(
        receive(
            ready(response(StatusCode::BAD_REQUEST, oversized)),
            Some(&id)
        )
        .await
        .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn response_budget_covers_all_chunks_and_the_complete_request() {
    let id = json!(3);
    let mut body = br#"{"jsonrpc":"2.0","id":3,"result":{}}"#.to_vec();
    body.resize(MAX_RESPONSE, b' ');
    assert!(
        receive(ready(response(StatusCode::OK, body.clone())), Some(&id))
            .await
            .is_ok()
    );
    let chunks = futures::stream::iter([Ok::<_, std::io::Error>(body), Ok(vec![b' '])]);
    let oversized = reqwest::Body::wrap_stream(chunks);
    assert!(
        receive(ready(response(StatusCode::OK, oversized)), Some(&id))
            .await
            .is_err()
    );
    let delayed =
        reqwest::Body::wrap_stream(futures::stream::pending::<std::io::Result<Vec<u8>>>());
    let error = receive(ready(response(StatusCode::OK, delayed)), Some(&id))
        .await
        .unwrap_err();
    assert!(error.1.contains("timed out"));
}
