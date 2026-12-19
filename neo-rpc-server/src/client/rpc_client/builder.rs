// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_client/builder.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::hooks::RpcClientHooks;
use super::{DEFAULT_HTTP_TIMEOUT, RpcClient};
use crate::client::RpcError;
use neo_cryptography::Base64;
use neo_protocol::ProtocolSettings;
use reqwest::{Client, Url};
use std::sync::Arc;
use std::time::Duration;
use zeroize::Zeroizing;

/// Builder for configuring an [`RpcClient`] with timeouts and hooks.
///
/// # Security Note
/// Credentials are stored using [`Zeroizing`] to ensure they are securely
/// cleared from memory when the builder is dropped or after `build()` completes.
#[must_use]
pub struct RpcClientBuilder {
    base_address: Url,
    rpc_user: Option<Zeroizing<String>>,
    rpc_pass: Option<Zeroizing<String>>,
    protocol_settings: Option<ProtocolSettings>,
    timeout: Duration,
    hooks: RpcClientHooks,
}

impl RpcClientBuilder {
    /// Creates a new builder targeting `base_address`.
    pub fn new(base_address: Url) -> Self {
        Self {
            base_address,
            rpc_user: None,
            rpc_pass: None,
            protocol_settings: None,
            timeout: DEFAULT_HTTP_TIMEOUT,
            hooks: RpcClientHooks::default(),
        }
    }

    /// Applies basic-auth credentials.
    ///
    /// # Security Note
    /// Credentials are wrapped in [`Zeroizing`] to ensure secure memory handling.
    pub fn with_basic_auth(mut self, user: impl Into<String>, pass: impl Into<String>) -> Self {
        self.rpc_user = Some(Zeroizing::new(user.into()));
        self.rpc_pass = Some(Zeroizing::new(pass.into()));
        self
    }

    /// Applies optional basic-auth credentials (helper for matching legacy constructor).
    pub fn with_optional_auth(mut self, user: Option<String>, pass: Option<String>) -> Self {
        self.rpc_user = user.map(Zeroizing::new);
        self.rpc_pass = pass.map(Zeroizing::new);
        self
    }

    /// Overrides the protocol settings used for serialisation.
    pub fn protocol_settings(mut self, settings: ProtocolSettings) -> Self {
        self.protocol_settings = Some(settings);
        self
    }

    /// Configures the HTTP client timeout.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Registers hooks for logging/metrics.
    pub fn hooks(mut self, hooks: RpcClientHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// Builds and configures an [`RpcClient`] from this builder.
    pub fn build(self) -> Result<RpcClient, RpcError> {
        let mut client_builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout);

        if let (Some(user), Some(pass)) = (self.rpc_user, self.rpc_pass) {
            // Credentials are in Zeroizing<String>, they will be securely cleared on drop
            let auth = Zeroizing::new(format!("{}:{}", user.as_str(), pass.as_str()));
            let encoded = Base64::encode(auth.as_bytes());
            client_builder = client_builder.default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::AUTHORIZATION,
                    format!("Basic {encoded}").parse()?,
                );
                headers
            });
            // user, pass, and auth are dropped here, triggering Zeroizing cleanup
        }

        let http_client = client_builder.build()?;

        Ok(RpcClient {
            base_address: self.base_address,
            http_client,
            protocol_settings: Arc::new(self.protocol_settings.unwrap_or_default()),
            request_timeout: self.timeout,
            hooks: self.hooks,
        })
    }
}

impl std::fmt::Debug for RpcClientBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcClientBuilder")
            .field("base_address", &self.base_address)
            .field(
                "has_auth",
                &(self.rpc_user.is_some() && self.rpc_pass.is_some()),
            )
            .field("protocol_settings", &self.protocol_settings)
            .field("timeout", &self.timeout)
            .field("hooks", &self.hooks)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn builder_disables_redirects_so_basic_auth_never_leaks() {
        let target = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind target");
        let target_addr = target.local_addr().expect("target addr");
        let leaked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let leaked_srv = Arc::clone(&leaked);
        let target_srv = tokio::spawn(async move {
            if let Ok(Ok((mut sock, _))) =
                tokio::time::timeout(Duration::from_millis(250), target.accept()).await
            {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                leaked_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let origin = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind origin");
        let origin_addr = origin.local_addr().expect("origin addr");
        let origin_srv = tokio::spawn(async move {
            let (mut sock, _) = origin.accept().await.expect("accept origin");
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let url = Url::parse(&format!("http://{origin_addr}/")).expect("url");
        let client = RpcClientBuilder::new(url)
            .with_basic_auth("user", "secret")
            .timeout(Duration::from_secs(5))
            .build()
            .expect("build client");
        let res = client.rpc_send_async("getblockcount", vec![]).await;
        assert!(res.is_err(), "302 response must not be followed");
        origin_srv.await.expect("join origin");
        target_srv.await.expect("join target");
        assert!(
            !leaked.load(std::sync::atomic::Ordering::SeqCst),
            "redirect target must never receive redirected BasicAuth request"
        );
    }
}
