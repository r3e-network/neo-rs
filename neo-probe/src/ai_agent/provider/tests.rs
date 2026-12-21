use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

fn spawn_redirect_server(location: &str) -> (Url, mpsc::Receiver<String>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect server");
    let address = listener.local_addr().expect("redirect server address");
    let location = location.to_owned();
    let (request_sender, request_receiver) = mpsc::channel();
    let task = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept provider request");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set request read timeout");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).expect("read provider request");
            if count == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..count]);
        }
        request_sender
            .send(String::from_utf8_lossy(&request).into_owned())
            .expect("capture provider request");
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(response.as_bytes())
            .expect("write redirect response");
    });
    (
        Url::parse(&format!("http://{address}/v1/complete")).expect("provider URL"),
        request_receiver,
        task,
    )
}

fn provider_config(endpoint: Url, credential_env: &str) -> HttpProviderConfig {
    let limits = RuntimeLimits {
        request_timeout_ms: 500,
        max_retries: 0,
        ..Default::default()
    };
    HttpProviderConfig {
        endpoint,
        model: "redirect-security-test".to_owned(),
        credential_env: Some(CredentialEnv::new(credential_env).expect("credential reference")),
        limits,
    }
}

fn request() -> ModelRequest {
    ModelRequest {
        system_instruction: "diagnose only".to_owned(),
        evidence_json: "{}".to_owned(),
        max_output_tokens: 16,
    }
}

fn spawn_body_server(status: &str, chunked: bool) -> (Url, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind body server");
    let address = listener.local_addr().expect("body server address");
    let payload = format!(
        "{}{}",
        " ".repeat(MAX_RESPONSE_BYTES),
        r#"{"choices":[{"message":{"content":"{}"}}]}"#
    );
    let body = if chunked {
        let mut body = format!("{:x}\r\n", payload.len());
        body.push_str(&payload);
        body.push_str("\r\n0\r\n\r\n");
        body
    } else {
        payload
    };
    let status = status.to_owned();
    let task = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept provider request");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set request read timeout");
        let mut buffer = [0_u8; 4096];
        while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).expect("read provider request");
            if count == 0 {
                break;
            }
        }
        let framing = if chunked {
            "Transfer-Encoding: chunked\r\n".to_owned()
        } else {
            format!("Content-Length: {}\r\n", body.len())
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{framing}Connection: close\r\n\r\n{body}"
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.shutdown(std::net::Shutdown::Write);
    });
    (
        Url::parse(&format!("http://{address}/v1/complete")).expect("provider URL"),
        task,
    )
}

#[tokio::test]
async fn provider_rejects_oversized_success_and_error_bodies() {
    for (status, chunked, expected) in [
        ("200 OK", false, "success"),
        ("200 OK", true, "chunked"),
        ("500 Internal Server Error", false, "error"),
    ] {
        let (endpoint, task) = spawn_body_server(status, chunked);
        let mut config = provider_config(endpoint, "NEO_TEST_BODY_KEY");
        // A loopback provider needs no credential.
        config.credential_env = None;
        let provider = OllamaProvider::new(config).expect("Ollama provider");

        let result = provider.complete(request()).await;
        match expected {
            "error" => assert!(
                matches!(result, Err(ProviderError::Http { status: 500, .. })),
                "{status} chunked={chunked}: {result:?}"
            ),
            _ => assert!(
                matches!(
                    result,
                    Err(ProviderError::InvalidResponse(ref message)) if message.contains("limit")
                ),
                "{status} chunked={chunked}: {result:?}"
            ),
        }
        task.join().expect("body server task");
    }
}

