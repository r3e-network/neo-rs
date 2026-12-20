use neo_keystore::signing::{
    AuthenticatedContext, FrozenSignIntent, KeyRef, SIGNING_SCHEMA_VERSION, SignPurpose,
    SignerService, SigningKeyResolver, TrustedSignerClient,
};
use std::sync::Arc;
use std::time::Duration;

/// Trusted node-local signer configuration used by protected wallet RPC methods.
#[derive(Clone)]
pub struct RpcSignerRuntime {
    /// Policy-enforcing signer service.
    pub service: Arc<dyn SignerService>,
    /// Exact provider selected by node configuration.
    pub default_provider: String,
    /// Policy version bound to requests.
    pub policy_version: String,
    /// Maximum duration of a signing request.
    pub request_timeout: Duration,
    /// Configured account/purpose to immutable versioned key bindings.
    pub key_resolver: Arc<SigningKeyResolver>,
    /// Authenticated local integration principal.
    pub principal: String,
    /// Authenticated local integration tenant.
    pub tenant: String,
}

impl std::fmt::Debug for RpcSignerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcSignerRuntime")
            .field("default_provider", &self.default_provider)
            .field("policy_version", &self.policy_version)
            .field("request_timeout", &self.request_timeout)
            .field("principal", &self.principal)
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

impl RpcSignerRuntime {
    /// Resumes the exact durable operation or creates its immutable request once.
    pub async fn resume_or_start(
        &self,
        operation_id: &str,
        frozen_intent: FrozenSignIntent,
    ) -> neo_keystore::signing::SignResult<neo_keystore::signing::SignResponse> {
        let client = TrustedSignerClient::new(
            Arc::clone(&self.service),
            self.default_provider.clone(),
            self.policy_version.clone(),
            self.request_timeout,
            AuthenticatedContext {
                schema_version: SIGNING_SCHEMA_VERSION,
                principal: self.principal.clone(),
                tenant: self.tenant.clone(),
                authentication_method: "node-local-protected-rpc".to_string(),
                scopes: std::collections::BTreeSet::from(["sign:transaction".to_string()]),
                claims: std::collections::BTreeMap::new(),
            },
            Arc::clone(&self.key_resolver),
        )?;
        client.resume_or_start(operation_id, frozen_intent).await
    }

    /// Resolves the exact configured key and version for an account and purpose.
    pub fn resolve_key(
        &self,
        account: &str,
        purpose: &SignPurpose,
    ) -> neo_keystore::signing::SignResult<KeyRef> {
        self.key_resolver.resolve(account, purpose)
    }
}
