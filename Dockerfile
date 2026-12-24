# syntax=docker/dockerfile:1
# ==========================================
# Stage 1: Build Web Frontend Assets
# ==========================================
FROM node:22-alpine AS frontend-builder
WORKDIR /app/web

# Copy package definitions and install dependencies with npm cache mount
COPY web/package*.json ./
RUN --mount=type=cache,target=/root/.npm npm ci

# Copy web source and build production bundle
COPY web/ ./
RUN npm run build

# ==========================================
# Shared Rust + SQLite 3.5.x base stage
# ==========================================
FROM rust:slim AS rust-base
WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    curl \
    ca-certificates \
    tar \
    gzip \
    build-essential \
    clang \
    && rm -rf /var/lib/apt/lists/*

# Install latest SQLite 3.5.x (3.54.1) with full feature support
RUN curl -sSL https://www.sqlite.org/2026/sqlite-autoconf-3540100.tar.gz | tar -xz -C /tmp \
    && cd /tmp/sqlite-autoconf-3540100 \
    && CFLAGS="-DSQLITE_ENABLE_COLUMN_METADATA=1 -DSQLITE_ENABLE_UNLOCK_NOTIFY=1 -DSQLITE_ENABLE_FTS5=1 -DSQLITE_ENABLE_RTREE=1 -DSQLITE_ENABLE_DBSTAT_VTAB=1" ./configure --prefix=/usr --disable-static \
    && make -j$(nproc) \
    && make install \
    && ldconfig \
    && cd /app \
    && rm -rf /tmp/sqlite-autoconf-3540100

# ==========================================
# Stage 2: Build Rust Backend Binary
# ==========================================
FROM rust-base AS backend-builder
WORKDIR /app

# Copy Cargo manifests first and pre-build dependencies with BuildKit cache mounts
COPY Cargo.toml Cargo.lock ./
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    mkdir -p src && \
    echo "fn main() {}" > src/main.rs && \
    cargo build --release && \
    rm -rf src

# Copy web/dist from frontend builder and actual backend sources
COPY --from=frontend-builder /app/web/dist ./web/dist
COPY build.rs ./
COPY src/ ./src/

ARG APP_VERSION=0.1.0
ENV BINGESYNC_VERSION=$APP_VERSION

# Compile optimized release binary and copy artifact out of cache mount
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    touch src/main.rs && \
    cargo build --release && \
    mkdir -p /out && \
    cp /app/target/release/bingesync /out/bingesync

# ==========================================
# Stage 2b: Test, Coverage, and Audit Stage
# (inherits from rust-base so code changes never invalidate tool installs)
# ==========================================
FROM rust-base AS tester
ARG CARGO_AUDIT_VERSION=0.23.0
RUN rustup component add llvm-tools-preview \
    && ARCH="$(uname -m)" \
    && if [ "$ARCH" = "x86_64" ]; then TRIPLE="x86_64-unknown-linux-gnu"; MUSL_TRIPLE="x86_64-unknown-linux-musl"; else TRIPLE="aarch64-unknown-linux-gnu"; MUSL_TRIPLE="aarch64-unknown-linux-musl"; fi \
    && curl -fsSL "https://github.com/taiki-e/cargo-llvm-cov/releases/latest/download/cargo-llvm-cov-${TRIPLE}.tar.gz" | tar -xz -C /usr/local/cargo/bin \
    && (curl -fsSL "https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv${CARGO_AUDIT_VERSION}/cargo-audit-${MUSL_TRIPLE}-v${CARGO_AUDIT_VERSION}.tgz" | tar -xz --strip-components=1 -C /usr/local/cargo/bin --wildcards '*/cargo-audit' || cargo install cargo-audit --locked) \
    && cargo llvm-cov --version && cargo audit --version
WORKDIR /app
COPY --from=frontend-builder /app/web/dist ./web/dist
COPY Cargo.toml Cargo.lock build.rs ./
COPY src/ ./src/
COPY tests/ ./tests/

# ==========================================
# Stage 3: Minimal Runtime Image
# ==========================================
FROM debian:trixie-slim AS runtime

# Install minimal runtime dependencies (SSL certificates, curl for healthcheck)
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Copy SQLite 3.5.x libraries and CLI from backend-builder
COPY --from=backend-builder /usr/lib/libsqlite3.so* /usr/lib/
COPY --from=backend-builder /usr/bin/sqlite3 /usr/bin/sqlite3
RUN ldconfig

# Create application user and data storage directory
RUN useradd -m -u 1000 -U -s /bin/sh bingesync && \
    mkdir -p /data /backup && \
    chown -R bingesync:bingesync /data /backup

WORKDIR /app

# Copy binary from builder (/out since /app/target is a cache mount)
COPY --from=backend-builder /out/bingesync /usr/local/bin/bingesync

# Set permissions
RUN chmod +x /usr/local/bin/bingesync

# Default Environment Variables
ENV HOST=0.0.0.0 \
    PORT=8080 \
    DATABASE_URL=sqlite:///data/bingesync.db?mode=rwc \
    BACKUP_DIR=/backup \
    APP_URL=http://localhost:8080 \
    OIDC_ENABLED=false \
    DEV_LOGIN_ENABLED=true \
    DOCKER_BASE_IMAGE="debian:trixie-slim"

# Storage volumes for SQLite database and database backups
VOLUME ["/data", "/backup"]

# Expose default HTTP port
EXPOSE 8080

# Switch to non-root user
USER bingesync

# Healthcheck
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
  CMD curl -f http://localhost:8080/api/v1/auth/status || exit 1

ENTRYPOINT ["/usr/local/bin/bingesync"]
