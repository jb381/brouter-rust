# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder

WORKDIR /src

# Install wasm32 target and Trunk for building the embedded Leptos Web UI
RUN rustup target add wasm32-unknown-unknown \
    && cargo install --locked trunk

# Copy workspace manifests, sources, and bundled profile/map fixtures
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY docs ./docs
COPY fixtures ./fixtures

# Build release native binary (zero-unsafe, rustls-only TLS)
RUN cargo build --release --locked -p brouter-server --bin brouter

# Build release Leptos WASM Web UI bundle (includes offline WASM routing engine)
RUN cd crates/brouter-ui && trunk build --release --locked

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin brouter \
    && mkdir -p /app/profiles /app/ui /data/segments /data/custom-profiles /data/exports \
    && chown -R brouter:brouter /app /data

COPY --from=builder /src/target/release/brouter /usr/local/bin/brouter
COPY --from=builder /src/fixtures/profiles2 /app/profiles
COPY --from=builder /src/crates/brouter-ui/dist /app/ui

USER brouter
WORKDIR /data

VOLUME ["/data/segments", "/data/custom-profiles", "/data/exports"]
EXPOSE 17777

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:17777/api/segments >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/brouter"]
CMD [ \
    "serve", \
    "--segments", "/data/segments", \
    "--profiles", "/app/profiles", \
    "--custom-profiles", "/data/custom-profiles", \
    "--export-dir", "/data/exports", \
    "--ui-dir", "/app/ui", \
    "--bind", "0.0.0.0:17777" \
]
