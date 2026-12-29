//! Unified signer providers and node-local signing runtime.

use crate::config::{SignerProviderKind, SignerServiceSection};
use crate::keystore::wallet_provider::NodeWalletProvider;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use neo_cryptography::Hex;
use neo_execution::helper::Helper as ContractHelper;
use neo_keystore::signing::{
    ALGORITHM_ECDSA_P256_SHA256, AuthenticatedContext, AuthorizedSignRequest, DefaultSignerService,
    DoubleSignGuard, DurableSigningStore, KeyInfo, KeyRef, MtlsRemoteSignerTransport, PolicyLimits,
    ProviderCapabilities, ProviderOutcomeProvenance, ProviderSignature, RemoteSignerProvider,
    RemoteSignerTransport, SIGNING_SCHEMA_VERSION, SecurityLevel, SignError, SignErrorCode,
    SignPayload, SignPurpose, SignResult, SignerProvider, SignerProviderRegistry, SignerService,
    SigningKeyBinding, SigningKeyResolver, SigningPolicy, SigningStore, TrustedSignerClient,
    WatermarkSlot, validate_remote_provider_config,
};
use neo_primitives::UInt160;
use neo_primitives::durable_fs::JournalLease;
#[cfg(test)]
use neo_primitives::time_provider::unix_millis;
use neo_wallets::{Wallet, WalletProvider};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tracing::info;

pub(crate) const NEO_SIGN_DATA_ENCODING: &str = "neo-n3-sign-data-v1";
pub(crate) const RPC_SIGNING_PRINCIPAL: &str = "neo-rpc-wallet";
pub(crate) const STATE_SIGNING_PRINCIPAL: &str = "neo-state-service";
pub(crate) const ORACLE_SIGNING_PRINCIPAL: &str = "neo-oracle-service";
pub(crate) const CONSENSUS_SIGNING_PRINCIPAL: &str = "neo-consensus-service";
pub(crate) const NODE_SIGNING_TENANT: &str = "neo-node";

/// Runtime signer backend selected by node startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveSignerBackend {
    pub(crate) kind: SignerProviderKind,
    pub(crate) security_level: SecurityLevel,
    /// The wallet's enclave verified its hardware evidence at startup; a
    /// simulated or debug enclave reports `false`.
    pub(crate) hardware_attested: bool,
}

/// Shared signer service and immutable entry-point configuration.
#[derive(Clone)]
pub(crate) struct NodeSignerRuntime {
    service: Arc<dyn SignerService>,
    default_provider: String,
    policy_version: String,
    request_timeout: Duration,
    key_resolver: Arc<SigningKeyResolver>,
    local_providers: BTreeMap<String, LocalProvider>,
    purposes: BTreeSet<SignPurpose>,
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    default_provider_kind: SignerProviderKind,
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    default_security_level: SecurityLevel,
}

impl std::fmt::Debug for NodeSignerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeSignerRuntime")
            .field("default_provider", &self.default_provider)
            .field("policy_version", &self.policy_version)
            .field("request_timeout", &self.request_timeout)
            .finish_non_exhaustive()
    }
}

impl NodeSignerRuntime {
    /// The transaction policy is shared by protected wallet RPC and the isolated
    /// console signer. Startup installs it in at most one of these entry points.
    pub(crate) fn transaction_runtime(&self) -> neo_rpc_server::RpcSignerRuntime {
        neo_rpc_server::RpcSignerRuntime {
            service: self.service(),
            default_provider: self.default_provider().to_string(),
            policy_version: self.policy_version().to_string(),
            request_timeout: self.request_timeout(),
            key_resolver: self.key_resolver(),
            principal: RPC_SIGNING_PRINCIPAL.to_string(),
            tenant: NODE_SIGNING_TENANT.to_string(),
        }
    }

    pub(crate) fn service(&self) -> Arc<dyn SignerService> {
        Arc::clone(&self.service)
    }

    pub(crate) fn default_provider(&self) -> &str {
        &self.default_provider
    }

    pub(crate) fn policy_version(&self) -> &str {
        &self.policy_version
    }

    pub(crate) fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    pub(crate) fn key_resolver(&self) -> Arc<SigningKeyResolver> {
        Arc::clone(&self.key_resolver)
    }

    /// Check the exact local wallet binding using account metadata only.
    /// Dedicated providers do not require a wallet or a hardware probe here.
    pub(crate) fn local_key_available(&self, key: &KeyRef) -> bool {
        self.local_providers
            .get(&key.provider)
            .is_none_or(|provider| provider.inner.public_key_for(key).is_ok())
    }

    pub(crate) fn ensure_purpose(&self, purpose: &SignPurpose) -> Result<()> {
        if self.purposes.contains(purpose) {
            return Ok(());
        }
        bail!(
            "unified signer policy '{}' has no key authorized for purpose {purpose:?}",
            self.policy_version
        )
    }

    pub(crate) fn has_purpose(&self, purpose: &SignPurpose) -> bool {
        self.purposes.contains(purpose)
    }

    #[cfg(feature = "admin")]
    pub(crate) fn default_security_level(&self) -> SecurityLevel {
        self.default_security_level
    }

    #[cfg(feature = "admin")]
    pub(crate) fn default_provider_kind(&self) -> SignerProviderKind {
        self.default_provider_kind
    }

    pub(crate) fn trusted_client(
        &self,
        principal: &str,
        authentication_method: &str,
        scope: &str,
    ) -> SignResult<TrustedSignerClient> {
        TrustedSignerClient::new(
            self.service(),
            self.default_provider.clone(),
            self.policy_version.clone(),
            self.request_timeout,
            AuthenticatedContext {
                schema_version: SIGNING_SCHEMA_VERSION,
                principal: principal.to_string(),
                tenant: NODE_SIGNING_TENANT.to_string(),
                authentication_method: authentication_method.to_string(),
                scopes: BTreeSet::from([scope.to_string()]),
                claims: BTreeMap::new(),
            },
            Arc::clone(&self.key_resolver),
        )
    }
}

struct WalletSignerProvider {
    wallet: Arc<dyn Wallet>,
    capabilities: ProviderCapabilities,
    keys: BTreeMap<KeyRef, (UInt160, Vec<u8>)>,
}

