//! Unit tests for Better Stack log forwarding.

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use super::{BetterStackSection, enqueue_line, read_source_token, start_forwarder};
use tracing_subscriber::fmt::MakeWriter;

/// One captured POST request.
#[derive(Debug, Clone)]
struct CapturedRequest {
    authorization: Option<String>,
    content_type: Option<String>,
    body: String,
}

struct PostCaptureServer {
    url: String,
    requests: Arc<(Mutex<Vec<CapturedRequest>>, std::sync::Condvar)>,
}

impl PostCaptureServer {
    fn serve(expected: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();
        let requests: Arc<(Mutex<Vec<CapturedRequest>>, std::sync::Condvar)> =
            Arc::new((Mutex::new(Vec::new()), std::sync::Condvar::new()));
        let shared = requests.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten().take(expected) {
                let mut stream = stream;
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                // Head first, then exactly content-length body bytes.
                loop {
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..read]);
                    let head_end = raw
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map(|position| position + 4);
                    if let Some(head_end) = head_end {
                        let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
                        let content_length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if raw.len() >= head_end + content_length {
                            break;
                        }
                    }
                }
                let head_end = raw
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|position| position + 4)
                    .unwrap_or(raw.len());
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let body = String::from_utf8_lossy(&raw[head_end..]).to_string();
                let find_header = |name: &str| {
                    head.lines().find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower.strip_prefix(&format!("{name}:")).map(|_| {
                            line.split_once(':')
                                .map(|(_, value)| value.trim().to_string())
                                .unwrap_or_default()
                        })
                    })
                };
                let request = CapturedRequest {
                    authorization: find_header("authorization"),
                    content_type: find_header("content-type"),
                    body,
                };
                {
                    let (lock, signal) = &*shared;
                    lock.lock().expect("request lock").push(request);
                    signal.notify_all();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/"),
            requests,
        }
    }

    /// Waits until at least one request was captured.
    fn wait_first_request(&self, timeout: Duration) -> CapturedRequest {
        let deadline = std::time::Instant::now() + timeout;
        let (lock, signal) = &*self.requests;
        let mut guard = lock.lock().expect("request lock");
        while guard.is_empty() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for a POST request");
            // A wake that is not a timeout may still be spurious; the loop re-checks.
            let (guard_next, _result) = signal.wait_timeout(guard, remaining).expect("wait");
            guard = guard_next;
        }
        guard[0].clone()
    }
}

fn unique_token_env(tag: &str) -> String {
    format!("NEO_TEST_BETTERSTACK_TOKEN_{tag}")
}

#[test]
fn read_source_token_fails_closed_when_missing() {
    let name = unique_token_env("missing");
    unsafe {
        std::env::remove_var(&name);
    }
    let error = read_source_token(&name).expect_err("missing token fails");
    assert!(error.to_string().contains(&name));
}

#[test]
fn read_source_token_trims_surrounding_whitespace() {
    let name = unique_token_env("trim");
    unsafe {
        std::env::set_var(&name, "  token-value  ");
    }
    let token = read_source_token(&name).expect("token read");
    assert_eq!(token.as_str(), "token-value");
    unsafe {
        std::env::remove_var(&name);
    }
}

#[test]
fn disabled_section_yields_inert_writer() {
    let section = BetterStackSection::default();
    let (writer, status) = start_forwarder(&section).expect("inert forwarder");
    let mut line_writer = writer.make_writer();
    line_writer
        .write_all(b"this line goes nowhere\n")
        .expect("inert write succeeds");
    line_writer.flush().expect("inert flush succeeds");
    let report = status.report();
    assert!(!report.enabled);
    assert_eq!(report.sent_lines, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn enabled_section_without_token_fails_closed() {
    let name = unique_token_env("absent");
    unsafe {
        std::env::remove_var(&name);
    }
    let section = BetterStackSection {
        enabled: true,
        source_token_env: name,
        ..BetterStackSection::default()
    };
    let Err(error) = start_forwarder(&section) else {
        panic!("expected the missing source token to fail closed");
    };
    assert!(error.to_string().contains("source token"));
}

#[tokio::test(flavor = "multi_thread")]
async fn forwarder_posts_lines_with_bearer_token() {
    let server = PostCaptureServer::serve(1);
    let token_env = unique_token_env("live");
    unsafe {
        std::env::set_var(&token_env, "test-token-1234");
    }
    let section = BetterStackSection {
        enabled: true,
        source_token_env: token_env.clone(),
        endpoint: server.url.clone(),
        batch_size: 8,
        flush_interval_ms: 100,
        max_queue: 100,
        ..BetterStackSection::default()
    };
    let (writer, status) = start_forwarder(&section).expect("forwarder starts");
    assert!(status.report().enabled);

    let mut line_writer = writer.make_writer();
    line_writer
        .write_all(b"{\"level\":\"INFO\",\"message\":\"first\"}\n{\"level\":\"INFO\",\"message\":\"second\"}\n")
        .expect("line write succeeds");
    line_writer.flush().expect("flush succeeds");
    drop(line_writer);
    drop(writer);

    let request = server.wait_first_request(Duration::from_secs(10));
    assert_eq!(
        request.authorization.as_deref(),
        Some("Bearer test-token-1234")
    );
    assert_eq!(request.content_type.as_deref(), Some("text/plain"));
    assert!(request.body.contains("\"first\""));
    assert!(request.body.contains("\"second\""));

    // The status counters catch up once the POST is acknowledged.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let report = status.report();
        if report.sent_lines >= 2 && report.batches >= 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "status never counted the send"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unsafe {
        std::env::remove_var(&token_env);
    }
}

#[test]
fn line_writer_splits_and_flushes_partial_lines() {
    // A closed channel deterministically exercises the drop accounting path.
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(1);
    let status = Arc::new(super::BetterStackStatus::new(true));
    let forward = Arc::new(super::ForwardInner {
        tx: tx.clone(),
        status: status.clone(),
    });
    drop(rx);

    let mut line_writer = super::ForwardingLineWriter {
        forward: Some(forward),
        buf: String::new(),
    };
    // No newline yet: the line stays buffered.
    line_writer.write_all(b"partial").expect("buffered write");
    assert_eq!(status.report().dropped_lines, 0);
    // flush() sends the trailing partial line; the closed channel counts it.
    line_writer.flush().expect("flush");
    let report = status.report();
    assert_eq!(report.dropped_lines, 1);
    assert_eq!(report.sent_lines, 0);

    // Newline-terminated lines are dispatched immediately (and counted as
    // dropped on the closed channel).
    line_writer.write_all(b"a\nb\n\n").expect("line write");
    assert_eq!(status.report().dropped_lines, 3);

    // Enqueueing on a full channel counts a drop too.
    let (full_tx, full_rx) = tokio::sync::mpsc::channel::<String>(1);
    full_tx
        .try_send("only slot".to_string())
        .expect("fill channel");
    enqueue_line(
        &super::ForwardInner {
            tx: full_tx,
            status: status.clone(),
        },
        "overflow line",
    );
    drop(full_rx);
    assert_eq!(status.report().dropped_lines, 4);
}

#[test]
fn status_report_is_non_destructive() {
    let status = super::BetterStackStatus::new(true);
    status.note_error("HTTP 503 Service Unavailable".to_string());

    let first = status.report();
    let second = status.report();
    assert_eq!(first.send_errors, 1);
    assert_eq!(second.send_errors, 1);
    assert_eq!(
        first.last_error.as_deref(),
        Some("HTTP 503 Service Unavailable")
    );
    assert_eq!(first.last_error, second.last_error);
}
