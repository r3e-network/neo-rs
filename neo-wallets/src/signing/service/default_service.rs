use super::*;
const DEFAULT_RECOVERY_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

async fn run_with_timeout<F, T>(_timeout: Duration, fut: F) -> Result<T, ()>
where
    F: std::future::Future<Output = T>,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        tokio::time::timeout(_timeout, fut).await.map_err(|_| ())
    }
    #[cfg(target_arch = "wasm32")]
    {
        Ok(fut.await)
    }
}

/// Default fail-closed implementation of [`SignerService`].
pub struct DefaultSignerService {
    providers: Arc<SignerProviderRegistry>,
    store: Arc<dyn SigningStore>,
    policy: Arc<SigningPolicy>,
    clock: Arc<dyn TimeSource>,
}

impl std::fmt::Debug for DefaultSignerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DefaultSignerService")
            .field("providers", &self.providers)
            .finish_non_exhaustive()
    }
}

impl DefaultSignerService {
    /// Creates a service using the current process time provider.
    pub fn new(
        provider: Arc<dyn SignerProvider>,
        store: Arc<dyn SigningStore>,
        policy: Arc<SigningPolicy>,
    ) -> Self {
        Self::with_clock(provider, store, policy, TimeProvider::current())
    }

    /// Creates a service with an explicit clock for deterministic integration.
    pub fn with_clock(
        provider: Arc<dyn SignerProvider>,
        store: Arc<dyn SigningStore>,
        policy: Arc<SigningPolicy>,
        clock: Arc<dyn TimeSource>,
    ) -> Self {
        let mut registry = SignerProviderRegistry::new();
        registry
            .register(provider)
            .expect("single provider registration must be valid");
        Self::with_registry_and_clock(Arc::new(registry), store, policy, clock)
    }

    /// Creates a service backed by a strict multi-provider registry.
    pub fn with_registry(
        providers: Arc<SignerProviderRegistry>,
        store: Arc<dyn SigningStore>,
        policy: Arc<SigningPolicy>,
    ) -> Self {
        Self::with_registry_and_clock(providers, store, policy, TimeProvider::current())
    }

    /// Creates a registry-backed service with an explicit deterministic clock.
    pub fn with_registry_and_clock(
        providers: Arc<SignerProviderRegistry>,
        store: Arc<dyn SigningStore>,
        policy: Arc<SigningPolicy>,
        clock: Arc<dyn TimeSource>,
    ) -> Self {
        Self {
            providers,
            store,
            policy,
            clock,
        }
    }

    fn remaining_timeout(&self, request: &SignRequest) -> SignResult<Duration> {
        let now = self.clock.utc_now_timestamp_millis();
        let remaining = request.deadline_unix_ms.saturating_sub(now);
        if remaining <= 0 {
            return Err(SignError::new(
                SignErrorCode::DeadlineExceeded,
                "signing request deadline has elapsed",
            )
            .for_request(request.request_id.clone()));
        }
        Ok(Duration::from_millis(remaining as u64))
    }

