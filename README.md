<div align="center">

# brender

*Pure-Rust Blender Cycles GPU render queue, local Apple Silicon Metal server, multi-cloud control plane, and Remote Cycles MCP server for AI agents and studios.*

[![CI](https://github.com/szha215/brender/actions/workflows/ci.yml/badge.svg)](https://github.com/szha215/brender/actions/workflows/ci.yml)
[![REUSE 3.3](https://img.shields.io/badge/REUSE-3.3%20compliant-brightgreen.svg)](REUSE.toml)
[![Rust 1.101+](https://img.shields.io/badge/Rust-1.101%2B-orange.svg)](rust-toolchain.toml)
[![Unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-success.svg)](Cargo.toml)
<br />
[![Server & CLI: AGPL-3.0-or-later](https://img.shields.io/badge/Server%20%26%20CLI-AGPL--3.0--or--later-blue.svg)](LICENSES/AGPL-3.0-or-later.txt)
[![Client & MCP: MIT](https://img.shields.io/badge/Client%20%26%20MCP-MIT-blue.svg)](LICENSES/MIT.txt)
[![Runner: GPL-3.0-or-later](https://img.shields.io/badge/Runner-GPL--3.0--or--later-blue.svg)](LICENSES/GPL-3.0-or-later.txt)

[Features](#features) • [AI Agents & MCP](#ai-agents-and-remote-cycles-mcp) • [Quick Start](#quick-start) • [Architecture](#architecture) • [Docs](#documentation) • [License](#license)

<br />

<img src="docs/images/hotpot-hero.webp" alt="Steaming spicy hotpot 3D scene with marbled beef lifted by chopsticks, mushrooms, greens, and tofu, built iteratively via brender MCP and rendered on Apple Silicon Metal" width="820" />

<p><em>Built iteratively via <code>brender mcp</code> and rendered with Cycles on Apple Silicon Metal (Blender 5.3.1), delivered as WebP.</em></p>

</div>

`brender` sends packed Blender scenes to a GPU render service — on a local
Apple Silicon Mac, across a LAN, or on Google Cloud and AWS GPUs. Render frame
batches or open an interactive GPU session to run Blender Python, inspect
Cycles previews, and save scene checkpoints. One native `brender` binary covers
the CLI, MCP stdio server, local/cloud API server, Apple Silicon Metal host,
and worker supervisor, while dedicated `brender-api` and `brender-worker`
binaries power slim cloud containers.

## Features

- **Unified binary & slim cloud containers** — full CLI (`submit`, `session`,
  `spend`, `ps --watch`, `doctor`), MCP server (`brender mcp`), local/cloud
  server (`brender up`, `brender server`, `brender admin`), Metal host
  (`brender host`), and worker (`brender worker`) in one Rust binary, plus
  dedicated distroless `brender-api` and `brender-worker` container images.
- **Local Metal, LAN, and multi-cloud GPU pools** — schedule Apple Silicon
  Metal hosts alongside Google Cloud Run GPU Jobs and AWS EC2 GPU instances
  from one control plane backed by SQLite locally or Firestore Native, GCS, and
  BigQuery in the cloud, with concurrent multi-provider fleet inspection.
- **Remote Cycles GPU MCP for AI agents** — six compact stdio tools
  (`pool_info`, `start_session`, `execute_blender_code`, `session_status`,
  `save_session`, `stop_session`) with a built-in empty Cycles starter scene
  (`scene="blank"`), optional Cycles previews, multi-frame checks, and atomic
  `download_to` saving.
- **Delta scene sync & flexible outputs** — bounded-concurrent FastCDC
  content-defined chunked scene uploads (with automatic whole-file fallback),
  transparent Zstd transport compression, and selectable `png` (adaptive
  lossless with opaque-alpha stripping), `jpg` (lossless metadata stripping),
  `webp`, and `exr` renders.
- **Spend guardrails & billing reconciliation** — atomic integer spend
  reservations before paid launches, daily and monthly project limits, and
  reconciliation against synced provider billing exports
  (`brender spend --actual`).
- **Fail-closed GPU isolation & memory safety** — Rust Edition 2024 with
  `#![forbid(unsafe_code)]`, strict GPU verification (never silently falls back
  to CPU), sandboxed Blender 5.3.x (>=5.3.1, <5.4.0) execution (macOS Seatbelt + locked APFS
  clone / unprivileged Linux worker with metadata isolation), secret redaction,
  REUSE 3.3 licensing, and `cargo-deny` policy checks.

## AI agents and Remote Cycles MCP

> **Installing for an AI coding agent?** Point your agent to
> **[docs/agent-setup.md](docs/agent-setup.md)** for step-by-step installation,
> local Metal or remote server setup, MCP registration, and verification
> commands.

`brender mcp` gives coding and multimodal AI agents the same interactive
Blender Python loop as a local Blender MCP, running remotely on real GPUs
without requiring a local workstation GPU:

- Open a live Blender 5.3.x (>=5.3.1, <5.4.0) session from a packed `.blend`, a saved scene
  SHA-256, or the built-in empty Cycles scene (`scene="blank"`).
- Run Python with `execute_blender_code` and inspect optional Cycles previews
  (rendered by default using the scene's denoiser settings, or skip with
  `picture=false`), including multi-frame checks (`frames=[1, 12, 24]`).
- Checkpoint durable scene versions with `save_session`: after a Blender runner
  crash or command timeout, the surviving worker reopens the last saved scene
  in a new generation (full worker loss requires starting a new session from a
  saved scene SHA-256; ordinary Python exceptions return the redacted error
  without restarting).
- Hand off the saved scene SHA-256 directly to multi-GPU batch rendering with
  `brender submit`.

## Quick start

1. **Install `brender`** — download a prebuilt archive (`aarch64-apple-darwin` or
   `x86_64-unknown-linux-gnu`) from
   [GitHub Releases](https://github.com/szha215/brender/releases), or build
   from source:

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
```

2. **Connect to a remote service — or run locally on Apple Silicon Metal:**

```sh
# Connect to an existing service
brender init --api-url https://render.example.org --key-file ./api.key
brender doctor

# Or bootstrap a local SQLite server + Apple Silicon Metal host
# (brender up prints the generated client.key and host.key commands)
brender up --pool mac-1 --port 8680
```

3. **Render a batch or register MCP:**

```sh
brender submit scene.blend --frames 1-24 --format webp --wait --to ./frames
```

```json
{
  "mcpServers": {
    "brender": { "command": "brender", "args": ["mcp"] }
  }
}
```

See [docs/agent-setup.md](docs/agent-setup.md) for the complete AI-agent
install guide and [docs/cli-reference.md](docs/cli-reference.md) for full CLI,
admin, host, cloud deployment, spend tracking, exit code, and Rust client
documentation.

## Architecture

```mermaid
flowchart LR
    CLI["brender CLI"] --> API["Render Service (brender up / brender-api)"]
    MCP["AI Agent (brender mcp)"] --> API
    API --> Host["Metal Host / Cloud Run & EC2 Workers"]
    Host --> Runner["Sandboxed Blender 5.3.x (>=5.3.1, <5.4.0, Runner JSONL v1)"]
    API --> Store["State & Blobs (SQLite / Firestore + GCS)"]
```

One control plane schedules every pool in a deployment — local Macs, LAN hosts,
Google Cloud Run GPU Jobs, and AWS EC2 GPU workers — deduplicating scenes by
SHA-256 and reserving spend before launching paid workers. Workers hold scoped
tokens and single-use signed URLs and fail closed if the requested GPU is
unavailable.

## Documentation

| Guide | Contents |
| --- | --- |
| [docs/agent-setup.md](docs/agent-setup.md) | Agent-ready install, local Metal or remote setup, MCP config, and 6-tool workflow |
| [docs/cli-reference.md](docs/cli-reference.md) | Full CLI, `brender admin`, Metal host, GCP/AWS deploy, `brender spend`, exit codes, and Rust client notes |
| [deploy/gcp/README.md](deploy/gcp/README.md) | Google Cloud OpenTofu deployment and AWS EC2 GPU worker AMI setup |
| [docs/architecture.md](docs/architecture.md) | Workspace crates, process boundaries, and scheduler architecture |
| [docs/protocol-boundaries.md](docs/protocol-boundaries.md) | Client HTTP v1, Host HTTP v1, Worker HTTP v4, and Runner JSONL v1 contracts |

## Contributing

Read [AGENTS.md](AGENTS.md) before opening changes. With Git, Bash, rustup,
`cargo-deny 0.22.3`, and `reuse 6.3.0` installed, run `scripts/check.sh` to
match CI (tracked paths, privacy, Rust rules, formatting, Clippy, tests,
REUSE 3.3 licensing, and `cargo-deny`).

## License

`brender` uses a REUSE 3.3 compliant 3-way license split:

| Component | Paths | License |
| --- | --- | --- |
| Core, server, cloud, workers, host, unified `brender` binary, and deployment templates | `crates/brender-core/`, `crates/brender-cloud/`, `crates/brender-server-local/`, `crates/brender-worker/`, `crates/brender-capture/`, `crates/brender-host/`, `crates/brender-cli/`, `deploy/` | [AGPL-3.0-or-later](LICENSES/AGPL-3.0-or-later.txt) ([LICENSE](LICENSE)) |
| Client, protocol, MCP libraries, `xtask`, contracts, scripts, and documentation | `crates/brender-protocol/`, `crates/brender-client/`, `crates/brender-mcp/`, `xtask/`, `contracts/v4/`, `docs/`, `scripts/` | [MIT](LICENSES/MIT.txt) |
| Process-isolated Blender runner (only code allowed to import `bpy`) | [runtime/blender/](runtime/blender/) | [GPL-3.0-or-later](LICENSES/GPL-3.0-or-later.txt) ([runtime/blender/LICENSE](runtime/blender/LICENSE)) |

See [REUSE.toml](REUSE.toml) for per-path SPDX annotations and the
[runner boundary decision](docs/adr/0003-gpl-runner-process-boundary.md) for
the process-isolation boundary between the AGPL-3.0-or-later Rust supervisor
and the GPL-3.0-or-later Blender runner.
