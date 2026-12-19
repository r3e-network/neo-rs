use super::rpc_server_settings::RpcServerConfig;
use crate::rpc_error::RpcError;
use neo_cryptography::{Crypto, Hex};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

/// Builds TLS configuration from RPC server settings asynchronously.
pub async fn build_tls_config_from_settings(
    settings: &RpcServerConfig,
) -> Result<Option<Arc<ServerConfig>>, RpcError> {
    build_tls_config(settings)
        .await
        .map_err(|err| RpcError::internal_server_error().with_data(err))
}

async fn build_tls_config(settings: &RpcServerConfig) -> Result<Option<Arc<ServerConfig>>, String> {
    let cert_path = settings.ssl_cert.trim();
    if cert_path.is_empty() {
        if !settings.ssl_cert_password.is_empty() || !settings.trusted_authorities.is_empty() {
            warn!(
                "RPC TLS settings provided without SslCert; TLS remains disabled (network {}).",
                settings.network
            );
        }
        return Ok(None);
    }

    if !settings.ssl_cert_password.is_empty() {
        return Err(
            "RPC TLS uses PEM certificates only (PKCS#12 removed); SslCertPassword is not supported"
                .to_string(),
        );
    }

    let pem_bytes = tokio::fs::read(cert_path)
        .await
        .map_err(|err| format!("failed to read TLS certificate {cert_path}: {err}"))?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&pem_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("invalid PEM TLS certificate chain in {cert_path}: {err}"))?;
    if certs.is_empty() {
        return Err(format!("no PEM TLS certificates found in {cert_path}"));
    }

    let key = PrivateKeyDer::from_pem_slice(&pem_bytes)
        .map_err(|err| format!("no supported PEM TLS private key found in {cert_path}: {err}"))?;

    let builder = ServerConfig::builder();
    let builder = if settings.trusted_authorities.is_empty() {
        builder.with_no_client_auth()
    } else {
        let roots = load_trusted_authorities(&settings.trusted_authorities)?;
        let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|err| format!("failed to configure client authentication: {err}"))?;
        builder.with_client_cert_verifier(verifier)
    };
    let config = builder
        .with_single_cert(certs, key)
        .map_err(|err| format!("failed to configure TLS for {cert_path}: {err}"))?;

    Ok(Some(Arc::new(config)))
}

fn load_trusted_authorities(thumbprints: &[String]) -> Result<RootCertStore, String> {
    let allowed: HashSet<String> = thumbprints
        .iter()
        .map(|value| normalize_thumbprint(value))
        .filter(|value| !value.is_empty())
        .collect();
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        warn!(target: "neo::rpc", %error, "skipping an unreadable certificate from the platform store");
    }

    let mut roots = RootCertStore::empty();
    let mut matched = 0usize;
    for cert in native.certs {
        let thumbprint = thumbprint_hex(cert.as_ref());
        if allowed.contains(&thumbprint) {
            roots
                .add(cert)
                .map_err(|err| format!("failed to add trusted authority {thumbprint}: {err}"))?;
            matched += 1;
        }
    }

    if matched == 0 {
        return Err(
            "RPC TLS TrustedAuthorities listed but none matched the configured certificate store"
                .to_string(),
        );
    }

    Ok(roots)
}

fn thumbprint_hex(cert_der: &[u8]) -> String {
    Hex::encode_upper(Crypto::sha256(cert_der))
}

fn normalize_thumbprint(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .replace(':', "")
        .to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{Certificate, CertificateParams, KeyPair};

    /// Writes a combined PEM file holding one self-signed certificate and its
    /// PKCS#8 private key.
    fn write_identity(directory: &std::path::Path) -> (String, CertificateDer<'static>) {
        let key = KeyPair::generate(&rcgen::PKCS_ECDSA_P256_SHA256).expect("test key");
        let key_pem = key.serialize_pem();
        let mut params = CertificateParams::new(vec!["localhost".to_string()]);
        params.key_pair = Some(key);
        let cert = Certificate::from_params(params).expect("test certificate");
        let cert_pem = cert.serialize_pem().expect("test certificate PEM");
        let cert_der =
            CertificateDer::from_pem_slice(cert_pem.as_bytes()).expect("test certificate DER");
        let path = directory.join("rpc.pem");
        std::fs::write(&path, format!("{cert_pem}{key_pem}")).expect("write PEM bundle");
        (path.to_str().expect("ASCII path").to_string(), cert_der)
    }

    fn settings(
        ssl_cert: String,
        password: &str,
        trusted_authorities: Vec<String>,
    ) -> RpcServerConfig {
        serde_json::from_value(serde_json::json!({
            "SslCert": ssl_cert,
            "SslCertPassword": password,
            "TrustedAuthorities": trusted_authorities,
        }))
        .expect("RPC server settings")
    }

    #[tokio::test]
    async fn a_pem_identity_completes_a_tls_handshake() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let (identity, expected) = write_identity(directory.path());
        let config = build_tls_config(&settings(identity, "", Vec::new()))
            .await
            .expect("the PEM identity loads")
            .expect("TLS is enabled when SslCert is set");

        let mut roots = RootCertStore::empty();
        roots.add(expected.clone()).expect("test root");
        let client = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback listener");
        let client_tcp = tokio::net::TcpStream::connect(listener.local_addr().expect("address"))
            .await
            .expect("connect");
        let (server_tcp, _) = listener.accept().await.expect("accept");
        let name = rustls::pki_types::ServerName::try_from("localhost").expect("server name");
        let (_, handshake) = tokio::join!(
            acceptor.accept(server_tcp),
            connector.connect(name, client_tcp),
        );
        let tls_stream = handshake.expect("the PEM identity must complete a handshake");
        let presented = tls_stream
            .get_ref()
            .1
            .peer_certificates()
            .expect("server certificate");
        assert_eq!(presented.len(), 1);
        assert_eq!(presented[0].as_ref(), expected.as_ref());
    }

    #[tokio::test]
    async fn a_non_empty_password_is_refused_for_pem_tls() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let (identity, _) = write_identity(directory.path());
        let error = build_tls_config(&settings(identity, "not-supported", Vec::new()))
            .await
            .expect_err("PEM-only TLS must refuse SslCertPassword");
        assert!(error.contains("PEM"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn trusted_authorities_matching_no_platform_certificate_are_refused() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let (identity, _) = write_identity(directory.path());
        // SHA-256 of empty bytes never matches a real certificate DER.
        let error = build_tls_config(&settings(
            identity,
            "",
            vec!["e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string()],
        ))
        .await
        .expect_err("an authority list that matches nothing must be refused");
        assert!(error.contains("none matched"), "unexpected error: {error}");
    }
}
