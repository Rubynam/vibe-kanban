# syntax=docker/dockerfile:1.6
# Build from the repository root:
#   docker build -f crates/session-store/Dockerfile .
# No config is baked in: mount the config file at /etc/session-store/session-store.toml (readable by uid 10001), or the container exits at startup.
# SESSION_STORE_PUBLIC_URL and SESSION_STORE_JWT_SECRET (or SESSION_STORE_JWT_SECRET_FILE) are required too; see docker-compose.yml.
# Set SESSION_STORE_DATABASE_URL (or SESSION_STORE_DATABASE_URL_FILE) to a Postgres database, or a restart loses the sessions. Add ?sslmode=verify-full unless the network is private: by default the connection may be plain text.

FROM rust:1.93-slim-bookworm AS builder

ENV CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse
ENV CARGO_TARGET_DIR=/app/target
# Checks the SQL against .sqlx, not a database.
ENV SQLX_OFFLINE=true

WORKDIR /app

COPY rust-toolchain.toml ./
RUN cargo --version >/dev/null
# session-store is its own Cargo workspace; it needs nothing else from the repo.
COPY crates/session-store crates/session-store

RUN mkdir -p /app/bin

RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=session-store-target,target=/app/target \
    cargo build --locked --release --manifest-path crates/session-store/Cargo.toml --bin session-store-server \
 && cp /app/target/release/session-store-server /app/bin/session-store-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates wget \
  && rm -rf /var/lib/apt/lists/* \
  && useradd --system --create-home --uid 10001 appuser

WORKDIR /srv

COPY --from=builder /app/bin/session-store-server /usr/local/bin/session-store-server

USER appuser

ENV SESSION_STORE_LISTEN_ADDR=0.0.0.0:8090 \
    SESSION_STORE_CONFIG=/etc/session-store/session-store.toml \
    RUST_LOG=info

EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["wget","--spider","-q","http://127.0.0.1:8090/healthz"]

ENTRYPOINT ["/usr/local/bin/session-store-server"]
