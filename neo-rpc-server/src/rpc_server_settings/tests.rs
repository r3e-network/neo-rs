use super::*;
use std::net::{IpAddr, Ipv4Addr};

/// Verbatim official `plugins/RpcServer/RpcServer.json` from Neo C# v3.11.3.
const CSHARP_V3_11_3_RPC_SERVER_JSON: &str = r#"{
  "PluginConfiguration": {
    "UnhandledExceptionPolicy": "Ignore",
    "Servers": [
      {
        "BindAddress": "127.0.0.1",
        "Port": 10332,
        "SslCert": "",
        "SslCertPassword": "",
        "TrustedAuthorities": [],
        "RpcUser": "",
        "RpcPass": "",
        "EnableCors": true,
        "AllowOrigins": [],
        "KeepAliveTimeout": 60,
        "RequestHeadersTimeout": 15,
        "MaxGasInvoke": 20,
        "MaxFee": 0.1,
        "MaxRequestBodySize": 1048576,
        "MaxBatchSize": 10,
        "MaxItemResponseSize": 102400,
        "AllowDiagnostic": false,
        "MaxResultStackSize": 2147483647,
        "MaxNotificationsSize": 2147483647,
        "MaxConcurrentConnections": 40,
        "MaxIteratorResultItems": 100,
        "MaxStackSize": 65535,
        "DisabledMethods": [ "openwallet" ],
        "SessionEnabled": false,
        "MaxSessions": 100,
        "SessionExpirationTime": 60,
        "FindStoragePageSize": 50
      }
    ]
  }
}"#;

#[test]
fn rpc_server_config_defaults_disable_cors() {
    // CORS defaults to closed: open CORS (`*`) combined with wallet RPCs
    // is an operations footgun. `rpc_server_config_loads_csharp_settings`
    // covers the explicit `EnableCors: true` from the C# fixture; this
    // locks the Rust-side default for configs that do not set it.
    let config = RpcServerConfig::default();
    assert!(!config.enable_cors);
    assert!(config.allow_origins.is_empty());
}

