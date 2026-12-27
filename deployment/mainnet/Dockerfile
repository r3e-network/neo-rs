# Neo N3 MainNet production image (deployment/mainnet).
#
# The builder stage is deliberately instruction-for-instruction identical to the
# root Dockerfile (same base image, packages, workdir, copies and build command)
# so that both images share one cached compile. A neo-node unit test
# (`dockerfiles_match_the_pinned_toolchain`) keeps the base image in sync with
# rust-toolchain.toml.

FROM rust:1.100.0-bookworm AS builder

# Install system dependencies for building
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    gcc \
    g++ \
    cmake \
    make \
    pkg-config \
    llvm-14 \
    libclang-14-dev \
    clang-14 \
    liblz4-dev \
    libzstd-dev \
    zlib1g-dev \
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
COPY neo-mpt/ neo-mpt/
COPY neo-storage/ neo-storage/
COPY neo-vm/ neo-vm/
COPY neo-protocol/ neo-protocol/
COPY neo-execution/ neo-execution/
COPY neo-p2p/ neo-p2p/
COPY neo-neofs/ neo-neofs/
COPY neo-oracle/ neo-oracle/
COPY neo-light-client/ neo-light-client/
COPY neo-web/ neo-web/
COPY neo-rpc-server/ neo-rpc-server/
COPY neo-system/ neo-system/
COPY neo-wallets/ neo-wallets/
COPY neo-keystore/ neo-keystore/
COPY neo-consensus/ neo-consensus/
COPY neo-probe/ neo-probe/
COPY neo-node/ neo-node/
COPY tests/ tests/
COPY benches-package/ benches-package/
COPY tools/ tools/
COPY scripts/ scripts/
COPY config/config.example.toml ./config/config.example.toml
COPY deployment/neofs/neofs-storage.toml ./deployment/neofs/neofs-storage.toml

# Build the node daemon with MDBX + full sync, AI-first autonomous runtime, and TEE support.
RUN cargo build --release --locked -p neo-node --features full,ai-first,tee

# Runtime stage
FROM debian:bookworm-slim

# Install runtime dependencies (MDBX is linked statically; only the
# compression libraries and OpenSSL are needed at run time).
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    liblz4-1 \
    libzstd1 \
    zlib1g \
    libssl3 \
    && rm -rf /var/lib/apt/lists/*

# Create neo user with deterministic UID/GID 10001
RUN groupadd -r -g 10001 neo && useradd -r -u 10001 -g neo --no-create-home --shell /usr/sbin/nologin neo

# Create directory structure
RUN mkdir -p /opt/neo-node/bin /opt/neo-node/config /opt/neo-node/data/mainnet \
        /opt/neo-node/logs \
    && chown -R neo:neo /opt/neo-node \
    && chmod 700 /opt/neo-node/data

# Copy binary from builder
COPY --from=builder /app/target/release/neo-node /opt/neo-node/bin/neo-node

# Copy canonical example configuration (override via --config or built-in --network mainnet)
COPY config/config.example.toml /opt/neo-node/config/config.example.toml

# Set permissions
RUN chmod 755 /opt/neo-node/bin/neo-node && \
    chmod 644 /opt/neo-node/config/config.example.toml && \
    chown neo:neo /opt/neo-node/bin/neo-node /opt/neo-node/config/config.example.toml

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
CMD ["--network", "mainnet", "--storage", "/opt/neo-node/data/mainnet", "--health-port", "8080"]
