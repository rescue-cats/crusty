# syntax=docker/dockerfile:1.7

ARG RUST_VERSION=1.89-alpine3.22

# ------------------------------------------------------------------------------
# Base Rust musl toolchain
# ------------------------------------------------------------------------------
FROM rust:${RUST_VERSION} AS toolchain
RUN apk add --no-cache musl-dev
WORKDIR /app

# ------------------------------------------------------------------------------
# Cached CI/Test tools stage (independent of source changes)
# ------------------------------------------------------------------------------
FROM toolchain AS test-tools
ARG TARGETARCH
ARG CARGO_DENY_VERSION=0.22.3
RUN apk add --no-cache curl tar; \
    case "${TARGETARCH}" in \
        amd64) ARCH="x86_64" ;; \
        arm64) ARCH="aarch64" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    PKG="cargo-deny-${CARGO_DENY_VERSION}-${ARCH}-unknown-linux-musl"; \
    URL="https://github.com/EmbarkStudios/cargo-deny/releases/download/${CARGO_DENY_VERSION}/${PKG}.tar.gz"; \
    curl -fsSL "${URL}" -o "/tmp/${PKG}.tar.gz"; \
    curl -fsSL "${URL}.sha256" -o "/tmp/${PKG}.tar.gz.sha256"; \
    (cd /tmp && sha256sum -c "${PKG}.tar.gz.sha256"); \
    tar -xzf "/tmp/${PKG}.tar.gz" -C /tmp; \
    mv "/tmp/${PKG}/cargo-deny" /usr/local/cargo/bin/cargo-deny; \
    rm -rf "/tmp/${PKG}" "/tmp/${PKG}.tar.gz" "/tmp/${PKG}.tar.gz.sha256"

# ------------------------------------------------------------------------------
# Shared manifest + stub layer (maximizes Docker layer caching across stages)
# ------------------------------------------------------------------------------
FROM toolchain AS manifests
COPY Cargo.toml Cargo.lock ./
COPY crates/crusty-core/Cargo.toml crates/crusty-core/Cargo.toml
COPY crates/crusty-ipc/Cargo.toml crates/crusty-ipc/Cargo.toml
COPY crates/crusty-storage/Cargo.toml crates/crusty-storage/Cargo.toml
COPY crates/crusty-daemon/Cargo.toml crates/crusty-daemon/Cargo.toml
COPY crates/crusty-tui/Cargo.toml crates/crusty-tui/Cargo.toml

RUN set -eu; \
    for c in crusty-core crusty-ipc crusty-storage crusty-daemon crusty-tui; do \
        mkdir -p "crates/$c/src"; \
        echo "" > "crates/$c/src/lib.rs"; \
    done; \
    echo "fn main() {}" > crates/crusty-daemon/src/main.rs; \
    echo "fn main() {}" > crates/crusty-tui/src/main.rs

# ------------------------------------------------------------------------------
# Cached workspace + dev-dependency layer for test & e2e stages
# Registry/git caches are mounted so raw .crate archives are not baked into layers.
# ------------------------------------------------------------------------------
FROM manifests AS deps
RUN --mount=type=cache,id=crusty-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=crusty-cargo-git,target=/usr/local/cargo/git \
    set -eu; \
    cargo test --locked --release --workspace --all-features --no-run; \
    rm -rf /app/target/release/.fingerprint/crusty-* \
           /app/target/release/deps/libcrusty_* \
           /app/target/release/deps/crusty_* \
           /app/target/release/crusty \
           /app/target/release/crustyd

# ------------------------------------------------------------------------------
# Cached test toolchain stage (independent of source changes)
# ------------------------------------------------------------------------------
FROM deps AS test-deps
RUN apk add --no-cache git && rustup component add rustfmt clippy
COPY --from=test-tools /usr/local/cargo/bin/cargo-deny /usr/local/cargo/bin/cargo-deny
RUN --mount=type=cache,id=crusty-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=crusty-cargo-git,target=/usr/local/cargo/git \
    set -eu; \
    cargo clippy --locked --release --workspace --all-targets --all-features; \
    rm -rf /app/target/release/.fingerprint/crusty-* \
           /app/target/release/deps/libcrusty_* \
           /app/target/release/deps/crusty_*

