//! TEE privacy-submission glue (assembly layer).
//!
//! Phase 3 S6c: the TEE runtime, privacy-encryption resolution and wallet
//! adapter sank into `neo-tee` (behind its `integration` feature). Only the
//! RPC-facing `PrivacySubmitter` adapter stays here so `neo-tee` remains
//! rpc-free. The `pub use` re-exports freeze every historical
//! `crate::keystore::tee_integration::*` path used by startup/consensus.

use neo_keystore::tee::attestation::AttestationService;
use neo_keystore::tee_mempool::{ContentCipher, KeyEncapsulation, MempoolCiphertext};
use neo_primitives::codec::Serializable;
use std::sync::Arc;

pub(crate) use neo_keystore::tee_runtime::{
    PrivacyEncryption, TeeRuntime, TeeRuntimeEnv, active_runtime, clear_active_runtime,
    register_active_runtime,
};

/// Host-side decrypting submitter backing the opt-in
/// `sendrawtransactionencrypted` RPC endpoint when privacy mode is enabled.
///
/// Holds the configured client-facing intake KEM plus the enclave attestation
/// service so submissions are answered with an attestation report containing
/// the enclave measurements.
pub(crate) struct PrivacySubmitter {
    runtime: Arc<TeeRuntime>,
    kem: Arc<KeyEncapsulation>,
    attestation: AttestationService,
}

/// Builds the host-side submitter for the encrypted RPC submission endpoint.
/// Returns `None` when privacy mode is off (no intake KEM is installed).
pub(crate) fn privacy_submitter(runtime: &Arc<TeeRuntime>) -> Option<Arc<PrivacySubmitter>> {
    let kem = runtime.intake_kem().cloned()?;
    let attestation = AttestationService::new(runtime.enclave.clone()).ok()?;
    Some(Arc::new(PrivacySubmitter {
        runtime: Arc::clone(runtime),
        kem,
        attestation,
    }))
}

impl neo_rpc_server::EncryptedTransactionSubmitter for PrivacySubmitter {
    fn open_encrypted(
        &self,
        tx_hash: &neo_primitives::UInt256,
        ciphertext: &neo_rpc_server::MempoolCiphertext,
    ) -> Result<Arc<neo_protocol::payloads::transaction::Transaction>, String> {
        // The RPC layer hands over the raw wire bytes (base64-decoded
        // envelope). Decode them into the TEE ciphertext envelope before
        // decryption; malformed envelopes fail closed.
        let envelope =
            MempoolCiphertext::decode(ciphertext.as_bytes()).map_err(|err| err.to_string())?;
        let plaintext = ContentCipher::open(&envelope, &tx_hash.as_bytes(), &self.kem)
            .map_err(|err| err.to_string())?;
        let transaction = neo_protocol::payloads::transaction::Transaction::from_bytes(&plaintext)
            .map_err(|err| err.to_string())?;
        if transaction.hash() != *tx_hash {
            return Err("decrypted transaction hash does not match the claimed hash".to_string());
        }
        Ok(Arc::new(transaction))
    }

    fn attestation_report(&self) -> Result<Vec<u8>, String> {
        let user_data = if let Some(pk) = self.kem.public_key_bytes() {
            let mut data = Vec::with_capacity(27 + pk.len());
            data.extend_from_slice(b"neo-node-privacy-submission");
            data.extend_from_slice(&pk);
            neo_cryptography::Crypto::sha256(&data).to_vec()
        } else {
            b"neo-node-privacy-submission".to_vec()
        };
        let report = self
            .attestation
            .generate_report(&user_data)
            .map_err(|err| err.to_string())?;
        Ok(report.to_bytes())
    }

