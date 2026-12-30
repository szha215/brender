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

### Choose a pool

Use `--on` with a pool ID or a preset. To define a preset, edit the existing
`default_target` line and add a `[targets]` table to the config. Use selectors
from `brender pools` and keep the service and key settings above the table.

```toml
default_target = "draw"

[targets]
draw = ["mac-1", "gcp/l4"]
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

Set `$SESSION` to the returned ID. Use the latest generation from `status`
for runs and saves (initially 1).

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
