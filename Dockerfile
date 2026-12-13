# Multi-stage Dockerfile for Neo Rust Node
# R3E Network <jimmy@r3e.network>

FROM rust:1.100.0-bookworm AS builder

# Install system dependencies for building
RUN apt-get update && apt-get install -y \
    build-essential \
    gcc \
    g++ \
    cmake \
    make \
    pkg-config \
    llvm-14 \
    libclang-14-dev \
    clang-14 \
    libsnappy-dev \
    liblz4-dev \
    libzstd-dev \
    zlib1g-dev \
    libbz2-dev \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# Set environment variables for libclang
ENV LIBCLANG_PATH=/usr/lib/llvm-14/lib

# Create app directory
WORKDIR /app

# Copy manifests and workspace crates (kept explicit for better Docker layer caching).
# The list mirrors `[workspace] members` in Cargo.toml; a neo-node unit test
# (`dockerfiles_copy_every_workspace_member`) fails when the two drift apart.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY neo-primitives/ neo-primitives/
COPY neo-cryptography/ neo-cryptography/
COPY neo-storage/ neo-storage/
COPY neo-codec/ neo-codec/
COPY neo-json/ neo-json/
COPY neo-vm/ neo-vm/
COPY neo-protocol/ neo-protocol/
COPY neo-native-contracts/ neo-native-contracts/
COPY neo-actors/ neo-actors/
COPY neo-ledger/ neo-ledger/
COPY neo-smart-contract/ neo-smart-contract/
COPY neo-p2p/ neo-p2p/
COPY neo-mempool/ neo-mempool/
COPY neo-state-service/ neo-state-service/
COPY neo-light-client/ neo-light-client/
COPY neo-web/ neo-web/
COPY neo-rpc-client/ neo-rpc-client/
COPY neo-rpc-server/ neo-rpc-server/
COPY neo-rpc/ neo-rpc/
COPY neo-system/ neo-system/
COPY neo-wallets/ neo-wallets/
COPY neo-oracle/ neo-oracle/
COPY neo-fs/ neo-fs/
COPY neo-consensus/ neo-consensus/
COPY neo-tee/ neo-tee/
COPY neo-hsm/ neo-hsm/
COPY neo-signer-server/ neo-signer-server/
COPY neo-ai-agent/ neo-ai-agent/
COPY neo-probe/ neo-probe/
COPY neo-node/ neo-node/
COPY neo-validator/ neo-validator/
COPY neo-admin/ neo-admin/
COPY tests/ tests/
COPY benches-package/ benches-package/
COPY tools/ tools/
COPY scripts/ scripts/
COPY neo_mainnet_node.toml neo_testnet_node.toml neo_production_node.toml ./

# Build the node daemon. The container's default storage backend is RocksDB,
# so the image MUST be built with the `full` feature set — without it the node
# refuses to start with its own shipped configuration (R13).
RUN cargo build --release --locked -p neo-node --features full

# Runtime stage
FROM debian:bookworm-slim

# Install runtime dependencies
RUN apt-get update && apt-get install -y \
    ca-certificates \
    bash \
    libsnappy1v5 \
    liblz4-1 \
    libzstd1 \
    zlib1g \
    libbz2-1.0 \
    libssl3 \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Create neo user and home
RUN groupadd -r neo && useradd -r -g neo -d /home/neo neo \
    && mkdir -p /home/neo && chown -R neo:neo /home/neo

# Create data directories (Logs for default config; keep /data/logs for backward compatibility)
RUN mkdir -p /data /data/blocks /data/Logs /data/logs && chown -R neo:neo /data

# Copy binaries from builder stage
COPY --from=builder /app/target/release/neo-node /usr/local/bin/neo-node

# Copy default configs and entrypoint
COPY neo_mainnet_node.toml /etc/neo/neo_mainnet_node.toml
COPY neo_testnet_node.toml /etc/neo/neo_testnet_node.toml
COPY neo_production_node.toml /etc/neo/neo_production_node.toml
COPY scripts/docker-entrypoint.sh /usr/local/bin/neo-entrypoint.sh
# `.gitattributes` pins `*.sh` to LF, but a working tree checked out before that
# rule (or with core.autocrlf) hands Docker a CRLF file, and the kernel then
# looks for an interpreter named `bash\r`. Strip the carriage returns here so
# the image does not depend on the checkout configuration.
RUN sed -i 's/\r$//' /usr/local/bin/neo-entrypoint.sh \
    && chmod +x /usr/local/bin/neo-entrypoint.sh && chown -R neo:neo /etc/neo

# Set up volumes
VOLUME ["/data"]

# Switch to neo user and working directory
USER neo
WORKDIR /data
ENV HOME=/home/neo

# Expose ports
# TestNet ports
EXPOSE 20332 20333
# MainNet ports
EXPOSE 10332 10333
# Private network ports
EXPOSE 30332 30333
# Health and metrics listener of the entrypoint (loopback inside the container
# unless NEO_HEALTH_BIND says otherwise)
EXPOSE 8080

# Health check - liveness of the private listener the entrypoint starts on
# loopback (`NEO_HEALTH_PORT`, 8080 by default). The RPC port is not probed:
# RPC may be disabled or require credentials, which would mark a healthy node
# as unhealthy.
HEALTHCHECK --interval=30s --timeout=10s --start-period=60s --retries=3 \
    CMD ["sh", "-c", "curl -fsS http://127.0.0.1:${NEO_HEALTH_PORT:-8080}/live >/dev/null"]

# Environment variables
ENV NEO_NETWORK=testnet \
    NEO_BACKEND=rocksdb \
    NEO_PLUGINS_DIR=/data/Plugins \
    RUST_LOG=info

# Default command for neo-node (configurable via env)
ENTRYPOINT ["/usr/local/bin/neo-entrypoint.sh"]
CMD []

# Metadata
LABEL org.opencontainers.image.title="Neo-Rust-Node"
LABEL org.opencontainers.image.description="AI-driven Neo N3 blockchain full node"
LABEL org.opencontainers.image.url="https://github.com/r3e-network/neo-rs"
LABEL org.opencontainers.image.documentation="https://github.com/r3e-network/neo-rs/blob/master/README.md"
LABEL org.opencontainers.image.source="https://github.com/r3e-network/neo-rs"
LABEL org.opencontainers.image.vendor="R3E Network"
LABEL org.opencontainers.image.licenses="MIT"
