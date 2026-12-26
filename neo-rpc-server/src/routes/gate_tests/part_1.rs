#![allow(dead_code, unused_imports)]

use super::super::gate::{BodyReadError, BufferedBody};
use super::super::*;
use super::*;
use crate::client_identity;
use crate::rpc_server::RpcHandler;
use crate::rpc_server::RpcMethodDescriptor;
use crate::test_support::test_system;
use bytes::Bytes;
use http_body::Frame;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, HeaderMap};
use hyper::{Request, StatusCode};
use neo_cryptography::Base64;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::{Service, service_fn};

#[tokio::test]
async fn unauthenticated_request_is_refused_before_its_body_is_read() {
    let settings = secured(RpcServerConfig::default());
    let gate = Arc::new(HttpGate::new(
        Arc::new(BasicAuth::from_settings(&settings)),
        &settings,
    ));
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));

    for authorization in rejected_credentials() {
        let request = post(
            counted_body(ECHO, &reads),
            ECHO.len(),
            authorization.as_deref(),
        );
        let response = Arc::clone(&gate)
            .serve_scoped(peer(), request, draining_service(&calls))
            .await
            .expect("gate");

        Answer::from_response(response).await.assert_unauthorized();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "body must stay unread");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "routes must not run");
    }

    let request = post(
        counted_body(ECHO, &reads),
        ECHO.len(),
        Some(&basic(USER, PASS)),
    );
    let response = Arc::clone(&gate)
        .serve_scoped(peer(), request, draining_service(&calls))
        .await
        .expect("gate");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_body_is_parsed_only_for_authenticated_requests() {
    const MALFORMED: &[u8] = b"{ invalid json";
    let harness = Harness::new(secured(RpcServerConfig::default()));
    let reads = Arc::new(AtomicUsize::new(0));

    for authorization in rejected_credentials() {
        let request = post(
            counted_body(MALFORMED, &reads),
            MALFORMED.len(),
            authorization.as_deref(),
        );
        harness.send(request).await.assert_unauthorized();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "body must stay unread");
    }

    let request = post(
        counted_body(MALFORMED, &reads),
        MALFORMED.len(),
        Some(&basic(USER, PASS)),
    );
    let answer = harness.send(request).await;

    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.error_code(),
        Some(RpcError::bad_request().code() as i64)
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(harness.handler_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_body_is_measured_only_for_authenticated_requests() {
    const OVERSIZED: &[u8] = &[b' '; 64];
    let harness = Harness::new(secured(RpcServerConfig {
        max_request_body_size: 16,
        ..Default::default()
    }));
    let reads = Arc::new(AtomicUsize::new(0));

    for authorization in rejected_credentials() {
        let request = post(
            counted_body(OVERSIZED, &reads),
            OVERSIZED.len(),
            authorization.as_deref(),
        );
        harness.send(request).await.assert_unauthorized();
    }

    let request = post(
        counted_body(OVERSIZED, &reads),
        OVERSIZED.len(),
        Some(&basic(USER, PASS)),
    );
    let answer = harness.send(request).await;

    // Same answer as before the gate existed: the declared length alone is
    // enough to reject it.
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reads.load(Ordering::SeqCst), 0, "body must stay unread");
    assert_eq!(harness.handler_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_get_is_parsed_only_for_authenticated_requests() {
    const MALFORMED: &str = "/?jsonrpc=2.0&method=echo&id=1&params=not-json";
    let harness = Harness::new(secured(RpcServerConfig::default()));

    for authorization in rejected_credentials() {
        let request = get(MALFORMED, authorization.as_deref());
        harness.send(request).await.assert_unauthorized();
    }

    let answer = harness.send(get(MALFORMED, Some(&basic(USER, PASS)))).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.error_code(),
        Some(RpcError::invalid_request().code() as i64)
    );
    assert_eq!(harness.handler_calls(), 0);

    let answer = harness
        .send(get(
            "/?jsonrpc=2.0&method=echo&id=1&params=%5B%5D",
            Some(&basic(USER, PASS)),
        ))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json().get("result"), Some(&json!("pong")));
    assert_eq!(harness.handler_calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn server_without_credentials_stays_open_for_public_methods() {
    let harness = Harness::new(RpcServerConfig::default());

    let answer = harness.send(post(whole_body(ECHO), ECHO.len(), None)).await;

    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json().get("result"), Some(&json!("pong")));
    assert_eq!(answer.json().get("id"), Some(&json!(7)));
    assert_eq!(harness.handler_calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn admission_limit_is_applied_per_peer_before_authentication() {
    let harness = Harness::new(secured(RpcServerConfig {
        admission_requests_per_second: Some(1),
        admission_burst: Some(2),
        ..Default::default()
    }));
    let reads = Arc::new(AtomicUsize::new(0));
    let unauthenticated = || post(counted_body(ECHO, &reads), ECHO.len(), None);

    harness.send(unauthenticated()).await.assert_unauthorized();
    harness.send(unauthenticated()).await.assert_unauthorized();

    // The burst is spent: the peer is now refused before its credentials are
    // even looked at, valid or not.
    for authorization in [None, Some(basic(USER, PASS))] {
        let request = post(
            counted_body(ECHO, &reads),
            ECHO.len(),
            authorization.as_deref(),
        );
        let answer = harness.send(request).await;
        assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(answer.headers.get(WWW_AUTHENTICATE).is_none());
        assert_eq!(
            answer.error_code(),
            Some(RpcError::too_many_requests().code() as i64)
        );
    }

    // Another peer has a budget of its own.
    let other: SocketAddr = "203.0.113.8:4242".parse().expect("peer address");
    harness
        .send_from(other, unauthenticated())
        .await
        .assert_unauthorized();

    assert_eq!(reads.load(Ordering::SeqCst), 0, "body must stay unread");
    assert_eq!(harness.handler_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn admission_draws_nothing_from_the_method_tier_budget() {
    // `echo` is a Standard-tier method, so its budget is exactly one call.
    // Were admission charged against the per-method limiter, the admitted
    // call would find that budget already spent.
    let harness = Harness::new(RpcServerConfig {
        max_requests_per_second: 1,
        rate_limit_burst: 1,
        ..Default::default()
    });

    let first = harness.send(post(whole_body(ECHO), ECHO.len(), None)).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.json().get("result"), Some(&json!("pong")));

    // The second call is admitted (the derived admission budget is larger)
    // and then limited by its method tier, as a JSON-RPC error with its id.
    let second = harness.send(post(whole_body(ECHO), ECHO.len(), None)).await;
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(
        second.error_code(),
        Some(RpcError::too_many_requests().code() as i64)
    );
    assert_eq!(second.json().get("id"), Some(&json!(7)));
    assert_eq!(harness.handler_calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn preflight_is_answered_without_credentials_or_admission_budget() {
    let harness = Harness::new(secured(RpcServerConfig {
        enable_cors: true,
        allow_origins: vec!["https://a.example".to_string()],
        admission_requests_per_second: Some(1),
        admission_burst: Some(1),
        ..Default::default()
    }));

    for _ in 0..3 {
        let request = Request::options("/")
            .header("origin", "https://a.example")
            .body(whole_body(b""))
            .expect("request");
        let answer = harness.send(request).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        assert_eq!(
            answer
                .headers
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some("https://a.example")
        );
    }

    // A refusal carries the CORS headers too, so a browser client can read it.
    let request = Request::post("/")
        .header(CONTENT_LENGTH, ECHO.len())
        .header("origin", "https://a.example")
        .body(whole_body(ECHO))
        .expect("request");
    let answer = harness.send(request).await;
    answer.assert_unauthorized();
    assert_eq!(
        answer
            .headers
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("https://a.example")
    );
}

#[tokio::test]
async fn websocket_upgrade_reaches_its_route_untouched() {
    let upgrade = |authorization: Option<&str>| {
        let mut builder = Request::get("/ws")
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        if let Some(value) = authorization {
            builder = builder.header(AUTHORIZATION, value);
        }
        builder.body(whole_body(b"")).expect("request")
    };
    let calls = Arc::new(AtomicUsize::new(0));

    let open = RpcServerConfig::default();
    let gate = Arc::new(HttpGate::new(Arc::new(None), &open));
    let response = gate
        .serve_scoped(peer(), upgrade(None), draining_service(&calls))
        .await
        .expect("gate");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let settings = secured(RpcServerConfig::default());
    let gate = Arc::new(HttpGate::new(
        Arc::new(BasicAuth::from_settings(&settings)),
        &settings,
    ));
    let response = Arc::clone(&gate)
        .serve_scoped(peer(), upgrade(None), draining_service(&calls))
        .await
        .expect("gate");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let response = gate
        .serve_scoped(
            peer(),
            upgrade(Some(&basic(USER, PASS))),
            draining_service(&calls),
        )
        .await
        .expect("gate");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn client_identity_is_the_tcp_peer_not_a_forwarding_header() {
    const SPOOFED: &str = "198.51.100.9";
    let settings = RpcServerConfig {
        admission_requests_per_second: Some(1),
        admission_burst: Some(1),
        ..Default::default()
    };
    let gate = Arc::new(HttpGate::new(Arc::new(None), &settings));
    let forwarded = |claimed: &str| {
        Request::post("/")
            .header(CONTENT_LENGTH, 0)
            .header("x-forwarded-for", claimed)
            .header("x-real-ip", claimed)
            .header("forwarded", format!("for={claimed}"))
            .body(whole_body(b""))
            .expect("request")
    };

    let seen = Arc::new(parking_lot::Mutex::new(None));
    let recorder = {
        let seen = Arc::clone(&seen);
        service_fn(move |request: Request<BufferedBody>| {
            let seen = Arc::clone(&seen);
            async move {
                *seen.lock() = Some((
                    client_identity::current_client_key(),
                    request.extensions().get::<SocketAddr>().copied(),
                ));
                Ok::<_, Infallible>(HttpResponse::new(Bytes::new().into()))
            }
        })
    };

    let response = Arc::clone(&gate)
        .serve_scoped(peer(), forwarded(SPOOFED), recorder)
        .await
        .expect("gate");
    assert_eq!(response.status(), StatusCode::OK);

    // Session quotas (task-local key) and the method-tier limiter (request
    // extension) see the same address.
    let (client_key, remote) = seen.lock().take().expect("routes ran");
    assert_eq!(client_key, Some(peer().ip().to_string()));
    assert_eq!(remote, Some(peer()));

    // And so does admission: claiming to be someone else buys no new budget.
    let calls = Arc::new(AtomicUsize::new(0));
    let response = gate
        .serve_scoped(peer(), forwarded("198.51.100.10"), draining_service(&calls))
        .await
        .expect("gate");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn server_answers_401_without_waiting_for_the_body() {
    let (server, address) = start_server(secured(RpcServerConfig::default()));

    let mut stream = TcpStream::connect(address).await.expect("connect");
    stream
        .write_all(
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
              Content-Length: 4096\r\n\r\n",
        )
        .await
        .expect("send request head");

    // None of the 4096 promised bytes is ever sent. The server answers from
    // the head alone and closes the connection instead of waiting for them.
    let received = tokio::time::timeout(Duration::from_secs(10), read_until_closed(&mut stream))
        .await
        .expect("server must answer and close without the body");
    let received = String::from_utf8_lossy(&received);
    assert!(received.starts_with("HTTP/1.1 401 "), "got: {received}");
    assert!(received.contains(r#""id":null"#), "got: {received}");

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn server_serves_authenticated_request_over_a_socket() {
    let (server, address) = start_server(secured(RpcServerConfig::default()));

    let mut stream = TcpStream::connect(address).await.expect("connect");
    let head = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Authorization: {}\r
Connection: close\r
Content-Length: {}\r
\r
",
        basic(USER, PASS),
        ECHO.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .expect("send request head");
    stream.write_all(ECHO).await.expect("send request body");

    let received = tokio::time::timeout(Duration::from_secs(10), read_until_closed(&mut stream))
        .await
        .expect("server must answer");
    let received = String::from_utf8_lossy(&received);
    assert!(received.starts_with("HTTP/1.1 200 "), "got: {received}");

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_request_head_is_cut_off_at_the_deadline() {
    let (server, address) = start_server(RpcServerConfig {
        request_headers_timeout: 1,
        ..Default::default()
    });

    let started = std::time::Instant::now();
    let mut stream = TcpStream::connect(address).await.expect("connect");
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: local")
        .await
        .expect("send partial request head");

    // The rest of the head never comes: the connection is closed without a
    // response once the deadline for the head has passed.
    assert_eq!(response_of(&mut stream).await, "");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "closed after {:?}",
        started.elapsed()
    );

    server.write().stop_rpc_server();
}

#[tokio::test]
async fn allowed_ips_cidr_rejects_unlisted_peer_before_body_read_and_allows_listed_peer() {
    let settings = RpcServerConfig {
        allowed_ips: vec!["10.42.0.0/16".to_string(), "127.0.0.1".to_string()],
        ..Default::default()
    };
    let gate = Arc::new(HttpGate::new(
        Arc::new(BasicAuth::from_settings(&settings)),
        &settings,
    ));
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));

    let blocked_peer: SocketAddr = "203.0.113.99:5555".parse().expect("peer");
    let blocked_req = post(counted_body(ECHO, &reads), ECHO.len(), None);
    let blocked_resp = Arc::clone(&gate)
        .serve_scoped(blocked_peer, blocked_req, draining_service(&calls))
        .await
        .expect("gate");
    assert_eq!(blocked_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "blocked peer body must stay unread"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "blocked peer must not hit routes"
    );

    let allowed_peer: SocketAddr = "10.42.7.19:5555".parse().expect("peer");
    let allowed_req = post(counted_body(ECHO, &reads), ECHO.len(), None);
    let allowed_resp = Arc::clone(&gate)
        .serve_scoped(allowed_peer, allowed_req, draining_service(&calls))
        .await
        .expect("gate");
    assert_eq!(allowed_resp.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invalid_allowed_ips_entry_fails_closed_for_all_peers() {
    let settings = RpcServerConfig {
        allowed_ips: vec!["not-a-valid-cidr/99".to_string()],
        ..Default::default()
    };
    let gate = Arc::new(HttpGate::new(
        Arc::new(BasicAuth::from_settings(&settings)),
        &settings,
    ));
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));

    let local_peer: SocketAddr = "127.0.0.1:4444".parse().expect("peer");
    let req = post(counted_body(ECHO, &reads), ECHO.len(), None);
    let resp = Arc::clone(&gate)
        .serve_scoped(local_peer, req, draining_service(&calls))
        .await
        .expect("gate");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
