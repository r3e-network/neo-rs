#![allow(dead_code, unused_imports)]
//! Tests for the checks applied at the HTTP boundary, ahead of the routes.

use super::gate::{BodyReadError, BufferedBody};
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

/// Error type of a [`TestBody`]; no test body ever fails.
type BodyError = Infallible;

type FedSender = futures::channel::mpsc::UnboundedSender<Result<Frame<Bytes>, BodyError>>;

/// A request body as the gate receives it from the transport: in pieces,
/// on a schedule, or whole.
type TestBody = http_body_util::combinators::BoxBody<Bytes, BodyError>;

const USER: &str = "testuser";
const PASS: &str = "testpass";

fn peer() -> SocketAddr {
    "203.0.113.7:4242".parse().expect("peer address")
}

fn secured(settings: RpcServerConfig) -> RpcServerConfig {
    RpcServerConfig {
        rpc_user: USER.to_string(),
        rpc_pass: PASS.to_string().into(),
        ..settings
    }
}

fn basic(user: &str, pass: &str) -> String {
    format!("Basic {}", Base64::encode(format!("{user}:{pass}")))
}

/// Missing credentials and wrong credentials.
fn rejected_credentials() -> [Option<String>; 2] {
    [None, Some(basic(USER, "wrong"))]
}

/// A request body that records when anything reads from it.
fn counted_body(content: &'static [u8], reads: &Arc<AtomicUsize>) -> TestBody {
    let reads = Arc::clone(reads);
    StreamBody::new(futures::stream::once(async move {
        reads.fetch_add(1, Ordering::SeqCst);
        Ok::<_, BodyError>(Frame::data(Bytes::from_static(content)))
    }))
    .boxed()
}

/// A request body that is already complete.
fn whole_body(content: &'static [u8]) -> TestBody {
    Full::new(Bytes::from_static(content)).boxed()
}

/// A request body fed piece by piece: what the sender passes arrives when the
/// gate next polls for data, and the body ends once the sender is dropped.
fn fed_body() -> (FedSender, TestBody) {
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    (sender, StreamBody::new(receiver).boxed())
}

/// Queues one piece on a body from [`fed_body`]; `false` once nothing reads
/// from the body any more.
fn send(sender: &FedSender, piece: &[u8]) -> bool {
    sender
        .unbounded_send(Ok(Frame::data(Bytes::copy_from_slice(piece))))
        .is_ok()
}

fn post(body: TestBody, content_length: usize, authorization: Option<&str>) -> Request<TestBody> {
    let mut builder = Request::post("/").header(CONTENT_LENGTH, content_length);
    if let Some(value) = authorization {
        builder = builder.header(AUTHORIZATION, value);
    }
    builder.body(body).expect("request")
}

fn get(path_and_query: &str, authorization: Option<&str>) -> Request<TestBody> {
    let mut builder = Request::get(path_and_query);
    if let Some(value) = authorization {
        builder = builder.header(AUTHORIZATION, value);
    }
    builder.body(whole_body(b"")).expect("request")
}

/// Stands in for the routes: counts calls and reads the whole body.
fn draining_service(
    calls: &Arc<AtomicUsize>,
) -> impl Service<Request<BufferedBody>, Response = HttpResponse, Error = Infallible> + use<> {
    let calls = Arc::clone(calls);
    service_fn(move |request: Request<BufferedBody>| {
        let calls = Arc::clone(&calls);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let _ = request.into_body().collect().await;
            Ok::<_, Infallible>(HttpResponse::new(Bytes::new().into()))
        }
    })
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: bytes::Bytes,
}

impl Answer {
    async fn from_response(response: HttpResponse) -> Self {
        let (parts, body) = response.into_parts();
        let body = body.collect().await.expect("response body").to_bytes();
        Self {
            status: parts.status,
            headers: parts.headers,
            body,
        }
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("JSON response body")
    }

