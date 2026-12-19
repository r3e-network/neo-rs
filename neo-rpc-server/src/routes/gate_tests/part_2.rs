#![allow(dead_code, unused_imports)]

use super::super::gate::{BodyReadError, BufferedBody};
use super::super::*;
use super::*;
use crate::client_identity;
use crate::rpc_method_attribute::RpcMethodDescriptor;
use crate::rpc_server::RpcHandler;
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

#[tokio::test(start_paused = true)]
async fn idle_deadline_restarts_only_when_data_arrives() {
    let gate = body_gate(0, 2, 1024);
    let calls = Arc::new(AtomicUsize::new(0));
    let (sender, body) = fed_body();
    let feed = async move {
        for piece in ["ab", "cd"] {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(send(&sender, piece.as_bytes()), "body is being read");
        }
        // Handed back still open: the body is never completed.
        sender
    };

    // Without a deadline this body would be awaited for ever; fail instead.
    let ((result, elapsed), _sender) = tokio::time::timeout(Duration::from_secs(600), async {
        tokio::join!(
            timed(&gate, post(body, 64, None), draining_service(&calls)),
            feed
        )
    })
    .await
    .expect("gate must give up on a stalled body");

    // Pieces 1.5 s apart keep a 2 s limit from passing. The stall after the
    // second piece, which arrived at 3 s, does not.
    assert!(
        matches!(result, Err(BodyReadError::Idle)),
        "got: {result:?}"
    );
    assert_took(elapsed, Duration::from_secs(5));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "routes must not run");
}

#[tokio::test(start_paused = true)]
async fn empty_chunks_do_not_count_as_progress() {
    let gate = body_gate(0, 2, 1024);
    let calls = Arc::new(AtomicUsize::new(0));
    let (sender, body) = fed_body();
    let feed = async move {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !send(&sender, b"") {
                break;
            }
        }
    };

    let ((result, elapsed), ()) = tokio::join!(
        timed(&gate, post(body, 64, None), draining_service(&calls)),
        feed
    );

    assert!(
        matches!(result, Err(BodyReadError::Idle)),
        "got: {result:?}"
    );
    assert_took(elapsed, Duration::from_secs(2));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "routes must not run");
}

#[tokio::test(start_paused = true)]
async fn total_deadline_is_not_extended_by_progress() {
    let gate = body_gate(5, 2, 1024);
    let calls = Arc::new(AtomicUsize::new(0));
    let (sender, body) = fed_body();
    let feed = async move {
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !send(&sender, b" ") {
                break;
            }
        }
    };

    let ((result, elapsed), ()) = tokio::join!(
        timed(&gate, post(body, 64, None), draining_service(&calls)),
        feed
    );

    // A byte a second never trips the 2 s idle limit.
    assert!(
        matches!(result, Err(BodyReadError::Deadline)),
        "got: {result:?}"
    );
    assert_took(elapsed, Duration::from_secs(5));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "routes must not run");
}

#[tokio::test(start_paused = true)]
async fn body_deadlines_end_once_the_body_is_complete() {
    const HANDLING: Duration = Duration::from_secs(3600);
    let gate = body_gate(1, 1, 1024);
    let slow = service_fn(|request: Request<BufferedBody>| async move {
        let body = request
            .into_body()
            .collect()
            .await
            .expect("buffered body")
            .to_bytes();
        tokio::time::sleep(HANDLING).await;
        Ok::<_, Infallible>(HttpResponse::new(body.into()))
    });

    let (result, elapsed) = timed(&gate, post(whole_body(ECHO), ECHO.len(), None), slow).await;

    let response = result.expect("handling a received request is not timed");
    assert_took(elapsed, HANDLING);
    let echoed = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    assert_eq!(&echoed[..], ECHO);
}

#[tokio::test(start_paused = true)]
async fn body_deadlines_can_be_disabled() {
    const DELAY: Duration = Duration::from_secs(24 * 3600);
    let gate = body_gate(0, 0, 1024);
    let calls = Arc::new(AtomicUsize::new(0));
    let (sender, body) = fed_body();
    let feed = async move {
        tokio::time::sleep(DELAY).await;
        assert!(send(&sender, ECHO), "body is being read");
    };

    let ((result, elapsed), ()) = tokio::join!(
        timed(
            &gate,
            post(body, ECHO.len(), None),
            draining_service(&calls)
        ),
        feed
    );

    assert_eq!(result.expect("gate").status(), StatusCode::OK);
    assert_took(elapsed, DELAY);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn body_received_in_pieces_reaches_the_routes_whole() {
    let harness = Harness::new(RpcServerConfig::default());
    let (sender, body) = fed_body();
    let feed = async move {
        for piece in ECHO.chunks(7) {
            assert!(send(&sender, piece), "body is being read");
        }
    };

    let (answer, ()) = tokio::join!(harness.send(post(body, ECHO.len(), None)), feed);

    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json().get("result"), Some(&json!("pong")));
    assert_eq!(answer.json().get("id"), Some(&json!(7)));
    assert_eq!(harness.handler_calls(), 1);
}