#[test]
fn rpc_server_config_loads_csharp_settings() {
    let json: Value =
        serde_json::from_str(CSHARP_V3_11_3_RPC_SERVER_JSON).expect("parse rpc server config");
    let servers = json["PluginConfiguration"]["Servers"]
        .as_array()
        .expect("servers array");
    let server = servers.first().expect("server entry");

    let config: RpcServerConfig =
        serde_json::from_value(server.clone()).expect("deserialize config");

    assert_eq!(config.network, RpcServerConfig::default().network);
    assert!(!config.allow_diagnostic);
    assert_eq!(config.port, 10332);
    assert_eq!(config.bind_address, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
    assert_eq!(config.ssl_cert, "");
    assert_eq!(config.ssl_cert_password, "");
    assert!(config.trusted_authorities.is_empty());
    assert_eq!(config.rpc_user, "");
    assert_eq!(config.rpc_pass, "");
    // The C# fixture sets EnableCors explicitly to true — the loaded value
    // must reflect the file, not the (deliberately closed) Rust default.
    assert!(config.enable_cors);
    assert!(config.allow_origins.is_empty());
    assert_eq!(config.keep_alive_timeout, 60);
    assert_eq!(config.request_headers_timeout, 15);
    // The C# file has no body deadlines; omitted keys take the defaults.
    assert_eq!(config.request_body_timeout, 120);
    assert_eq!(config.request_body_idle_timeout, 30);
    assert_eq!(config.max_gas_invoke, 2_000_000_000);
    assert_eq!(config.max_fee, 10_000_000);
    assert_eq!(config.max_concurrent_connections, 40);
    assert_eq!(config.max_request_body_size, 1_048_576);
    assert_eq!(config.max_batch_size, 10);
    assert_eq!(config.max_iterator_result_items, 100);
    assert_eq!(config.max_stack_size, 65_535);
    assert_eq!(config.disabled_methods, vec!["openwallet"]);
    assert!(!config.session_enabled);
    assert_eq!(config.max_sessions, 100);
    assert_eq!(config.session_expiration_time, 60);
    assert_eq!(config.find_storage_page_size, 50);
    assert!(!config.enable_experimental_methods);

    let enabled: RpcServerConfig =
        serde_json::from_value(serde_json::json!({ "AllowDiagnostic": true }))
            .expect("deserialize AllowDiagnostic=true");
    assert!(enabled.allow_diagnostic);
}

#[test]
fn request_body_deadlines_default_to_finite_values() {
    let config = RpcServerConfig::default();
    assert_eq!(
        config.request_body_timeout_duration(),
        Some(Duration::from_secs(120))
    );
    assert_eq!(
        config.request_body_idle_timeout_duration(),
        Some(Duration::from_secs(30))
    );

    // A config file written before these settings existed still loads,
    // and gets the same deadlines.
    let config: RpcServerConfig =
        serde_json::from_value(serde_json::json!({ "Port": 10332 })).expect("deserialize");
    assert_eq!(config, RpcServerConfig::default());
}

#[test]
fn request_body_deadlines_follow_explicit_settings() {
    let config: RpcServerConfig = serde_json::from_value(serde_json::json!({
        "RequestBodyTimeout": 45,
        "RequestBodyIdleTimeout": 5,
    }))
    .expect("deserialize config");
    assert_eq!(
        config.request_body_timeout_duration(),
        Some(Duration::from_secs(45))
    );
    assert_eq!(
        config.request_body_idle_timeout_duration(),
        Some(Duration::from_secs(5))
    );

    let config: RpcServerConfig = serde_json::from_value(serde_json::json!({
        "request_body_timeout": 0,
        "request_body_idle_timeout": 0,
    }))
    .expect("deserialize config");
    assert_eq!(config.request_body_timeout_duration(), None);
    assert_eq!(config.request_body_idle_timeout_duration(), None);
}

#[test]
fn admission_limit_defaults_to_headroom_over_the_method_limiter() {
    let config = RpcServerConfig::default();
    assert_eq!(config.admission_requests_per_second, None);
    assert_eq!(config.admission_burst, None);
    assert_eq!(config.admission_rate_limit(), Some((400, 800)));

    // `rate_limit_burst: 0` means "use the rate", for both limiters.
    let config = RpcServerConfig {
        max_requests_per_second: 10,
        rate_limit_burst: 0,
        ..Default::default()
    };
    assert_eq!(config.admission_rate_limit(), Some((40, 40)));
}

#[test]
fn admission_limit_follows_explicit_settings() {
    let config: RpcServerConfig = serde_json::from_value(serde_json::json!({
        "AdmissionRequestsPerSecond": 7,
        "AdmissionBurst": 9,
    }))
    .expect("deserialize config");
    assert_eq!(config.admission_rate_limit(), Some((7, 9)));

    let config: RpcServerConfig = serde_json::from_value(serde_json::json!({
        "admission_requests_per_second": 7,
    }))
    .expect("deserialize config");
    assert_eq!(config.admission_rate_limit(), Some((7, 7)));
}

#[test]
fn admission_limit_can_be_disabled() {
    // Explicitly, while the method limiter stays on.
    let config = RpcServerConfig {
        admission_requests_per_second: Some(0),
        ..Default::default()
    };
    assert_eq!(config.admission_rate_limit(), None);

    // Implicitly, by disabling rate limiting altogether.
    let config = RpcServerConfig {
        max_requests_per_second: 0,
        ..Default::default()
    };
    assert_eq!(config.admission_rate_limit(), None);

    // An explicit budget does not depend on the method limiter.
    let config = RpcServerConfig {
        max_requests_per_second: 0,
        admission_requests_per_second: Some(50),
        ..Default::default()
    };
    assert_eq!(config.admission_rate_limit(), Some((50, 50)));
}

#[test]
fn bind_address_accepts_bracketed_ipv6_and_load_rejects_malformed_servers() {
    let bracketed: RpcServerConfig = serde_json::from_value(serde_json::json!({
        "BindAddress": "[::]",
    }))
    .expect("bracketed ipv6 must parse");
    assert_eq!(
        bracketed.bind_address,
        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
    );

    let malformed_servers = serde_json::json!({
        "PluginConfiguration": {
            "Servers": [
                {
                    "BindAddress": "not-an-ip",
                    "Port": 10332
                }
            ]
        }
    });
    assert!(
        RpcServerSettings::parse(Some(&malformed_servers)).is_err(),
        "malformed Servers entry must fail closed instead of falling back to defaults"
    );
}
