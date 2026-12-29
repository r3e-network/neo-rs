use super::*;
use crate::state::{ValidationPhase, VerifiedPoint};
use crate::upstream::NodeKind;
use http_body::Frame;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn wrong_or_missing_bearer_is_rejected() {
    let expected = TokenDigest::from_token("secret");
    let mut headers = hyper::HeaderMap::new();
    assert!(!bearer_matches(&headers, &expected));
    headers.insert(
        hyper::header::AUTHORIZATION,
        "Bearer wrong".parse().unwrap(),
    );
    assert!(!bearer_matches(&headers, &expected));
    headers.insert(
        hyper::header::AUTHORIZATION,
        "Bearer secret".parse().unwrap(),
    );
    assert!(bearer_matches(&headers, &expected));
}

#[tokio::test]
async fn declared_body_over_the_limit_is_refused_before_it_is_read() {
    let body = Full::new(Bytes::from(vec![b'x'; 65]));
    assert!(read_bounded(body, 64).await.is_err());
}

#[tokio::test]
async fn chunked_body_cannot_bypass_limit() {
    // No size hint on a chunked body: the streaming cap must stop it.
    let chunk = || Ok::<_, Infallible>(Frame::data(Bytes::from(vec![b'x'; 40])));
    let body = http_body_util::StreamBody::new(futures::stream::iter([chunk(), chunk(), chunk()]));
    assert!(read_bounded(body, 64).await.is_err());
}

#[tokio::test]
async fn healthy_proxy_forwards_only_at_verified_height() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), false, false).await;
    let gateway = gateway(gates, &url);
    let response = gateway.handle(request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    server.abort();
}

#[tokio::test]
async fn incident_during_forward_discards_upstream_response() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), true, false).await;
    let gateway = gateway(gates.clone(), &url);
    let response = gateway.handle(request()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(gates.status().phase, ValidationPhase::Mismatch);
    server.abort();
}

#[tokio::test]
async fn block_advanced_during_forward_discards_upstream_response() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), false, true).await;
    let gateway = gateway(gates, &url);
    let response = gateway.handle(request()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    server.abort();
}

fn healthy_gates() -> GateRegistry {
    let gates = GateRegistry::default();
    gates
        .mark_verified(VerifiedPoint {
            height: 7,
            block_hash: UInt256::zero(),
            state_root: UInt256::zero(),
        })
        .unwrap();
    gates
}

fn gateway(gates: GateRegistry, url: &str) -> ProxyGateway {
    let config = crate::config::UpstreamConfig {
        rpc_url: url.to_owned(),
        ..Default::default()
    };
    let node = HttpNode::new(
        NodeKind::NeoCli,
        &config,
        std::time::Duration::from_secs(2),
        1024 * 1024,
        1024 * 1024,
    )
    .unwrap();
    ProxyGateway::new(
        node,
        gates,
        Arc::new(BTreeSet::from(["getblockcount".to_owned()])),
        None,
        4096,
    )
}

fn request() -> Request<Full<Bytes>> {
    Request::builder()
        .method(hyper::Method::POST)
        .uri("/")
        .body(Full::new(Bytes::from_static(
            br#"{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}"#,
        )))
        .unwrap()
}

async fn spawn_upstream(
    gates: GateRegistry,
    incident: bool,
    advance: bool,
) -> (String, tokio::task::JoinHandle<()>) {
    let height = Arc::new(AtomicU32::new(8));
    let calls = Arc::new(AtomicU32::new(0));
    let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = serve_http1(
            listener,
            ListenerLimits::default(),
            move |request: Request<Incoming>| {
                let gates = gates.clone();
                let height = height.clone();
                let calls = calls.clone();
                async move {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let bytes = request.into_body().collect().await.unwrap().to_bytes();
                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                    let id = request["id"].clone();
                    if call == 2 && incident {
                        gates
                            .quarantine(
                                ValidationPhase::Mismatch,
                                8,
                                "in_flight_test",
                                "incident while forwarding",
                            )
                            .unwrap();
                    }
                    if call == 2 && advance {
                        height.fetch_add(1, Ordering::SeqCst);
                    }
                    let body = json!({
                        "jsonrpc":"2.0",
                        "id":id,
                        "result":height.load(Ordering::SeqCst),
                    });
                    Response::new(Full::new(Bytes::from(body.to_string())))
                }
            },
        )
        .await;
    });
    (format!("http://{address}"), handle)
}

/// Admission limits a socket test can actually wait for.
fn short_limits(max_connections: usize, header_read_timeout: Duration) -> ListenerLimits {
    ListenerLimits {
        max_connections,
        header_read_timeout,
    }
}

/// Serves the accept loop over a stub handler that answers every complete
/// request with `200`; the tests below exercise the loop, not the handler.
async fn serve_stub(limits: ListenerLimits) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = serve_http1(listener, limits, |_: Request<Incoming>| async {
            Response::new(Full::new(Bytes::from_static(
                br#"{"jsonrpc":"2.0","id":1,"result":8}"#,
            )))
        })
        .await;
    });
    (address, handle)
}