/// Enforces `ShadowCanaryGuard` (before consuming a slot) and durable
/// `DoubleSignGuard` identically across both local and remote signer backends.
async fn enforce_signing_guards(
    request: &AuthorizedSignRequest,
    shadow_canary: Option<&Arc<crate::ops::shadow_canary::ShadowCanaryGuard>>,
    watermark: Option<&Arc<DoubleSignGuard>>,
) -> SignResult<()> {
    if let Some(canary) = shadow_canary
        && *request.purpose() == SignPurpose::StateRoot
    {
        let fields = &request.protocol_context().fields;
        let idx_str = fields
            .get("root_index")
            .or_else(|| fields.get("block_index"))
            .ok_or_else(|| {
                SignError::new(
                    SignErrorCode::InvalidRequest,
                    "shadow canary requires root_index in StateRoot signing context",
                )
            })?;
        let root_str = fields
            .get("root_hash")
            .or_else(|| fields.get("roothash"))
            .ok_or_else(|| {
                SignError::new(
                    SignErrorCode::InvalidRequest,
                    "shadow canary requires root_hash in StateRoot signing context",
                )
            })?;
        let idx = idx_str.parse::<u32>().map_err(|_| {
            SignError::new(
                SignErrorCode::InvalidRequest,
                format!("invalid shadow canary root_index '{idx_str}'"),
            )
        })?;
        let root = neo_primitives::UInt256::from_str(root_str.trim()).map_err(|_| {
            SignError::new(
                SignErrorCode::InvalidRequest,
                format!("invalid shadow canary root_hash '{root_str}'"),
            )
        })?;
        canary
            .verify_state_root(idx, &root)
            .await
            .map_err(|err| SignError::new(SignErrorCode::PolicyDenied, err.to_string()))?;
    }
    if let (Some(guard), Some(slot)) = (watermark, watermark_slot_for_request(request)) {
        guard
            .check_and_record(slot, *request.signed_digest())
            .map_err(|err| SignError::new(SignErrorCode::PolicyDenied, err.to_string()))?;
    }
    Ok(())
}

/// Wrapper guaranteeing every local and remote [`SignerProvider`] passes
/// shadow-canary verification and durable double-sign watermark enforcement
/// before any signing request reaches the backend.
struct GuardedSignerProvider<P> {
    inner: P,
    watermark: Option<Arc<DoubleSignGuard>>,
    shadow_canary: Option<Arc<crate::ops::shadow_canary::ShadowCanaryGuard>>,
}

impl<P> GuardedSignerProvider<P> {
    fn new(
        inner: P,
        watermark: Option<Arc<DoubleSignGuard>>,
        shadow_canary: Option<Arc<crate::ops::shadow_canary::ShadowCanaryGuard>>,
    ) -> Self {
        Self {
            inner,
            watermark,
            shadow_canary,
        }
    }
}

#[async_trait]
impl<P: SignerProvider> SignerProvider for GuardedSignerProvider<P> {
    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        self.inner.key_info(key_ref).await
    }

    async fn sign_authorized(
        &self,
        request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        enforce_signing_guards(
            request,
            self.shadow_canary.as_ref(),
            self.watermark.as_ref(),
        )
        .await?;
        self.inner.sign_authorized(request).await
    }

    async fn query_authorized(
        &self,
        request: &AuthorizedSignRequest,
    ) -> SignResult<neo_keystore::signing::ProviderOperationStatus> {
        self.inner.query_authorized(request).await
    }
}

fn watermark_slot_for_fields(
    network: u32,
    purpose: &SignPurpose,
    fields: &BTreeMap<String, String>,
) -> Option<WatermarkSlot> {
    match purpose {
        SignPurpose::StateRoot => {
            let root_index = fields
                .get("root_index")
                .or_else(|| fields.get("block_index"))
                .and_then(|v| v.parse::<u32>().ok())?;
            Some(match fields.get("phase").map(String::as_str) {
                Some("state-vote-envelope") => WatermarkSlot::state_root_vote(network, root_index),
                Some("state-root-envelope") => {
                    WatermarkSlot::state_root_announcement(network, root_index)
                }
                _ => WatermarkSlot::state_root(network, root_index),
            })
        }
        SignPurpose::Consensus => {
            let block_height = fields
                .get("block_height")
                .or_else(|| fields.get("block_index"))
                .or_else(|| fields.get("height"))
                .and_then(|v| v.parse::<u32>().ok())?;
            let view_number = fields
                .get("view_number")
                .or_else(|| fields.get("view"))
                .and_then(|v| v.parse::<u8>().ok())?;
            let phase = fields.get("phase").or_else(|| fields.get("message_type"))?;
            // Only lock equivocation-sensitive dBFT 2.0 slots. `change_view`,
            // `recovery_request`, and `recovery_message` legitimately carry
            // retry timestamps or newer votes at the same `(height, view)`.
            // `commit_block` and `commit_envelope` are height-sticky across ALL
            // views in dBFT 2.0 (`view_number = 0`) so a cross-view failover can
            // never double-sign a conflicting block at the same height.
            match phase.as_str() {
                "commit_block" | "commit_envelope" => {
                    Some(WatermarkSlot::consensus(network, block_height, 0, phase))
                }
                "prepare_request" | "prepare_response" => Some(WatermarkSlot::consensus(
                    network,
                    block_height,
                    view_number,
                    phase,
                )),
                "change_view" | "recovery_request" | "recovery_message" => None,
                _ => Some(WatermarkSlot::consensus(
                    network,
                    block_height,
                    view_number,
                    phase,
                )),
            }
        }
        _ => None,
    }
}

fn watermark_slot_for_request(request: &AuthorizedSignRequest) -> Option<WatermarkSlot> {
    watermark_slot_for_fields(
        request.network(),
        request.purpose(),
        &request.protocol_context().fields,
    )
}

impl WalletSignerProvider {
    fn new(
        wallet: Arc<dyn Wallet>,
        provider: &crate::config::SignerProviderSection,
    ) -> Result<Self> {
        let mut keys = BTreeMap::new();
        for key in &provider.keys {
            let (account, public_key) = parse_provider_key(provider, key)?;
            keys.insert(
                KeyRef::new(&provider.id, &key.key_id, key.version),
                (account, public_key),
            );
        }
        Ok(Self {
            wallet,
            keys,
            capabilities: ProviderCapabilities {
                provider: provider.id.clone(),
                purposes: provider.purposes.iter().cloned().collect(),
                canonical_encodings: provider.canonical_encodings.iter().cloned().collect(),
                algorithms: provider.algorithms.iter().cloned().collect(),
                security_level: provider
                    .security_level
                    .context("validated signer provider security level is missing")?,
                outcome_provenance: ProviderOutcomeProvenance::DeterministicLocal,
            },
        })
    }