    fn error_code(&self) -> Option<i64> {
        self.json()
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_i64)
    }

    /// The transport-level refusal of a request that failed authentication:
    /// HTTP 401 with a challenge and, the body being unread, a null id.
    fn assert_unauthorized(&self) {
        assert_eq!(self.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            self.headers
                .get(WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok()),
            Some("Basic realm=\"Restricted\"")
        );
        assert_eq!(
            self.error_code(),
            Some(RpcError::access_denied().code() as i64)
        );
        assert_eq!(self.json().get("id"), Some(&Value::Null));
    }
}

/// The gate in front of the real routes, wired as `start_rpc_server` wires
/// them, with one public method (`echo`) that counts its invocations.
struct Harness {
    gate: Arc<HttpGate>,
    routes: Router,
    handler_calls: Arc<AtomicUsize>,
    _server: Arc<RwLock<RpcServer>>,
}

impl Harness {
    fn new(settings: RpcServerConfig) -> Self {
        let handler_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&handler_calls);
        let system = test_system();
        let health_system = Arc::downgrade(&system);
        let mut server = RpcServer::new(system, settings.clone());
        server.register_handlers(vec![RpcHandler::new(
            RpcMethodDescriptor::new("echo"),
            Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(Value::String("pong".to_string()))
            }),
        )]);
        let server = Arc::new(RwLock::new(server));

        let auth = Arc::new(BasicAuth::from_settings(&settings));
        let rate_limiter = build_rate_limiter(&settings);
        let routes = build_rpc_routes(
            Arc::downgrade(&server),
            health_system,
            Arc::new(HashSet::new()),
            Arc::clone(&auth),
            settings.clone(),
            rate_limiter,
        );
        Self {
            gate: Arc::new(HttpGate::new(auth, &settings)),
            routes,
            handler_calls,
            _server: server,
        }
    }

    async fn send(&self, request: Request<TestBody>) -> Answer {
        self.send_from(peer(), request).await
    }

    async fn send_from(&self, remote: SocketAddr, request: Request<TestBody>) -> Answer {
        let response = Arc::clone(&self.gate)
            .serve_scoped(remote, request, self.routes.clone())
            .await
            .expect("gate");
        Answer::from_response(response).await
    }

    fn handler_calls(&self) -> usize {
        self.handler_calls.load(Ordering::SeqCst)
    }
}

const ECHO: &[u8] = br#"{"jsonrpc":"2.0","method":"echo","params":[],"id":7}"#;

/// How long the `nap` method of a server from `start_server` takes.
const NAP: Duration = Duration::from_millis(1500);

/// Starts a real server on an ephemeral loopback port.
fn start_server(settings: RpcServerConfig) -> (Arc<RwLock<RpcServer>>, SocketAddr) {
    start_server_with(settings, false)
}

/// [`start_server`], serving the WebSocket route at `/ws` when asked.
fn start_server_with(
    settings: RpcServerConfig,
    websocket: bool,
) -> (Arc<RwLock<RpcServer>>, SocketAddr) {
    let system = test_system();
    let mut server = RpcServer::new(
        system,
        RpcServerConfig {
            port: 0,
            ..settings
        },
    );
    server.register_handlers(vec![
        RpcHandler::new(
            RpcMethodDescriptor::new("echo"),
            Arc::new(|_, _| Ok(Value::String("pong".to_string()))),
        ),
        RpcHandler::new(
            RpcMethodDescriptor::new("nap"),
            Arc::new(|_, _| {
                std::thread::sleep(NAP);
                Ok(Value::String("rested".to_string()))
            }),
        ),
    ]);
    if websocket {
        server.enable_websocket(8);
    }
    let server = Arc::new(RwLock::new(server));
    server
        .write()
        .start_rpc_server(Arc::downgrade(&server), None)
        .expect("start test rpc server");
    let address = server.read().local_addr().expect("bound address");
    (server, address)
}

/// Reads until the server closes the connection. A reset counts as closed.
async fn read_until_closed<R: AsyncRead + Unpin>(stream: &mut R) -> Vec<u8> {
    let mut received = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return received,
            Ok(read) => received.extend_from_slice(&chunk[..read]),
        }
    }
}

