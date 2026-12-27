//! SecureSign (workload-HMAC gRPC) bridge for dBFT consensus signing.

use super::controller::{WalletConsensusSigner, run_blocking_wait};
use crate::config::DbftRemoteSignerSection;
use neo_consensus::{ConsensusError, ConsensusResult, ConsensusSignContext, ConsensusSigner};
use neo_cryptography::{Crypto, ECCurve, ECPoint, Hex};
use neo_execution::contract::Contract;
use neo_keystore::securesign::{
    BlockSignFields, SecureSignClientConfig, SecureSignWorkloadClient, WorkloadIdentity,
    extensible_sign_data, extensible_unsigned,
};
use neo_keystore::signing::DoubleSignGuard;
use neo_primitives::UInt160;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const ACCOUNT_STATUS_SINGLE: i32 = 2;
const DEFAULT_SECURESIGN_TIMEOUT_MS: u64 = 1_500;
const SLOW_SECURESIGN_WARN_MS: u64 = 250;
const SECURESIGN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Consensus signer backed by a remote SecureSign enclave/gateway.
///
/// Uses a persistent HTTP/2 connection (lazily connected and auto-reconnecting)
/// driven on a dedicated OS worker thread with its own `current_thread` Tokio
/// runtime so synchronous [`ConsensusSigner::sign`] never blocks an async runtime
/// thread. Every signing request rebuilds the canonical preimage from structured
/// consensus fields and verifies it equals `data` before dispatching (fail-closed).
pub(super) struct SecureSignGrpcConsensusSigner {
    network: u32,
    script_hash: UInt160,
    timeout: Duration,
    tx: std::sync::mpsc::Sender<(SecureSignJob, SignReply)>,
    watermark: Option<Arc<DoubleSignGuard>>,
}

enum SecureSignJob {
    Extensible {
        category: String,
        valid_block_start: u32,
        valid_block_end: u32,
        sender: [u8; 20],
        data: Vec<u8>,
    },
    Block(BlockSignFields),
}

type SignReply = std::sync::mpsc::Sender<ConsensusResult<Vec<u8>>>;

pub(crate) fn remote_signer_key(section: &DbftRemoteSignerSection) -> anyhow::Result<ECPoint> {
    let pk_hex = section
        .public_key
        .trim()
        .strip_prefix("0x")
        .or_else(|| section.public_key.trim().strip_prefix("0X"))
        .unwrap_or_else(|| section.public_key.trim());
    let pk_bytes = Hex::decode(pk_hex)
        .map_err(|e| anyhow::anyhow!("dbft.remote_signer.public_key hex invalid: {e}"))?;
    let point = ECPoint::new(ECCurve::Secp256r1, pk_bytes)
        .map_err(|e| anyhow::anyhow!("dbft.remote_signer.public_key invalid P-256 point: {e}"))?;
    Ok(point)
}

