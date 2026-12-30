# brender

`brender` sends packed Blender scenes to a GPU render service. Render a batch of
frames, or open an interactive session to run Python, preview changes and save a
new scene. One native binary provides the CLI and the Model Context Protocol
(MCP) server. Both use the same configuration and HTTP client.

## Quick start

You need Rust with rustup, a running service that supports
[Client HTTP v1](docs/protocol-boundaries.md) and an API key. This repository
includes the client and [protocol test vectors](contracts/v4/README.md).
The render service runs separately.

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

On Apple Silicon macOS, configure the service URL and a per-host key. Install
Blender 5.3.1 and supply the external GPL runner directory. Run the first
command in one terminal and use the others in a second terminal.

```sh
brender host run --pool mac-1 --runner ./runtime/blender/brender_runner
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
waits for completion and downloads verified frames.

```sh
brender submit scene.blend --frames 1-24 --on draw --wait --to ./frames
```

For both `brender submit` and `brender session start`, you can replace the
packed file path with a stored scene SHA-256 (64 lowercase hex digits).
A local file with that name takes precedence.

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

```sh
brender session start scene.blend --on draw --minutes 30
```

Use `brender session list` or `brender session status` without an ID to see
open sessions, their pools, states and costs. Set `$SESSION` to a session ID.
Use the latest generation from `status` for runs and saves (initially 1).

```sh
brender session status "$SESSION"
brender session run "$SESSION" --generation 1 --code 'print(bpy.context.scene.name)' --render 1 --to ./preview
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
discover available pools, configured presets and the default target.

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

We compared the compiled Rust CLI and MCP binary with the Python reference
on a 16-core Apple Silicon Mac running macOS and Blender 5.3.1 with Metal.
Paired timings show p50 / p95. Cold starts and idle memory use 25 samples each.

| Measure | Python reference | Rust | Change |
| --- | ---: | ---: | ---: |
| CLI + MCP disk space | 251.9 MB (`.venv`) | **12.7 MB** (one binary) | 19.9× smaller |
| Cold `brender --help` | 174.9 / 529.8 ms | **6.4 / 7.6 ms** | 27.5× faster p50 |
| Cold `brender doctor --json` | 545.0 / 1,451.4 ms | **96.5 / 108.5 ms** | 5.6× faster p50 |
| Cold MCP `initialize` + `tools/list` | 387.0 / 977.9 ms | **101.9 / 113.9 ms** | 3.8× faster p50 |
| Idle MCP physical memory (p50) | 71.3 MB | **13.5 MB** | 5.3× less RAM |
| Active MCP turn overhead (15 Metal calls) | 63.2 / 525.3 ms | **11.2 / 30.1 ms** | 5.6× faster p50, 17.5× faster p95 |
| Large 3-frame signed-URL preview overhead | 281.1 ms | **30.1 ms** | 9.4× faster |
| 24-frame download (30.6 MB, 4 parallel transfers) | 312.4 ms (98.0 MB/s) | **239.9 ms (127.6 MB/s)** | 1.3× throughput |
| Compact MCP schema + instructions (tools array / full result) | 4,069 chars | **3,966 / 3,976 chars** | 103 / 93 fewer chars |

Local host and Blender startup account for most of the time to open a
session (about 3.0 s warm or 7.4 s cold).

## Architecture

One server schedules all pools in a deployment, whether the GPUs are on a
single Mac, a local network, or a mix of local and cloud hosts. It deduplicates
scenes by SHA-256 and reserves compute costs before launching paid workers.

Hosts start workers that supervise sandboxed Blender processes. Workers use
scoped tokens and signed URLs. If a requested GPU is unavailable, the worker
fails the render instead of silently switching to the CPU.

See the [system architecture](docs/architecture.md) and
[wire protocols](docs/protocol-boundaries.md) for the component boundaries.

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
| Process-isolated Blender runner (only code allowed to import `bpy`) | `runtime/blender/` | `GPL-3.0-or-later` |

See [REUSE.toml](REUSE.toml) for per-path SPDX annotations and the
[runner boundary decision](docs/adr/0003-gpl-runner-process-boundary.md) for
the process-isolation boundary between the AGPL-3.0-or-later Rust supervisor
and the GPL-3.0-or-later Blender runner.
