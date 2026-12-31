# API server image: single Rust brender binary on minimal Debian Trixie runtime.
# Built for linux/amd64 from the root of the repository.

FROM rust:1.101.0-slim-trixie@sha256:80ef3a39857119e38e07dec5b547e64e0834a0454a94786fd3b4addf82d18f97 AS builder
RUN apt-get update \
    && apt-get install --yes --no-install-recommends build-essential cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /source
COPY Cargo.toml Cargo.lock ./
COPY .cargo .cargo
COPY crates crates
COPY xtask xtask
RUN --mount=type=cache,id=brender-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=brender-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=brender-cargo-target,target=/source/target \
    cargo build --release --locked --bin brender \
    && install -m 755 target/release/brender /usr/local/bin/brender

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --gid 10001 api \
    && useradd --uid 10001 --gid api --create-home --shell /usr/sbin/nologin api
COPY --from=builder /usr/local/bin/brender /usr/local/bin/brender
USER 10001:10001
# Exec form so PID 1 receives SIGTERM directly.
ENTRYPOINT ["/usr/local/bin/brender", "server"]
