<div align="center">

# brender

*Fast, single-binary Blender GPU render queue, local Metal server, and MCP server for AI agents and studios.*

[![CI](https://github.com/szha215/brender/actions/workflows/ci.yml/badge.svg)](https://github.com/szha215/brender/actions/workflows/ci.yml)
[![Server & CLI: AGPL-3.0-or-later](https://img.shields.io/badge/Server%20%26%20CLI-AGPL--3.0--or--later-blue.svg)](LICENSES/AGPL-3.0-or-later.txt)
[![Client & MCP: MIT](https://img.shields.io/badge/Client%20%26%20MCP-MIT-blue.svg)](LICENSES/MIT.txt)
[![Runner: GPL-3.0-or-later](https://img.shields.io/badge/Runner-GPL--3.0--or--later-blue.svg)](LICENSES/GPL-3.0-or-later.txt)
[![REUSE 3.3](https://img.shields.io/badge/REUSE-3.3%20compliant-brightgreen.svg)](REUSE.toml)
[![Rust 1.101+](https://img.shields.io/badge/Rust-1.101%2B-orange.svg)](rust-toolchain.toml)
[![Unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-success.svg)](Cargo.toml)

[Highlights](#highlights) • [Quick Start](#quick-start) • [MCP Agent](#connect-an-mcp-agent) • [Benchmarks](#benchmarks) • [Architecture](#architecture) • [Contributing](#contributing)

<br />

<img src="docs/images/hotpot-hero.webp" alt="Steaming spicy hotpot 3D scene with marbled beef lifted by chopsticks, mushrooms, greens, and tofu, built iteratively via brender MCP and rendered on Apple Silicon Metal" width="820" />

<p><em>Built iteratively via <code>brender mcp</code> and rendered on Apple Silicon Metal (Blender 5.3.1) — delivered as a <strong>98 KB WebP</strong> (<code>-92.1%</code> vs lossless PNG, SSIM <code>0.9975</code>).</em></p>

</div>

`brender` sends packed Blender scenes to a GPU render service. Render a batch of
frames, or open an interactive session to run Python, preview changes and save a
new scene. One native binary provides the CLI, the Model Context Protocol (MCP)
server, a local SQLite render server (`brender up`, `brender server`,
`brender admin`), the Metal host (`brender host`), and the worker
(`brender worker`). The CLI and MCP server share the same configuration and
HTTP client.

## Highlights

- **One 18.7 MB static-friendly binary** — CLI, MCP stdio server, local SQLite server (`brender up` / `server` / `admin`), Apple Silicon Metal host (`brender host`), GPU worker (`brender worker`), and live fleet monitor (`brender ps --watch`).
- **Native AI-agent MCP loop** — 6 compact tools (`4,022` schema chars), built-in empty Cycles starter scene (`scene="blank"`), inline previews, and atomic `download_to` saving in a single call.
- **84–99.5% less data over the wire** — user-selectable `png` (opaque-alpha stripped), `jpg` (metadata stripped), `webp` (pure-Rust lossy/alpha VP8), and `exr`, plus FastCDC content-defined chunked scene uploads and transparent Zstd compression.
- **Built for spend & GPU safety** — atomic integer spend reservations before paid launches, fail-closed GPU verification (never silently falls back to CPU), sandboxed Blender execution (macOS Seatbelt + locked APFS clone / unprivileged Linux worker), and strict secret redaction.
- **Zero `unsafe` Rust** — Edition 2024, `#![forbid(unsafe_code)]`, REUSE 3.3 compliant (AGPL-3.0-or-later server & CLI, MIT client/protocol/MCP libraries, process-isolated GPL-3.0-or-later Blender runner), `cargo-deny` audited.

## Quick start

You need Rust with rustup, an API key, and either a local server started with
`brender up` or a remote service that supports
[Client HTTP v1](docs/protocol-boundaries.md). See the
[protocol test vectors](contracts/v4/README.md) for the wire contract.

### Build and connect

From the repository root, build the binary and put it on your shell's path.
Replace the example service address and key file with yours. Use HTTPS outside
loopback and a regular, private key file (mode 0600 on Unix).

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
brender init --api-url https://render.example.org --key-file ./api.key
brender pools
brender doctor
```

`brender init` writes a private `brender.toml` and prints an MCP configuration.
The default file is `~/.config/brender/brender.toml` or
`$XDG_CONFIG_HOME/brender/brender.toml`. Set `BRENDER_CONFIG` to use another file.
Use `brender doctor --offline` to check configuration without contacting the service.

Use `brender ps` to see hosts, pools, workers and active jobs or sessions.
Run `brender ps --watch` for live updates, or add `--json` or `--compact` for NDJSON.

### Run a local server

Bootstrap a ready-to-use local SQLite server with a Metal pool, default project
and private key files in one command:

```sh
brender up --pool mac-1 --port 8680
```

Or run from an explicit settings TOML file and manage projects, keys, images,
limits and pause state with `brender admin`:

```sh
brender server --settings ./settings.toml --new
brender admin images use --pool mac-1
brender admin projects create demo --name Demo
brender admin keys create --host-pool mac-1 --save-to ./host.key
brender admin keys create --project demo --scopes render session --save-to ./client.key
brender admin status
```

Pass `--listen 127.0.0.1:8680` to `brender server` to bind loopback behind an
HTTPS reverse proxy.

### Run a Metal host

On Apple Silicon macOS, configure the service URL and a per-host key and
install Blender 5.3.1. `brender host run` discovers the bundled
process-isolated GPL-3.0-or-later [Blender runner](runtime/blender/)
automatically at `./runtime/blender` when run from the repository root or an
extracted release archive, or accepts `--runner <PATH>` to point elsewhere
(see the
[runner boundary decision](docs/adr/0003-gpl-runner-process-boundary.md)).
Run the first command in one terminal and use the others in a second terminal.

```sh
brender host run --pool mac-1
brender host pause --pool mac-1
brender host resume --pool mac-1
```

Pause and resume work offline. Pausing lets an active worker finish.
Use the same `--state-dir` outside `/Users` for all three commands if you
override the default cache location. Use `--blender-app` for a custom install.
The host prevents sleep during work. Add `--keep-awake` to include idle time.

The host launches `brender worker metal` automatically. Containers can run
`brender worker run` with `BRENDER_WORKER_ID`, `BRENDER_API_URL` and
`BRENDER_START_TOKEN`. Set `BRENDER_BLENDER_BIN` and `BRENDER_RUNNER_DIR`
to override the container paths.

### Choose a pool

Use `--on` with a preset, pool ID, provider, GPU, `provider/GPU` (such as
`gcp/l4`) or `provider/region/GPU`. Check `brender pools` for available names.
To define presets, edit `default_target` and add a `[targets]` table below the
service and key settings. Each preset accepts a string or an ordered array
of strings. Run `brender doctor` to see which pools match.

```toml
default_target = "draw"

[targets]
draw = ["mac-1", "gcp/l4"]
final = "pro6000"
```

`--on draw` tries the entries in order. If `mac-1` is offline, disabled or
missing its worker image, the client reports the skip and selects the matching
cloud pool. **Fallback can incur charges.** Use `--on mac-1` to pin that pool
or `--auto` to use the service's priority order. Presets cannot reference
other presets. If a selector is ambiguous, choose one of the reported pool IDs.

### Render a batch

Pack external assets into the scene first. This submits frames 1 through 24,
waits for completion and downloads verified frames. Use `--format` to choose
`png` (the default, lossless with opaque-alpha stripping), `jpg`, `webp`, or
`exr`.

```sh
brender submit scene.blend --frames 1-24 --format webp --on draw --wait --to ./frames
```

For both `brender submit` and `brender session start`, you can replace the
packed file path with a stored scene SHA-256 (64 lowercase hex digits).
A local file with that name takes precedence. Against local servers, scene
uploads automatically deduplicate and transfer only changed content-defined
chunks with Zstd compression, falling back automatically to whole-file upload
on servers without chunk endpoints. Compressible downloads and large JSON
replies use transparent Zstd encoding.

Omit both `--wait` and `--to` to return after submission. Use the printed job
ID as `$JOB` to manage the job. Choose the command you need.

```sh
brender status "$JOB"
brender wait "$JOB" --timeout 300
brender download "$JOB" --to ./frames
brender cancel "$JOB"
brender retry "$JOB"
```

A wait timeout leaves the job running. Cancellation keeps completed frames.
Retry requests unfinished frames with the original placement unless overridden.

### Work in a live session

Start a session from a packed scene, or pass `--blank` to open a built-in empty
Cycles scene without a local `.blend` file.

```sh
brender session start scene.blend --on draw --minutes 30
brender session start --blank --on draw --minutes 30
```

Use `brender session list` or `brender session status` without an ID to see
open sessions, their pools, states and costs. Set `$SESSION` to a session ID.
Use the latest generation from `status` for runs and saves (initially 1).
Add `--format png|jpg|webp` with `--render` to pick the preview image format.

```sh
brender session status "$SESSION"
brender session run "$SESSION" --generation 1 --code 'print(bpy.context.scene.name)' --render 1 --format webp --to ./preview
brender session save "$SESSION" --generation 1
brender session stop "$SESSION" --download-to ./final.blend
```

To recover a command result, use its printed command ID as `$COMMAND`. To
retrieve a confirmed save, use its SHA-256 as `$HASH`.

```sh
brender session result "$SESSION" "$COMMAND" --to ./recovered
brender scene download "$HASH" --to ./saved.blend
```

### Connect an MCP agent

The CLI handles interactive sessions and batch jobs (`submit`, `wait`,
`status`, `download`, `retry` and `cancel`). `brender mcp` exposes six
interactive tools — `pool_info`, `start_session`, `execute_blender_code`,
`session_status`, `save_session` and `stop_session`. Use `pool_info` to
discover available pools, configured presets and the default target. Pass
`scene="blank"` to `start_session` to open the built-in empty Cycles scene
without a local `.blend` file. On `execute_blender_code`, pass `format`
(`png`, `jpg` or `webp`) and `download_to` (with optional `overwrite`) to
inspect and save verified renders directly to disk.

Add the snippet from `brender init` to the agent's MCP configuration. With the
default config, use the example below. If `brender` is missing from the agent's
`PATH`, set `command` to the absolute binary path, such as `/path/to/brender`.

```json
{
  "mcpServers": {
    "brender": { "command": "brender", "args": ["mcp"] }
  }
}
```

`brender mcp` reserves stdout for JSON-RPC. Omit `--json`, `--compact` and
`--quiet`. Start with `pool_info` to check connectivity. **Closing the agent
can leave sessions billing.** Save your changes, call `stop_session` and check
`session_status` if the stop is uncertain.

### Exit codes

| Code | Meaning |
| ---: | --- |
| 0 | Done |
| 1 | Failed or refused |
| 2 | Unreachable, unavailable or timed out |
| 3 | Authentication, configuration or usage error |
| 5 | Outcome unknown |
| 130 | Interrupted |
| 143 | MCP terminated by SIGTERM on Unix |

For an unknown outcome, check the reported ID before retrying. Reuse the
same `--idempotency-key` for the same submission, retry or session start,
or the same `--id` for a session command.

## Client configuration

`BRENDER_API_URL` takes precedence over `BRENDER_URL`, then `api_url`.
Supply the key through `BRENDER_API_KEY`, then `BRENDER_API_KEY_FILE`, then
the configuration file. Choose either `api_key_file` or inline `api_key`.
Relative key paths in TOML resolve from the configuration file's directory.
Key file symlinks are rejected. Existing `default_pool` settings still work
as an alias for `default_target`. The file is optional when the environment
supplies both the service address and key.

## Requests and waits

Use one idempotency key per job submission, retry or session start. Reuse
it when repeating the same request after an uncertain outcome.
`ClientError::is_outcome_unknown` signals an uncertain mutation. Failed
reads keep their transport or decoding errors.

`BrenderApi::with_policy` shares the connection pool and scopes settings to
the returned handle. The deadline bounds an RPC across retries. Set it to
`None` for an open-ended call without automatic retries. Byte transfers
reset the idle timer on progress. Session, command and job waits use their
own overall budgets. On expiry, `WaitOutcome::StillRunning` carries the last
observed answer. Persistent transport or service failures return an error.
Pass a submitted command answer to `wait_for_command_until` to resume from
its cursor and verify identity, generation, sequence and kind.

`stop_and_reconcile` distinguishes a pending stop from a confirmed end.
After an end it allows at least 60 seconds to check command history.
`StopOutcome::EndedUnverified` preserves the terminal session if that check
fails. Only started runs after the last confirmed save count as lost changes.
Check warnings for incomplete saves and missing packed assets.

## Benchmarks

We compared the full single-binary Rust stack (server, Metal host, worker, CLI
and MCP) against a Python reference implementation on a 16-core Apple Silicon
Mac running macOS and Blender 5.3.1 with Metal. Paired timings show p50 / p95.
Cold starts and idle memory use 25 trials each.

### Full-stack runtime and latency

| Measure | Python reference | Rust | Change |
| --- | ---: | ---: | ---: |
| Runtime disk footprint | 251.9 MB (`.venv`) | **18.7 MB** (one binary) | 13.5× smaller |
| Cold `brender --help` | 174.9 / 529.8 ms | **6.8 / 7.6 ms** | 25.6× faster p50 |
| Cold `brender pools --json` | 195.8 / 539.2 ms | **6.6 / 7.7 ms** | 29.5× faster p50 |
| Cold `brender doctor --json` | 545.0 / 1,451.4 ms | **6.7 / 8.4 ms** | 81.2× faster p50 |
| Cold MCP `initialize` + `tools/list` | 387.0 / 977.9 ms | **8.9 / 16.4 ms** | 43.3× faster p50 |
| Idle non-Blender stack physical memory (`server` + `host` + `mcp`, p50) | 193.5 MB | **18.6 MB** | 10.4× less RAM |
| Active non-Blender stack physical memory (`+worker`, p50) | 231.7 MB | **35.8 MB** | 6.5× less RAM |
| Interactive mutation turn overhead (p50 / p95) | 42.4 / 525.3 ms | **4.4 / 7.2 ms** | 9.5× faster p50, 72.6× faster p95 |
| Interactive overall turn overhead (13 Metal commands) | 63.2 / 525.3 ms | **11.7 / 34.1 ms** | 5.4× faster p50, 15.4× faster p95 |
| 24-frame 720p lossless PNG batch download (4 parallel transfers) | 312.4 ms (30.6 MB, 98.0 MB/s) | **134.8 ms (26.3 MB, 195.1 MB/s)** | 2.3× faster, 14.1% smaller PNG |
| Compact MCP schema + instructions (tools array / full result) | 4,069 chars | **4,022 / 4,032 chars** | 47 / 37 fewer chars |

### Wire transfer and output format reductions

Measured over encrypted HTTPS between a Linux client and an Apple Silicon Metal
host:

| Workload | Baseline | Optimized | Wire reduction |
| --- | ---: | ---: | ---: |
| First upload of uncompressed 12.7 MB `.blend` (FastCDC + Zstd chunks) | 12.67 MB | **5.18 MB** | **59.2%** |
| Iterative edit upload of 12.7 MB `.blend` (FastCDC delta + Zstd) | 12.67 MB | **63.5 KB** | **99.5%** |
| Download of uncompressed 12.7 MB `.blend` (`Content-Encoding: zstd`) | 12.67 MB | **5.19 MB** | **59.1%** |
| 4-frame 720p batch render: `jpg` vs opaque-stripped `png` (SSIM 0.9979) | 4.96 MB | **796 KB** | **84.0%** |
| 4-frame 720p batch render: `webp` vs opaque-stripped `png` (SSIM 0.9975) | 4.96 MB | **392 KB** | **92.1%** |
| 720p interactive preview: `webp` vs `png` | 1.23 MB | **96.4 KB** | **92.2%** |
| 540p interactive preview: `webp` vs `png` | 736 KB | **50.4 KB** | **93.2%** |

Blender startup still accounts for most of the time to open a session (about
3.2 s warm or 7.7 s cold).

## Architecture

```mermaid
flowchart LR
    CLI["brender CLI"] --> API["Render Service (brender up / Cloud API)"]
    MCP["AI Agent (brender mcp)"] --> API
    API --> SQLite["State Store & Signed Blobs"]
    API --> Host["Metal Host / Cloud Workers"]
    Host --> Runner["Sandboxed Blender 5.3.1 (Runner JSONL v1)"]
```

One server schedules all pools in a deployment, whether the GPUs are on a
single Mac, a local network, or a mix of local and cloud hosts. It deduplicates
scenes by SHA-256 and reserves compute costs before launching paid workers.

Hosts start workers that supervise sandboxed Blender processes. Workers use
scoped tokens and signed URLs. If a requested GPU is unavailable, the worker
fails the render instead of silently switching to the CPU.

See the [system architecture](docs/architecture.md),
[wire protocols](docs/protocol-boundaries.md), and [changelog](CHANGELOG.md)
for component boundaries and release history.

## Contributing

Read the [contribution rules](AGENTS.md). With Git, Bash, rustup and pipx installed,
run these commands from the repository root to match CI. Make sure the Cargo
and pipx executable directories are on your `PATH`.

```sh
rustup show active-toolchain
cargo install --locked cargo-deny --version 0.22.3
pipx install reuse==6.3.0
scripts/check.sh
```

The script checks tracked paths, privacy, Rust source rules, formatting,
Clippy, workspace tests, licensing and dependency policy. Run
`scripts/test-privacy.sh` to test the privacy and path checks in isolation.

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
