//! Distributed single-share-per-node DKLs23 P-256 MPC-TSS [`SignerProvider`].
//!
//! Connects the unified policy-enforcing [`crate::signing::SignerProvider`]
//! contract directly to [`crate::signer_server::tss_session::coordinate_remote_tss_sign`]
//! so `neo-node` and [`crate::signing::SignerService`] can obtain Neo N3 ECDSA
//! P-256 signatures from `t-of-n` isolated mTLS signer servers without any single
//! node ever holding the complete private key.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};

use crate::signer_server::tss_session::coordinate_remote_tss_sign;
use crate::signing::{
    ALGORITHM_ECDSA_P256_SHA256, AuthorizedSignRequest, KeyInfo, KeyRef, ProviderCapabilities,
    ProviderOutcomeProvenance, ProviderSignature, SIGNING_SCHEMA_VERSION, SecurityLevel, SignError,
    SignErrorCode, SignPurpose, SignResult, SignerProvider,
};

/// Configuration for a distributed `t-of-n` mTLS MPC-TSS signing provider.
#[derive(Debug, Clone)]
pub struct RemoteTssProviderConfig {
    /// Logical key reference served by this quorum.
    pub key_ref: KeyRef,
    /// Neo N3 network magic bound to this quorum.
    pub network: u32,
    /// Compressed SEC-1 NIST P-256 group public key (33 bytes).
    pub compressed_public_key: [u8; 33],
    /// Minimum participating parties required to produce a signature (`t`).
    pub threshold: u8,
    /// Total shares issued in the group (`n`).
    pub share_count: u8,
    /// Isolated remote mTLS TSS party URLs (`(party_index, base_https_url)`).
    pub party_endpoints: Vec<(u8, String)>,
    /// Purposes permitted on this quorum.
    pub purposes: BTreeSet<SignPurpose>,
    /// Canonical payload encodings accepted by this quorum.
    pub canonical_encodings: BTreeSet<String>,
    /// Whether to normalize signature `s` to low-S.
    pub normalize_low_s: bool,
}

/// [`SignerProvider`] backed by a distributed mTLS DKLs23 P-256 TSS quorum.
#[derive(Clone)]
pub struct RemoteTssSigningProvider {
    config: RemoteTssProviderConfig,
    client: reqwest::Client,
}

impl std::fmt::Debug for RemoteTssSigningProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteTssSigningProvider")
            .field("key_ref", &self.config.key_ref)
            .field("network", &self.config.network)
            .field("threshold", &self.config.threshold)
            .field("share_count", &self.config.share_count)
            .field("endpoint_count", &self.config.party_endpoints.len())
            .finish_non_exhaustive()
    }
}

impl RemoteTssSigningProvider {
    /// Builds a validated distributed TSS provider using the caller-supplied
    /// mTLS-configured `reqwest::Client`.
    pub fn new(config: RemoteTssProviderConfig, client: reqwest::Client) -> SignResult<Self> {
        if config.threshold == 0 || config.threshold > config.share_count {
            return Err(SignError::new(
                SignErrorCode::InvalidRequest,
                format!(
                    "invalid TSS threshold {}/{}",
                    config.threshold, config.share_count
                ),
            ));
        }
        if config.party_endpoints.len() < usize::from(config.threshold) {
            return Err(SignError::new(
                SignErrorCode::InvalidRequest,
                format!(
                    "need at least {} TSS party endpoints, got {}",
                    config.threshold,
                    config.party_endpoints.len()
                ),
            ));
        }
        let mut seen = BTreeSet::new();
        for (party_id, url) in &config.party_endpoints {
            if *party_id == 0 || *party_id > config.share_count {
                return Err(SignError::new(
                    SignErrorCode::InvalidRequest,
                    format!(
                        "TSS party id {party_id} out of range 1..={}",
                        config.share_count
                    ),
                ));
            }
            if url.trim().is_empty() {
                return Err(SignError::new(
                    SignErrorCode::InvalidRequest,
                    format!("TSS party id {party_id} has empty endpoint URL"),
                ));
            }
            if !seen.insert(*party_id) {
                return Err(SignError::new(
                    SignErrorCode::InvalidRequest,
                    format!("duplicate TSS party id {party_id}"),
                ));
            }
        }
        P256VerifyingKey::from_sec1_bytes(&config.compressed_public_key).map_err(|e| {
            SignError::new(
                SignErrorCode::InvalidRequest,
                format!("invalid compressed P-256 group public key: {e}"),
            )
        })?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl SignerProvider for RemoteTssSigningProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        let mut algorithms = BTreeSet::new();
        algorithms.insert(ALGORITHM_ECDSA_P256_SHA256.to_string());
        ProviderCapabilities {
            provider: self.config.key_ref.provider.clone(),
            purposes: self.config.purposes.clone(),
            canonical_encodings: self.config.canonical_encodings.clone(),
            algorithms,
            // Honest boundary: distributed shares eliminate single-host key exposure,
            // but without hardware attestation on every party node it reports `Software`.
            security_level: SecurityLevel::Software,
            outcome_provenance: ProviderOutcomeProvenance::RemoteUncertain,
        }
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        if key_ref != &self.config.key_ref {
            return Err(SignError::new(
                SignErrorCode::KeyNotFound,
                format!("unknown TSS key reference {}", key_ref.selector()),
            ));
        }
        let mut attributes = BTreeMap::new();
        attributes.insert("mode".to_string(), "mpc-tss-dkls23".to_string());
        attributes.insert("threshold".to_string(), self.config.threshold.to_string());
        attributes.insert(
            "share_count".to_string(),
            self.config.share_count.to_string(),
        );
        Ok(KeyInfo {
            schema_version: SIGNING_SCHEMA_VERSION,
            key_ref: self.config.key_ref.clone(),
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            public_key: self.config.compressed_public_key.to_vec(),
            security_level: SecurityLevel::Software,
            enabled: true,
            attributes,
        })
    }

