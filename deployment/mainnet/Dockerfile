# Neo N3 MainNet production image (deployment/mainnet).
#
# The builder stage is deliberately instruction-for-instruction identical to the
# root Dockerfile (same base image, packages, workdir, copies and build command)
# so that both images share one cached compile. A neo-node unit test
# (`dockerfiles_match_the_pinned_toolchain`) keeps the base image in sync with
# rust-toolchain.toml.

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

# Install runtime dependencies (RocksDB is linked statically; only the
# compression libraries and OpenSSL are needed at run time).
RUN apt-get update && apt-get install -y \
    ca-certificates \
    curl \
    libsnappy1v5 \
    liblz4-1 \
    libzstd1 \
    zlib1g \
    libbz2-1.0 \
    libssl3 \
    && rm -rf /var/lib/apt/lists/*

# Create neo user
RUN groupadd -r neo && useradd -r -g neo --no-create-home --shell /usr/sbin/nologin neo

# Create directory structure
RUN mkdir -p /opt/neo-node/bin /opt/neo-node/config /opt/neo-node/data/mainnet \
        /opt/neo-node/logs \
    && chown -R neo:neo /opt/neo-node \
    && chmod 700 /opt/neo-node/data

# Copy binary from builder
COPY --from=builder /app/target/release/neo-node /opt/neo-node/bin/neo-node

# Copy configuration
COPY deployment/mainnet/config/mainnet-production.toml /opt/neo-node/config/

# Set permissions
RUN chmod 755 /opt/neo-node/bin/neo-node && \
    chmod 600 /opt/neo-node/config/mainnet-production.toml && \
    chown neo:neo /opt/neo-node/bin/neo-node /opt/neo-node/config/mainnet-production.toml

# Switch to neo user
USER neo
WORKDIR /opt/neo-node

# Expose ports (P2P, RPC, and the loopback-bound health and metrics listener)
EXPOSE 10333 10332 8080

# Health check: the private, loopback-bound listener opened by --health-port below.
# /live answers for as long as the process does; /healthz on the same port reports
# readiness (503 while the header lag exceeds 300 blocks), which is what an
# orchestrator should gate traffic on, not restarts.
HEALTHCHECK --interval=30s --timeout=10s --start-period=60s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8080/live"]

# Start neo-node
ENTRYPOINT ["/opt/neo-node/bin/neo-node"]
CMD ["--config", "/opt/neo-node/config/mainnet-production.toml", "--health-port", "8080"]