    fn public_key_for(&self, key_ref: &KeyRef) -> SignResult<(UInt160, Vec<u8>)> {
        let (script_hash, configured_public_key) =
            self.keys.get(key_ref).cloned().ok_or_else(|| {
                SignError::new(
                    SignErrorCode::KeyNotFound,
                    "signer key id and version are not configured for the wallet provider",
                )
            })?;
        let account = self.wallet.get_account(&script_hash).ok_or_else(|| {
            SignError::new(SignErrorCode::KeyNotFound, "wallet account was not found")
        })?;
        if account.is_locked() || !account.has_key() {
            return Err(SignError::new(
                SignErrorCode::KeyDisabled,
                "wallet account is locked or has no signing key",
            ));
        }
        let contract = account.contract().ok_or_else(|| {
            SignError::new(
                SignErrorCode::CapabilityUnavailable,
                "wallet signer requires an explicit signature contract",
            )
        })?;
        if !ContractHelper::is_signature_contract(&contract.script) || contract.script.len() < 35 {
            return Err(SignError::new(
                SignErrorCode::CapabilityUnavailable,
                "wallet signer only supports standard single-signature contracts",
            ));
        }
        let wallet_public_key = contract.script[2..35].to_vec();
        if wallet_public_key != configured_public_key {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "wallet account public key does not match configured KeyRef binding",
            ));
        }
        Ok((script_hash, wallet_public_key))
    }
}

#[async_trait]
impl SignerProvider for WalletSignerProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        let (_, public_key) = self.public_key_for(key_ref)?;
        Ok(KeyInfo {
            schema_version: SIGNING_SCHEMA_VERSION,
            key_ref: key_ref.clone(),
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            public_key,
            security_level: self.capabilities.security_level,
            enabled: true,
            attributes: BTreeMap::from([("wallet".to_string(), self.wallet.name().to_string())]),
        })
    }

    async fn sign_authorized(
        &self,
        request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        let bytes = match request.payload() {
            SignPayload::Canonical { encoding, bytes } if encoding == NEO_SIGN_DATA_ENCODING => {
                bytes
            }
            SignPayload::Canonical { .. } => {
                return Err(SignError::new(
                    SignErrorCode::CapabilityUnavailable,
                    "wallet provider rejected an unsupported canonical encoding",
                ));
            }
            SignPayload::Digest { .. } => {
                return Err(SignError::new(
                    SignErrorCode::CapabilityUnavailable,
                    "wallet provider does not accept pre-hashed payloads",
                ));
            }
        };
        let (script_hash, _) = self.public_key_for(request.key_ref())?;
        let signature = self.wallet.sign(bytes, &script_hash).map_err(|error| {
            SignError::new(
                SignErrorCode::ProviderFailure,
                format!("wallet signing failed: {error}"),
            )
        })?;
        if signature.len() != 64 {
            return Err(SignError::new(
                SignErrorCode::ProviderFailure,
                "wallet provider returned a non-P-256 signature",
            ));
        }
        Ok(ProviderSignature {
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            signature,
        })
    }
}

#[cfg(all(windows, feature = "windows-tpm"))]
struct WindowsCngTpmSignerProvider {
    tpm: neo_keystore::WindowsCngTpmProvider,
    capabilities: ProviderCapabilities,
    keys: BTreeMap<KeyRef, Vec<u8>>,
}

#[cfg(all(windows, feature = "windows-tpm"))]
impl WindowsCngTpmSignerProvider {
    fn new(provider: &crate::config::SignerProviderSection) -> Result<Self> {
        if provider.security_level != Some(SecurityLevel::Hsm) {
            bail!(
                "signer provider '{}' (tpm2_cng) must declare security_level = 'hsm' (never software or hardware_tee)",
                provider.id
            );
        }
        let mut keys = BTreeMap::new();
        for key in &provider.keys {
            let (_account, public_key) = parse_provider_key(provider, key)?;
            keys.insert(
                KeyRef::new(&provider.id, &key.key_id, key.version),
                public_key,
            );
        }
        Ok(Self {
            tpm: neo_keystore::WindowsCngTpmProvider::new(),
            keys,
            capabilities: ProviderCapabilities {
                provider: provider.id.clone(),
                purposes: provider.purposes.iter().cloned().collect(),
                canonical_encodings: provider.canonical_encodings.iter().cloned().collect(),
                algorithms: provider.algorithms.iter().cloned().collect(),
                security_level: SecurityLevel::Hsm,
                outcome_provenance: ProviderOutcomeProvenance::DeterministicLocal,
            },
        })
    }

    fn verify_key_binding(&self, key_ref: &KeyRef) -> SignResult<Vec<u8>> {
        use neo_keystore::HardwareKeyProvider;
        let expected = self.keys.get(key_ref).cloned().ok_or_else(|| {
            SignError::new(
                SignErrorCode::KeyNotFound,
                "signer key id and version are not configured for the TPM2 CNG provider",
            )
        })?;
        let actual = self.tpm.public_key_compressed(&key_ref.key_id)?;
        if actual.as_slice() != expected.as_slice() {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "Windows CNG TPM key public key does not match configured KeyRef binding",
            ));
        }
        Ok(expected)
    }
}

#[cfg(all(windows, feature = "windows-tpm"))]
#[async_trait]
impl SignerProvider for WindowsCngTpmSignerProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn key_info(&self, key_ref: &KeyRef) -> SignResult<KeyInfo> {
        let public_key = self.verify_key_binding(key_ref)?;
        Ok(KeyInfo {
            schema_version: SIGNING_SCHEMA_VERSION,
            key_ref: key_ref.clone(),
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            public_key,
            security_level: SecurityLevel::Hsm,
            enabled: true,
            attributes: BTreeMap::from([("backend".to_string(), "windows-cng-tpm2".to_string())]),
        })
    }

    async fn sign_authorized(
        &self,
        request: &AuthorizedSignRequest,
    ) -> SignResult<ProviderSignature> {
        use neo_keystore::HardwareKeyProvider;
        let bytes = match request.payload() {
            SignPayload::Canonical { encoding, bytes } if encoding == NEO_SIGN_DATA_ENCODING => {
                bytes
            }
            SignPayload::Canonical { .. } => {
                return Err(SignError::new(
                    SignErrorCode::CapabilityUnavailable,
                    "TPM2 CNG provider rejected an unsupported canonical encoding",
                ));
            }
            SignPayload::Digest { .. } => {
                return Err(SignError::new(
                    SignErrorCode::CapabilityUnavailable,
                    "TPM2 CNG provider does not accept pre-hashed payloads",
                ));
            }
        };
        let _ = self.verify_key_binding(request.key_ref())?;
        let digest = neo_cryptography::Crypto::sha256(bytes);
        let signature = self
            .tpm
            .sign_prehash(&request.key_ref().key_id, &digest)?
            .to_vec();
        Ok(ProviderSignature {
            algorithm: ALGORITHM_ECDSA_P256_SHA256.to_string(),
            signature,
        })
    }
}

