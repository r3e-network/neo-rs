//! Reference binary for the mTLS remote TEE signer service.
//!
//! **Reference implementation.** The attestation evidence is produced by the
//! neo-tee simulation enclave; it does not satisfy a production
//! `RemoteHardwareTee` policy. See the crate documentation of
//! `neo_signer_server` for the production deployment requirements.

use anyhow::{Context, Result, bail};
use clap::Parser;
use neo_keystore::signer_server::config::{
    CLIENT_AUTHORIZATION_ENV, DEFAULT_SESSION_LIFETIME_MS, MAX_ATTESTATION_CLOCK_SKEW_MS,
};
use neo_keystore::signer_server::{
    ClientAuthorizationPolicy, FaultPolicy, SignerServerConfig, TlsPaths, spawn_signer_server,
    spawn_signer_server_with,
};
use neo_keystore::signing::{KeyRef, SignPurpose};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "neo-signer-server")]
#[command(about = "Reference mTLS remote TEE signer service (simulation attestation)")]
struct Args {
    /// HTTPS listen address.
    #[arg(long, default_value = "127.0.0.1:4261")]
    bind: SocketAddr,
    /// PEM file with the server certificate.
    #[arg(long)]
    tls_certificate: PathBuf,
    /// PEM file with the server private key.
    #[arg(long)]
    tls_private_key: PathBuf,
    /// PEM file with the CA certificate that client certificates must chain to.
    #[arg(long)]
    ca_certificate: PathBuf,
    /// neo-tee sealed-data directory (monotonic counter + rollback floor).
    #[arg(long)]
    sealed_data_dir: PathBuf,
    /// File the sealed signing key is persisted to.
    #[arg(long)]
    sealed_key_file: PathBuf,
    /// Attested service identity.
    #[arg(long, default_value = "signer.prod")]
    service_identity: String,
    /// Signing policy version.
    #[arg(long, default_value = "policy-v1")]
    policy_version: String,
    /// Key provider namespace.
    #[arg(long, default_value = "remote")]
    provider: String,
    /// Key identifier.
    #[arg(long, default_value = "validator-1")]
    key_id: String,
    /// Immutable key version.
    #[arg(long, default_value_t = 1)]
    key_version: u64,
    /// Purposes this signer authorizes (repeatable). Only these purposes are
    /// authorized; anything else receives an authenticated permanent
    /// rejection.
    #[arg(
        long = "allow-purpose",
        value_delimiter = ',',
        default_value = "consensus"
    )]
    allowed_purposes: Vec<String>,
    /// JSON policy mapping client-certificate common names to the key IDs and
    /// purposes they may use. Defaults to the file named by
    /// `NEO_SIGNER_CLIENT_AUTHORIZATION`, then to
    /// `<sealed-data-dir>/client-authorization.json`; without either, every
    /// CA-authenticated client is scoped to the single configured key.
    #[arg(long)]
    client_authorization: Option<PathBuf>,

    // === Fault injection (test/staging only; never enable in production) ===
    /// [TEST ONLY] Skew the attestation evidence timestamp by this many
    /// milliseconds.
    #[arg(long, default_value_t = 0)]
    attest_clock_skew_ms: i64,
    /// [TEST ONLY] Delay the attest response by this many milliseconds.
    #[arg(long, default_value_t = 0)]
    attest_delay_ms: u64,
    /// [TEST ONLY] Answer the first sign dispatch ambiguously (HTTP 503) and
    /// complete it on the first query.
    #[arg(long)]
    hold_dispatch: bool,

    /// Explicit TEE backend (`software`, `intel-sgx`, `intel-tdx`, `amd-sev-snp`,
    /// `aws-nitro`, `azure-confidential`, `gcp-confidential`, `arm-cca`).
    /// When omitted, runs the reference simulation enclave.
    #[arg(long)]
    tee_backend: Option<String>,

    /// Optional bind address for the official Neo C# `v3.11.3` `SignClient`
    /// gRPC compatibility server (`servicepb.SecureSign`).
    #[cfg(feature = "signclient-grpc")]
    #[arg(long)]
    signclient_grpc_bind: Option<SocketAddr>,
    /// Required Neo network magic when `--signclient-grpc-bind` is set
    /// (e.g. `860833102` for MainNet, `894710606` for TestNet).
    #[cfg(feature = "signclient-grpc")]
    #[arg(long)]
    signclient_network: Option<u32>,
}

