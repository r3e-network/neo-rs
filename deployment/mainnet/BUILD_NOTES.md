# Build the Neo N3 MainNet deployment

The [Compose stack](README.md#docker-compose) and installer in this directory
are source-checkout examples. The official native archive has its own
`neo-node` at the archive root, `config/config.example.toml` and service
templates. Use its [integration guide](../../docs/SYSTEM_INTEGRATION.md) for
a native installation without this source tree.

## Build a MainNet image

Run from the repository root. This image uses `/opt/neo-node` and starts
the MainNet binary directly. The root Dockerfile uses a different entrypoint.

```bash
docker build -f deployment/mainnet/Dockerfile -t neo-node:mainnet .
docker run --rm --network none --no-healthcheck neo-node:mainnet --version
```

Use the matching Compose file and [RPC setup](README.md#docker-compose)
to start the monitored stack.

## Build a native binary

Run these commands from the repository root. The build uses Rust 1.100.0
from `rust-toolchain.toml`. For compiler, libclang and library requirements
see [build prerequisites](../../docs/DEPLOYMENT.md#dependencies).
The release profile uses fat LTO, one codegen unit, panic unwinding and
`strip = "none"`. It links libmdbx statically.

On Linux, prepare the file expected by the installer.

```bash
cargo build --release --locked -p neo-node --features full,ai-first,tee &&
  ./target/release/neo-node --version &&
  ./target/release/neo-node --network mainnet --config config/config.example.toml --check-config &&
  install -D -m 0755 ./target/release/neo-node deployment/mainnet/bin/neo-node
```

A local Windows build uses the MSVC toolchain and the Windows service
[adapter](../windows/install-service.ps1). The Bash installer below targets Linux.

```powershell
cargo build --release --locked -p neo-node --features full,ai-first,tee,windows-tpm --target x86_64-pc-windows-msvc
.\target\x86_64-pc-windows-msvc\release\neo-node.exe --version
```

## Optional private Linux bundle

To transfer only the install inputs, create a fresh archive outside the
checkout. Use the binary built above and the public example. Include only
these files. A working checkout may contain local configuration or credentials.

```bash
(
  set -eu
  stage=$(mktemp -d)
  mkdir -p "$stage/mainnet"/{bin,config,scripts}
  cp deployment/mainnet/bin/neo-node "$stage/mainnet/bin/"
  cp config/config.example.toml "$stage/mainnet/config/config.toml"
  cp deployment/mainnet/scripts/{install,healthcheck,backup}.sh "$stage/mainnet/scripts/"
  tar -C "$stage" -czf "$stage/mainnet.tar.gz" mainnet
  cd "$stage"
  sha256sum mainnet.tar.gz > mainnet.tar.gz.sha256
  printf 'Archive and checksum in %s\n' "$stage"
)
```

Verify the expected digest through an independent channel. On the destination
extract into a fresh directory, enter `mainnet` and follow the
[native steps](README.md#native-deployment-steps). Offline backup is available
in this bundle. Online backup also needs the matching repository helper.
