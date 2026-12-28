//! Strict JSON-RPC upstream adapter. No response field is parsed lossily.

use crate::config::{UpstreamConfig, UpstreamCredentials};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures::StreamExt;
use neo_cryptography::Base64;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{Hardfork, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use url::Url;

/// Identifies one of the two external Neo reference node implementations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// Official C# `neo-cli` reference node.
    NeoCli,
    /// Go `neo-go` reference node.
    NeoGo,
}

impl NodeKind {
    /// Both supported upstream node kinds.
    pub const ALL: [Self; 2] = [Self::NeoCli, Self::NeoGo];

    /// Returns the snake-case identifier string for this node kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeoCli => "neo_cli",
            Self::NeoGo => "neo_go",
        }
    }
}

/// Normalized per-trigger execution receipt extracted from a block application log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    /// Execution trigger name (such as `OnPersist` or `Application`).
    pub trigger: String,
    /// Final NeoVM state name reported for this execution.
    pub vm_state: String,
    /// Total GAS consumed in datoshi.
    pub gas_consumed: i64,
    /// Whether the execution recorded a non-empty fault exception.
    pub has_exception: bool,
}

/// Complete block payload, hashes, and execution logs fetched from an upstream node.
#[derive(Debug, Clone)]
pub struct BlockEvidence {
    /// Raw serialized block bytes.
    pub raw_block: Vec<u8>,
    /// Reported block hash.
    pub block_hash: UInt256,
    /// Reported state root hash for the block.
    pub state_root: UInt256,
    /// Application log execution receipts associated with the block.
    pub executions: Vec<ExecutionReceipt>,
}

/// Strict JSON-RPC client interface for querying an upstream Neo node.
#[async_trait]
pub trait NodeRpc: Send + Sync {
    /// Returns which reference node implementation this client targets.
    fn kind(&self) -> NodeKind;
    /// Fetches the raw `getversion` JSON object from the upstream node.
    async fn protocol_identity(&self) -> Result<Value>;
    /// Fetches the current block count (`height + 1`) from the upstream node.
    async fn block_count(&self) -> Result<u32>;
    /// Fetches raw block bytes, block hash, state root, and execution logs for `height`.
    async fn block_evidence(&self, height: u32) -> Result<BlockEvidence>;
}

/// HTTP(S) JSON-RPC client for a single configured upstream Neo node.
pub struct HttpNode {
    kind: NodeKind,
    client: reqwest::Client,
    url: Url,
    credentials: Option<UpstreamCredentials>,
    timeout: Duration,
    max_response_bytes: usize,
    max_block_bytes: usize,
    next_id: AtomicU64,
}

impl std::fmt::Debug for HttpNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpNode")
            .field("kind", &self.kind)
            .field("url", &self.url)
            .field("has_credentials", &self.credentials.is_some())
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_block_bytes", &self.max_block_bytes)
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl HttpNode {
    /// Builds a new [`HttpNode`] client wrapped in `Arc` from `config` and size/timeout limits.
    pub fn new(
        kind: NodeKind,
        config: &UpstreamConfig,
        timeout: Duration,
        max_response_bytes: usize,
        max_block_bytes: usize,
    ) -> Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .context("failed to construct upstream HTTP client")?;
        Ok(Arc::new(Self {
            kind,
            client,
            url: config.parsed_url()?,
            credentials: config.credentials()?,
            timeout,
            max_response_bytes,
            max_block_bytes,
            next_id: AtomicU64::new(1),
        }))
    }

    /// Forwards a raw JSON-RPC request payload to the upstream node with bounded response reading.
    pub async fn send_raw(&self, body: &[u8]) -> Result<Vec<u8>> {
        let mut request = self
            .client
            .post(self.url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_vec());
        if let Some(credentials) = &self.credentials {
            request = request.basic_auth(
                credentials.username.as_str(),
                Some(credentials.password.as_str()),
            );
        }
        let response = request
            .send()
            .await
            .context("upstream HTTP request failed")?;
        let status = response.status();
        if !status.is_success() {
            bail!("upstream returned HTTP {status}");
        }
        if let Some(length) = response.content_length()
            && length > self.max_response_bytes as u64
        {
            bail!("upstream response exceeds configured limit");
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("failed while reading upstream response")?;
            if bytes.len().saturating_add(chunk.len()) > self.max_response_bytes {
                bail!("upstream response exceeds configured limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        let bytes = self.send_raw(&serde_json::to_vec(&request)?).await?;
        let response: Value = serde_json::from_slice(&bytes).context("invalid upstream JSON")?;
        let object = response
            .as_object()
            .context("upstream response is not an object")?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || object.get("id") != Some(&json!(id))
        {
            bail!("upstream JSON-RPC envelope or id is invalid");
        }
        if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown upstream error");
            bail!("upstream {method} failed with JSON-RPC {code}: {message}");
        }
        object
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("upstream {method} omitted result"))
    }
}