fn parse_purpose(value: &str) -> Result<SignPurpose> {
    match value.trim().to_ascii_lowercase().as_str() {
        "consensus" => Ok(SignPurpose::Consensus),
        "transaction" => Ok(SignPurpose::Transaction),
        "oracle-response" | "oracle" => Ok(SignPurpose::OracleResponse),
        "state-root" => Ok(SignPurpose::StateRoot),
        "cross-chain" => Ok(SignPurpose::CrossChain),
        other => bail!("unsupported purpose '{other}'"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let mut allowed_purposes = Vec::new();
    for value in &args.allowed_purposes {
        allowed_purposes.push(
            parse_purpose(value)
                .with_context(|| format!("failed to parse allowed purpose '{value}'"))?,
        );
    }

    let faults = FaultPolicy {
        attest_clock_skew_ms: args.attest_clock_skew_ms,
        attest_delay_ms: args.attest_delay_ms,
        hold_dispatch: args.hold_dispatch,
    };
    let env_truthy = |name: &str| {
        std::env::var_os(name).is_some_and(|v| {
            matches!(
                v.to_str(),
                Some("1" | "true" | "TRUE" | "True" | "yes" | "YES" | "Yes")
            )
        })
    };
    if (args.attest_clock_skew_ms != 0 || args.attest_delay_ms != 0 || args.hold_dispatch)
        && !env_truthy("NEO_SIGNER_SERVER_ALLOW_FAULTS")
    {
        bail!(
            "fault-injection flags require NEO_SIGNER_SERVER_ALLOW_FAULTS=1; \
             they are never valid for production deployments"
        );
    }

    let tee_backend = match args.tee_backend.as_deref() {
        Some(raw) => Some(
            raw.parse::<neo_keystore::tee::TeeBackend>()
                .map_err(|msg| anyhow::anyhow!("invalid --tee-backend '{raw}': {msg}"))?,
        ),
        None => None,
    };

    #[cfg(feature = "tee-sgx")]
    neo_keystore::tee::sgx_env::configure_sgx_env(neo_keystore::tee::sgx_env::SgxRuntimeEnv {
        quote_hex: std::env::var("NEO_TEE_SGX_QUOTE_HEX")
            .ok()
            .filter(|v| !v.is_empty()),
        quote_path: std::env::var("NEO_TEE_SGX_QUOTE_PATH")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        allow_host_sealing_key: env_truthy("NEO_TEE_ALLOW_HOST_SEALING_KEY"),
        sealing_key_hex: std::env::var("NEO_TEE_SGX_SEALING_KEY_HEX")
            .ok()
            .filter(|v| !v.is_empty()),
        sealing_key_path: std::env::var("NEO_TEE_SGX_SEALING_KEY_PATH")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        qv_lib_path: std::env::var("NEO_TEE_SGX_QV_LIB_PATH")
            .ok()
            .filter(|v| !v.is_empty()),
        allow_non_terminal_qv: env_truthy("NEO_TEE_SGX_ALLOW_NON_TERMINAL_QV"),
        allow_expired_collateral: env_truthy("NEO_TEE_SGX_ALLOW_EXPIRED_COLLATERAL"),
        quote_service_enabled: env_truthy("NEO_TEE_SGX_QUOTE_SERVICE"),
        quote_timeout_ms: std::env::var("NEO_TEE_SGX_QUOTE_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok()),
        quote_poll_ms: std::env::var("NEO_TEE_SGX_QUOTE_POLL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok()),
    });

    let config = SignerServerConfig {
        bind_addr: args.bind,
        tls: TlsPaths {
            server_certificate_path: args.tls_certificate,
            server_private_key_path: args.tls_private_key,
            ca_certificate_path: args.ca_certificate,
        },
        sealed_data_dir: args.sealed_data_dir,
        sealed_key_path: args.sealed_key_file,
        service_identity: args.service_identity,
        policy_version: args.policy_version,
        key_ref: KeyRef::new(args.provider, args.key_id, args.key_version),
        allowed_purposes,
        session_lifetime_ms: DEFAULT_SESSION_LIFETIME_MS,
        max_challenge_age_ms: MAX_ATTESTATION_CLOCK_SKEW_MS,
        faults,
        tee_backend,
    };

    let server = match args.client_authorization {
        Some(path) => {
            let authorization =
                ClientAuthorizationPolicy::from_json_file(&path).with_context(|| {
                    format!(
                        "failed to load the client-authorization policy {}",
                        path.display()
                    )
                })?;
            spawn_signer_server_with(config, authorization).await?
        }
        None => {
            if std::env::var_os(CLIENT_AUTHORIZATION_ENV).is_none()
                && !config.client_authorization_path().exists()
            {
                tracing::warn!(
                    "no client-authorization policy configured; every CA-authenticated client \
                     is scoped to key '{}:{}' and the configured purposes only",
                    config.key_ref.provider,
                    config.key_ref.key_id
                );
            }
            spawn_signer_server(config).await?
        }
    };
    let addr = server.local_addr();
    tracing::info!(
        "neo-signer-server listening on https://{addr} (simulation attestation; reference implementation)"
    );

    #[cfg(feature = "signclient-grpc")]
    let grpc_handle = if let Some(grpc_bind) = args.signclient_grpc_bind {
        let allow_plaintext = env_truthy("NEO_SIGNCLIENT_ALLOW_PLAINTEXT");
        if allow_plaintext && !grpc_bind.ip().is_loopback() {
            bail!(
                "NEO_SIGNCLIENT_ALLOW_PLAINTEXT is only permitted on loopback binds, refusing {grpc_bind}"
            );
        }
        let service_ref = server.service();
        let cfg = service_ref.config();
        let tls_config = if allow_plaintext {
            tracing::warn!(
                "SignClient gRPC starting WITHOUT mTLS on loopback {grpc_bind} because NEO_SIGNCLIENT_ALLOW_PLAINTEXT=1"
            );
            None
        } else {
            Some(
                neo_keystore::signer_server::signclient_grpc::build_signclient_tls_config(&cfg.tls)
                    .context("failed to configure mTLS for SignClient gRPC")?,
            )
        };
        let network = args.signclient_network.ok_or_else(|| {
            anyhow::anyhow!("--signclient-network is required when --signclient-grpc-bind is set")
        })?;
        let allow_consensus = cfg.is_purpose_authorized(&SignPurpose::Consensus);
        let allow_stateroot = cfg.is_purpose_authorized(&SignPurpose::StateRoot);
        let shared_double_sign_guard = service_ref.double_sign_guard();
        let backend =
            neo_keystore::signer_server::signclient_grpc::SealedKeySignClientBackend::new(
                service_ref.sealed_key(),
                network,
            )
            .with_block_guard(&cfg.sealed_data_dir)
            .context("failed to initialize SignClient gRPC anti-double-sign journal")?
            .with_double_sign_guard(std::sync::Arc::clone(&shared_double_sign_guard))
            .with_split_purpose_flags(
                allow_consensus,
                allow_consensus,
                allow_stateroot,
            );
        let mut grpc_service =
            neo_keystore::signer_server::signclient_grpc::SignClientGrpcService::new(
                std::sync::Arc::new(backend),
            )
            .with_extensible_guard(&cfg.sealed_data_dir)
            .context("failed to initialize SignClient extensible anti-double-sign journal")?
            .with_double_sign_guard(shared_double_sign_guard);
        if tls_config.is_some() {
            grpc_service = grpc_service.with_client_authorization(
                service_ref.client_authorization().clone(),
                cfg.key_ref.clone(),
            );
        }
        let scheme = if tls_config.is_some() {
            "https"
        } else {
            "http"
        };
        let (grpc_tx, grpc_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut builder = tonic::transport::Server::builder();
            if let Some(tls_cfg) = tls_config {
                builder = match builder.tls_config(tls_cfg) {
                    Ok(configured) => configured,
                    Err(err) => {
                        tracing::error!(error = %err, "failed to apply SignClient gRPC mTLS config");
                        return;
                    }
                };
            }
            let result = builder
                .add_service(grpc_service.into_server())
                .serve_with_shutdown(grpc_bind, async move {
                    let _ = grpc_rx.await;
                })
                .await;
            if let Err(err) = result {
                tracing::error!(error = %err, "SignClient gRPC server exited with error");
            }
        });
        tracing::info!(
            "neo-signer-server SignClient gRPC listening on {scheme}://{grpc_bind} (network {network})"
        );
        Some((grpc_tx, task))
    } else {
        None
    };

    tokio::signal::ctrl_c()
        .await
        .context("failed to wait for ctrl-c")?;

    #[cfg(feature = "signclient-grpc")]
    if let Some((grpc_tx, task)) = grpc_handle {
        let _ = grpc_tx.send(());
        let _ = task.await;
    }

    server.shutdown().await;
    Ok(())
}