    fn submit_ciphertext(
        &self,
        tx_hash: &neo_primitives::UInt256,
        ciphertext: &neo_rpc_server::MempoolCiphertext,
    ) -> Result<(), String> {
        let tx = self.open_encrypted(tx_hash, ciphertext)?;
        if tx.size() > neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE {
            return Err("transaction exceeds MAX_TRANSACTION_SIZE".to_string());
        }
        if tx.script().is_empty() {
            return Err("transaction script must be non-empty".to_string());
        }
        if tx.signers().is_empty() || tx.witnesses().len() != tx.signers().len() {
            return Err(
                "transaction signers and witnesses must be non-empty and equal length".to_string(),
            );
        }
        if tx.network_fee() < 0 || tx.system_fee() < 0 {
            return Err("transaction fees must be non-negative".to_string());
        }
        let mut sender = [0u8; 20];
        if let Some(script_hash) = tx.sender() {
            sender.copy_from_slice(script_hash.as_bytes().as_ref());
        }
        let hash_bytes = tx_hash.as_bytes();
        let network_fee = tx.network_fee();
        let system_fee = tx.system_fee();
        // Drop decoded plaintext before inserting the encrypted envelope only.
        drop(tx);
        self.runtime
            .mempool
            .add_ciphertext(
                hash_bytes,
                ciphertext.as_bytes().to_vec(),
                network_fee,
                system_fee,
                sender,
            )
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn privacy_info(&self) -> Result<serde_json::Value, String> {
        let report = self.attestation_report()?;
        let kem_mode = match self.kem.mode_byte() {
            neo_keystore::tee_mempool::MODE_TEE_SEALED_KEY => "tee_sealed_key",
            neo_keystore::tee_mempool::MODE_ML_KEM_768 => "ml_kem_768",
            _ => "unknown",
        };
        let mut info = serde_json::json!({
            "enabled": true,
            "kemmode": kem_mode,
            "epochid": self.kem.epoch_id(),
            "hardwareattested": self.runtime.hardware_attested(),
            "poolsize": self.runtime.mempool.len(),
            "attestationreport": neo_cryptography::Base64::encode(report),
        });
        // Expose encryption public key ONLY for asymmetric KEM modes (never symmetric secrets).
        if let Some(pk) = self.kem.public_key_bytes()
            && let Some(obj) = info.as_object_mut()
        {
            obj.insert(
                "publickey".to_string(),
                serde_json::Value::String(neo_cryptography::Hex::encode(pk)),
            );
        }
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    use neo_keystore::tee::attestation::AttestationReport;
    use neo_primitives::UInt256;
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::transaction::Transaction;
    use neo_rpc_server::EncryptedTransactionSubmitter;
    use neo_wallets::KeyPair;

    fn build_privacy_test_transaction(keypair: &KeyPair) -> Transaction {
        use neo_primitives::WitnessScope;
        use neo_protocol::get_sign_data_vec;
        use neo_protocol::payloads::Signer;
        use neo_protocol::witness::Witness;
        use neo_vm::OpCode;

        let settings = ProtocolSettings::default();
        let mut tx = Transaction::new();
        tx.set_nonce(1);
        tx.set_network_fee(1_0000_0000);
        tx.set_system_fee(0);
        tx.set_valid_until_block(1);
        tx.set_script(vec![OpCode::PUSH1.byte()]);
        tx.set_signers(vec![Signer::new(
            keypair.get_script_hash(),
            WitnessScope::GLOBAL,
        )]);

        let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
        let signature = keypair.sign(&sign_data).expect("sign");
        let mut invocation = Vec::with_capacity(signature.len() + 2);
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(signature.len() as u8);
        invocation.extend_from_slice(&signature);
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            keypair.get_verification_script(),
        )]);
        tx
    }

    #[cfg(not(feature = "tee-sgx"))]
    #[test]
    fn privacy_disabled_by_default_keeps_plaintext_runtime() {
        let temp = tempdir().unwrap();
        let runtime = Arc::new(
            TeeRuntime::new(temp.path().to_path_buf(), "batched", 1000)
                .expect("TEE runtime (privacy off)"),
        );

        // No encryption engine is installed: no privacy flag, no intake KEM,
        // no encrypted-submission submitter.
        assert!(!runtime.privacy_enabled());
        assert!(runtime.intake_kem().is_none());
        assert!(privacy_submitter(&runtime).is_none());

        // Pre-privacy path: a mirrored transaction is immediately ordered
        // without any resolve step.
        let tx_hash = [4u8; 32];
        runtime
            .mempool
            .add_transaction(tx_hash, b"plain".to_vec(), 1_000, 0, [7u8; 20])
            .unwrap();
        assert_eq!(runtime.mempool.get_ordered_hashes(1), vec![tx_hash]);
    }

    #[cfg(not(feature = "tee-sgx"))]
    #[test]
    fn privacy_mode_ml_kem_768_intake_kem_round_trips_and_exposes_pubkey() {
        let temp = tempdir().unwrap();
        let runtime = Arc::new(
            TeeRuntime::with_privacy(
                temp.path().to_path_buf(),
                "batched",
                1000,
                PrivacyEncryption::MlKem768 { epoch_id: 9 },
            )
            .expect("TEE runtime with ML-KEM-768 privacy"),
        );

        assert!(runtime.privacy_enabled());
        let submitter = privacy_submitter(&runtime).expect("privacy submitter");
        let kem = runtime.intake_kem().expect("intake kem");

        let keypair = KeyPair::from_private_key(&[0x44u8; 32]).expect("keypair");
        let tx = build_privacy_test_transaction(&keypair);
        let ciphertext =
            ContentCipher::seal(&tx.to_bytes(), &tx.hash().as_bytes(), kem).expect("seal");
        // Wrap the encoded envelope into the RPC wire-format handle exactly as
        // the RPC endpoint would after base64 decoding.
        let wire_ciphertext = neo_rpc_server::MempoolCiphertext::from_wire_bytes(
            ciphertext.encode().expect("encode envelope"),
        );

        let opened = submitter
            .open_encrypted(&tx.hash(), &wire_ciphertext)
            .expect("open encrypted");
        assert_eq!(opened.hash(), tx.hash());

        // A wrong claimed hash fails closed (AEAD binds the hash as AAD).
        let wrong_hash = UInt256::from_bytes(&[0xABu8; 32]).unwrap();
        assert!(
            submitter
                .open_encrypted(&wrong_hash, &wire_ciphertext)
                .is_err()
        );

        // The attestation report carries enclave measurements.
        let report = submitter.attestation_report().expect("report");
        let parsed = AttestationReport::from_bytes(&report).expect("parse report");
        assert_ne!(parsed.mrenclave, [0u8; 32]);
        assert_ne!(parsed.mrsigner, [0u8; 32]);

        submitter
            .submit_ciphertext(&tx.hash(), &wire_ciphertext)
            .expect("submit ciphertext");
        assert_eq!(runtime.mempool.len(), 1);
        let summary = runtime.mempool.resolve_pending();
        assert_eq!(summary.resolved, 1);
        assert_eq!(summary.rejected, 0);
        let ordered = runtime.mempool.get_ordered_transactions(1);
        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered[0].0, tx.hash().as_bytes());
        assert_eq!(ordered[0].1, tx.to_bytes());

        let info = submitter.privacy_info().expect("privacy info");
        assert_eq!(info["enabled"], serde_json::json!(true));
        assert_eq!(info["kemmode"], serde_json::json!("ml_kem_768"));
        assert_eq!(info["epochid"], serde_json::json!(9));
        assert_eq!(
            info["publickey"].as_str().map(str::len),
            Some(neo_cryptography::pqc::ML_KEM_768_PUBLIC_KEY_LEN * 2)
        );
    }
}