    fn verify_provider_signature(
        request: &SignRequest,
        key_info: &KeyInfo,
        signature: &ProviderSignature,
    ) -> SignResult<()> {
        if signature.algorithm != key_info.algorithm
            || signature.algorithm != ALGORITHM_ECDSA_P256_SHA256
            || signature.signature.len() != 64
        {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "provider returned empty, mismatched, or unsupported signature material",
            )
            .for_request(request.request_id.clone()));
        }
        let raw_signature: [u8; 64] = signature.signature.as_slice().try_into().map_err(|_| {
            SignError::new(
                SignErrorCode::VerificationFailed,
                "provider returned an invalid P-256 signature length",
            )
            .for_request(request.request_id.clone())
        })?;
        let verified = match &request.payload {
            SignPayload::Canonical { bytes, .. } => {
                let digest = neo_cryptography::Crypto::sha256(bytes);
                Secp256r1Crypto::verify_prehash(&digest, &raw_signature, &key_info.public_key)
            }
            SignPayload::Digest { digest, .. } => {
                Secp256r1Crypto::verify_prehash(digest, &raw_signature, &key_info.public_key)
            }
        }
        .unwrap_or(false);
        if !verified {
            return Err(SignError::new(
                SignErrorCode::VerificationFailed,
                "provider signature failed cryptographic verification",
            )
            .for_request(request.request_id.clone()));
        }
        Ok(())
    }

    async fn audit(
        &self,
        request: &SignRequest,
        context: &AuthenticatedContext,
        request_digest: Option<[u8; 32]>,
        outcome: AuditOutcome,
        reason: Option<String>,
    ) -> SignResult<()> {
        self.store
            .append_audit(SigningAuditEvent {
                schema_version: SIGNING_SCHEMA_VERSION,
                timestamp_unix_ms: self.clock.utc_now_timestamp_millis(),
                request_id: request.request_id.clone(),
                principal: context.principal.clone(),
                tenant: context.tenant.clone(),
                key_ref: request.key_ref.clone(),
                network: request.network,
                purpose: request.purpose.clone(),
                policy_version: request.policy_version.clone(),
                request_digest,
                outcome,
                reason,
                attributes: BTreeMap::new(),
            })
            .await
    }

    /// Audits `outcome` (`reason`) for `request` and returns `error`, so a
    /// refused, failed or unverified request is reported only once its audit
    /// record is durable; a failed audit is reported in its place.
    async fn reject(
        &self,
        request: &SignRequest,
        context: &AuthenticatedContext,
        request_digest: Option<[u8; 32]>,
        outcome: AuditOutcome,
        reason: impl Into<String>,
        error: SignError,
    ) -> SignError {
        self.audit(
            request,
            context,
            request_digest,
            outcome,
            Some(reason.into()),
        )
        .await
        .err()
        .unwrap_or(error)
    }

    /// Rejects `request` with a new failure (`code`, `message`) bound to its
    /// request id; see [`Self::reject`] for the ordering of audit and failure.
    async fn reject_new(
        &self,
        request: &SignRequest,
        context: &AuthenticatedContext,
        request_digest: Option<[u8; 32]>,
        outcome: AuditOutcome,
        reason: impl Into<String>,
        code: SignErrorCode,
        message: impl Into<String>,
    ) -> SignError {
        let error = SignError::new(code, message).for_request(request.request_id.clone());
        self.reject(request, context, request_digest, outcome, reason, error)
            .await
    }

    /// The provider request authorizing the signature of `request` under
    /// `policy_version`.
    fn authorized_request(
        request: &SignRequest,
        request_digest: [u8; 32],
        policy_version: String,
    ) -> AuthorizedSignRequest {
        AuthorizedSignRequest {
            request_id: request.request_id.clone(),
            key_ref: request.key_ref.clone(),
            network: request.network,
            purpose: request.purpose.clone(),
            protocol_context: request.protocol_context.clone(),
            payload: request.payload.clone(),
            signed_digest: request.payload.signing_digest(),
            request_digest,
            policy_version,
        }
    }

    /// Stores `signature` as the successful result of `request`, audits it as
    /// signed (`reason` tells a recovered result from a fresh one) and returns
    /// the response, which certifies `policy_version`.
    async fn complete_signed(
        &self,
        request: &SignRequest,
        context: &AuthenticatedContext,
        request_digest: [u8; 32],
        signature: ProviderSignature,
        policy_version: String,
        reason: Option<&str>,
    ) -> SignResult<SignResponse> {
        let response = SignResponse {
            schema_version: SIGNING_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            key_ref: request.key_ref.clone(),
            algorithm: signature.algorithm,
            signature: signature.signature,
            signed_digest: request.payload.signing_digest(),
            request_digest,
            policy_version,
            completed_at_unix_ms: self.clock.utc_now_timestamp_millis(),
            idempotent_replay: false,
        };
        self.store
            .complete(&request.request_id, response.clone())
            .await?;
        self.audit(
            request,
            context,
            Some(request_digest),
            AuditOutcome::Signed,
            reason.map(str::to_string),
        )
        .await?;
        Ok(response)
    }

    /// Resumes `operation`, which `frozen_intent` must describe, and resolves its
    /// outcome to a response; a vanished operation is reported as `{missing}`.
    async fn resume_loaded(
        &self,
        operation_id: &str,
        frozen_intent: &FrozenSignIntent,
        operation: PersistedSigningOperation,
        context: &AuthenticatedContext,
        request_timeout: Duration,
        missing: &str,
    ) -> SignResult<SignResponse> {
        frozen_intent.verify_existing(operation_id, &operation.request)?;
        match self
            .recover_loaded(operation, context, request_timeout)
            .await?
        {
            SigningRequestStatus::Succeeded(response) => Ok(response),
            SigningRequestStatus::Failed(error) => Err(error),
            SigningRequestStatus::Pending => Err(SignError::new(
                SignErrorCode::RequestInProgress,
                "the original signing operation remains pending after provider query",
            )
            .for_request(operation_id.to_string())
            .retryable(true)),
            SigningRequestStatus::NotFound => Err(SignError::new(
                SignErrorCode::CorruptState,
                format!("a {missing} signing operation unexpectedly became missing"),
            )
            .for_request(operation_id.to_string())),
        }
    }

    async fn recover_loaded(
        &self,
        operation: PersistedSigningOperation,
        context: &AuthenticatedContext,
        query_timeout: Duration,
    ) -> SignResult<SigningRequestStatus> {
        if query_timeout.is_zero() {
            return Err(SignError::new(
                SignErrorCode::InvalidRequest,
                "signing recovery query timeout must be positive",
            )
            .for_request(operation.request.request_id));
        }
        let persisted_digest = operation.request.binding_digest(&operation.context)?;
        if persisted_digest != operation.request_digest {
            return Err(SignError::new(
                SignErrorCode::CorruptState,
                "persisted signing request no longer matches its durable authorization digest",
            )
            .for_request(operation.request.request_id));
        }
        if &operation.context != context {
            return Err(SignError::new(
                SignErrorCode::Unauthenticated,
                "recovery identity and scopes do not match the original authorization",
            )
            .for_request(operation.request.request_id));
        }
        match operation.status {
            SigningRequestStatus::Succeeded(response) => {
                return Ok(SigningRequestStatus::Succeeded(response));
            }
            SigningRequestStatus::Failed(error) => {
                return Ok(SigningRequestStatus::Failed(error));
            }
            SigningRequestStatus::NotFound => return Ok(SigningRequestStatus::NotFound),
            SigningRequestStatus::Pending => {}
        }

        let request = operation.request;
        let request_digest = operation.request_digest;
        let key_info = operation.key_info;
        if key_info.schema_version != SIGNING_SCHEMA_VERSION
            || key_info.key_ref != request.key_ref
            || !key_info.enabled
        {
            return Err(SignError::new(
                SignErrorCode::CorruptState,
                "persisted historical key binding is incomplete or mismatched",
            )
            .for_request(request.request_id));
        }
        let provider = self.providers.provider_for(&request.key_ref)?;
        let capabilities = provider.capabilities();
        if capabilities.provider != request.key_ref.provider
            || capabilities.security_level != key_info.security_level
        {
            return Err(SignError::new(
                SignErrorCode::CapabilityUnavailable,
                "persisted request provider or security level no longer matches the registered provider",
            )
            .for_request(request.request_id));
        }
        let authorized =
            Self::authorized_request(&request, request_digest, request.policy_version.clone());
        let queried = match run_with_timeout(query_timeout, provider.query_authorized(&authorized)).await
            {
                Ok(result) => {
                    result.map_err(|error| error.for_request(request.request_id.clone()))?
                }
                Err(_) => {
                    let error = SignError::new(
                        SignErrorCode::ResultUnknown,
                        "provider status query timed out; the original operation remains pending",
                    )
                    .for_request(request.request_id.clone())
                    .retryable(true);
                    return Err(self
                        .reject(
                            &request,
                            context,
                            Some(request_digest),
                            AuditOutcome::ResultUnknown,
                            "recovery_query_timeout",
                            error,
                        )
                        .await);
                }
            };
        match queried {
            ProviderOperationStatus::Pending | ProviderOperationStatus::NotFound => {
                Ok(SigningRequestStatus::Pending)
            }
            ProviderOperationStatus::Failed(error) => {
                let error = error.for_request(request.request_id.clone());
                self.store.fail(&request.request_id, error.clone()).await?;
                Ok(SigningRequestStatus::Failed(error))
            }
            ProviderOperationStatus::Succeeded(signature) => {
                if let Err(error) = Self::verify_provider_signature(&request, &key_info, &signature)
                {
                    if capabilities.has_remote_outcome_uncertainty() {
                        self.audit(
                            &request,
                            context,
                            Some(request_digest),
                            AuditOutcome::ResultUnknown,
                            Some("recovered_remote_signature_unverified".to_string()),
                        )
                        .await?;
                        return Ok(SigningRequestStatus::Pending);
                    }
                    self.store.fail(&request.request_id, error.clone()).await?;
                    return Ok(SigningRequestStatus::Failed(error));
                }
                return Ok(SigningRequestStatus::Succeeded(
                    self.complete_signed(
                        &request,
                        context,
                        request_digest,
                        signature,
                        request.policy_version.clone(),
                        Some("recovered_provider_result"),
                    )
                    .await?,
                ));
            }
        }
    }
}