/// A gate with no credentials and the given body limits, in seconds and
/// bytes.
fn body_gate(total: u64, idle: u64, max_len: usize) -> Arc<HttpGate> {
    let settings = RpcServerConfig {
        request_body_timeout: total,
        request_body_idle_timeout: idle,
        max_request_body_size: max_len,
        ..Default::default()
    };
    Arc::new(HttpGate::new(Arc::new(None), &settings))
}

/// Runs `request` through `gate` and reports how long the gate took.
async fn timed<S>(
    gate: &Arc<HttpGate>,
    request: Request<TestBody>,
    service: S,
) -> (Result<HttpResponse, BodyReadError>, Duration)
where
    S: Service<Request<BufferedBody>, Response = HttpResponse, Error = Infallible>,
{
    let started = tokio::time::Instant::now();
    let result = Arc::clone(gate)
        .serve_scoped(peer(), request, service)
        .await;
    (result, started.elapsed())
}

/// Paused time moves from one timer to the next, each rounded up to a
/// millisecond.
fn assert_took(elapsed: Duration, expected: Duration) {
    assert!(
        elapsed >= expected && elapsed < expected + Duration::from_millis(50),
        "took {elapsed:?}, expected {expected:?}"
    );
}

const POST_HEAD: &str = "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
                         Connection: close\r\n";

/// The head of a POST that declares `content_length` body bytes.
fn post_head(content_length: usize) -> String {
    format!("{POST_HEAD}Content-Length: {content_length}\r\n\r\n")
}

/// A complete POST of `body`.
fn post_request(body: &[u8]) -> Vec<u8> {
    let mut request = post_head(body.len()).into_bytes();
    request.extend_from_slice(body);
    request
}

/// Everything the server sends before it closes the connection. The wait is
/// far shorter than any deadline a test wants to show was not the cause.
async fn response_of<R: AsyncRead + Unpin>(stream: &mut R) -> String {
    let received = tokio::time::timeout(Duration::from_secs(20), read_until_closed(stream))
        .await
        .expect("server must close the connection");
    String::from_utf8_lossy(&received).into_owned()
}

/// Sends `request` on a new connection and returns the server's response.
async fn exchange(address: SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(address).await.expect("connect");
    // A connection the server does not want may already be closed.
    let _ = stream.write_all(request).await;
    response_of(&mut stream).await
}

/// Reads the response head of `stream`, up to the empty line that ends it.
async fn response_head<R: AsyncRead + Unpin>(stream: &mut R) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte).await.expect("response head");
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            return String::from_utf8_lossy(&head).into_owned();
        }
    }
}

/// A client WebSocket text frame carrying `payload`, masked as a client's
/// frames must be (here with a zero key, which leaves the payload as is).
fn ws_text_frame(payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() < 126, "a short frame is enough here");
    let mut frame = vec![0x81, 0x80 | payload.len() as u8];
    frame.extend_from_slice(&[0, 0, 0, 0]);
    frame.extend_from_slice(payload);
    frame
}

/// Reads one WebSocket frame from `stream` and returns its payload. Servers
/// send their frames unmasked.
async fn ws_frame_payload<R: AsyncRead + Unpin>(stream: &mut R) -> Vec<u8> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await.expect("frame head");
    assert_eq!(head[0] & 0x0f, 0x1, "a text frame is expected");
    assert_eq!(head[1] & 0x80, 0, "a server frame is not masked");
    let len = match head[1] & 0x7f {
        len @ 0..=125 => len as usize,
        126 => {
            let mut extended = [0u8; 2];
            stream
                .read_exact(&mut extended)
                .await
                .expect("frame length");
            u16::from_be_bytes(extended) as usize
        }
        _ => panic!("a short frame is expected"),
    };
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .await
        .expect("frame payload");
    payload
}

#[path = "gate_tests/part_1.rs"]
mod part_1;
#[path = "gate_tests/part_2.rs"]
mod part_2;