/// Decodes one configured provider key — the account hash and the compressed
/// public key — with the shared context messages on either failure.
fn parse_provider_key(
    provider: &crate::config::SignerProviderSection,
    key: &crate::config::SignerKeySection,
) -> Result<(UInt160, Vec<u8>)> {
    let account = UInt160::from_str(&key.account).with_context(|| {
        format!(
            "signer provider '{}' key '{}' has invalid account",
            provider.id, key.key_id
        )
    })?;
    let public_key = Hex::decode(&key.public_key_hex).with_context(|| {
        format!(
            "signer provider '{}' key '{}' has invalid public key",
            provider.id, key.key_id
        )
    })?;
    Ok((account, public_key))
}

fn signer_watermark_path(config: &SignerServiceSection) -> String {
    format!("{}.watermark.jsonl", config.state_path)
}

/// Startup creates missing parent directories. Check the nearest existing
/// component without creating a journal or taking the running signer's lock.
fn validate_signer_journal_path(raw: &str) -> Result<()> {
    let path = std::path::Path::new(raw);
    if path.file_name().is_none()
        || matches!(raw.rsplit(std::path::is_separator).next(), Some("" | "."))
    {
        bail!("signer_service.state_path must name a journal file");
    }
    let lease = JournalLease::checked_path(path)
        .context("signer_service.state_path cannot use the reserved .lease or .lock extension")?;
    validate_signer_file(path)?;
    validate_signer_file(&lease).context("invalid .lease path for signer_service.state_path")
}

fn validate_signer_file(path: &std::path::Path) -> Result<()> {
    use std::io::ErrorKind;
    for component in path.ancestors() {
        if component.as_os_str().is_empty() {
            break;
        }
        let metadata = if component == path {
            component.symlink_metadata()
        } else {
            component.metadata()
        };
        match metadata {
            Ok(meta) if component == path && !meta.is_file() => {
                bail!("signer_service.state_path must name a regular file");
            }
            Ok(meta) if component != path && !meta.is_dir() => {
                bail!("signer_service.state_path requires a directory as its parent");
            }
            Ok(_) => break,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(e) => return Err(e).context("cannot inspect signer_service.state_path"),
        }
    }
    Ok(())
}

pub(crate) fn validate_service_config(config: &SignerServiceSection) -> Result<()> {
    // Also exercised by the admin console before persisting a generated
    // `[signer_service]` section, so the profile cannot become unbootable.
    if config.state_path.trim().is_empty()
        || config.policy_version.trim().is_empty()
        || config.request_timeout_ms == 0
        || config.quota_limit_units == 0
        || config.quota_window_ms <= 0
    {
        bail!(
            "enabled signer service requires a durable state path, policy version, positive timeout and quota policy"
        );
    }
    validate_signer_journal_path(&config.state_path)?;
    let marker = DurableSigningStore::checked_lock_path(&config.state_path)
        .context("signer_service.state_path must differ from its .lock file")?;
    validate_signer_file(&marker).context("invalid .lock path for signer_service.state_path")?;
    validate_signer_journal_path(&signer_watermark_path(config))
        .context("invalid watermark journal for signer_service.state_path")?;
    let enabled: Vec<_> = config
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .collect();
    if enabled.is_empty() || enabled.iter().filter(|provider| provider.default).count() != 1 {
        bail!("enabled signer service requires providers and exactly one default provider");
    }
    let default = enabled
        .iter()
        .copied()
        .find(|provider| provider.default)
        .context("default signer provider is missing")?;
    for provider in &enabled {
        if provider.id.trim().is_empty()
            || provider.security_level.is_none()
            || provider.purposes.is_empty()
            || provider.canonical_encodings.is_empty()
            || provider.algorithms.is_empty()
            || provider.keys.is_empty()
        {
            bail!(
                "signer provider '{}' must declare identity, security, capabilities and keys",
                provider.id
            );
        }
        for key in &provider.keys {
            let (_, public_key) = parse_provider_key(provider, key)?;
            if key.key_id.trim().is_empty()
                || key.version == 0
                || key.purposes.is_empty()
                || public_key.len() != 33
            {
                bail!(
                    "signer provider '{}' key '{}' requires a name, nonzero version, purposes and compressed P-256 public key",
                    provider.id,
                    key.key_id
                );
            }
        }
    }
    let default_purposes: BTreeSet<_> = default.purposes.iter().cloned().collect();
    let default_encodings: BTreeSet<_> = default.canonical_encodings.iter().cloned().collect();
    let default_algorithms: BTreeSet<_> = default.algorithms.iter().cloned().collect();
    if !config
        .required_purposes
        .iter()
        .all(|purpose| default_purposes.contains(purpose))
        || !config
            .required_canonical_encodings
            .iter()
            .all(|encoding| default_encodings.contains(encoding))
        || !config
            .required_algorithms
            .iter()
            .all(|algorithm| default_algorithms.contains(algorithm))
        || config
            .required_security_level
            .is_some_and(|level| Some(level) != default.security_level)
    {
        bail!("default signer provider does not satisfy the required capability boundary");
    }
    Ok(())
}

