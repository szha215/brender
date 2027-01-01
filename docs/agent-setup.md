# Agent Setup Guide

Follow this guide to install `brender`, connect to a local Apple Silicon Metal
host or remote GPU render service, register the `brender mcp` stdio server, and
verify end-to-end readiness.

## 1. Prerequisites

- **Connecting to an existing remote service (Linux or macOS):** an HTTPS
  service URL and a private API key file (mode `0600` on Unix, regular file,
  not a symlink).
- **Running a local Apple Silicon Metal host (macOS):** Apple Silicon Mac with
  Blender 5.3.x (>=5.3.1, <5.4.0) installed at `/Applications/Blender.app` (or pass
  `--blender-app <PATH>`).
- **Building from source (optional):** Rust toolchain matching
  [rust-toolchain.toml](../rust-toolchain.toml) installed via `rustup`.

## 2. Install `brender`

### Option A: Download a prebuilt release archive (recommended)

Download the archive for your platform (`aarch64-apple-darwin` or
`x86_64-unknown-linux-gnu`) and `SHA256SUMS.txt` from
[GitHub Releases](https://github.com/szha215/brender/releases), verify the
checksum, and extract it:

```sh
# macOS (Apple Silicon)
TARGET=aarch64-apple-darwin
# Linux (x86_64): TARGET=x86_64-unknown-linux-gnu

TAG=$(curl -fsSL https://api.github.com/repos/szha215/brender/releases/latest | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n1)
ARCHIVE="brender-${TAG}-${TARGET}.tar.gz"
BASE="https://github.com/szha215/brender/releases/download/${TAG}"

curl -fSLO "${BASE}/${ARCHIVE}"
curl -fSLO "${BASE}/SHA256SUMS.txt"

# Verify SHA-256 (macOS: shasum -a 256 -c; Linux: sha256sum -c)
grep " ${ARCHIVE}$" SHA256SUMS.txt | shasum -a 256 -c -

mkdir -p "$HOME/.local/opt/brender"
tar -xzf "${ARCHIVE}" -C "$HOME/.local/opt/brender" --strip-components=1
export PATH="$HOME/.local/opt/brender:$PATH"
```

Add `export PATH="$HOME/.local/opt/brender:$PATH"` to your shell profile and
check the installed binary (if upgrading from an older install, run
`which -a brender` to confirm no stale binary shadows it earlier on `PATH`):

```sh
which -a brender
brender --version
```

Keeping `brender` alongside the extracted `runtime/blender/` directory lets
`brender host run` discover the bundled GPL-3.0-or-later Blender runner
automatically, including when invoked through a symlink such as
`$HOME/.local/bin/brender -> $HOME/.local/opt/brender/brender` (or pass
`--runner "$HOME/.local/opt/brender/runtime/blender"` / `BRENDER_RUNNER_DIR`).

### Option B: Build from source

```sh
git clone https://github.com/szha215/brender.git
cd brender
cargo build --release
export PATH="$PWD/target/release:$PATH"
brender --version
```

## 3. Connect to a service (or start one locally)

### Mode A: Connect to an existing remote service

Store the API key in a private non-symlink file (`chmod 0600`), then run
`brender init`:

```sh
mkdir -p "$HOME/.config/brender"
chmod 700 "$HOME/.config/brender"
chmod 600 "$HOME/.config/brender/api.key"

brender init \
  --api-url https://render.example.org \
  --key-file "$HOME/.config/brender/api.key"
```

`brender init` writes `~/.config/brender/brender.toml` (or
`$XDG_CONFIG_HOME/brender/brender.toml`; set `BRENDER_CONFIG` to override) and
prints a ready-to-paste MCP configuration snippet whose `command` is always the
absolute path to the current `brender` binary.

### Mode B: Bootstrap a local Apple Silicon Metal server and host

On an Apple Silicon Mac, start the local SQLite server in one terminal (it
creates `settings.toml`, `state.sqlite3`, `blobs/`, `host.key`, and
`client.key`, and prints the exact host and client commands):

```sh
brender up --pool mac-1 --port 8680
```

In a second terminal, run the printed `brender host run --pool mac-1` command
(with `BRENDER_API_URL` and `BRENDER_API_KEY_FILE` set to the printed
`host.key`; `./runtime/blender` is discovered automatically alongside the
binary or from the repository root, or pass `--runner <PATH>`):

```sh
BRENDER_API_URL=http://127.0.0.1:8680 \
BRENDER_API_KEY_FILE=<PATH_TO_HOST_KEY> \
  brender host run --pool mac-1
```

Then run `brender init --api-url http://127.0.0.1:8680 --key-file <PATH_TO_CLIENT_KEY>`
using the printed `client.key` path.

## 4. Configure target presets (optional)

Edit `~/.config/brender/brender.toml` to define default and named target
presets:

```toml
default_target = "draw"

[targets]
draw = ["mac-1", "gcp/l4"]
final = "pro6000"
```

- Ordered arrays try each pool in order and report skips if an earlier pool is
  offline or disabled.
- **Fallback from a local pool to a cloud pool can incur cloud charges.** Pin a
  specific pool with `--on mac-1` (CLI) or `pool="mac-1"` (MCP) when you want
  to forbid cloud fallback.

To route different local workspaces to different API keys, servers, or presets,
add `[[projects]]` rules to `~/.config/brender/brender.toml`:

```toml
[[projects]]
dir = "~/work/studio-a"
api_key_file = "studio-a.key"
default_target = "mac-1"
```

- Rules match the longest canonical directory prefix of the process working
  directory (evaluated once at startup for `brender mcp`).
- Repo-local `.brender.toml` files are intentionally unsupported so untrusted
  repositories cannot redirect credentials or cloud targets.
- See [Client configuration](cli-reference.md#client-configuration) for origin
  binding, target inheritance, and environment override precedence.

## 5. Register the MCP server

Add `brender mcp` to your AI client's MCP configuration. `brender init` always
emits the absolute path to the current binary (for example
`$HOME/.local/opt/brender/brender` or `$PWD/target/release/brender`) so MCP
clients launch the exact binary even without your shell `PATH`:

```json
{
  "mcpServers": {
    "brender": {
      "command": "/absolute/path/to/brender",
      "args": ["mcp"]
    }
  }
}
```

- `brender mcp` reserves `stdout` strictly for JSON-RPC. Do not pass `--json`,
  `--compact`, or `--quiet`.
- To point MCP at a non-default config file, add
  `"env": { "BRENDER_CONFIG": "/path/to/brender.toml" }` to the server entry.

## 6. Agent workflow with the 6 MCP tools

`brender mcp` exposes six tools sharing the CLI's configuration and HTTP
client:

| Tool | Purpose |
| --- | --- |
| `pool_info` | Discover available pools, configured presets, default target, server `worker_protocols`, and active `project_rule` |
| `start_session` | Start an interactive Blender 5.3.x (>=5.3.1, <5.4.0) GPU session from a packed `.blend`, saved SHA-256, or `scene="blank"`; ends with a compact JSON status line |
| `execute_blender_code` | Run Blender Python (`bpy`) inside the live session; returns optional Cycles previews (`format`: `png`, `jpg`, or `webp` on v4 servers; `exr` is batch-only via `brender submit --format exr`; `picture=false` to skip; `frames` for multi-frame checks; `download_to` + `overwrite` to save verified files atomically with mode `0600` on Unix) |
| `session_status` | Inspect active session state, generation, pool, `worker_protocol`, and estimated spend (with a trailing compact JSON line) |
| `save_session` | Persist a durable scene checkpoint and return its content-addressed SHA-256 |
| `stop_session` | End the session and release the GPU |

Both `start_session` and `session_status` (when given a `session_id` without
`command_id`) end with a single-line compact JSON summary containing `session`,
`pool`, `state`, `generation`, `worker_protocol`, timer/cost fields, and
`commands_since_save`.
When `download_to` writes a preview or saved `.blend` on Unix, it persists the
file atomically with mode `0600`; run `chmod` if another local process or user
needs read access.

Recommended session discipline for agents:

1. Call `pool_info` first to verify connectivity and inspect available pools.
2. Start from `scene="blank"` when building procedurally, or pack external
   textures/assets into a `.blend` file before passing a local path.
3. Call `save_session` after meaningful milestones. After a Blender runner
   crash or command timeout, the surviving worker reopens the last saved scene
   in a new generation; full worker loss requires starting a new session from a
   saved scene SHA-256, while ordinary Python exceptions return the redacted
   error without restarting.
4. **Always call `stop_session` when done.** Closing an agent chat without
   stopping a cloud session can leave the remote GPU billing until its lease
   expires. If a stop outcome is uncertain, confirm with `session_status`.
5. For multi-frame final renders after look-dev is approved, hand off the saved
   scene SHA-256 to the CLI:

```sh
brender submit <SAVED_SHA256> --frames 1-24 --format webp --on final --wait --to ./frames
```

## 7. Verification checklist

Run these core commands after installation to confirm everything is ready:

```sh
brender --version
brender doctor --json
brender pools
brender session list
```

If your server enables fleet telemetry (`/v1/fleet`), you can optionally verify
live host and worker status with:

```sh
brender ps
```

Use `brender doctor --offline --json` to validate configuration files and key
permissions without contacting a remote server. For full CLI commands, server
administration, cloud deployment, host pause automation, and spend
reconciliation, see [cli-reference.md](cli-reference.md).