# ------------------------------------------------------------------------------
# Cached static musl dependency stage (branches from manifests: zero dev-deps!)
# ------------------------------------------------------------------------------
FROM manifests AS deps-static
ARG CARGO_PROFILE=release
RUN --mount=type=cache,id=crusty-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=crusty-cargo-git,target=/usr/local/cargo/git \
    set -eu; \
    HOST_TRIPLE="$(rustc -vV | awk '/^host:/ {print $2}')"; \
    RUSTFLAGS="-C target-feature=+crt-static" cargo build --locked --profile "${CARGO_PROFILE}" --workspace --bins --target "${HOST_TRIPLE}"; \
    rm -rf "/app/target/${HOST_TRIPLE}/${CARGO_PROFILE}/.fingerprint/crusty-"* \
           "/app/target/${HOST_TRIPLE}/${CARGO_PROFILE}/deps/libcrusty_"* \
           "/app/target/${HOST_TRIPLE}/${CARGO_PROFILE}/deps/crusty_"* \
           "/app/target/${HOST_TRIPLE}/${CARGO_PROFILE}/crusty" \
           "/app/target/${HOST_TRIPLE}/${CARGO_PROFILE}/crustyd"

# ------------------------------------------------------------------------------
# Source stage (shared by e2e)
# ------------------------------------------------------------------------------
FROM deps AS source
COPY crates ./crates
COPY scripts ./scripts
COPY deny.toml ./deny.toml

# ------------------------------------------------------------------------------
# Test & Quality Gate stage (STRICTLY --release, never debug mode)
# ------------------------------------------------------------------------------
FROM test-deps AS test
COPY crates ./crates
COPY scripts ./scripts
COPY deny.toml ./deny.toml

RUN --mount=type=cache,id=crusty-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=crusty-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=crusty-advisory-dbs,target=/usr/local/cargo/advisory-dbs \
    set -eu; \
    cargo fmt --all -- --check; \
    cargo clippy --locked --release --workspace --all-targets --all-features -- -D warnings; \
    cargo test --locked --release --workspace; \
    sh scripts/check-boundaries.sh; \
    cargo deny check

# ------------------------------------------------------------------------------
# E2E Test Runner stage (runs against external/Dockerized Ergo IRCd)
# ------------------------------------------------------------------------------
FROM source AS e2e
RUN --mount=type=cache,id=crusty-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=crusty-cargo-git,target=/usr/local/cargo/git \
    set -eu; \
    rm -f /app/target/release/deps/*e2e*; \
    cargo test --locked --release -p crusty-core --test ergo_e2e --no-run; \
    cargo test --locked --release -p crusty-daemon --test daemon_ergo_e2e --no-run; \
    mkdir -p /e2e-tests; \
    find /app/target/release/deps -maxdepth 1 -type f -perm -111 -name '*e2e*' -exec cp {} /e2e-tests/ \; ; \
    test "$(ls -A /e2e-tests | wc -l)" -gt 0
ENTRYPOINT ["sh", "-c", "set -eu; for bin in /e2e-tests/*; do [ -x \"$bin\" ] && \"$bin\" --ignored --nocapture; done"]

# ------------------------------------------------------------------------------
# Release Builder stage (static musl binaries, release-only or dist LTO)
# ------------------------------------------------------------------------------
FROM deps-static AS builder
ARG CARGO_PROFILE=release
COPY crates ./crates
RUN --mount=type=cache,id=crusty-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=crusty-cargo-git,target=/usr/local/cargo/git \
    set -eu; \
    HOST_TRIPLE="$(rustc -vV | awk '/^host:/ {print $2}')"; \
    RUSTFLAGS="-C target-feature=+crt-static" cargo build --locked --profile "${CARGO_PROFILE}" --workspace --bins --target "${HOST_TRIPLE}"; \
    mkdir -p /out; \
    cp "/app/target/${HOST_TRIPLE}/${CARGO_PROFILE}/crustyd" /out/crustyd; \
    cp "/app/target/${HOST_TRIPLE}/${CARGO_PROFILE}/crusty" /out/crusty

# ------------------------------------------------------------------------------
# Release Artifacts stage (for `docker build --target artifacts --output ...`)
# ------------------------------------------------------------------------------
FROM scratch AS artifacts
COPY --from=builder /out/crustyd /crustyd
COPY --from=builder /out/crusty /crusty

# ------------------------------------------------------------------------------
# Minimal Non-Root Runtime stage for headless crustyd
# ------------------------------------------------------------------------------
FROM gcr.io/distroless/static-debian12:nonroot AS runtime
COPY --from=builder /out/crustyd /usr/local/bin/crustyd
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/crustyd"]
