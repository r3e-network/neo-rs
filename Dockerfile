# Multi-stage Dockerfile for Neo Rust Node
# R3E Network <jimmy@r3e.network>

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

# Install runtime dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    bash \
    liblz4-1 \
    libzstd1 \
    zlib1g \
    libssl3 \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Create neo user and home with deterministic UID/GID 10001
RUN groupadd -r -g 10001 neo && useradd -r -u 10001 -g neo -d /home/neo neo \
    && mkdir -p /home/neo && chown -R neo:neo /home/neo

# Create data directories (Logs for default config; keep /data/logs for backward compatibility)
RUN mkdir -p /data /data/blocks /data/Logs /data/logs && chown -R neo:neo /data

# Copy binaries from builder stage
COPY --from=builder /app/target/release/neo-node /usr/local/bin/neo-node

# Copy example config and entrypoint
COPY config/config.example.toml /etc/neo/config.example.toml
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

# The entrypoint supplies ordinary TestNet/MDBX defaults after checking the
# selected profile. ENV would make them explicit overrides in clap.
ENV NEO_PLUGINS_DIR=/data/Plugins \
    RUST_LOG=info

# Default command for neo-node (configurable via env)
ENTRYPOINT ["/usr/local/bin/neo-entrypoint.sh"]
CMD []

# Metadata
LABEL org.opencontainers.image.title="Neo-Rust-Node"
LABEL org.opencontainers.image.description="AI-driven Neo N3 blockchain full node"
LABEL org.opencontainers.image.url="https://github.com/r3e-network/neo-rs"
LABEL org.opencontainers.image.documentation="https://github.com/r3e-network/neo-rs/blob/main/README.md"
LABEL org.opencontainers.image.source="https://github.com/r3e-network/neo-rs"
LABEL org.opencontainers.image.vendor="R3E Network"
LABEL org.opencontainers.image.licenses="MIT"
