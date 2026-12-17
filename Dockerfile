# Stratum backend image
# One image holds every Rust binary: logai-api, logai-worker, anomaly-runner,
# logai (CLI), logai-simulate and logai-stress. Compose picks one per service.
#
# Build:  docker build -t stratum .
#
# Dependencies are compiled in their own layer with cargo-chef, so changing
# code under crates/ only rebuilds the workspace crates, not all of crates.io.

# Pinned toolchain. Keep it at or above 1.89: rusqlite 0.44 (Lite storage,
# logai-store-lite) needs it, and edition 2024 crates need 1.85. Bump
# together with the cargo-chef version.
ARG RUST_VERSION=1.100.1
ARG CARGO_CHEF_VERSION=0.1.78

# ============================================
# Stage 1: Toolchain with cargo-chef
# ============================================
FROM lukemathwalker/cargo-chef:${CARGO_CHEF_VERSION}-rust-${RUST_VERSION}-trixie AS chef

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    cmake \
    clang \
    && rm -rf /var/lib/apt/lists/*

# ============================================
# Stage 2: Dependency recipe
# ============================================
# recipe.json only changes when Cargo.toml / Cargo.lock change, so the cook
# step below stays cached across ordinary code edits.
FROM chef AS planner

COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# ============================================
# Stage 3: Build
# ============================================
FROM chef AS builder

# Optional cap on parallel compile jobs for machines with little memory:
#   docker build --build-arg CARGO_BUILD_JOBS=4 ...
# Unset means one job per CPU.
ARG CARGO_BUILD_JOBS

# Compile dependencies only (cached layer)
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json

# Compile the workspace itself
COPY . .
RUN cargo build --release --locked

# ============================================
# Stage 4: Runtime
# ============================================
FROM debian:trixie-slim AS runtime

# Links the image to the repository on GHCR. The release workflow adds the
# version, revision and creation date on top.
LABEL org.opencontainers.image.source="https://github.com/YEDASAVG/Stratum" \
      org.opencontainers.image.description="Stratum backend services and CLI tools" \
      org.opencontainers.image.licenses="Apache-2.0"

# curl is used by the Compose health check on the API
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3t64 \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Unprivileged user. Fixed IDs so bind mounts and volumes behave the same
# on every machine.
RUN groupadd --gid 10001 stratum \
    && useradd --uid 10001 --gid stratum --home-dir /app --no-create-home --shell /usr/sbin/nologin stratum

WORKDIR /app

# Binaries and config are owned by root: the app user can read them, not change them
COPY --from=builder /app/target/release/logai-api \
                    /app/target/release/logai-worker \
                    /app/target/release/logai \
                    /app/target/release/logai-simulate \
                    /app/target/release/logai-stress \
                    /app/target/release/anomaly-runner \
                    /app/
COPY config/ /app/config/

# fastembed downloads the embedding model (about 90 MB) on first start of the
# API and the worker. This is the only path the app writes to.
RUN mkdir -p /app/.fastembed_cache && chown stratum:stratum /app/.fastembed_cache
ENV FASTEMBED_CACHE_DIR=/app/.fastembed_cache

# Default environment variables
ENV PORT=3000
ENV RUST_LOG=info
ENV NATS_URL=nats:4222
ENV QDRANT_URL=http://qdrant:6334
ENV CLICKHOUSE_URL=http://clickhouse:8123

USER stratum:stratum

EXPOSE 3000

# Default command (Compose overrides it per service)
CMD ["./logai-api"]