#[async_trait]
impl SignerService for DefaultSignerService {
    async fn sign(
        &self,
        request: SignRequest,
        context: AuthenticatedContext,
    ) -> SignResult<SignResponse> {
        request.validate(&context)?;
        let now = self.clock.utc_now_timestamp_millis();
        if request.deadline_unix_ms <= now {
            return Err(self
                .reject_new(
                    &request,
                    &context,
                    None,
                    AuditOutcome::Failed,
                    "deadline_exceeded",
                    SignErrorCode::DeadlineExceeded,
                    "signing request deadline has elapsed",
                )
                .await);
        }

        let request_digest = request.binding_digest(&context)?;
        let digest = Some(request_digest);
        let provider = match self.providers.provider_for(&request.key_ref) {
            Ok(provider) => provider,
            Err(error) => {
                let error = error.for_request(request.request_id.clone());
                return Err(self
                    .reject(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::Denied,
                        "provider_not_registered",
                        error,
                    )
                    .await);
            }
        };
        let capabilities = provider.capabilities();
        if capabilities.provider != request.key_ref.provider {
            return Err(self
                .reject_new(
                    &request,
                    &context,
                    digest,
                    AuditOutcome::Denied,
                    "provider_mismatch",
                    SignErrorCode::CapabilityUnavailable,
                    "request selected a provider that is not registered for the key reference",
                )
                .await);
        }
        let key_info_result = run_with_timeout(
            self.remaining_timeout(&request)?,
            provider.key_info(&request.key_ref),
        )
        .await;
        let key_info = match key_info_result {
            Ok(Ok(info)) => info,
            Ok(Err(error)) => {
                let error = error.for_request(request.request_id.clone());
                return Err(self
                    .reject(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::Failed,
                        format!("{:?}", error.code),
                        error,
                    )
                    .await);
            }
            Err(_) => {
                return Err(self
                    .reject_new(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::Failed,
                        "key_lookup_timeout",
                        SignErrorCode::DeadlineExceeded,
                        "provider key lookup exceeded the request deadline before signing dispatch",
                    )
                    .await);
            }
        };
        if key_info.security_level != capabilities.security_level
            || !capabilities.supports(&request.purpose, &request.payload, &key_info.algorithm)
        {
            return Err(self
                .reject_new(
                    &request,
                    &context,
                    digest,
                    AuditOutcome::Denied,
                    "capability_mismatch",
                    SignErrorCode::CapabilityUnavailable,
                    "selected provider does not explicitly support the requested purpose, encoding, algorithm, and security level",
                )
                .await);
        }
        let decision = match self.policy.evaluate(&request, &context, &key_info) {
            Ok(decision) => decision,
            Err(error) => {
                return Err(self
                    .reject(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::Denied,
                        format!("{:?}", error.code),
                        error,
                    )
                    .await);
            }
        };
        self.audit(&request, &context, digest, AuditOutcome::Authorized, None)
            .await?;

        let begin = self
            .store
            .begin(BeginSigningRequest {
                request: request.clone(),
                context: context.clone(),
                request_digest,
                key_info: key_info.clone(),
                quota: decision.quota,
                now_unix_ms: now,
            })
            .await?;
        if let BeginSigningOutcome::Cached(mut response) = begin {
            response.idempotent_replay = true;
            self.audit(
                &request,
                &context,
                digest,
                AuditOutcome::IdempotentReplay,
                None,
            )
            .await?;
            return Ok(response);
        }

        let authorized =
            Self::authorized_request(&request, request_digest, decision.policy_version.clone());
        let remaining_timeout = match self.remaining_timeout(&request) {
            Ok(timeout) => timeout,
            Err(error) => {
                self.store.fail(&request.request_id, error.clone()).await?;
                return Err(self
                    .reject(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::Failed,
                        format!("{:?}", error.code),
                        error,
                    )
                    .await);
            }
        };
        let sign_result =
            run_with_timeout(remaining_timeout, provider.sign_authorized(&authorized)).await;
        let provider_signature = match sign_result {
            Ok(Ok(signature)) => signature,
            Ok(Err(error)) => {
                let error = error.for_request(request.request_id.clone());
                if error.code == SignErrorCode::ResultUnknown {
                    return Err(self
                        .reject(
                            &request,
                            &context,
                            digest,
                            AuditOutcome::ResultUnknown,
                            "provider_result_unknown",
                            error.retryable(true),
                        )
                        .await);
                }
                self.store.fail(&request.request_id, error.clone()).await?;
                return Err(self
                    .reject(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::Failed,
                        format!("{:?}", error.code),
                        error,
                    )
                    .await);
            }
            Err(_) => {
                let error = SignError::new(
                    SignErrorCode::ResultUnknown,
                    "provider signing exceeded the deadline; the signing result is unknown",
                )
                .for_request(request.request_id.clone())
                .retryable(true);
                return Err(self
                    .reject(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::ResultUnknown,
                        "provider_timeout",
                        error,
                    )
                    .await);
            }
        };

        if let Err(error) =
            Self::verify_provider_signature(&request, &key_info, &provider_signature)
        {
            if capabilities.has_remote_outcome_uncertainty() {
                let unknown = SignError::new(
                    SignErrorCode::ResultUnknown,
                    format!(
                        "remote provider returned signature material that could not be locally verified: {}",
                        error.message
                    ),
                )
                .for_request(request.request_id.clone())
                .retryable(true);
                return Err(self
                    .reject(
                        &request,
                        &context,
                        digest,
                        AuditOutcome::ResultUnknown,
                        "remote_signature_unverified",
                        unknown,
                    )
                    .await);
            }
            self.store.fail(&request.request_id, error.clone()).await?;
            return Err(self
                .reject(
                    &request,
                    &context,
                    digest,
                    AuditOutcome::Failed,
                    "signature_verification_failed",
                    error,
                )
                .await);
        }

        self.complete_signed(
            &request,
            &context,
            request_digest,
            provider_signature,
            decision.policy_version,
            None,
        )
        .await
    }