/// Validates and constructs a distributed `t-of-n` mTLS DKLs23 MPC-TSS provider.
#[cfg(feature = "tss")]
fn build_remote_tss_provider(
    provider: &crate::config::SignerProviderSection,
    network: u32,
) -> Result<neo_keystore::RemoteTssSigningProvider> {
    if provider.security_level != Some(SecurityLevel::Software) {
        bail!(
            "remote_tss provider '{}' must declare security_level = \"software\" (distributed shares without per-party hardware attestation cannot claim hardware_tee)",
            provider.id
        );
    }
    if provider.keys.len() != 1 {
        bail!(
            "remote_tss provider '{}' must declare exactly one group public key entry, got {}",
            provider.id,
            provider.keys.len()
        );
    }
    let tss = provider.tss.as_ref().with_context(|| {
        format!(
            "remote_tss provider '{}' requires a [signer_service.providers.tss] section",
            provider.id
        )
    })?;
    if tss.threshold == 0 || tss.threshold > tss.share_count {
        bail!(
            "remote_tss provider '{}' has invalid threshold {}/{}",
            provider.id,
            tss.threshold,
            tss.share_count
        );
    }
    if tss.party_endpoints.len() < usize::from(tss.threshold) {
        bail!(
            "remote_tss provider '{}' requires at least {} party endpoints, got {}",
            provider.id,
            tss.threshold,
            tss.party_endpoints.len()
        );
    }
    if tss.ca_certificate_path.trim().is_empty()
        || tss.client_certificate_path.trim().is_empty()
        || tss.client_private_key_path.trim().is_empty()
    {
        bail!(
            "remote_tss provider '{}' requires pinned CA and client mTLS certificate/key paths",
            provider.id
        );
    }
    let mut seen_parties = BTreeSet::new();
    let mut party_endpoints = Vec::with_capacity(tss.party_endpoints.len());
    for entry in &tss.party_endpoints {
        if entry.party_index == 0
            || entry.party_index > tss.share_count
            || !seen_parties.insert(entry.party_index)
        {
            bail!(
                "remote_tss provider '{}' has invalid or duplicate party_index {}",
                provider.id,
                entry.party_index
            );
        }
        let url = reqwest::Url::parse(&entry.endpoint).with_context(|| {
            format!(
                "remote_tss provider '{}' party {} has invalid endpoint URL",
                provider.id, entry.party_index
            )
        })?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.host_str().is_none()
        {
            bail!(
                "remote_tss provider '{}' party {} endpoint must be credential-free HTTPS",
                provider.id,
                entry.party_index
            );
        }
        party_endpoints.push((entry.party_index, entry.endpoint.clone()));
    }
    let key = &provider.keys[0];
    let (_, pub_vec) = parse_provider_key(provider, key)?;
    let compressed_public_key: [u8; 33] = pub_vec.try_into().map_err(|_| {
        anyhow::anyhow!(
            "remote_tss provider '{}' key '{}' must be a 33-byte compressed P-256 public key",
            provider.id,
            key.key_id
        )
    })?;
    let client = neo_keystore::signing::build_pinned_mtls_client(
        &provider.id,
        &tss.ca_certificate_path,
        &tss.client_certificate_path,
        &tss.client_private_key_path,
    )?;
    let cfg = neo_keystore::RemoteTssProviderConfig {
        key_ref: KeyRef {
            schema_version: SIGNING_SCHEMA_VERSION,
            provider: provider.id.clone(),
            key_id: key.key_id.clone(),
            version: key.version,
        },
        network,
        compressed_public_key,
        threshold: tss.threshold,
        share_count: tss.share_count,
        party_endpoints,
        purposes: provider.purposes.iter().cloned().collect(),
        canonical_encodings: provider.canonical_encodings.iter().cloned().collect(),
        normalize_low_s: tss.normalize_low_s,
    };
    neo_keystore::RemoteTssSigningProvider::new(cfg, client).map_err(|e| {
        anyhow::anyhow!(
            "failed to construct remote_tss provider '{}': {e}",
            provider.id
        )
    })
}

type LocalProvider = Arc<GuardedSignerProvider<WalletSignerProvider>>;

/// Binds `provider` to the loaded local wallet. The caller has already
/// matched its kind and security level against the active backend.
fn local_wallet_provider(
    wallet: Option<&Arc<dyn Wallet>>,
    provider: &crate::config::SignerProviderSection,
    local_providers: &mut BTreeMap<String, LocalProvider>,
    watermark: Option<&Arc<DoubleSignGuard>>,
    shadow_canary: Option<&Arc<crate::ops::shadow_canary::ShadowCanaryGuard>>,
) -> Result<Arc<dyn SignerProvider>> {
    let signer = Arc::new(GuardedSignerProvider::new(
        WalletSignerProvider::new(
            Arc::clone(wallet.context("local wallet is missing")?),
            provider,
        )?,
        watermark.cloned(),
        shadow_canary.cloned(),
    ));
    local_providers.insert(provider.id.clone(), Arc::clone(&signer));
    Ok(signer)
}

/// Admits a `hardware_tee` provider only against the enclave wallet of a
/// hardware-attested TEE runtime that itself carries the `hardware_tee`
/// level. Any other backend is a refused substitution, never a downgrade.
fn require_hardware_tee_backend(
    active_backend: Option<ActiveSignerBackend>,
    provider: &crate::config::SignerProviderSection,
) -> Result<()> {
    let attested = active_backend.is_some_and(|backend| {
        backend.kind == SignerProviderKind::HardwareTee
            && backend.hardware_attested
            && provider.security_level == Some(SecurityLevel::HardwareTee)
    });
    if attested {
        return Ok(());
    }
    match active_backend {
        Some(backend) => bail!(
            "signer provider '{}' is a hardware_tee provider declaring {:?}, but the active wallet is {:?}/{:?}; refusing to substitute an HSM or software signer",
            provider.id,
            provider.security_level,
            backend.kind,
            backend.security_level
        ),
        None => bail!(
            "signer provider '{}' requests a locally attested hardware TEE, but no attested local TEE provider is available; refusing to substitute an HSM or software signer",
            provider.id
        ),
    }
}

/// Every enabled provider is initialized, including non-default ones.
/// Hardware TEE providers use the enclave wallet.
pub(crate) fn signer_requires_wallet(config: &SignerServiceSection) -> bool {
    config.enabled
        && config.providers.iter().any(|provider| {
            provider.enabled
                && !matches!(
                    provider.kind,
                    SignerProviderKind::Remote
                        | SignerProviderKind::RemoteTee
                        | SignerProviderKind::RemoteTss
                        | SignerProviderKind::Tpm2Cng
                )
        })
}

/// A council deployment can retain this binding in its profile while
/// observing. Only the manual Web entry point activates it.
pub(crate) fn validate_council_signer(config: &SignerServiceSection) -> Result<()> {
    let mut enabled = config.providers.iter().filter(|p| p.enabled);
    if !enabled.next().is_some_and(|provider| {
        provider.default
            && provider.kind == SignerProviderKind::Nep6
            && provider.security_level == Some(SecurityLevel::Software)
            && provider.purposes == [SignPurpose::Transaction]
            && provider
                .keys
                .iter()
                .all(|k| k.purposes == [SignPurpose::Transaction])
    }) || enabled.next().is_some()
    {
        bail!("council permits only a single transaction-only NEP-6 signer provider");
    }
    Ok(())
}