    async fn sign_authorized(
        &self,
        request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        if request.key_ref() != &self.config.key_ref {
            return Err(SignError::new(
                SignErrorCode::KeyNotFound,
                "request key_ref does not match configured TSS group key",
            ));
        }
        if request.network() != self.config.network {
            return Err(SignError::new(
                SignErrorCode::PolicyDenied,
                format!(
                    "request network {} does not match TSS provider network {}",
                    request.network(),
                    self.config.network
                ),
            ));
        }
        let req_id_bytes = request.request_id().as_bytes();
        let nonce_hash;
        let nonce = if (4..=120).contains(&req_id_bytes.len()) {
            req_id_bytes
        } else {
            nonce_hash = neo_cryptography::Crypto::sha256(req_id_bytes);
            &nonce_hash
        };
        let threshold = usize::from(self.config.threshold);
        let subsets = quorum_subsets(&self.config.party_endpoints, threshold, 16);
        let mut last_err = None;
        let mut signed_bytes = None;
        for (attempt, subset) in subsets.iter().enumerate() {
            let attempt_nonce;
            let sign_id = if attempt == 0 {
                crate::signer_server::tss_session::make_tss_sign_id(nonce)
            } else {
                let mut material = Vec::with_capacity(nonce.len() + 8);
                material.extend_from_slice(nonce);
                material.extend_from_slice(&(attempt as u64).to_le_bytes());
                attempt_nonce = neo_cryptography::Crypto::sha256(&material);
                crate::signer_server::tss_session::make_tss_sign_id(&attempt_nonce)
            };
            match coordinate_remote_tss_sign(
                &self.client,
                subset,
                &sign_id,
                request.network(),
                request.purpose().clone(),
                request.payload().clone(),
                self.config.normalize_low_s,
            )
            .await
            {
                Ok(bytes) => {
                    signed_bytes = Some(bytes);
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        let sig_bytes = signed_bytes.ok_or_else(|| {
            let err = last_err.expect("at least one quorum subset exists");
            SignError::new(
                SignErrorCode::ResultUnknown,
                format!("distributed TSS ceremony failed: {err}"),
            )
            .for_request(request.request_id().to_string())
        })?;

        // Fail closed if the returned quorum signature fails local verification.
        let vk =
            P256VerifyingKey::from_sec1_bytes(&self.config.compressed_public_key).map_err(|e| {
                SignError::new(
                    SignErrorCode::VerificationFailed,
                    format!("invalid TSS group public key: {e}"),
                )
            })?;
        let sig = P256Signature::from_slice(&sig_bytes).map_err(|e| {
            SignError::new(
                SignErrorCode::VerificationFailed,
                format!("invalid TSS signature encoding: {e}"),
            )
        })?;
        vk.verify_prehash(request.signed_digest(), &sig)
            .map_err(|e| {
                SignError::new(
                    SignErrorCode::VerificationFailed,
                    format!("TSS signature failed prehash verification: {e}"),
                )
            })?;

        Ok(ProviderSignature {
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            signature: sig_bytes.to_vec(),
        })
    }
}

fn quorum_subsets(
    endpoints: &[(u8, String)],
    threshold: usize,
    max_subsets: usize,
) -> Vec<Vec<(u8, String)>> {
    fn collect(
        endpoints: &[(u8, String)],
        start: usize,
        need: usize,
        max_subsets: usize,
        current: &mut Vec<(u8, String)>,
        out: &mut Vec<Vec<(u8, String)>>,
    ) {
        if out.len() >= max_subsets {
            return;
        }
        if need == 0 {
            out.push(current.clone());
            return;
        }
        if endpoints.len() - start < need {
            return;
        }
        for i in start..=(endpoints.len() - need) {
            current.push(endpoints[i].clone());
            collect(endpoints, i + 1, need - 1, max_subsets, current, out);
            current.pop();
            if out.len() >= max_subsets {
                return;
            }
        }
    }
    let mut out = Vec::new();
    let mut current = Vec::with_capacity(threshold);
    collect(endpoints, 0, threshold, max_subsets, &mut current, &mut out);
    out
}