impl SecureSignGrpcConsensusSigner {
    pub(super) fn new(network: u32, section: &DbftRemoteSignerSection) -> anyhow::Result<Self> {
        if section.endpoint.trim().is_empty() {
            anyhow::bail!("dbft.remote_signer.endpoint must not be empty");
        }
        let point = remote_signer_key(section)?;
        // Normalize to 33-byte compressed SEC1 (matches SecureSign `PublicKey.Bytes()`).
        let compressed_pk = point.to_bytes();
        let script_hash = Contract::create_signature_contract(point).script_hash();

        let identity = WorkloadIdentity::load(
            section.workload_id.clone(),
            section.workload_role.clone(),
            section.workload_token_file.as_deref().map(Path::new),
        )
        .map_err(|e| anyhow::anyhow!("SecureSign workload identity: {e}"))?;

        let timeout = Duration::from_millis(
            section
                .timeout_ms
                .unwrap_or(DEFAULT_SECURESIGN_TIMEOUT_MS)
                .clamp(50, 30_000),
        );
        let config = SecureSignClientConfig {
            endpoint: section.endpoint.trim().to_string(),
            network,
            public_key: compressed_pk,
            timeout,
            identity,
        };

        // Build the lazy channel inside the dedicated runtime thread.
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let (tx, rx) = std::sync::mpsc::channel::<(SecureSignJob, SignReply)>();
        std::thread::Builder::new()
            .name("neo-securesign-grpc".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = init_tx.send(Err("tokio runtime init failed".to_string()));
                    return;
                };
                let client = match rt.block_on(async { SecureSignWorkloadClient::connect_lazy(config) }) {
                    Ok(client) => client,
                    Err(err) => {
                        let _ = init_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                if init_tx.send(Ok(())).is_err() {
                    return;
                }

                // Advisory readiness check (matches NeoGo CheckReady semantics):
                // failure logs a warning but node startup and future rounds proceed;
                // every signing RPC still fails closed on its own.
                let mut last_keepalive_ok = match rt.block_on(client.account_status()) {
                    Ok(ACCOUNT_STATUS_SINGLE) => {
                        crate::ops::metrics::record_securesign_keepalive(true);
                        info!(target: "neo::consensus", "SecureSign account ready (Single)");
                        true
                    }
                    Ok(status) => {
                        crate::ops::metrics::record_securesign_keepalive(false);
                        warn!(target: "neo::consensus", status, "SecureSign account status is not Single; consensus signing will fail closed until unlocked");
                        false
                    }
                    Err(err) => {
                        crate::ops::metrics::record_securesign_keepalive(false);
                        warn!(target: "neo::consensus", error = %err, "SecureSign readiness check failed (advisory); will reconnect on demand");
                        false
                    }
                };

                loop {
                    match rx.recv_timeout(SECURESIGN_KEEPALIVE_INTERVAL) {
                        Ok((job, reply)) => {
                            let kind = match &job {
                                SecureSignJob::Block(_) => "SignBlock",
                                SecureSignJob::Extensible { .. } => "SignExtensiblePayload",
                            };
                            let started = Instant::now();
                            let result = rt
                                .block_on(async {
                                    match job {
                                        SecureSignJob::Extensible {
                                            category,
                                            valid_block_start,
                                            valid_block_end,
                                            sender,
                                            data,
                                        } => client
                                            .sign_extensible_payload(
                                                &category,
                                                valid_block_start,
                                                valid_block_end,
                                                sender,
                                                data,
                                            )
                                            .await
                                            .map(|sig| sig.to_vec()),
                                        SecureSignJob::Block(fields) => client
                                            .sign_block(&fields)
                                            .await
                                            .map(|sig| sig.to_vec()),
                                    }
                                })
                                .map_err(|err| {
                                    ConsensusError::state_error(format!(
                                        "SecureSign signing failed: {err}"
                                    ))
                                });
                            let elapsed_ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            let slow = elapsed_ms >= SLOW_SECURESIGN_WARN_MS;
                            crate::ops::metrics::record_securesign_rpc(
                                elapsed_ms,
                                result.is_ok(),
                                slow,
                            );
                            if slow {
                                warn!(
                                    target: "neo::consensus",
                                    method = kind,
                                    elapsed_ms,
                                    ok = result.is_ok(),
                                    "slow SecureSign signing RPC observed"
                                );
                            }
                            let _ = reply.send(result);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            // Periodic lightweight readiness probe keeps the WireGuard/HTTP2
                            // connection warm across quiet windows without spamming logs.
                            let ok = match rt.block_on(client.account_status()) {
                                Ok(ACCOUNT_STATUS_SINGLE) => true,
                                Ok(status) => {
                                    if last_keepalive_ok {
                                        warn!(target: "neo::consensus", status, "SecureSign keepalive reported non-Single account status");
                                    }
                                    false
                                }
                                Err(err) => {
                                    if last_keepalive_ok {
                                        warn!(target: "neo::consensus", error = %err, "SecureSign keepalive probe failed");
                                    }
                                    false
                                }
                            };
                            if ok && !last_keepalive_ok {
                                info!(target: "neo::consensus", "SecureSign keepalive recovered (Single)");
                            }
                            last_keepalive_ok = ok;
                            crate::ops::metrics::record_securesign_keepalive(ok);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| anyhow::anyhow!("failed to spawn SecureSign worker thread: {e}"))?;

        init_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow::anyhow!("SecureSign worker thread failed to initialize"))?
            .map_err(anyhow::Error::msg)?;

        Ok(Self {
            network,
            script_hash,
            timeout,
            tx,
            watermark: None,
        })
    }

    pub(super) fn with_watermark(mut self, guard: Arc<DoubleSignGuard>) -> Self {
        self.watermark = Some(guard);
        self
    }
}

impl ConsensusSigner for SecureSignGrpcConsensusSigner {
    fn can_sign(&self, script_hash: &UInt160) -> bool {
        script_hash == &self.script_hash
    }

    fn sign(
        &self,
        data: &[u8],
        script_hash: &UInt160,
        context: &ConsensusSignContext,
    ) -> ConsensusResult<Vec<u8>> {
        if script_hash != &self.script_hash {
            return Err(ConsensusError::state_error(format!(
                "SecureSign signer is not authorized for validator script hash {script_hash}"
            )));
        }

        // Transport choice (`SignBlock` vs `SignExtensiblePayload`), category and
        // validity range are internal details of this backend adapter.
        let job = if context.commit_block_hash {
            let header = context.unsigned_header.as_ref().ok_or_else(|| {
                ConsensusError::state_error("SecureSign block signing missing unsigned header")
            })?;
            let fields = BlockSignFields {
                version: header.version,
                prev_hash: header.previous_hash.to_array(),
                merkle_root: header.merkle_root.to_array(),
                timestamp: header.timestamp,
                nonce: header.nonce,
                block_index: header.index,
                primary_index: u32::from(header.primary_index),
                next_consensus: header.next_consensus.to_array(),
                prev_state_root: None,
                state_root_enabled: false,
                tx_hashes: context
                    .tx_hashes
                    .iter()
                    .map(neo_primitives::UInt256::to_array)
                    .collect(),
            };
            fields.validate_merkle_root().map_err(|e| {
                ConsensusError::state_error(format!("SecureSign merkle root mismatch: {e}"))
            })?;
            let (expected, block_hash) = fields.sign_data(self.network).map_err(|e| {
                ConsensusError::state_error(format!("SecureSign block preimage error: {e}"))
            })?;
            if expected.as_slice() != data
                || !context
                    .proposal_digest
                    .is_some_and(|d| d.to_array() == block_hash)
            {
                return Err(ConsensusError::state_error(
                    "SecureSign block preimage does not match requested sign_data or proposal hash",
                ));
            }
            SecureSignJob::Block(fields)
        } else {
            let message_bytes = context.message_bytes.as_ref().ok_or_else(|| {
                ConsensusError::state_error("SecureSign envelope signing missing message bytes")
            })?;
            let sender = script_hash.to_array();
            let unsigned =
                extensible_unsigned("dBFT", 0, context.block_index, &sender, message_bytes);
            let expected = extensible_sign_data(self.network, &unsigned);
            if expected.as_slice() != data {
                return Err(ConsensusError::state_error(
                    "SecureSign extensible preimage does not match requested sign_data",
                ));
            }
            SecureSignJob::Extensible {
                category: "dBFT".to_string(),
                valid_block_start: 0,
                valid_block_end: context.block_index,
                sender,
                data: message_bytes.clone(),
            }
        };

        if let Some(ref guard) = self.watermark
            && let Some(slot) = WalletConsensusSigner::watermark_slot(self.network, context)
        {
            let digest = Crypto::sha256(data);
            guard.check_and_record(slot, digest).map_err(|err| {
                ConsensusError::state_error(format!(
                    "dBFT double-sign protection refused remote SecureSign for {script_hash}: {err}"
                ))
            })?;
        }

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.tx
            .send((job, reply_tx))
            .map_err(|_| ConsensusError::state_error("SecureSign worker thread terminated"))?;
        let wait_timeout = self.timeout + Duration::from_secs(2);
        run_blocking_wait(|| reply_rx.recv_timeout(wait_timeout)).map_err(|_| {
            ConsensusError::state_error("SecureSign signing timed out or worker dropped reply")
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_consensus::ConsensusMessageType;

    fn test_signer() -> (
        SecureSignGrpcConsensusSigner,
        std::sync::mpsc::Receiver<(SecureSignJob, SignReply)>,
        UInt160,
    ) {
        let kp = neo_wallets::KeyPair::from_private_key(&[7u8; 32]).expect("validator key");
        let point = kp
            .get_public_key_point()
            .expect("validator public key point");
        let script_hash = Contract::create_signature_contract(point).script_hash();
        let (tx, rx) = std::sync::mpsc::channel();
        (
            SecureSignGrpcConsensusSigner {
                network: 860_833_102,
                script_hash,
                timeout: Duration::from_millis(100),
                tx,
                watermark: None,
            },
            rx,
            script_hash,
        )
    }

    #[test]
    fn can_sign_only_matching_validator_script_hash() {
        let (signer, _rx, script_hash) = test_signer();
        assert!(signer.can_sign(&script_hash));
        assert!(!signer.can_sign(&UInt160::zero()));
    }

    #[test]
    fn rejects_mismatched_or_missing_material_fail_closed() {
        let (signer, rx, script_hash) = test_signer();
        let base = ConsensusSignContext {
            block_index: 42,
            view_number: 0,
            message_type: ConsensusMessageType::Commit,
            proposal_digest: None,
            commit_block_hash: true,
            message_bytes: None,
            unsigned_header: None,
            tx_hashes: Vec::new(),
        };
        assert!(signer.sign(&[0u8; 36], &script_hash, &base).is_err());

        let sender_arr: [u8; 20] = script_hash.to_array();
        let ext_unsigned = extensible_unsigned("dBFT", 0, 42, &sender_arr, &[1, 2, 3]);
        let good_data = extensible_sign_data(860_833_102, &ext_unsigned);
        let ctx = ConsensusSignContext {
            message_type: ConsensusMessageType::PrepareRequest,
            commit_block_hash: false,
            message_bytes: Some(vec![1, 2, 3]),
            ..base.clone()
        };
        let mut wrong_data = good_data.to_vec();
        wrong_data[10] ^= 0xff;
        assert!(signer.sign(&wrong_data, &script_hash, &ctx).is_err());

        // Valid envelope preimage passes local check and reaches the worker queue.
        std::thread::scope(|s| {
            let _ = s.spawn(|| signer.sign(&good_data, &script_hash, &ctx));
            let (job, _reply) = rx.recv().expect("envelope job dispatched");
            assert!(matches!(job, SecureSignJob::Extensible { .. }));
        });

        // Block signing must fail closed if block hash or merkle root does not match.
        let header = neo_protocol::header_wire::UnsignedHeader {
            version: 0,
            previous_hash: neo_primitives::UInt256::from([1u8; 32]),
            merkle_root: neo_primitives::UInt256::zero(),
            timestamp: 1_700_000_000_000,
            nonce: 7,
            index: 42,
            primary_index: 0,
            next_consensus: script_hash,
        };
        let bfields = BlockSignFields {
            version: 0,
            prev_hash: [1u8; 32],
            merkle_root: neo_primitives::UInt256::zero().to_array(),
            timestamp: 1_700_000_000_000,
            nonce: 7,
            block_index: 42,
            primary_index: 0,
            next_consensus: script_hash.to_array(),
            prev_state_root: None,
            state_root_enabled: false,
            tx_hashes: Vec::new(),
        };
        let (bsign, bhash) = bfields.sign_data(860_833_102).unwrap();
        let bctx = ConsensusSignContext {
            proposal_digest: Some(neo_primitives::UInt256::from(bhash)),
            unsigned_header: Some(header.clone()),
            tx_hashes: Vec::new(),
            ..base
        };
        std::thread::scope(|s| {
            let _ = s.spawn(|| signer.sign(&bsign, &script_hash, &bctx));
            let (job, _reply) = rx.recv().expect("block job dispatched");
            assert!(matches!(job, SecureSignJob::Block(_)));
        });

        let mut wrong_header_ctx = bctx.clone();
        wrong_header_ctx.proposal_digest = Some(neo_primitives::UInt256::from([0x99u8; 32]));
        assert!(
            signer
                .sign(&bsign, &script_hash, &wrong_header_ctx)
                .is_err()
        );
        assert!(
            rx.try_recv().is_err(),
            "mismatched block hash must not dispatch"
        );
    }
}