#[async_trait]
impl NodeRpc for HttpNode {
    fn kind(&self) -> NodeKind {
        self.kind
    }

    async fn protocol_identity(&self) -> Result<Value> {
        self.call("getversion", json!([])).await
    }

    async fn block_count(&self) -> Result<u32> {
        strict_u32(&self.call("getblockcount", json!([])).await?, "block count")
    }

    async fn block_evidence(&self, height: u32) -> Result<BlockEvidence> {
        let total_budget = self.timeout.saturating_mul(6).max(Duration::from_secs(30));
        tokio::time::timeout(total_budget, async {
            let encoded = self.call("getblock", json!([height, false])).await?;
            let encoded = encoded
                .as_str()
                .context("getblock result is not a string")?;
            if encoded.len() > self.max_block_bytes.saturating_mul(2) {
                bail!("encoded block exceeds configured limit");
            }
            let raw_block =
                Base64::try_decode(encoded).context("getblock result is not canonical Base64")?;
            if raw_block.len() > self.max_block_bytes {
                bail!("decoded block exceeds configured limit");
            }

            let hash = self.call("getblockhash", json!([height])).await?;
            let block_hash = parse_hash(hash.as_str(), "block hash")?;

            let mut reader = MemoryReader::new(&raw_block);
            let block = <Block as Serializable>::deserialize(&mut reader)
                .context("failed to decode upstream raw block")?;
            if reader.position() != raw_block.len() {
                bail!("upstream raw block has trailing bytes");
            }
            let decoded_hash = block
                .computed_hash()
                .context("failed to compute decoded block hash")?;
            if decoded_hash != block_hash {
                bail!("decoded block hash {decoded_hash} does not match getblockhash {block_hash}");
            }

            let root = self.call("getstateroot", json!([height])).await?;
            if strict_u32(
                root.get("index").context("state root index missing")?,
                "state index",
            )? != height
            {
                bail!("state root height does not match requested height");
            }
            let state_root =
                parse_hash(root.get("roothash").and_then(Value::as_str), "state root")?;

            let log = self
                .call("getapplicationlog", json!([block_hash.to_string()]))
                .await?;
            if let Some(log_hash) = log.get("blockhash")
                && parse_hash(log_hash.as_str(), "application-log block hash")? != block_hash
            {
                bail!("application log belongs to another block");
            }
            let block_executions = parse_executions(&log, "application log executions missing")?;

            // Bound per-block transaction receipt fanout to 8 concurrent RPCs while preserving order.
            let tx_hashes: Vec<UInt256> = block
                .transactions
                .iter()
                .map(neo_protocol::payloads::Transaction::hash)
                .collect();
            let mut tx_results =
                futures::stream::iter(tx_hashes.into_iter().map(|tx_hash| async move {
                    let tx_log = self
                        .call("getapplicationlog", json!([tx_hash.to_string()]))
                        .await
                        .with_context(|| {
                            format!("failed to fetch application log for tx {tx_hash}")
                        })?;
                    if let Some(log_txid) = tx_log.get("txid")
                        && parse_hash(log_txid.as_str(), "application-log txid")? != tx_hash
                    {
                        bail!("application log txid belongs to another transaction");
                    }
                    let context_msg =
                        format!("application log executions missing for tx {tx_hash}");
                    parse_executions(&tx_log, &context_msg)
                }))
                .buffered(8);
            let mut tx_executions = Vec::with_capacity(block.transactions.len());
            while let Some(res) = tx_results.next().await {
                tx_executions.extend(res?);
            }

            let executions = assemble_block_executions(block_executions, tx_executions);

            Ok(BlockEvidence {
                raw_block,
                block_hash,
                state_root,
                executions,
            })
        })
        .await
        .with_context(|| format!("block evidence fetch timed out for height {height}"))?
    }
}

