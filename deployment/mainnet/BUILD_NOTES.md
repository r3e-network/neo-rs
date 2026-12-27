# Neo-RS Mainnet Deployment Package - Build Instructions

## Build options

The binary is a single stripped executable with `libmdbx` (`MDBX + StaticFiles`) linked
statically; the host only needs the compression and TLS shared libraries at
run time. Use the pinned toolchain: `rust-toolchain.toml` selects 1.100.0.

### Option 1: Docker build (recommended)

Both paths use `deployment/mainnet/Dockerfile`. Before running the Compose
stack, prepare the [RPC password, PEM and environment](README.md#docker-compose).
Building only the image requires none of those files.

```bash
docker compose up -d --build          # from deployment/mainnet/

# Binary only, without running the stack
docker build -f deployment/mainnet/Dockerfile -t neo-node:mainnet .   # from the repository root
docker create --name neo-temp neo-node:mainnet
docker cp neo-temp:/opt/neo-node/bin/neo-node ./bin/
docker rm neo-temp
```

### Option 2: Linux build

```bash
# Ubuntu/Debian
sudo apt-get install -y build-essential clang cmake liblz4-dev libzstd-dev libssl-dev
cargo build --profile production --features full --package neo-node

# Binary location
./target/production/neo-node
```

### Option 3: Windows build (MSVC)

```bash
# Visual Studio Build Tools with the "Desktop development with C++" workload
rustup default stable-x86_64-pc-windows-msvc
cargo build --profile production --features full --package neo-node

# Binary location
.\target\production\neo-node.exe
```

A Windows MSVC-built binary is supported for development and local nodes; Linux is recommended for production MainNet validators.

## Package

```bash
mkdir -p ./deployment/mainnet/bin
cp ./target/production/neo-node ./deployment/mainnet/bin/
cd deployment
tar -czf neo-rs-mainnet-$(git describe --tags --always).tar.gz mainnet/
```

`scripts/install.sh` copies `./bin/neo-node` and `./config/mainnet-production.toml`
from the package, so keep that layout.

## Verify the binary

```bash
./target/production/neo-node --version
file ./target/production/neo-node          # "stripped"
ldd ./target/production/neo-node           # libmdbx is linked statically
./target/production/neo-node --config deployment/mainnet/config/mainnet-production.toml --check-config
```

`--check-config` reports the shipped `CHANGE_ME` RPC credentials until they are
replaced; the node refuses to start with them.

## Deploy

```bash
scp neo-rs-mainnet-<ref>.tar.gz user@server:/tmp/
ssh user@server
cd /tmp && tar -xzf neo-rs-mainnet-<ref>.tar.gz && cd mainnet
sudo ./scripts/install.sh
sudo nano /opt/neo-node/config/mainnet-production.toml    # rpc_user / rpc_pass
sudo systemctl start neo-node
./scripts/healthcheck.sh
```