/// A complete POST request with `Connection: close`, so the reply is followed
/// by an EOF instead of a keep-alive pause.
fn raw_post(body: &str) -> Vec<u8> {
    format!(
        "POST / HTTP/1.1\r\nHost: validator\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Reads until the server closes the connection.
async fn read_closed(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut received = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
        }
    }
    received
}

async fn exchange(address: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream.write_all(payload).await.expect("write");
    read_closed(&mut stream).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_request_head_is_closed_at_the_deadline() {
    let (address, server) = serve_stub(short_limits(8, Duration::from_millis(200))).await;

    let started = Instant::now();
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: ")
        .await
        .expect("send part of a request head");
    let reply = read_closed(&mut stream).await;
    assert!(
        reply.is_empty(),
        "closed before any route saw it: {:?}",
        String::from_utf8_lossy(&reply)
    );
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "held until the deadline, not closed on arrival ({:?})",
        started.elapsed()
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_over_the_cap_are_closed_without_being_read() {
    // The stalled connections below must outlast the test.
    let (address, server) = serve_stub(short_limits(2, Duration::from_secs(60))).await;

    // Two connections stall inside their request head: both slots are taken
    // for as long as they stay open.
    let mut stalled = Vec::new();
    for _ in 0..2 {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(b"POST / HTTP/1.1\r\nHost: ")
            .await
            .expect("stall");
        stalled.push(stream);
    }
    tokio::task::yield_now().await;

    // A third one is closed at once instead of waiting for a slot.
    let over = tokio::time::timeout(Duration::from_secs(5), exchange(address, &raw_post("{}")))
        .await
        .expect("a connection over the cap is not left waiting");
    assert!(over.is_empty(), "closed without a reply: {over:?}");

    // The cap is released when a connection goes away.
    drop(stalled.pop());
    let served = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let reply = exchange(address, &raw_post("{}")).await;
            if !reply.is_empty() {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a free slot is used");
    let served = String::from_utf8_lossy(&served);
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http2_connection_is_refused() {
    let (address, server) = serve_stub(ListenerLimits::default()).await;

    // The HTTP/2 connection preface, exactly as a client sends it.
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        exchange(address, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"),
    )
    .await
    .expect("the preface is answered or closed, not parked");
    let reply = String::from_utf8_lossy(&reply);
    // The preface is either answered with an HTTP/1 error or met with a
    // close. An HTTP/2-capable listener would answer with a SETTINGS frame,
    // which is neither.
    assert!(
        reply.is_empty() || reply.starts_with("HTTP/1.1 4"),
        "no upgrade, no HTTP/2 frames: {}",
        reply.escape_debug()
    );

    server.abort();
}

#[tokio::test]
async fn body_read_errors_map_to_distinct_http_statuses() {
    let oversize = Full::new(Bytes::from(vec![b'x'; 65]));
    let err = read_bounded(oversize, 64).await.unwrap_err();
    assert_eq!(err.status_code(), StatusCode::PAYLOAD_TOO_LARGE);

    let pending = http_body_util::StreamBody::new(futures::stream::pending::<
        std::result::Result<Frame<Bytes>, Infallible>,
    >());
    let err = read_bounded_with_timeout(pending, 64, Duration::from_millis(20))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::REQUEST_TIMEOUT);

    let err_stream = futures::stream::iter([Err::<Frame<Bytes>, std::io::Error>(
        std::io::Error::other("broken stream"),
    )]);
    let err = read_bounded(http_body_util::StreamBody::new(err_stream), 64)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn strict_json_rejects_duplicate_unknown_and_case_variant_keys() {
    let gates = healthy_gates();
    let (url, server) = spawn_upstream(gates.clone(), false, false).await;
    let gateway = gateway(gates, &url);

    for bad_body in [
        // Duplicate `method` key (second would bypass allow-list if forwarded raw).
        br#"{"jsonrpc":"2.0","id":1,"method":"getblockcount","method":"submitblock","params":[]}"#
            .as_slice(),
        // Case-variant key.
        br#"{"jsonrpc":"2.0","id":1,"Method":"getblockcount","params":[]}"#.as_slice(),
        // Unknown extra key.
        br#"{"jsonrpc":"2.0","id":1,"method":"getblockcount","extra":true,"params":[]}"#.as_slice(),
    ] {
        let req = Request::builder()
            .method(hyper::Method::POST)
            .uri("/")
            .body(Full::new(Bytes::from_static(bad_body)))
            .unwrap();
        let resp = gateway.handle(req).await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "body must be rejected: {}",
            String::from_utf8_lossy(bad_body)
        );
    }

    // Valid non-canonical whitespace/key ordering succeeds via canonical re-serialization.
    let valid_noncanonical = Request::builder()
        .method(hyper::Method::POST)
        .uri("/")
        .body(Full::new(Bytes::from_static(
            b"{\n  \"method\" : \"getblockcount\",\n  \"params\" : [ ],\n  \"id\" : 1,\n  \"jsonrpc\" : \"2.0\"\n}",
        )))
        .unwrap();
    let ok_resp = gateway.handle(valid_noncanonical).await;
    assert_eq!(ok_resp.status(), StatusCode::OK);

    server.abort();
}
