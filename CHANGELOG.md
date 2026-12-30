# Changelog

All notable changes to `brender` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0]

Initial public release of the single-binary Rust stack for headless Blender GPU
rendering, interactive sessions, local Metal hosting, and AI-agent MCP tooling.

### Added

- **Unified CLI (`brender`)** — single native binary covering configuration and
  diagnostics (`init`, `pools`, `doctor`), live fleet inspection (`ps`,
  `ps --watch`), batch rendering (`submit`, `status`, `wait`, `download`,
  `cancel`, `retry`), scene storage (`scene upload`, `status`, `download`),
  interactive sessions (`session start`, `run`, `save`, `result`, `list`,
  `status`, `stop`), local server administration (`up`, `server`, `admin`),
  Metal hosting (`host run`, `pause`, `resume`), worker execution (`worker run`,
  `worker metal`), and MCP stdio serving (`mcp`).
- **Model Context Protocol server (`brender mcp`)** — six compact interactive
  tools (`pool_info`, `start_session`, `execute_blender_code`,
  `session_status`, `save_session`, `stop_session`) sharing the in-process HTTP
  client, with built-in empty Cycles scene startup (`scene="blank"`), inline
  previews, selectable output formats, and atomic `download_to` saving.
- **Local SQLite render server (`brender-server-local`)** — single-authority
  scheduler and blob store with one-command `brender up` bootstrapping,
  `brender admin` management for projects, API keys, worker images, spend
  limits and pause state, checked integer spend reservations, and SQLite
  `PRAGMA secure_delete = ON`.
- **Apple Silicon Metal host (`brender-host`)** — polls Host HTTP v1, launches
  sandboxed Metal workers under exclusive locks with locked APFS clones and
  deny-by-default macOS Seatbelt profiles, manages active/idle sleep
  prevention, supports offline pause/resume, and verifies process identity
  before reaping orphans.
- **Worker supervisor & bounded capture (`brender-worker`, `brender-capture`)**
  — speaks Worker HTTP v4 with scoped worker tokens and single-use signed URLs,
  communicates with the bundled process-isolated GPL-3.0-or-later Blender runner
  strictly over Runner JSONL v1 (`AF_UNIX`), enforces fail-closed GPU
  verification without silent CPU fallback, bounds untrusted output capture,
  and reaps process groups on failure or timeout.
- **Bundled GPL-3.0-or-later Blender runner (`runtime/blender/`)** — includes
  the 11 manifest-verified Python runner files under a clean per-path REUSE 3.3
  3-way licensing split (`AGPL-3.0-or-later` for server, core, cloud, worker,
  capture, host, CLI, and `deploy/**`; `MIT` for protocol, client, MCP,
  `xtask`, contracts, scripts, and documentation; `GPL-3.0-or-later` for
  `runtime/blender/**`), discovered automatically by `brender host run`.
- **Live fleet telemetry** — read-only fleet snapshots (`GET /v1/fleet`) and
  Server-Sent Events (`GET /v1/fleet/events`) with cursor resumption and live
  terminal/NDJSON streaming in `brender ps --watch`.
- **Output formats & wire-transfer optimizations** — selectable `png`
  (asynchronous lossless repacking with opaque-alpha stripping), `jpg`
  (lossless metadata stripping), `webp` (pure-Rust VP8 encoding with alpha
  support), and `exr` outputs; FastCDC content-defined chunked scene uploads
  (`/v1/scenes/chunks/*`) with automatic fallback; and bounded transparent Zstd
  compression for compressible blob downloads and large JSON replies.
- **Built-in blank starter scene** — start interactive sessions with
  `brender session start --blank` or MCP `start_session(scene="blank")` without
  requiring a local `.blend` file.
- **Release packaging workflow (`.github/workflows/release.yml`)** —
  tag-triggered (`v*`) cross-platform release workflow building Apple Silicon
  macOS (`aarch64-apple-darwin`) and Linux (`x86_64-unknown-linux-gnu`)
  archives containing `brender`, `runtime/blender/`, and license files,
  published alongside `SHA256SUMS.txt`.
- **Security, hygiene & licensing** — Rust Edition 2024 with
  `#![forbid(unsafe_code)]`, strict wire validation and secret redaction,
  verified [protocol test vectors](contracts/v4/README.md), REUSE 3.3 3-way
  split licensing (`AGPL-3.0-or-later` server/core/cloud/worker/CLI, `MIT`
  protocol/client/MCP/docs, and `GPL-3.0-or-later` runner), `cargo-deny`
  policy checks, and a process-isolated
  [GPL-3.0-or-later runner boundary](docs/adr/0003-gpl-runner-process-boundary.md).