fn parse_executions(log: &Value, missing_context: &str) -> Result<Vec<ExecutionReceipt>> {
    log.get("executions")
        .and_then(Value::as_array)
        .with_context(|| missing_context.to_owned())?
        .iter()
        .map(parse_execution)
        .collect()
}

fn assemble_block_executions(
    block_executions: Vec<ExecutionReceipt>,
    tx_executions: Vec<ExecutionReceipt>,
) -> Vec<ExecutionReceipt> {
    let post_persist_pos = block_executions
        .iter()
        .position(|exec| exec.trigger == "PostPersist")
        .unwrap_or(block_executions.len());
    let mut combined = Vec::with_capacity(block_executions.len() + tx_executions.len());
    let mut iter = block_executions.into_iter();
    combined.extend(iter.by_ref().take(post_persist_pos));
    combined.extend(tx_executions);
    combined.extend(iter);
    combined
}

/// Strictly parses an application log execution entry into an [`ExecutionReceipt`].
pub fn parse_execution(value: &Value) -> Result<ExecutionReceipt> {
    let has_exception = match value.get("exception") {
        None | Some(Value::Null) => false,
        Some(Value::String(message)) => !message.is_empty(),
        Some(_) => bail!("execution exception is not a string or null"),
    };
    Ok(ExecutionReceipt {
        trigger: value
            .get("trigger")
            .and_then(Value::as_str)
            .context("execution trigger missing")?
            .to_owned(),
        vm_state: value
            .get("vmstate")
            .and_then(Value::as_str)
            .context("execution vmstate missing")?
            .to_owned(),
        gas_consumed: strict_i64(
            value.get("gasconsumed").context("execution gas missing")?,
            "gas consumed",
        )?,
        has_exception,
    })
}

/// Parses a required hex `UInt256` hash string for `field`.
pub fn parse_hash(value: Option<&str>, field: &str) -> Result<UInt256> {
    let value = value.with_context(|| format!("{field} is not a string"))?;
    UInt256::parse(value).map_err(|error| anyhow::anyhow!("invalid {field}: {error}"))
}

/// Strictly converts an unsigned JSON integer value to `u32`.
pub fn strict_u32(value: &Value, field: &str) -> Result<u32> {
    let number = value
        .as_u64()
        .with_context(|| format!("{field} is not an unsigned integer"))?;
    u32::try_from(number).with_context(|| format!("{field} exceeds u32"))
}

/// Strictly parses a signed 64-bit integer from a JSON number or decimal string.
pub fn strict_i64(value: &Value, field: &str) -> Result<i64> {
    if let Some(number) = value.as_i64() {
        return Ok(number);
    }
    value
        .as_str()
        .with_context(|| format!("{field} is not an integer or decimal string"))?
        .parse()
        .with_context(|| format!("{field} is not a signed 64-bit integer"))
}