#[tokio::test]
async fn all_llm_http_clients_reject_redirects_without_forwarding_credentials() {
    let cases = [
        (
            ProviderKind::OpenAiCompatible,
            "NEO_TEST_OPENAI_REDIRECT_KEY",
        ),
        (ProviderKind::Anthropic, "NEO_TEST_ANTHROPIC_REDIRECT_KEY"),
        (ProviderKind::Ollama, "NEO_TEST_OLLAMA_REDIRECT_KEY"),
        (ProviderKind::Hermes, "NEO_TEST_HERMES_REDIRECT_KEY"),
    ];

    for (kind, credential_env) in cases {
        let credential = format!("task16-{kind:?}-secret").to_ascii_lowercase();
        // SAFETY: this test owns unique variable names and runs all cases serially.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var(credential_env, &credential);
        }
        let redirect_target = TcpListener::bind("127.0.0.1:0").expect("bind redirect target");
        redirect_target
            .set_nonblocking(true)
            .expect("set redirect target nonblocking");
        let target_address = redirect_target
            .local_addr()
            .expect("redirect target address");
        let (endpoint, captured_request, redirect_task) =
            spawn_redirect_server(&format!("http://{target_address}/credential-leak"));
        let config = provider_config(endpoint, credential_env);
        let provider: Box<dyn ModelProvider> = match kind {
            ProviderKind::OpenAiCompatible => {
                Box::new(OpenAiCompatibleProvider::new(config).expect("OpenAI provider"))
            }
            ProviderKind::Anthropic => {
                Box::new(AnthropicProvider::new(config).expect("Anthropic provider"))
            }
            ProviderKind::Ollama => Box::new(OllamaProvider::new(config).expect("Ollama provider")),
            ProviderKind::Hermes => {
                Box::new(crate::ai_agent::HermesProvider::new(config).expect("Hermes provider"))
            }
        };

        let result = provider.complete(request()).await;
        assert!(matches!(
            result,
            Err(ProviderError::Http { status: 302, .. })
        ));
        redirect_task.join().expect("redirect server task");
        let initial_request = captured_request
            .recv_timeout(Duration::from_secs(1))
            .expect("captured initial provider request")
            .to_ascii_lowercase();
        assert!(initial_request.contains(&credential));
        assert!(matches!(
            redirect_target.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        // SAFETY: this test removes only the unique variable it set above.
        #[allow(unsafe_code)]
        unsafe {
            std::env::remove_var(credential_env);
        }
    }
}

#[test]
fn credential_env_deserialization_validates_format() {
    let valid: CredentialEnv = serde_json::from_str("\"OPENAI_API_KEY\"").unwrap();
    assert_eq!(valid.name(), "OPENAI_API_KEY");

    for invalid in ["\"\"", "\"lowercase_key\"", "\"1INVALID\"", "\"BAD-KEY\""] {
        assert!(
            serde_json::from_str::<CredentialEnv>(invalid).is_err(),
            "accepted {invalid}"
        );
    }
}

#[test]
fn endpoint_is_allowed_handles_ipv6_loopback_and_rejects_remote_http() {
    assert!(endpoint_is_allowed(
        &Url::parse("http://[::1]:11434/api/chat").unwrap()
    ));
    assert!(endpoint_is_allowed(
        &Url::parse("http://127.0.0.1:11434/api/chat").unwrap()
    ));
    assert!(endpoint_is_allowed(
        &Url::parse("http://LOCALHOST:11434/api/chat").unwrap()
    ));
    assert!(endpoint_is_allowed(
        &Url::parse("https://api.example.com/v1/chat").unwrap()
    ));
    assert!(!endpoint_is_allowed(
        &Url::parse("http://example.com/v1/chat").unwrap()
    ));
    assert!(!endpoint_is_allowed(
        &Url::parse("http://[::ffff:192.0.2.1]:11434/api/chat").unwrap()
    ));
}

#[test]
fn hermes_json_payload_strips_think_blocks_and_unwraps_tool_calls() {
    let raw = "<think>analyzing telemetry\nchecking peer scores</think>\n{\"summary\":\"ok\",\"severity\":\"low\"}";
    assert_eq!(
        extract_hermes_json_payload(raw),
        "{\"summary\":\"ok\",\"severity\":\"low\"}"
    );

    let tool_wrapped = "<think>reasoning</think>\n<tool_call>\n{\"name\":\"diagnose\",\"arguments\":{\"summary\":\"peer flood\"}}\n</tool_call>";
    assert_eq!(
        extract_hermes_json_payload(tool_wrapped),
        "{\"name\":\"diagnose\",\"arguments\":{\"summary\":\"peer flood\"}}"
    );

    let plain = "  {\"status\":\"healthy\"}  ";
    assert_eq!(
        extract_hermes_json_payload(plain),
        "{\"status\":\"healthy\"}"
    );
}

#[tokio::test]
async fn governed_provider_resets_budget_after_sliding_window_elapses() {
    struct OkProvider;

    #[async_trait]
    impl ModelProvider for OkProvider {
        async fn complete(&self, _request: ModelRequest) -> Result<ModelResponse, ProviderError> {
            Ok(ModelResponse {
                content: "ok".to_owned(),
                input_tokens: Some(1),
                output_tokens: Some(1),
            })
        }
    }

    let limits = RuntimeLimits {
        request_timeout_ms: 500,
        max_concurrency: 1,
        request_budget: 1,
        token_budget: 100_000,
        budget_window_ms: 25,
        max_retries: 0,
        ..Default::default()
    };
    let provider = GovernedProvider::new(OkProvider, limits).unwrap();
    assert!(provider.complete(request()).await.is_ok());
    assert!(matches!(
        provider.complete(request()).await,
        Err(ProviderError::BudgetExhausted)
    ));
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(provider.complete(request()).await.is_ok());
}
