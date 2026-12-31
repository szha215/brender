# API server image: slim Rust brender-api binary on distroless Debian 13 runtime.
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
    cargo build --release --locked --bin brender-api \
    && install -m 755 target/release/brender-api /usr/local/bin/brender-api

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=builder /usr/local/bin/brender-api /usr/local/bin/brender-api
# Exec form so PID 1 receives SIGTERM directly.
ENTRYPOINT ["/usr/local/bin/brender-api"]
