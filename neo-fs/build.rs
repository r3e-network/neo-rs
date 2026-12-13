//! Build script generating NeoFS gRPC bindings when the `grpc` feature is enabled.

use std::env;
use std::path::PathBuf;

fn main() {
    // Proto compilation is only needed for the gRPC object API.
    if env::var("CARGO_FEATURE_GRPC").is_err() {
        return;
    }

    if env::var("PROTOC").is_err()
        && let Ok(path) = protoc_bin_vendored::protoc_bin_path()
    {
        set_env_var("PROTOC", path);
    }

    let proto_root = PathBuf::from("proto/neofs");
    let object_proto = proto_root.join("object/service.proto");
    let container_proto = proto_root.join("container/service.proto");

    tonic_build::configure()
        .build_server(false)
        .compile_protos(&[object_proto, container_proto], &[proto_root])
        .expect("failed to compile neofs protos");

    println!("cargo:rerun-if-changed=proto/neofs/object/service.proto");
    println!("cargo:rerun-if-changed=proto/neofs/object/types.proto");
    println!("cargo:rerun-if-changed=proto/neofs/container/service.proto");
    println!("cargo:rerun-if-changed=proto/neofs/container/types.proto");
    println!("cargo:rerun-if-changed=proto/neofs/netmap/types.proto");
    println!("cargo:rerun-if-changed=proto/neofs/refs/types.proto");
    println!("cargo:rerun-if-changed=proto/neofs/session/types.proto");
    println!("cargo:rerun-if-changed=proto/neofs/acl/types.proto");
    println!("cargo:rerun-if-changed=proto/neofs/status/types.proto");
}

fn set_env_var<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(key: K, value: V) {
    // SAFETY: Build scripts run as short-lived single-purpose processes. This
    // mutation happens before invoking prost/tonic code that reads PROTOC.
    #[allow(unused_unsafe)]
    unsafe {
        env::set_var(key, value);
    }
}