#[cfg(feature = "admin")]
pub(crate) fn initialize_council_signer(
    node: &crate::config::NodeConfig,
    network: u32,
    wallet: &Arc<neo_wallets::Nep6Wallet>,
) -> Result<Arc<NodeSignerRuntime>> {
    let config = node
        .signer_service
        .as_ref()
        .filter(|s| s.enabled && s.max_fee_units > 0)
        .context(
            "council manual signing requires an enabled signer_service with a positive fee limit",
        )?;
    validate_council_signer(config)?;
    // Recheck the actual locked session, which must match the sole binding
    // selected at preflight. Approval still performs the normal key checks.
    let bindings = node.role_signers(SignPurpose::Transaction)?;
    let [(point, _)] = bindings.as_slice() else {
        bail!("council manual signing requires exactly one transaction account");
    };
    if node.role != Some(crate::config::NodeRole::Council)
        || node.role_key()?.as_ref() != Some(point)
    {
        bail!("council manual signing requires a matching role_public_key");
    }
    let contract = neo_execution::Contract::create_signature_contract(point.clone());
    let account = contract.script_hash();
    if wallet.is_account_locked_in_file(&account) != Some(false)
        || !wallet.get_account(&account).is_some_and(|a| {
            a.is_locked()
                && a.has_key()
                && a.contract().is_some_and(|c| c.script == contract.script)
        })
    {
        bail!("council requires a locked NEP-6 session with a matching signable account");
    }
    initialize_signer(
        Some(config),
        network,
        WalletSource::Council(wallet),
        Some(ActiveSignerBackend {
            kind: SignerProviderKind::Nep6,
            security_level: SecurityLevel::Software,
            hardware_attested: false,
        }),
    )?
    .context("council manual signer unavailable")
}

