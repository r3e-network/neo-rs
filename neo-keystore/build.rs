//! Build script generating Neo C# `SignClient` gRPC bindings when
//! `signclient-grpc` is enabled.

use std::env;
use std::path::PathBuf;

fn main() {
    if env::var("CARGO_FEATURE_SIGNCLIENT_GRPC").is_err()
        && env::var("CARGO_FEATURE_SECURESIGN_GRPC").is_err()
    {
        return;
    }

    if env::var("PROTOC").is_err()
        && let Ok(path) = protoc_bin_vendored::protoc_bin_path()
    {
        set_env_var("PROTOC", path);
    }

    let proto_root = PathBuf::from("proto");
    let service_proto = proto_root.join("servicepb.proto");
    let sign_proto = proto_root.join("signpb.proto");

    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&[service_proto, sign_proto], &[proto_root])
        .expect("failed to compile SignClient protos");

    println!("cargo:rerun-if-changed=proto/servicepb.proto");
    println!("cargo:rerun-if-changed=proto/signpb.proto");
}

fn set_env_var<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(key: K, value: V) {
    // SAFETY: Build scripts execute as short-lived single-purpose processes
    // before invoking tonic-build/prost code generation that reads PROTOC.
    unsafe {
        env::set_var(key, value);
    }
}
