# brender

`brender` is a headless Blender GPU render queue and interactive session engine.
Its command-line interface and Model Context Protocol (MCP) server share one
workflow. Open a scene, edit it in a live Blender session, inspect previews,
then save the scene and submit its frames for batch rendering.

The project is in development. This checkout contains the Rust workspace
tooling and [wire protocol test vectors](contracts/v4/README.md).
It does not yet include a runnable render service.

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