enum WalletSource<'a> {
    Automatic(Option<&'a Arc<NodeWalletProvider>>),
    #[cfg(feature = "admin")]
    Council(&'a Arc<neo_wallets::Nep6Wallet>),
}

pub(crate) fn initialize_signer_service(
    config: Option<&SignerServiceSection>,
    network: u32,
    wallet_provider: Option<&Arc<NodeWalletProvider>>,
    active_backend: Option<ActiveSignerBackend>,
) -> Result<Option<Arc<NodeSignerRuntime>>> {
    initialize_signer(
        config,
        network,
        WalletSource::Automatic(wallet_provider),
        active_backend,
    )
}

fn initialize_signer(
    config: Option<&SignerServiceSection>,
    network: u32,
    source: WalletSource<'_>,
    active_backend: Option<ActiveSignerBackend>,
) -> Result<Option<Arc<NodeSignerRuntime>>> {
    let Some(config) = config.filter(|config| config.enabled) else {
        return Ok(None);
    };
    validate_service_config(config)?;
    let enabled: Vec<_> = config
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .collect();
    let default = enabled
        .iter()
        .copied()
        .find(|provider| provider.default)
        .context("validated signer configuration has no default provider")?;
    // Checked before the wallet resolves so a missing TEE is reported as
    // such instead of as a missing wallet.
    for provider in &enabled {
        if provider.kind == SignerProviderKind::HardwareTee {
            require_hardware_tee_backend(active_backend, provider)?;
        }
    }
    let wallet: Option<Arc<dyn Wallet>> = if signer_requires_wallet(config) {
        match source {
            WalletSource::Automatic(provider) => {
                let wallet = provider
                    .context("local signer service requires an attached node wallet provider")?
                    .get_wallet()
                    .context("local signer service requires a loaded wallet")?;
                if wallet
                    .get_accounts()
                    .iter()
                    .all(|a| a.is_locked() || !a.has_key())
                {
                    bail!("signer service wallet has no unlocked signable accounts");
                }
                Some(wallet)
            }
            #[cfg(feature = "admin")]
            WalletSource::Council(wallet) => Some(wallet.clone()),
        }
    } else {
        None
    };

    // Acquire the fence recognized by older signers before opening (and
    // potentially repairing) the shared double-sign watermark.
    let store: Arc<dyn SigningStore> = Arc::new(
        DurableSigningStore::open(&config.state_path)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?,
    );

    // Always enforce durable double-sign watermark locking and shadow canary
    // cross-checking for BOTH local and remote signer backends.
    let wm_path = signer_watermark_path(config);
    let watermark_guard = Some(Arc::new(
        DoubleSignGuard::open(std::path::Path::new(&wm_path)).with_context(|| {
            format!("failed to open double-sign watermark ledger at '{wm_path}'")
        })?,
    ));
    let shadow_canary = crate::ops::shadow_canary::ShadowCanaryGuard::from_env()?.map(Arc::new);

    let mut registry = SignerProviderRegistry::new();
    let mut local_providers = BTreeMap::new();
    for provider in &enabled {
        let registered: Arc<dyn SignerProvider> = match provider.kind {
            SignerProviderKind::Remote | SignerProviderKind::RemoteTee => {
                validate_remote_provider_config(provider)?;
                let transport: Arc<dyn RemoteSignerTransport> = Arc::new(
                    MtlsRemoteSignerTransport::from_config(provider).with_context(|| {
                        format!(
                            "failed to configure remote signer provider '{}'",
                            provider.id
                        )
                    })?,
                );
                let verifier = if provider.kind == SignerProviderKind::RemoteTee {
                    build_remote_tee_verifier()?
                } else {
                    None
                };
                Arc::new(GuardedSignerProvider::new(
                    RemoteSignerProvider::new(
                        provider,
                        &config.policy_version,
                        transport,
                        verifier,
                    )?,
                    watermark_guard.clone(),
                    shadow_canary.clone(),
                ))
            }
            SignerProviderKind::RemoteTss => {
                #[cfg(feature = "tss")]
                {
                    let tss_provider = build_remote_tss_provider(provider, network)?;
                    Arc::new(GuardedSignerProvider::new(
                        tss_provider,
                        watermark_guard.clone(),
                        shadow_canary.clone(),
                    ))
                }
                #[cfg(not(feature = "tss"))]
                {
                    bail!(
                        "signer provider '{}' requests 'remote_tss', which requires building neo-node with feature `tss` (refusing software fallback)",
                        provider.id
                    );
                }
            }
            SignerProviderKind::Tpm2Cng => {
                #[cfg(all(windows, feature = "windows-tpm"))]
                {
                    Arc::new(GuardedSignerProvider::new(
                        WindowsCngTpmSignerProvider::new(provider)?,
                        watermark_guard.clone(),
                        shadow_canary.clone(),
                    ))
                }
                #[cfg(not(all(windows, feature = "windows-tpm")))]
                {
                    bail!(
                        "signer provider '{}' requests 'tpm2_cng', which requires Windows with feature `windows-tpm` (refusing software fallback)",
                        provider.id
                    );
                }
            }
            SignerProviderKind::HardwareTee => {
                // Admitted against the attested enclave wallet above.
                local_wallet_provider(
                    wallet.as_ref(),
                    provider,
                    &mut local_providers,
                    watermark_guard.as_ref(),
                    shadow_canary.as_ref(),
                )?
            }
            _ => {
                let active_backend = active_backend
                    .context("local signer service requires an active local backend")?;
                if provider.kind != active_backend.kind
                    || provider.security_level != Some(active_backend.security_level)
                {
                    bail!(
                        "signer provider '{}' requests {:?}/{:?}, but the active wallet is {:?}/{:?}; implicit provider or security downgrade is forbidden",
                        provider.id,
                        provider.kind,
                        provider.security_level,
                        active_backend.kind,
                        active_backend.security_level
                    );
                }
                local_wallet_provider(
                    wallet.as_ref(),
                    provider,
                    &mut local_providers,
                    watermark_guard.as_ref(),
                    shadow_canary.as_ref(),
                )?
            }
        };
        registry
            .register(registered)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    }

    let mut key_bindings = Vec::new();
    for provider in &enabled {
        for key in &provider.keys {
            let public_key = Hex::decode(&key.public_key_hex)?;
            let key_ref = KeyRef::new(&provider.id, &key.key_id, key.version);
            for purpose in &key.purposes {
                key_bindings.push(SigningKeyBinding {
                    account: key.account.clone(),
                    purpose: purpose.clone(),
                    key_ref: key_ref.clone(),
                    public_key: public_key.clone(),
                });
            }
        }
    }
    let key_resolver = Arc::new(
        SigningKeyResolver::new(key_bindings)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?,
    );
    let mut policy = SigningPolicy {
        version: config.policy_version.clone(),
        key_resolver: (*key_resolver).clone(),
        limits: PolicyLimits {
            max_fee_units: config.max_fee_units,
            quota_limit_units: config.quota_limit_units,
            quota_window_ms: config.quota_window_ms,
        },
        ..SigningPolicy::default()
    };
    policy.principals.allow.extend([
        RPC_SIGNING_PRINCIPAL.to_string(),
        STATE_SIGNING_PRINCIPAL.to_string(),
        ORACLE_SIGNING_PRINCIPAL.to_string(),
        CONSENSUS_SIGNING_PRINCIPAL.to_string(),
    ]);
    policy.tenants.allow.insert(NODE_SIGNING_TENANT.to_string());
    policy.networks.allow.insert(network);
    let mut purposes = BTreeSet::new();
    for provider in &enabled {
        let level = provider
            .security_level
            .context("validated provider security level is missing")?;
        policy.security_levels.allow.insert(level);
        policy
            .purposes
            .allow
            .extend(provider.purposes.iter().cloned());
        for key in &provider.keys {
            let key_ref = KeyRef::new(&provider.id, &key.key_id, key.version);
            policy.keys.allow.insert(key_ref.selector());
            policy.accounts.allow.insert(key.account.clone());
            for purpose in &key.purposes {
                purposes.insert(purpose.clone());
                let principal = match purpose {
                    SignPurpose::Transaction => RPC_SIGNING_PRINCIPAL,
                    SignPurpose::StateRoot => STATE_SIGNING_PRINCIPAL,
                    SignPurpose::OracleResponse => ORACLE_SIGNING_PRINCIPAL,
                    SignPurpose::Consensus => CONSENSUS_SIGNING_PRINCIPAL,
                    _ => continue,
                };
                policy
                    .authorizations
                    .allow
                    .insert(SigningPolicy::authorization_selector(
                        principal,
                        NODE_SIGNING_TENANT,
                        &key_ref,
                        network,
                        purpose,
                        &purpose.required_scope(),
                    ));
            }
        }
    }

    let service: Arc<dyn SignerService> = Arc::new(DefaultSignerService::with_registry(
        Arc::new(registry),
        store,
        Arc::new(policy),
    ));
    let runtime = Arc::new(NodeSignerRuntime {
        service,
        default_provider: default.id.clone(),
        policy_version: config.policy_version.clone(),
        request_timeout: Duration::from_millis(config.request_timeout_ms),
        key_resolver,
        local_providers,
        purposes,
        default_provider_kind: default.kind,
        default_security_level: default
            .security_level
            .context("validated default provider security level is missing")?,
    });
    info!(
        target: "neo::signing",
        default_provider = %runtime.default_provider,
        providers = enabled.len(),
        security_level = ?default.security_level,
        policy_version = %runtime.policy_version,
        "unified signer service initialized"
    );
    Ok(Some(runtime))
}

#[cfg(feature = "tee")]
struct MultiPlatformRemoteAttestationVerifier {
    root_ca_der: Vec<u8>,
    amd_ask_der: Option<Vec<u8>>,
    amd_vcek_der: Option<Vec<u8>>,
}

#[cfg(feature = "tee")]
impl neo_keystore::signing::RemoteAttestationVerifier for MultiPlatformRemoteAttestationVerifier {
    fn verify(
        &self,
        evidence: &neo_keystore::signing::AttestationEvidence,
        expected: &neo_keystore::signing::AttestationExpectations,
        now_unix_ms: i64,
    ) -> SignResult<neo_keystore::signing::VerifiedAttestation> {
        use neo_keystore::tee::providers::{
            AmdSevSnpChainVerifier, AmdSevSnpProvider, AwsNitroChainVerifier, AwsNitroProvider,
            IntelSgxDcapVerifier, IntelSgxProvider, IntelTdxDcapVerifier, IntelTdxProvider,
            TeeEvidencePolicy, TeeProvider,
        };

        // 1. Freshness & challenge window checks.
        if evidence.challenge != expected.challenge {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "remote attestation challenge mismatch",
            ));
        }
        let max_skew = i64::try_from(expected.max_clock_skew_ms).unwrap_or(i64::MAX);
        let max_challenge_age = i64::try_from(expected.max_challenge_age_ms).unwrap_or(i64::MAX);
        if evidence.issued_at_unix_ms > now_unix_ms.saturating_add(max_skew) {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "remote attestation evidence issued in the future beyond clock skew",
            ));
        }
        if evidence.issued_at_unix_ms
            < expected
                .challenge_issued_at_unix_ms
                .saturating_sub(max_skew)
        {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "remote attestation evidence predates challenge",
            ));
        }
        if now_unix_ms.saturating_sub(expected.challenge_issued_at_unix_ms) > max_challenge_age {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "remote attestation challenge expired",
            ));
        }
        if now_unix_ms >= evidence.expires_at_unix_ms {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "remote attestation session expired",
            ));
        }

        // 2. Cryptographic chain verification across supported hardware TEE formats.
        let policy = TeeEvidencePolicy::default();
        let raw = &evidence.evidence;
        let sgx = IntelSgxProvider::new().with_chain_verifier(Arc::new(IntelSgxDcapVerifier::new(
            self.root_ca_der.clone(),
        )));
        let tdx = IntelTdxProvider::new().with_chain_verifier(Arc::new(IntelTdxDcapVerifier::new(
            self.root_ca_der.clone(),
        )));
        let nitro = AwsNitroProvider::new().with_chain_verifier(Arc::new(
            AwsNitroChainVerifier::new(self.root_ca_der.clone()),
        ));

        let mut last_err = String::from("no hardware TEE verifier matched remote evidence");
        let verified_measurement = if let Ok(m) = sgx.verify_evidence(raw, &policy) {
            Some(m)
        } else if let Ok(m) = tdx.verify_evidence(raw, &policy) {
            Some(m)
        } else if let Ok(m) = nitro.verify_evidence(raw, &policy) {
            Some(m)
        } else if let (Some(ask), Some(vcek)) = (&self.amd_ask_der, &self.amd_vcek_der) {
            let snp = AmdSevSnpProvider::new().with_chain_verifier(Arc::new(
                AmdSevSnpChainVerifier::new(self.root_ca_der.clone(), ask.clone(), vcek.clone()),
            ));
            match snp.verify_evidence(raw, &policy) {
                Ok(m) => Some(m),
                Err(e) => {
                    last_err = e.to_string();
                    None
                }
            }
        } else {
            None
        };

        let measurement = verified_measurement.ok_or_else(|| {
            SignError::new(
                SignErrorCode::VerificationFailed,
                format!("remote hardware TEE attestation verification failed: {last_err}"),
            )
        })?;
        let binding = evidence.binding_digest()?;
        verify_measurement_claims(&measurement, expected, binding)
    }
}

