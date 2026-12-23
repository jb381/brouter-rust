# syntax=docker/dockerfile:1

# ---------------------------------------------------------------------------
# Stage 0: Version-normalized workspace manifests for Docker dependency cache
# Normalizing workspace package versions to 0.0.0 keeps the external crate
# build layer 100% cached across release tags (v0.X.Y -> v0.X.Z) whenever
# third-party dependencies in Cargo.lock do not change.
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS server-dep-manifests

WORKDIR /in

COPY Cargo.toml Cargo.lock ./
COPY crates/brouter-util/Cargo.toml crates/brouter-util/Cargo.toml
COPY crates/brouter-codec/Cargo.toml crates/brouter-codec/Cargo.toml
COPY crates/brouter-expressions/Cargo.toml crates/brouter-expressions/Cargo.toml
COPY crates/brouter-mapaccess/Cargo.toml crates/brouter-mapaccess/Cargo.toml
COPY crates/brouter-core/Cargo.toml crates/brouter-core/Cargo.toml
COPY crates/brouter-pois/Cargo.toml crates/brouter-pois/Cargo.toml
COPY crates/brouter-map-creator/Cargo.toml crates/brouter-map-creator/Cargo.toml
COPY crates/brouter-mcp/Cargo.toml crates/brouter-mcp/Cargo.toml
COPY crates/brouter-server/Cargo.toml crates/brouter-server/Cargo.toml

RUN mkdir -p /out/crates/brouter-server/benches \
    && awk ' \
        /^\[workspace\.package\]/ { in_ws = 1 } \
        /^\[/ && !/^\[workspace\.package\]/ { in_ws = 0 } \
        in_ws && /^version = "/ { print "version = \"0.0.0\""; next } \
        { print } \
      ' Cargo.toml > /out/Cargo.toml \
    && awk ' \
        /^name = "brouter-/ { is_ws = 1; print; next } \
        is_ws && /^version = "/ { print "version = \"0.0.0\""; is_ws = 0; next } \
        { is_ws = 0; print } \
      ' Cargo.lock > /out/Cargo.lock \
    && for crate in brouter-util brouter-codec brouter-expressions brouter-mapaccess brouter-core brouter-pois brouter-map-creator brouter-mcp brouter-server; do \
        mkdir -p "/out/crates/${crate}/src"; \
        cp "crates/${crate}/Cargo.toml" "/out/crates/${crate}/Cargo.toml"; \
        : > "/out/crates/${crate}/src/lib.rs"; \
      done \
    && printf 'fn main() {}\n' > /out/crates/brouter-server/src/main.rs \
    && printf 'fn main() {}\n' > /out/crates/brouter-server/benches/routing_bench.rs \
    && find /out -exec touch -d '1970-01-01T00:00:00Z' {} +

# ---------------------------------------------------------------------------
# Stage 1: Native Rust server & CLI binary (used by both Cloud Run and Docker)
# ---------------------------------------------------------------------------
FROM rust:1-bookworm AS server-builder

WORKDIR /src

# Pre-compile third-party dependencies into a cacheable layer (registry + target)
COPY --from=server-dep-manifests /out/ ./
RUN cargo build --release --locked -p brouter-server --bin brouter \
    && rm -rf \
       /src/target/release/brouter* \
       /src/target/release/deps/libbrouter_* \
       /src/target/release/deps/brouter_* \
       /src/target/release/.fingerprint/brouter-*

# Copy real workspace manifests, sources, and bundled profile/map fixtures
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY docs/openapi.yaml ./docs/openapi.yaml
COPY fixtures/profiles2 ./fixtures/profiles2

ARG BROUTER_VERSION=""
ARG BROUTER_GIT_SHA=""
ARG BROUTER_RELEASE_TAG=""
ENV BROUTER_VERSION=${BROUTER_VERSION} \
    BROUTER_GIT_SHA=${BROUTER_GIT_SHA} \
    BROUTER_RELEASE_TAG=${BROUTER_RELEASE_TAG}

# Build release native binary (zero-unsafe, rustls-only TLS) reusing cached deps
# Remove /src/target afterward so BuildKit cache export stays small.
RUN cargo build --release --locked --offline -p brouter-server --bin brouter \
    && cp /src/target/release/brouter /tmp/brouter \
    && rm -rf /src/target

# ---------------------------------------------------------------------------
# Stage 2: Slim server-only runtime (target for Cloud Run + Cloud Run Jobs)
# Web UI is served from Firebase Hosting CDN, skipping WASM/Trunk in CI.
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS server-runtime

ARG BROUTER_VERSION=""
ARG BROUTER_GIT_SHA=""
LABEL org.opencontainers.image.source="https://github.com/jb381/brouter-rust" \
      org.opencontainers.image.version="${BROUTER_VERSION}" \
      org.opencontainers.image.revision="${BROUTER_GIT_SHA}"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin brouter \
    && mkdir -p /app/profiles /app/ui /data/segments /data/pois /data/custom-profiles /data/exports \
    && chown -R brouter:brouter /app /data

COPY --from=server-builder /tmp/brouter /usr/local/bin/brouter
COPY --from=server-builder /src/fixtures/profiles2 /app/profiles
COPY --chmod=0755 deploy/sync-europe-segments.sh /usr/local/bin/sync-europe-segments.sh
COPY --chmod=0755 deploy/sync-pois.sh /usr/local/bin/sync-pois.sh

USER brouter
WORKDIR /data

EXPOSE 17777

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:17777/api/version >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/brouter"]
CMD [ \
    "serve", \
    "--segments", "/data/segments", \
    "--profiles", "/app/profiles", \
    "--custom-profiles", "/data/custom-profiles", \
    "--bind", "0.0.0.0:17777", \
    "--no-mcp" \
]

# ---------------------------------------------------------------------------
# Stage 3: Leptos WASM Web UI bundle (for all-in-one Docker / Docker Compose)
# ---------------------------------------------------------------------------
FROM rust:1-bookworm AS ui-builder

WORKDIR /src

RUN rustup target add wasm32-unknown-unknown \
    && cargo install --locked trunk

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY fixtures/profiles2 ./fixtures/profiles2

ARG BROUTER_VERSION=""
ARG BROUTER_GIT_SHA=""
ARG BROUTER_RELEASE_TAG=""
ENV BROUTER_VERSION=${BROUTER_VERSION} \
    BROUTER_GIT_SHA=${BROUTER_GIT_SHA} \
    BROUTER_RELEASE_TAG=${BROUTER_RELEASE_TAG}

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/crates/brouter-ui/target \
    cd crates/brouter-ui && trunk build --release --locked

# ---------------------------------------------------------------------------
# Stage 4: Default all-in-one runtime (server + embedded Web UI + MCP)
# ---------------------------------------------------------------------------
FROM server-runtime AS runtime

COPY --from=ui-builder --chown=brouter:brouter /src/crates/brouter-ui/dist /app/ui

VOLUME ["/data/segments", "/data/custom-profiles", "/data/exports"]

CMD [ \
    "serve", \
    "--segments", "/data/segments", \
    "--profiles", "/app/profiles", \
    "--custom-profiles", "/data/custom-profiles", \
    "--export-dir", "/data/exports", \
    "--ui-dir", "/app/ui", \
    "--bind", "0.0.0.0:17777" \
]
