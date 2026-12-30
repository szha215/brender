# brender

`brender` is a headless Blender GPU render queue and interactive session engine.
Its command-line interface and Model Context Protocol (MCP) server share one
workflow. Open a scene, edit it in a live Blender session, inspect previews,
then save the scene and submit its frames for batch rendering.

The project is in development. This checkout contains the Rust client,
protocol types, workspace tooling and [wire protocol test vectors](contracts/v4/README.md).
It does not yet include a runnable render service.

## Client configuration

`brender_client::ClientConfig::load()` reads the file named by `BRENDER_CONFIG`.
By default it looks for `brender/brender.toml` under `XDG_CONFIG_HOME` or
`~/.config`. The file is optional when the environment supplies both the
service address and key.

```toml
api_url = "http://127.0.0.1:8680"
api_key_file = "api.key"
default_target = "draw"

[targets]
draw = ["mac-1", "gcp/l4"]
final = ["gcp/pro6000"]
```

`BRENDER_API_URL` takes precedence over `BRENDER_URL`, then `api_url`.
Supply the key through `BRENDER_API_KEY`, then `BRENDER_API_KEY_FILE`, then
the configuration file. Choose either `api_key_file` or inline `api_key`.
Relative key paths in TOML resolve from the configuration file's directory.
Use a regular file with mode 0600 on Unix. Key file symlinks are rejected.
Use HTTPS outside loopback. Existing `default_pool` settings still work as
an alias for `default_target`.

Call `ClientConfig::resolve_target` with the result of `BrenderApi::list_pools`.
Presets can contain pool selectors and cannot reference other presets.
The client validates the whole preset, selects the first usable entry and
reports which entries it skipped. In the example, `draw` can select a paid cloud
pool if `mac-1` is disabled, offline or missing an image. Passing an exact
pool ID directly preserves that choice. An inferred filter pins the GPU
checked during selection. An ambiguous shorthand returns matching pool IDs.
Online `doctor` checks the default and all presets.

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

## Benchmarks

Verified results will be published here once measured on the Rust release
binary, alongside the hardware, Blender version and workload used.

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