/// Verifies that an upstream `getversion` response matches the expected [`ProtocolSettings`].
pub fn validate_protocol_identity(identity: &Value, settings: &ProtocolSettings) -> Result<()> {
    let protocol = identity
        .get("protocol")
        .and_then(Value::as_object)
        .context("getversion protocol object missing")?;
    let value = |field: &str| -> Result<&Value> {
        protocol
            .get(field)
            .with_context(|| format!("getversion protocol.{field} missing"))
    };
    let checks = [
        ("network", u64::from(settings.network)),
        ("addressversion", u64::from(settings.address_version)),
        (
            "maxtransactionsperblock",
            u64::from(settings.max_transactions_per_block),
        ),
        (
            "maxvaliduntilblockincrement",
            u64::from(settings.max_valid_until_block_increment),
        ),
        (
            "maxtraceableblocks",
            u64::from(settings.max_traceable_blocks),
        ),
    ];
    for (field, expected) in checks {
        let actual = value(field)?
            .as_u64()
            .with_context(|| format!("protocol.{field} is not an unsigned integer"))?;
        if actual != expected {
            bail!("protocol.{field}={actual} does not match expected {expected}");
        }
    }
    let block_time = protocol
        .get("msperblock")
        .or_else(|| protocol.get("millisecondsperblock"))
        .context("getversion protocol.msperblock missing")?
        .as_u64()
        .context("protocol.msperblock is not an unsigned integer")?;
    if block_time != u64::from(settings.milliseconds_per_block) {
        bail!(
            "protocol.msperblock={block_time} does not match expected {}",
            settings.milliseconds_per_block
        );
    }
    for (field, expected) in [
        ("validatorscount", i64::from(settings.validators_count)),
        (
            "memorypoolmaxtransactions",
            i64::from(settings.memory_pool_max_transactions),
        ),
        (
            "initialgasdistribution",
            settings.initial_gas_distribution as i64,
        ),
    ] {
        let actual = strict_i64(value(field)?, field)?;
        if actual != expected {
            bail!("protocol.{field}={actual} does not match expected {expected}");
        }
    }
    let committee = value("standbycommittee")?
        .as_array()
        .context("standbycommittee is not an array")?
        .iter()
        .map(|key| {
            key.as_str()
                .context("standby committee key is not a string")
                .map(str::to_owned)
        })
        .collect::<Result<Vec<_>>>()?;
    let expected_committee = settings
        .standby_committee
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if committee != expected_committee {
        bail!("standby committee does not match protocol settings");
    }
    let actual_hardforks = parse_hardforks(value("hardforks")?)?;
    let expected_hardforks = settings
        .hardforks
        .iter()
        .map(|(fork, height)| (*fork, *height))
        .collect::<std::collections::BTreeMap<_, _>>();
    if actual_hardforks != expected_hardforks {
        bail!(
            "hardfork configuration mismatch: actual={actual_hardforks:?}, expected={expected_hardforks:?}"
        );
    }
    Ok(())
}

fn parse_hardforks(value: &Value) -> Result<std::collections::BTreeMap<Hardfork, u32>> {
    let mut result = std::collections::BTreeMap::new();
    match value {
        Value::Object(entries) => {
            for (name, height) in entries {
                insert_hardfork(&mut result, name, height)?;
            }
        }
        Value::Array(entries) => {
            for entry in entries {
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .context("hardfork name missing")?;
                let height = entry
                    .get("blockheight")
                    .context("hardfork blockheight missing")?;
                insert_hardfork(&mut result, name, height)?;
            }
        }
        _ => bail!("hardforks must be an object or an array"),
    }
    Ok(result)
}

