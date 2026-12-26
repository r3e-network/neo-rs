use super::rpc_server_settings::RpcServerConfig;
use crate::rpc_error::RpcError;
use neo_cryptography::{Crypto, Hex};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use std::collections::HashSet;
use std::io::Read as _;
use std::sync::Arc;
use tokio::io::AsyncReadExt as _;
use tracing::warn;

/// Upper bound on any TLS certificate chain or CA bundle PEM file loaded at startup (4 MiB).
const MAX_TLS_PEM_BYTES: u64 = 4 * 1024 * 1024;

async fn read_bounded_pem_async(path: &str, label: &str) -> Result<Vec<u8>, String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|err| format!("failed to read {label} {path}: {err}"))?;
    let mut pem_bytes = Vec::new();
    file.take(MAX_TLS_PEM_BYTES + 1)
        .read_to_end(&mut pem_bytes)
        .await
        .map_err(|err| format!("failed to read {label} {path}: {err}"))?;
    if pem_bytes.len() as u64 > MAX_TLS_PEM_BYTES {
        return Err(format!(
            "{label} {path} exceeds {MAX_TLS_PEM_BYTES} bytes limit"
        ));
    }
    Ok(pem_bytes)
}

fn read_bounded_pem_sync(path: &str, label: &str) -> Result<Vec<u8>, String> {
    let file =
        std::fs::File::open(path).map_err(|err| format!("failed to read {label} {path}: {err}"))?;
    let mut pem_bytes = Vec::new();
    file.take(MAX_TLS_PEM_BYTES + 1)
        .read_to_end(&mut pem_bytes)
        .map_err(|err| format!("failed to read {label} {path}: {err}"))?;
    if pem_bytes.len() as u64 > MAX_TLS_PEM_BYTES {
        return Err(format!(
            "{label} {path} exceeds {MAX_TLS_PEM_BYTES} bytes limit"
        ));
    }
    Ok(pem_bytes)
}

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

    let pem_bytes = read_bounded_pem_async(cert_path, "TLS certificate").await?;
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

fn load_trusted_authorities(entries: &[String]) -> Result<RootCertStore, String> {
    let mut thumbprints = HashSet::new();
    let mut pem_paths = Vec::new();
    for raw in entries {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = std::path::Path::new(trimmed);
        let looks_like_pem_path = path.is_file()
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.ends_with(".pem")
            || trimmed.ends_with(".crt")
            || trimmed.ends_with(".cer");
        if looks_like_pem_path {
            pem_paths.push(trimmed.to_string());
        } else {
            thumbprints.insert(normalize_thumbprint(trimmed));
        }
    }

    let mut roots = RootCertStore::empty();
    let mut matched = 0usize;

    for pem_path in pem_paths {
        let pem_bytes = read_bounded_pem_sync(&pem_path, "trusted authority PEM")?;
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&pem_bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| {
                format!("invalid PEM certificate in trusted authority {pem_path}: {err}")
            })?;
        if certs.is_empty() {
            return Err(format!(
                "no PEM certificates found in trusted authority file {pem_path}"
            ));
        }
        for cert in certs {
            roots.add(cert).map_err(|err| {
                format!("failed to add trusted authority certificate from {pem_path}: {err}")
            })?;
            matched += 1;
        }
    }

    if !thumbprints.is_empty() {
        let native = rustls_native_certs::load_native_certs();
        for error in &native.errors {
            warn!(target: "neo::rpc", %error, "skipping an unreadable certificate from the platform store");
        }
        for cert in native.certs {
            let thumbprint = thumbprint_hex(cert.as_ref());
            if thumbprints.contains(&thumbprint) {
                roots.add(cert).map_err(|err| {
                    format!("failed to add trusted authority {thumbprint}: {err}")
                })?;
                matched += 1;
            }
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

    #[tokio::test]
    async fn a_missing_pem_ca_file_is_refused() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let (identity, _) = write_identity(directory.path());
        let missing_ca = directory.path().join("missing-ca.pem");
        let error = build_tls_config(&settings(
            identity,
            "",
            vec![missing_ca.to_str().expect("path").to_string()],
        ))
        .await
        .expect_err("missing PEM CA file must fail closed");
        assert!(
            error.contains("failed to read trusted authority PEM"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn a_pem_ca_file_enforces_mutual_tls_handshake() {
        use rcgen::{BasicConstraints, IsCa};

        let directory = tempfile::tempdir().expect("temporary directory");
        let (server_identity, server_cert_der) = write_identity(directory.path());

        let mut ca_params = CertificateParams::new(vec!["exchange-ca".to_string()]);
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = Certificate::from_params(ca_params).expect("ca cert");
        let ca_pem = ca_cert.serialize_pem().expect("ca pem");
        let ca_path = directory.path().join("exchange-client-ca.pem");
        std::fs::write(&ca_path, &ca_pem).expect("write ca pem");

        let client_params = CertificateParams::new(vec!["exchange-client".to_string()]);
        let client_cert = Certificate::from_params(client_params).expect("client cert");
        let client_signed_pem = client_cert
            .serialize_pem_with_signer(&ca_cert)
            .expect("sign client cert");
        let client_key_pem = client_cert.serialize_private_key_pem();
        let client_chain: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(client_signed_pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .expect("client chain");
        let client_key =
            PrivateKeyDer::from_pem_slice(client_key_pem.as_bytes()).expect("client key");

        let server_cfg = build_tls_config(&settings(
            server_identity,
            "",
            vec![ca_path.to_str().expect("ca path").to_string()],
        ))
        .await
        .expect("PEM CA mTLS config loads")
        .expect("TLS enabled");

        let mut server_roots = RootCertStore::empty();
        server_roots.add(server_cert_der).expect("server root");
        let valid_client = rustls::ClientConfig::builder()
            .with_root_certificates(server_roots.clone())
            .with_client_auth_cert(client_chain, client_key)
            .expect("valid client config");
        let anon_client = rustls::ClientConfig::builder()
            .with_root_certificates(server_roots)
            .with_no_client_auth();

        let acceptor = tokio_rustls::TlsAcceptor::from(server_cfg);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");

        // 1. Valid CA-signed client succeeds.
        let valid_connector = tokio_rustls::TlsConnector::from(Arc::new(valid_client));
        let client_tcp = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (server_tcp, _) = listener.accept().await.expect("accept");
        let name = rustls::pki_types::ServerName::try_from("localhost").expect("sni");
        let (srv_res, cli_res) = tokio::join!(
            acceptor.accept(server_tcp),
            valid_connector.connect(name.clone(), client_tcp)
        );
        srv_res.expect("server must accept CA-signed client cert");
        cli_res.expect("client must complete mTLS handshake");

        // 2. Client without certificate is rejected by the server.
        let anon_connector = tokio_rustls::TlsConnector::from(Arc::new(anon_client));
        let client_tcp = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (server_tcp, _) = listener.accept().await.expect("accept");
        let (srv_res, _cli_res) = tokio::join!(
            acceptor.accept(server_tcp),
            anon_connector.connect(name, client_tcp)
        );
        assert!(
            srv_res.is_err(),
            "mTLS server must reject clients presenting no certificate"
        );
    }
}