#[tokio::test]
async fn body_is_measured_as_it_arrives_not_as_declared() {
    let gate = body_gate(0, 0, 16);
    let calls = Arc::new(AtomicUsize::new(0));
    let pieces = |pieces: [&'static str; 2]| {
        StreamBody::new(futures::stream::iter(pieces.map(|piece| {
            Ok::<_, BodyError>(Frame::data(Bytes::from_static(piece.as_bytes())))
        })))
        .boxed()
    };

    // Sixteen bytes are allowed, however they arrive.
    let (result, _) = timed(
        &gate,
        post(pieces(["12345678", "12345678"]), 8, None),
        draining_service(&calls),
    )
    .await;
    assert_eq!(result.expect("gate").status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Seventeen are not, whatever length was declared.
    let (result, _) = timed(
        &gate,
        post(pieces(["12345678", "123456789"]), 8, None),
        draining_service(&calls),
    )
    .await;
    assert!(
        matches!(result, Err(BodyReadError::TooLarge)),
        "got: {result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "routes must not run");
}

#[tokio::test(flavor = "multi_thread")]
async fn post_without_content_length_is_rejected_unread() {
    let harness = Harness::new(RpcServerConfig::default());
    let reads = Arc::new(AtomicUsize::new(0));
    let request = Request::post("/")
        .body(counted_body(ECHO, &reads))
        .expect("request");

    let answer = harness.send(request).await;

    // Same answer as before the gate received bodies.
    assert_eq!(answer.status, StatusCode::LENGTH_REQUIRED);
    assert_eq!(reads.load(Ordering::SeqCst), 0, "body must stay unread");
    assert_eq!(harness.handler_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_body_is_cut_off_at_the_idle_deadline() {
    let (server, address) = start_server(RpcServerConfig {
        request_body_timeout: 60,
        request_body_idle_timeout: 1,
        ..Default::default()
    });

    let started = std::time::Instant::now();
    let mut stream = TcpStream::connect(address).await.expect("connect");
    let mut sent = post_head(ECHO.len()).into_bytes();
    sent.extend_from_slice(&ECHO[..ECHO.len() / 2]);
    stream.write_all(&sent).await.expect("send partial request");

    // The rest never comes. The connection is closed without a response.
    let received = response_of(&mut stream).await;
    assert_eq!(received, "");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "closed after {:?}",
        started.elapsed()
    );

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn dribbled_body_is_cut_off_at_the_total_deadline() {
    let (server, address) = start_server(RpcServerConfig {
        request_body_timeout: 2,
        request_body_idle_timeout: 1,
        ..Default::default()
    });

    let started = std::time::Instant::now();
    let mut stream = TcpStream::connect(address).await.expect("connect");
    stream
        .write_all(post_head(4096).as_bytes())
        .await
        .expect("send request head");
    let (mut reader, mut writer) = stream.into_split();
    let dribble = tokio::spawn(async move {
        // Whitespace is valid ahead of a JSON value, so nothing but the
        // deadline can end this body early.
        while writer.write_all(b" ").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    // A byte every 100 ms keeps the 1 s idle limit from passing, which the
    // connection outliving it shows. The total limit closes it regardless.
    let received = response_of(&mut reader).await;
    assert_eq!(received, "");
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "closed after {:?}",
        started.elapsed()
    );

    dribble.abort();
    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn timely_body_sent_in_pieces_is_served() {
    let (server, address) = start_server(RpcServerConfig {
        request_body_timeout: 2,
        request_body_idle_timeout: 1,
        ..Default::default()
    });

    let mut stream = TcpStream::connect(address).await.expect("connect");
    stream
        .write_all(post_head(ECHO.len()).as_bytes())
        .await
        .expect("send request head");
    for piece in ECHO.chunks(20) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        stream.write_all(piece).await.expect("send request body");
    }

    let received = response_of(&mut stream).await;
    assert!(received.starts_with("HTTP/1.1 200 "), "got: {received}");

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn body_deadline_does_not_cut_off_a_slow_handler() {
    const NAP_CALL: &[u8] = br#"{"jsonrpc":"2.0","method":"nap","params":[],"id":1}"#;
    let (server, address) = start_server(RpcServerConfig {
        request_body_timeout: 1,
        request_body_idle_timeout: 1,
        ..Default::default()
    });

    let started = std::time::Instant::now();
    let received = exchange(address, &post_request(NAP_CALL)).await;

    // The handler runs for longer than either body deadline.
    assert!(received.starts_with("HTTP/1.1 200 "), "got: {received}");
    assert!(started.elapsed() >= NAP, "took {:?}", started.elapsed());

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn timed_out_connection_gives_its_slot_back() {
    let (server, address) = start_server(RpcServerConfig {
        max_concurrent_connections: 1,
        request_body_timeout: 60,
        request_body_idle_timeout: 2,
        ..Default::default()
    });

    let mut stalled = TcpStream::connect(address).await.expect("connect");
    stalled
        .write_all(post_head(ECHO.len()).as_bytes())
        .await
        .expect("send request head");

    // While the stalled connection holds the only slot, nobody else is
    // served.
    let turned_away = exchange(address, &post_request(ECHO)).await;
    assert_eq!(turned_away, "");

    // The idle deadline closes it...
    assert_eq!(response_of(&mut stalled).await, "");

    // ...and that frees the slot. The server lets go of it just after the
    // client sees the close, hence the retries.
    let mut served = String::new();
    for _ in 0..100 {
        served = exchange(address, &post_request(ECHO)).await;
        if !served.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(served.starts_with("HTTP/1.1 200 "), "got: {served}");

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn body_size_and_length_rules_hold_over_a_socket() {
    let (server, address) = start_server(RpcServerConfig {
        max_request_body_size: 64,
        ..Default::default()
    });
    assert!(ECHO.len() <= 64);
    let chunked = |content: &[u8]| {
        let mut body = format!("{:x}\r\n", content.len()).into_bytes();
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n0\r\n\r\n");
        body
    };

    // Declared length over the limit: rejected from the head, as before.
    let received = exchange(address, post_head(4096).as_bytes()).await;
    assert!(received.starts_with("HTTP/1.1 413 "), "got: {received}");

    // No declared length, with or without a chunked body: rejected as before.
    let received = exchange(address, format!("{POST_HEAD}\r\n").as_bytes()).await;
    assert!(received.starts_with("HTTP/1.1 411 "), "got: {received}");

    let mut request = format!("{POST_HEAD}Transfer-Encoding: chunked\r\n\r\n").into_bytes();
    request.extend_from_slice(&chunked(ECHO));
    let received = exchange(address, &request).await;
    assert!(received.starts_with("HTTP/1.1 411 "), "got: {received}");

    // A declared length next to a chunked encoding is a request-smuggling
    // shape: the HTTP parser refuses it before the gate or the routes see it,
    // whatever the chunks would carry and whether or not it would fit.
    let both = format!("{POST_HEAD}Content-Length: 8\r\nTransfer-Encoding: chunked\r\n\r\n");
    for content in [ECHO, &[b' '; 200][..]] {
        let mut request = both.clone().into_bytes();
        request.extend_from_slice(&chunked(content));
        let received = exchange(address, &request).await;
        assert!(received.starts_with("HTTP/1.1 411 "), "got: {received}");
    }

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn websocket_upgrade_hands_the_connection_to_the_ws_handler() {
    let (server, address) = start_server_with(RpcServerConfig::default(), true);

    let mut stream = TcpStream::connect(address).await.expect("connect");
    stream
        .write_all(
            b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\n\
              Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .expect("send upgrade request");

    // The 101 alone is not proof: it is written before the connection is
    // handed over. A JSON-RPC reply that arrives as a WebSocket frame is.
    let head = tokio::time::timeout(Duration::from_secs(10), response_head(&mut stream))
        .await
        .expect("server must answer the upgrade");
    assert!(head.starts_with("HTTP/1.1 101 "), "got: {head}");
    assert!(
        head.to_ascii_lowercase().contains("sec-websocket-accept:"),
        "got: {head}"
    );

    stream
        .write_all(&ws_text_frame(
            br#"{"jsonrpc":"2.0","id":1,"method":"invalid"}"#,
        ))
        .await
        .expect("send frame");
    let reply = tokio::time::timeout(Duration::from_secs(10), ws_frame_payload(&mut stream))
        .await
        .expect("server must answer on the upgraded connection");
    let reply = String::from_utf8_lossy(&reply);
    assert!(reply.contains("-32601"), "got: {reply}");
    assert!(reply.contains("\"id\":1"), "got: {reply}");

    server.write().stop_rpc_server();
}

#[tokio::test(flavor = "multi_thread")]
async fn start_rpc_server_fails_closed_when_bind_address_is_in_use() {
    let (first_server, address) = start_server_with(RpcServerConfig::default(), false);

    let config = RpcServerConfig {
        bind_address: address.ip(),
        port: address.port(),
        ..RpcServerConfig::default()
    };
    let second_server = Arc::new(RwLock::new(RpcServer::new(test_system(), config)));

    let err = second_server
        .write()
        .start_rpc_server(Arc::downgrade(&second_server), None)
        .expect_err("binding an already-used address must fail closed");
    assert!(
        err.to_string().contains("error binding RPC server"),
        "unexpected error: {err}"
    );
    assert!(second_server.read().local_addr().is_none());

    first_server.write().stop_rpc_server();
}
