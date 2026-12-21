//! End-to-end 5-validator simulation of the `t-of-n` private mempool pipeline
//! under `tee-sgx-sim`:
//!
//! 1. Non-Primary Backup #2 receives a client-sealed `MempoolCiphertext` (never plaintext).
//! 2. Backup #2 forwards only `PrivacyRelayEnvelope` bytes to Primary #0 over a
//!    point-to-point validator channel (`tokio::sync::mpsc`).
//! 3. Primary #0 admits ciphertext only (`ContentState::Encrypted`), verifies
//!    zero plaintext exists on the wire or in any Backup pool.
//! 4. Duplicate share / cross-epoch share are rejected fail-closed.
//! 5. Quorum of 2 < 3 shares fails to unlock decryption.
//! 6. Quorum of 3-of-5 distinct `EpochShareGrant`s reconstructs the exact
//!    `CommitteeEpochKey`, decrypts via `resolve_pending_with_kem`, and yields
//!    the exact byte-for-byte original transaction payload for block proposal.
//! 7. A tampered ciphertext envelope fails AEAD authentication and is excluded
//!    from `get_ordered_transactions`.

#![cfg(not(feature = "tee-sgx"))]

use neo_keystore::tee::{EnclaveConfig, TeeEnclave};
use neo_keystore::tee_mempool::{
    CommitteeEpochKey, ContentCipher, EpochShareGrant, FairOrderingPolicy, KeyEncapsulation,
    PrivacyRelayEnvelope, TeeMempool, TeeMempoolConfig, ThresholdShareCollector,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const EPOCH_ID: u64 = 12;
const THRESHOLD: u8 = 3;
const TOTAL_VALIDATORS: u8 = 5;
const PLAINTEXT_MARKER: &[u8] = b"PRIVATE_ORDER_SWAP_12345_SLIPPAGE_50BPS";

struct SimValidator {
    index: u16,
    enclave: Arc<TeeEnclave>,
    mempool: TeeMempool,
}

impl SimValidator {
    fn new(index: u16, path: &std::path::Path) -> Self {
        let enclave = Arc::new(TeeEnclave::new(EnclaveConfig {
            sealed_data_path: path.join(format!("val-{index}")),
            simulation: true,
            ..Default::default()
        }));
        enclave.initialize().expect("init sim enclave");
        // Each node starts with an encrypted pool backed by an unshared
        // placeholder key — it cannot decrypt client envelopes until the
        // `t-of-n` validator quorum combines its epoch shares.
        let placeholder_kem = Arc::new(KeyEncapsulation::CommitteeKey(
            ThresholdShareCollector::random_placeholder_key(EPOCH_ID),
        ));
        let mempool = TeeMempool::with_kem(
            Arc::clone(&enclave),
            TeeMempoolConfig {
                capacity: 64,
                ordering_policy: FairOrderingPolicy::ThresholdEncryption,
                batch_interval: Duration::from_millis(100),
                encrypt_contents: true,
            },
            placeholder_kem,
        )
        .expect("create encrypted mempool");
        Self {
            index,
            enclave,
            mempool,
        }
    }
}

impl Drop for SimValidator {
    fn drop(&mut self) {
        let _ = self.enclave.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_validator_threshold_privacy_relay_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Provision 3-of-5 Shamir shares for epoch 12.
    let epoch_key = CommitteeEpochKey::generate(EPOCH_ID);
    let shares = epoch_key
        .split_into_shares(THRESHOLD, TOTAL_VALIDATORS)
        .expect("split 3-of-5");
    let client_kem = KeyEncapsulation::CommitteeKey(CommitteeEpochKey::from_secret(
        EPOCH_ID,
        epoch_key.public_key(),
    ));

    // 2. Spin up 5 simulated validator nodes (Primary = 0, Backups = 1..=4).
    let validators: Vec<SimValidator> = (0..u16::from(TOTAL_VALIDATORS))
        .map(|i| SimValidator::new(i, dir.path()))
        .collect();

    // Point-to-point validator channels delivering strictly ciphertext & share grants.
    let (relay_tx, mut relay_rx) = mpsc::channel::<Vec<u8>>(16);
    let (share_tx, mut share_rx) = mpsc::channel::<EpochShareGrant>(16);

    // 3. Client encrypts a transaction and submits ciphertext to non-Primary Backup #2.
    let tx_hash = [0x42u8; 32];
    let sender = [0x11u8; 20];
    let envelope =
        ContentCipher::seal(PLAINTEXT_MARKER, &tx_hash, &client_kem).expect("seal tx payload");
    let wire_ct = envelope.encode().expect("encode ciphertext envelope");

    // Verify zero plaintext leakage in ciphertext bytes.
    assert!(
        !wire_ct
            .windows(PLAINTEXT_MARKER.len())
            .any(|w| w == PLAINTEXT_MARKER),
        "plaintext leaked into ciphertext envelope"
    );

    let backup_2 = &validators[2];
    backup_2
        .mempool
        .add_ciphertext(tx_hash, wire_ct.clone(), 5_000, 1_000, sender)
        .expect("backup #2 admits ciphertext");
    assert!(backup_2.mempool.get_ordered_transactions(10).is_empty());

    // Backup #2 forwards ciphertext-only PrivacyRelayEnvelope to Primary #0.
    let relay_env = PrivacyRelayEnvelope {
        tx_hash,
        ciphertext: wire_ct.clone(),
        network_fee: 5_000,
        system_fee: 1_000,
        sender,
        origin_validator_index: backup_2.index,
    };
    let relay_bytes = relay_env.encode_bytes().expect("encode relay envelope");
    assert!(
        !relay_bytes
            .windows(PLAINTEXT_MARKER.len())
            .any(|w| w == PLAINTEXT_MARKER),
        "plaintext leaked onto validator relay wire"
    );
    relay_tx.send(relay_bytes).await.expect("send relay");

    // Also simulate a malicious backup forwarding a tampered ciphertext envelope.
    let tampered_hash = [0x99u8; 32];
    let mut tampered_ct = wire_ct.clone();
    let last_idx = tampered_ct.len() - 1;
    tampered_ct[last_idx] ^= 0xFF;
    let tampered_env = PrivacyRelayEnvelope {
        tx_hash: tampered_hash,
        ciphertext: tampered_ct,
        network_fee: 1_000,
        system_fee: 0,
        sender,
        origin_validator_index: 4,
    };
    relay_tx
        .send(tampered_env.encode_bytes().expect("encode tampered"))
        .await
        .expect("send tampered");
    drop(relay_tx);

    // Primary #0 ingests both forwarded ciphertext envelopes.
    let primary = &validators[0];
    while let Some(frame) = relay_rx.recv().await {
        let decoded = PrivacyRelayEnvelope::decode_bytes(&frame).expect("decode relay");
        primary
            .mempool
            .add_ciphertext(
                decoded.tx_hash,
                decoded.ciphertext,
                decoded.network_fee,
                decoded.system_fee,
                decoded.sender,
            )
            .expect("primary admits relayed ciphertext");
    }
    assert_eq!(primary.mempool.len(), 2);
    // Before quorum decrypt, Primary cannot surface any proposal candidates.
    assert!(primary.mempool.get_ordered_transactions(10).is_empty());

    // 4. Share collection: send duplicate + cross-epoch + 2 valid shares (still < 3).
    let mut collector =
        ThresholdShareCollector::new(EPOCH_ID, THRESHOLD, TOTAL_VALIDATORS).expect("collector");

    let grant_v1 = EpochShareGrant::from_share(&shares[1], 1, 0);
    assert!(format!("{grant_v1:?}").contains("<redacted>"));
    let grant_v1_dup = EpochShareGrant::from_share(&shares[1], 1, 0);
    let mut bad_epoch_share = shares[2].clone();
    bad_epoch_share.epoch_id = EPOCH_ID + 1;
    let grant_bad_epoch = EpochShareGrant::from_share(&bad_epoch_share, 2, 0);
    let grant_v3 = EpochShareGrant::from_share(&shares[3], 3, 0);
    let grant_v4 = EpochShareGrant::from_share(&shares[4], 4, 0);

    for g in [grant_v1, grant_v1_dup, grant_bad_epoch, grant_v3] {
        share_tx.send(g).await.expect("send share");
    }
    let mut reconstructed = None;
    for _ in 0..4 {
        let grant = share_rx.recv().await.expect("recv share");
        match collector.ingest_grant(grant) {
            Ok(Some(key)) => reconstructed = Some(key),
            Ok(None) => {}
            Err(_) => {
                // Expected rejections for duplicate & cross-epoch grants.
            }
        }
    }
    assert_eq!(collector.collected_count(), 2);
    assert!(
        reconstructed.is_none(),
        "2 unique shares must not satisfy 3-of-5 quorum"
    );

    // 5. Third distinct validator share reaches 3-of-5 quorum!
    share_tx.send(grant_v4).await.expect("send 3rd valid share");
    let third = share_rx.recv().await.expect("recv 3rd valid share");
    let quorum_key = collector
        .ingest_grant(third)
        .expect("ingest 3rd share")
        .expect("quorum reached");
    assert_eq!(quorum_key.epoch_id(), EPOCH_ID);
    assert_eq!(quorum_key.public_key(), epoch_key.public_key());

    // 6. Primary decrypts queued encrypted entries with the quorum key.
    let quorum_kem = KeyEncapsulation::CommitteeKey(quorum_key);
    let summary = primary.mempool.resolve_pending_with_kem(&quorum_kem);
    assert_eq!(summary.resolved, 1, "valid sealed tx must resolve");
    assert_eq!(summary.rejected, 1, "tampered tx must fail closed");

    let proposal_candidates = primary.mempool.get_ordered_transactions(10);
    assert_eq!(proposal_candidates.len(), 1);
    assert_eq!(proposal_candidates[0].0, tx_hash);
    assert_eq!(proposal_candidates[0].1.as_slice(), PLAINTEXT_MARKER);

    // Backups never decrypted or saw plaintext.
    for v in &validators[1..] {
        assert!(v.mempool.get_ordered_transactions(10).is_empty());
    }
}