#[cfg(feature = "tee")]
fn verify_measurement_claims(
    measurement: &neo_keystore::tee::providers::TeeMeasurement,
    expected: &neo_keystore::signing::AttestationExpectations,
    binding: [u8; 32],
) -> SignResult<neo_keystore::signing::VerifiedAttestation> {
    use neo_keystore::signing::{
        CollateralStatus, SignError, SignErrorCode, TcbStatus, VerifiedAttestation,
    };
    use neo_keystore::tee::providers::TeeBackend;

    if !measurement.security_tier.is_hardware()
        || !measurement.crypto_chain_verified
        || measurement.debug
    {
        return Err(SignError::new(
            SignErrorCode::VerificationFailed,
            "remote TEE evidence is not verified non-debug hardware",
        ));
    }
    if measurement.report_data.get(..32) != Some(binding.as_slice()) {
        return Err(SignError::new(
            SignErrorCode::VerificationFailed,
            "remote TEE report_data does not bind session challenge and public key",
        ));
    }
    if !expected.measurement.is_empty() && measurement.primary_measurement != expected.measurement {
        return Err(SignError::new(
            SignErrorCode::VerificationFailed,
            "remote TEE code measurement mismatch",
        ));
    }
    let signer_measurement = match measurement.backend {
        TeeBackend::IntelSgx => measurement.secondary_measurements.get("mrsigner").cloned(),
        TeeBackend::IntelTdx => measurement
            .secondary_measurements
            .get("mr_signer_seam")
            .cloned(),
        TeeBackend::AmdSevSnp => measurement
            .secondary_measurements
            .get("author_key_digest")
            .cloned(),
        _ => None,
    };
    if let Some(expected_signer) = expected.signer_measurement.as_ref()
        && signer_measurement.as_ref() != Some(expected_signer)
    {
        return Err(SignError::new(
            SignErrorCode::VerificationFailed,
            "remote TEE signer measurement mismatch or unavailable",
        ));
    }
    let product_id = match measurement.backend {
        TeeBackend::IntelSgx => measurement
            .platform_claims
            .get("isv_prod_id")
            .ok_or_else(|| {
                SignError::new(
                    SignErrorCode::VerificationFailed,
                    "verified SGX measurement missing isv_prod_id",
                )
            })?
            .parse::<u16>()
            .map_err(|_| {
                SignError::new(
                    SignErrorCode::VerificationFailed,
                    "verified SGX measurement has invalid isv_prod_id",
                )
            })?,
        _ => 0,
    };
    if product_id != expected.product_id {
        return Err(SignError::new(
            SignErrorCode::VerificationFailed,
            "remote TEE product_id mismatch",
        ));
    }
    let svn = u16::try_from(measurement.svn.unwrap_or(0)).unwrap_or(u16::MAX);
    if svn < expected.minimum_security_version {
        return Err(SignError::new(
            SignErrorCode::VerificationFailed,
            format!(
                "remote TEE security version {svn} below required {}",
                expected.minimum_security_version
            ),
        ));
    }

    Ok(VerifiedAttestation {
        report_data: binding,
        measurement: measurement.primary_measurement.clone(),
        signer_measurement: signer_measurement.unwrap_or_default(),
        product_id,
        security_version: svn,
        debug: false,
        tcb_status: TcbStatus::UpToDate,
        collateral_status: CollateralStatus::Valid,
        revoked: false,
    })
}

#[cfg(feature = "tee")]
fn build_remote_tee_verifier()
-> Result<Option<Arc<dyn neo_keystore::signing::RemoteAttestationVerifier>>> {
    let Some(root_path) = crate::env::value("NEO_TEE_ROOT_CA_DER") else {
        return Ok(None);
    };
    let root_ca_der = std::fs::read(&root_path)
        .with_context(|| format!("failed to read NEO_TEE_ROOT_CA_DER at '{root_path}'"))?;
    let amd_ask_der = match crate::env::value("NEO_TEE_AMD_ASK_DER") {
        Some(path) => Some(
            std::fs::read(&path)
                .with_context(|| format!("failed to read NEO_TEE_AMD_ASK_DER at '{path}'"))?,
        ),
        None => None,
    };
    let amd_vcek_der = match crate::env::value("NEO_TEE_AMD_VCEK_DER") {
        Some(path) => Some(
            std::fs::read(&path)
                .with_context(|| format!("failed to read NEO_TEE_AMD_VCEK_DER at '{path}'"))?,
        ),
        None => None,
    };
    Ok(Some(Arc::new(MultiPlatformRemoteAttestationVerifier {
        root_ca_der,
        amd_ask_der,
        amd_vcek_der,
    })))
}

#[cfg(not(feature = "tee"))]
fn build_remote_tee_verifier()
-> Result<Option<Arc<dyn neo_keystore::signing::RemoteAttestationVerifier>>> {
    Ok(None)
}

#[cfg(test)]
mod tests;