fn insert_hardfork(
    result: &mut std::collections::BTreeMap<Hardfork, u32>,
    name: &str,
    height: &Value,
) -> Result<()> {
    let fork = name
        .parse::<Hardfork>()
        .map_err(|error| anyhow::anyhow!("unknown reported {error}"))?;
    let height = strict_u32(height, "hardfork block height")?;
    if result.insert(fork, height).is_some() {
        bail!("hardfork {name} is reported more than once");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(settings: &ProtocolSettings, go_shape: bool) -> Value {
        let hardforks = if go_shape {
            json!(
                settings
                    .hardforks
                    .iter()
                    .map(|(fork, height)| json!({"name": fork.name(), "blockheight": height}))
                    .collect::<Vec<_>>()
            )
        } else {
            json!(
                settings
                    .hardforks
                    .iter()
                    .map(|(fork, height)| (fork.name().to_owned(), *height))
                    .collect::<std::collections::BTreeMap<_, _>>()
            )
        };
        json!({
            "protocol": {
                "network": settings.network,
                "addressversion": settings.address_version,
                "msperblock": settings.milliseconds_per_block,
                "maxtransactionsperblock": settings.max_transactions_per_block,
                "maxvaliduntilblockincrement": settings.max_valid_until_block_increment,
                "maxtraceableblocks": settings.max_traceable_blocks,
                "validatorscount": settings.validators_count,
                "memorypoolmaxtransactions": settings.memory_pool_max_transactions,
                "initialgasdistribution": settings.initial_gas_distribution,
                "standbycommittee": settings.standby_committee.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "hardforks": hardforks,
            }
        })
    }

    #[test]
    fn accepts_exact_neo_cli_and_neo_go_protocol_shapes() {
        let settings = ProtocolSettings::default();
        validate_protocol_identity(&identity(&settings, false), &settings).unwrap();
        validate_protocol_identity(&identity(&settings, true), &settings).unwrap();

        let mut legacy_time = identity(&settings, false);
        let protocol = legacy_time["protocol"].as_object_mut().unwrap();
        let milliseconds = protocol.remove("msperblock").unwrap();
        protocol.insert("millisecondsperblock".to_owned(), milliseconds);
        validate_protocol_identity(&legacy_time, &settings).unwrap();
    }

    #[test]
    fn execution_exception_requires_a_string_null_or_missing_value() {
        let receipt = |exception: Option<Value>| {
            let mut execution = json!({
                "trigger": "Application",
                "vmstate": "HALT",
                "gasconsumed": "0",
            });
            if let Some(exception) = exception {
                execution["exception"] = exception;
            }
            parse_execution(&execution)
        };

        assert!(!receipt(None).unwrap().has_exception);
        assert!(!receipt(Some(Value::Null)).unwrap().has_exception);
        assert!(!receipt(Some(json!(""))).unwrap().has_exception);
        assert!(receipt(Some(json!("boom"))).unwrap().has_exception);
        for rejected in [
            json!(7),
            json!(true),
            json!(["boom"]),
            json!({"message": "boom"}),
        ] {
            assert!(
                receipt(Some(rejected))
                    .unwrap_err()
                    .to_string()
                    .contains("exception is not a string or null")
            );
        }
    }

    #[test]
    fn rejects_duplicate_unknown_and_missing_hardforks() {
        let settings = ProtocolSettings::default();
        let mut duplicate = identity(&settings, true);
        let entries = duplicate["protocol"]["hardforks"].as_array_mut().unwrap();
        entries.push(entries[0].clone());
        assert!(
            validate_protocol_identity(&duplicate, &settings)
                .unwrap_err()
                .to_string()
                .contains("more than once")
        );

        let mut unknown = identity(&settings, true);
        unknown["protocol"]["hardforks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "HF_Unknown", "blockheight": 0}));
        assert!(validate_protocol_identity(&unknown, &settings).is_err());

        let mut missing = identity(&settings, false);
        let hardforks = missing["protocol"]["hardforks"].as_object_mut().unwrap();
        let first = hardforks.keys().next().cloned().unwrap();
        hardforks.remove(&first);
        assert!(
            validate_protocol_identity(&missing, &settings)
                .unwrap_err()
                .to_string()
                .contains("hardfork configuration mismatch")
        );
    }

    #[tokio::test]
    async fn block_evidence_fetches_tx_logs_and_preserves_persist_order() {
        use bytes::Bytes;
        use http_body_util::{BodyExt, Full};
        use hyper::server::conn::http1;
        use hyper::service::service_fn;
        use hyper::{Request, Response, body::Incoming};
        use hyper_util::rt::TokioIo;
        use neo_primitives::codec::SerializableExtensions;
        use neo_primitives::{UInt160, WitnessScope};
        use neo_protocol::payloads::{Signer, Transaction};
        use neo_protocol::witness::Witness;

        let mut tx = Transaction::new();
        tx.set_valid_until_block(10);
        tx.set_script(vec![0x40]); // RET
        tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
        tx.set_witnesses(vec![Witness::empty()]);
        let tx_hash = tx.hash();

        let mut block = Block::new();
        block.header.set_index(1);
        block.header.set_merkle_root(tx_hash);
        block.header.witness = Witness::empty();
        block.transactions = vec![tx];
        let block_hash = block.hash();
        let raw_block = block.to_array().expect("encode block");
        let raw_block_b64 = Base64::encode(&raw_block);
        let state_root = UInt256::from([0x22; 32]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let block_hash_str = block_hash.to_string();
        let tx_hash_str = tx_hash.to_string();
        let state_root_str = state_root.to_string();

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let block_hash_str = block_hash_str.clone();
                let tx_hash_str = tx_hash_str.clone();
                let state_root_str = state_root_str.clone();
                let raw_block_b64 = raw_block_b64.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let _ = http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |req: Request<Incoming>| {
                                let block_hash_str = block_hash_str.clone();
                                let tx_hash_str = tx_hash_str.clone();
                                let state_root_str = state_root_str.clone();
                                let raw_block_b64 = raw_block_b64.clone();
                                async move {
                                    let body = req.into_body().collect().await.unwrap().to_bytes();
                                    let req_json: Value = serde_json::from_slice(&body).unwrap();
                                    let id = req_json["id"].clone();
                                    let method = req_json["method"].as_str().unwrap();
                                    let result = match method {
                                        "getblock" => json!(raw_block_b64),
                                        "getblockhash" => json!(block_hash_str),
                                        "getstateroot" => json!({
                                            "index": 1,
                                            "roothash": state_root_str,
                                        }),
                                        "getapplicationlog" => {
                                            let key = req_json["params"][0].as_str().unwrap();
                                            if key == block_hash_str {
                                                json!({
                                                    "blockhash": block_hash_str,
                                                    "executions": [
                                                        { "trigger": "OnPersist", "vmstate": "HALT", "gasconsumed": "100" },
                                                        { "trigger": "PostPersist", "vmstate": "HALT", "gasconsumed": "200" }
                                                    ]
                                                })
                                            } else {
                                                assert_eq!(key, tx_hash_str);
                                                json!({
                                                    "txid": tx_hash_str,
                                                    "executions": [
                                                        { "trigger": "Application", "vmstate": "HALT", "gasconsumed": "300" }
                                                    ]
                                                })
                                            }
                                        }
                                        other => panic!("unexpected RPC method: {other}"),
                                    };
                                    let resp = json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": result,
                                    });
                                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(
                                        Bytes::from(serde_json::to_vec(&resp).unwrap()),
                                    )))
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let config = UpstreamConfig {
            rpc_url: format!("http://{addr}"),
            ..Default::default()
        };
        let node = HttpNode::new(
            NodeKind::NeoCli,
            &config,
            Duration::from_secs(5),
            1024 * 1024,
            1024 * 1024,
        )
        .expect("construct HttpNode");

        let evidence = node.block_evidence(1).await.expect("block evidence");
        server_task.abort();

        assert_eq!(evidence.block_hash, block_hash);
        assert_eq!(evidence.state_root, state_root);
        assert_eq!(evidence.raw_block, raw_block);
        assert_eq!(
            evidence.executions,
            vec![
                ExecutionReceipt {
                    trigger: "OnPersist".to_owned(),
                    vm_state: "HALT".to_owned(),
                    gas_consumed: 100,
                    has_exception: false,
                },
                ExecutionReceipt {
                    trigger: "Application".to_owned(),
                    vm_state: "HALT".to_owned(),
                    gas_consumed: 300,
                    has_exception: false,
                },
                ExecutionReceipt {
                    trigger: "PostPersist".to_owned(),
                    vm_state: "HALT".to_owned(),
                    gas_consumed: 200,
                    has_exception: false,
                },
            ]
        );
    }
}
