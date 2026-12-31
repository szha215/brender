# Worker image: Rust brender supervisor (AGPL-3.0-or-later), Blender 5.3.1, and runner (GPL-3.0-or-later).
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
    cargo build --release --locked --bin brender-worker \
    && install -m 755 target/release/brender-worker /usr/local/bin/brender-worker

# Dedicated stage so the Blender .tar.xz archive never enters any final layer.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS blender-archive
RUN apt-get update \
    && apt-get install --yes --no-install-recommends xz-utils \
    && rm -rf /var/lib/apt/lists/*
ADD --checksum=sha256:32949925325bb85ee4273ea4c05841aa7abad81c5549c1543409f6824bc182fe \
    https://download.blender.org/release/Blender5.3/blender-5.3.1-linux-x64.tar.xz /tmp/blender.tar.xz
RUN mkdir /opt/blender \
    && tar --extract --file /tmp/blender.tar.xz --directory /opt/blender \
        --strip-components=1 --no-same-owner

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS base
# Only the shared libraries Blender 5.3.1 links to and does not bundle, plus TLS root CAs.
RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        ca-certificates \
        libgcc-s1 libgl1 libice6 libopengl0 libsm6 libstdc++6 libx11-6 libxext6 libxfixes3 \
        libxi6 libxkbcommon0 libxrender1 libxt6t64 \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --gid 10001 blender \
    && useradd --uid 10001 --gid blender --create-home --shell /usr/sbin/nologin blender

# No USER directive: the supervisor runs as root so it can drop privileges to UID/GID 10001
# for Blender and enforce process-group kills.
FROM base AS runner
COPY --from=blender-archive /opt/blender /opt/blender
COPY --chmod=755 runtime/blender/start.py runtime/blender/LICENSE /opt/brender-runner/
COPY --chmod=755 runtime/blender/brender_runner /opt/brender-runner/brender_runner
COPY --chmod=755 runtime/blender/optix /opt/brender-runner/optix
COPY --from=builder /usr/local/bin/brender-worker /usr/local/bin/brender-worker
# Exec form so PID 1 receives SIGTERM directly.
ENTRYPOINT ["/usr/local/bin/brender-worker"]

# Marker enables CPU rendering strictly in the test target.
FROM runner AS test
RUN touch /opt/brender-runner/CPU_ALLOWED_FOR_TESTS

# Final default target when built without --target.
FROM runner AS production