    async fn resume_or_start(
        &self,
        operation_id: &str,
        frozen_intent: FrozenSignIntent,
        context: AuthenticatedContext,
        request_timeout: Duration,
    ) -> SignResult<SignResponse> {
        if operation_id.trim().is_empty() || request_timeout.is_zero() {
            return Err(SignError::new(
                SignErrorCode::InvalidRequest,
                "resume-or-start requires an operation id and positive query timeout",
            ));
        }

        if let Some(operation) = self.store.load(operation_id).await? {
            return self
                .resume_loaded(
                    operation_id,
                    &frozen_intent,
                    operation,
                    &context,
                    request_timeout,
                    "loaded",
                )
                .await;
        }

        let now = self.clock.utc_now_timestamp_millis();
        let timeout_ms = request_timeout.as_millis().min(i64::MAX as u128) as i64;
        let request = frozen_intent
            .clone()
            .into_request(operation_id, now.saturating_add(timeout_ms))?;
        match self.sign(request, context.clone()).await {
            Ok(response) => Ok(response),
            Err(error)
                if matches!(
                    error.code,
                    SignErrorCode::RequestInProgress | SignErrorCode::IdempotencyConflict
                ) =>
            {
                let operation = self.store.load(operation_id).await?.ok_or(error)?;
                self.resume_loaded(
                    operation_id,
                    &frozen_intent,
                    operation,
                    &context,
                    request_timeout,
                    "raced",
                )
                .await
            }
            Err(error) => Err(error),
        }
    }

    async fn recover(
        &self,
        request: SignRequest,
        context: AuthenticatedContext,
    ) -> SignResult<SigningRequestStatus> {
        request.validate(&context)?;
        let Some(operation) = self.store.load(&request.request_id).await? else {
            return Ok(SigningRequestStatus::NotFound);
        };
        if operation.request != request || operation.context != context {
            return Err(SignError::new(
                SignErrorCode::IdempotencyConflict,
                "recovery request does not match the complete first persisted request",
            )
            .for_request(operation.request.request_id));
        }
        self.recover_loaded(operation, &context, DEFAULT_RECOVERY_QUERY_TIMEOUT)
            .await
    }

    async fn recover_operation(
        &self,
        request_id: &str,
        context: AuthenticatedContext,
    ) -> SignResult<SigningRequestStatus> {
        let Some(operation) = self.store.load(request_id).await? else {
            return Ok(SigningRequestStatus::NotFound);
        };
        self.recover_loaded(operation, &context, DEFAULT_RECOVERY_QUERY_TIMEOUT)
            .await
    }
}
