use super::rpc_server_settings::RpcServerConfig;
use neo_cryptography::Hex;
use p12::PFX;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

/// Builds TLS configuration from RPC server settings asynchronously.
pub async fn build_tls_config_from_settings(
    settings: &RpcServerConfig,
) -> Result<Option<Arc<ServerConfig>>, String> {
    build_tls_config(settings).await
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

    let cert_bytes = tokio::fs::read(cert_path)
        .await
        .map_err(|err| format!("failed to read TLS certificate {cert_path}: {err}"))?;
    let pfx =
        PFX::parse(&cert_bytes).map_err(|err| format!("invalid PKCS#12 {cert_path}: {err:?}"))?;
    if !pfx.verify_mac(settings.ssl_cert_password.as_str()) {
        return Err(format!("invalid TLS certificate password for {cert_path}"));
    }

    let certs_der = pfx
        .cert_x509_bags(settings.ssl_cert_password.as_str())
        .map_err(|err| format!("failed to read TLS certificate chain from {cert_path}: {err:?}"))?;
    if certs_der.is_empty() {
        return Err(format!("no TLS certificates found in {cert_path}"));
    }
    let certs = certs_der
        .into_iter()
        .map(CertificateDer::from)
        .collect::<Vec<_>>();

    let mut keys = pfx
        .key_bags(settings.ssl_cert_password.as_str())
        .map_err(|err| format!("failed to read TLS private key from {cert_path}: {err:?}"))?;
    let key_der = keys
        .pop()
        .ok_or_else(|| format!("no TLS private key found in {cert_path}"))?;
    // The bag holds PKCS#8 DER; a PKCS#1 or SEC1 key is still accepted the way
    // rustls resolved it before.
    let key = PrivateKeyDer::try_from(key_der)
        .map_err(|err| format!("unsupported TLS private key in {cert_path}: {err}"))?;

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
        let cert_der = cert.as_ref();
        let thumbprint = thumbprint_hex(cert_der);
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
    let mut hasher = Sha1::new();
    hasher.update(cert_der);
    let digest = hasher.finalize();
    Hex::encode_upper(digest)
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

    const PASSWORD: &str = "rpc-tls-test";

    /// Writes a PKCS#12 bundle holding one self-signed certificate and its
    /// PKCS#8 key, the shape the C# RPC server ships as `SslCert`.
    fn write_identity(directory: &std::path::Path) -> String {
        let key = KeyPair::generate(&rcgen::PKCS_ECDSA_P256_SHA256).expect("test key");
        let key_der = key.serialize_der();
        let mut params = CertificateParams::new(vec!["localhost".to_string()]);
        params.key_pair = Some(key);
        let cert = Certificate::from_params(params).expect("test certificate");
        let cert_der = cert.serialize_der().expect("test certificate DER");
        let bundle = PFX::new(&cert_der, &key_der, None, PASSWORD, "neo-rpc-test")
            .expect("PKCS#12 bundle")
            .to_der();
        let path = directory.join("rpc.pfx");
        std::fs::write(&path, bundle).expect("write PKCS#12 bundle");
        path.to_str().expect("ASCII path").to_string()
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
    async fn a_pkcs12_identity_completes_a_tls_handshake() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let identity = write_identity(directory.path());
        let config = build_tls_config(&settings(identity.clone(), PASSWORD, Vec::new()))
            .await
            .expect("the bundle password unlocks the identity")
            .expect("TLS is enabled when SslCert is set");

        // The chain presented on the wire is the one inside the bundle, so a
        // client that trusts exactly that certificate completes a handshake.
        let expected = PFX::parse(&std::fs::read(&identity).expect("read bundle"))
            .expect("bundle")
            .cert_x509_bags(PASSWORD)
            .expect("certificate bags")[0]
            .clone();
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(expected.clone()))
            .expect("test root");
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
        let tls_stream = handshake.expect("the bundled identity must complete a handshake");
        let presented = tls_stream
            .get_ref()
            .1
            .peer_certificates()
            .expect("server certificate");
        assert_eq!(presented.len(), 1);
        assert_eq!(presented[0].as_ref(), expected.as_slice());
    }

    #[tokio::test]
    async fn a_wrong_bundle_password_is_refused() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let identity = write_identity(directory.path());
        let error = build_tls_config(&settings(identity, "not-the-password", Vec::new()))
            .await
            .expect_err("a wrong password must not yield a TLS identity");
        assert!(error.contains("password"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn trusted_authorities_matching_no_platform_certificate_are_refused() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let identity = write_identity(directory.path());
        // A SHA-1 thumbprint of an all-zero certificate never names a real one.
        let error = build_tls_config(&settings(
            identity,
            PASSWORD,
            vec!["da39a3ee5e6b4b0d3255bfef95601890afd80709".to_string()],
        ))
        .await
        .expect_err("an authority list that matches nothing must be refused");
        assert!(error.contains("none matched"), "unexpected error: {error}");
    }
}
