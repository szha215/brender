# CLI, Server, and Deployment Reference

Complete command-line, server administration, Metal host, cloud deployment,
configuration, and Rust client reference for `brender`. For a streamlined
installation and MCP walkthrough, see [agent-setup.md](agent-setup.md).

## Contents

- [Local server and admin](#local-server-and-admin)
- [Apple Silicon Metal host and workers](#apple-silicon-metal-host-and-workers)
- [Deploy to Google Cloud and AWS](#deploy-to-google-cloud-and-aws)
- [Pool selection and presets](#pool-selection-and-presets)
- [Render a batch](#render-a-batch)
- [Interactive sessions and scenes](#interactive-sessions-and-scenes)
- [Track and reconcile spend](#track-and-reconcile-spend)
- [Fleet monitoring](#fleet-monitoring)
- [Exit codes](#exit-codes)
- [Client configuration](#client-configuration)
- [Rust client requests and waits](#rust-client-requests-and-waits)

## Local server and admin

Bootstrap a ready-to-use local SQLite server with a Metal pool, default
project, and private key files in one command:

```sh
brender up --pool mac-1 --port 8680
```

Or run from an explicit settings TOML file and manage projects, keys, images,
limits, and pause state with `brender admin`:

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

## Apple Silicon Metal host and workers

On Apple Silicon macOS, configure the service URL and a per-host key and
install Blender 5.3.x (>=5.3.1, <5.4.0). `brender host run` discovers the bundled
process-isolated GPL-3.0-or-later [Blender runner](../runtime/blender/)
automatically alongside the binary (following symlinks to the real binary path)
or at `./runtime/blender` from the repository root, or accepts `--runner <PATH>`
to point elsewhere (see the
[runner boundary decision](adr/0003-gpl-runner-process-boundary.md)). Run the
first command in one terminal and use pause/resume in a second terminal:

```sh
brender host run --pool mac-1
brender host pause --pool mac-1
brender host resume --pool mac-1
```

For external pause automation (for example, pausing before local GPU workloads
or backups), pass `--pause-file <PATH>` to `brender host run`:

```sh
brender host run --pool mac-1 --pause-file "$HOME/.local/state/brender/local.pause"
```

- Pause and resume work offline. Pausing lets an active worker finish cleanly
  and stops accepting new work until resumed.
- `--pause-file` composes with `brender host pause` / `resume`: the host is
  paused while either the pool's local pause flag or the pause file is present,
  and `brender host resume` never modifies or removes the pause file.
- Keep the pause file in a user-owned private directory, use a regular file
  only (directories and symlinks are rejected at startup and fail closed to
  paused if they appear mid-run), and assign a single automation owner to create
  and remove it.
- Use the same `--state-dir` outside `/Users` for `run`, `pause`, and `resume`
  if you override the default cache location. Use `--blender-app` for a custom
  install.
- The host prevents sleep during work. Add `--keep-awake` to include idle time.
- The host launches `brender worker metal` automatically. Containers run the
  dedicated `brender-worker` binary (or `brender worker run`) with
  `BRENDER_WORKER_ID`, `BRENDER_API_URL`, and `BRENDER_START_TOKEN`. Set
  `BRENDER_BLENDER_BIN` and `BRENDER_RUNNER_DIR` to override container paths.

## Deploy to Google Cloud and AWS

Build the slim production container images for `linux/amd64` from the
repository root:

```sh
docker build -f deploy/api.Dockerfile -t brender-api:latest .
docker build -f deploy/worker.Dockerfile -t brender-worker:latest .
```

- **Cloud API image ([deploy/api.Dockerfile](../deploy/api.Dockerfile)):**
  packages the dedicated `brender-api` binary on
  `gcr.io/distroless/cc-debian13:nonroot`. Configure via `BRENDER_SERVER_*`
  environment variables or `--settings <FILE>`.
- **GPU worker image ([deploy/worker.Dockerfile](../deploy/worker.Dockerfile)):**
  packages the dedicated `brender-worker` binary alongside Blender 5.3.1 and
  the process-isolated GPL-3.0-or-later [runtime/blender/](../runtime/blender/)
  runner. Defaults to the `production` target (use `--target test` only for CPU
  test environments).
- **Google Cloud OpenTofu ([deploy/gcp/README.md](../deploy/gcp/README.md)):**
  provisions least-privilege IAM, a GCS blob bucket, a dedicated Firestore
  Native database with weekly backups and composite indexes, Artifact Registry,
  the Cloud Run API service, four Cloud Run GPU job slots per pool, Cloud
  Scheduler triggers for `/internal/tick` and optional `POST /internal/bill`
  (enabled when BigQuery billing export is configured), an optional BigQuery
  billing export view, and monthly budget alerts (`deploy/gcp/`).
- **AWS EC2 GPU worker AMIs ([deploy/aws/build.sh](../deploy/aws/build.sh)):**
  builds hardened Amazon Linux 2023 AMIs (`deploy/aws/`) with pinned NVIDIA
  open kernel drivers and container toolkit, IMDSv2 hop-limit and iptables
  metadata isolation (`brender-start`), `tmpfs` container metadata storage, and
  scoped IAM roles federated from GCP via Workload Identity OIDC.

## Pool selection and presets

Use `--on` with a preset, pool ID, provider, GPU, `provider/GPU` (such as
`gcp/l4`), or `provider/region/GPU`. Check `brender pools` for available names.
To define presets, set `default_target` and add a `[targets]` table to
`brender.toml`. Each preset accepts a string or an ordered array of strings.
Run `brender doctor` to verify which pools match.

```toml
default_target = "draw"

[targets]
draw = ["mac-1", "gcp/l4"]
final = "pro6000"
```

`--on draw` tries entries in order. If `mac-1` is offline, disabled, or missing
its worker image, the client reports the skip and selects the next matching
pool. **Fallback can incur charges.** Use `--on mac-1` to pin that pool or
`--auto` to use the service's priority order. Presets cannot reference other
presets. If a selector is ambiguous, choose one of the reported pool IDs.

## Render a batch

Pack external assets into the scene first. Use `--format` to choose `png` (the
default, lossless with adaptive filtering and opaque-alpha stripping), `jpg`
(lossless metadata stripping), `webp`, or `exr`:

```sh
brender submit scene.blend --frames 1-24 --format webp --on draw --wait --to ./frames
```

For both `brender submit` and `brender session start`, you can pass a stored
scene SHA-256 (64 lowercase hex digits) instead of a local file path. A local
file with that name takes precedence. Scene uploads automatically deduplicate
and transfer only changed FastCDC chunks with Zstd compression (falling back
automatically to whole-file upload on servers without chunk endpoints).
Compressible downloads and large JSON replies use transparent Zstd encoding.

Omit both `--wait` and `--to` to return immediately after submission, then use
the printed job ID as `$JOB`:

```sh
brender status "$JOB"
brender wait "$JOB" --timeout 300
brender download "$JOB" --to ./frames
brender cancel "$JOB"
brender retry "$JOB"
```

A wait timeout leaves the job running. Cancellation keeps completed frames.
Retry requests unfinished frames with the original placement unless overridden.

## Interactive sessions and scenes

Start a session from a packed scene, a stored scene SHA-256, or pass `--blank`
to open the built-in empty Cycles scene without a local `.blend` file:

```sh
brender session start scene.blend --on draw --minutes 30
brender session start --blank --on draw --minutes 30
```

Use `brender session list` or `brender session status` without an ID to see
open sessions, their pools, states, and estimated costs. Set `$SESSION` to a
session ID and pass the latest generation from `status` (initially `1`). Add
`--format png|jpg|webp` with `--render` to pick the preview image format (`webp`
requires a worker-protocol-4 server; `exr` is batch-only via
`brender submit --format exr`). Downloads written via `--to` or MCP
`download_to` are persisted atomically with mode `0600` on Unix (`chmod` if
sharing with another local process):

```sh
brender session status "$SESSION"
brender session run "$SESSION" --generation 1 --code 'print(bpy.context.scene.name)' --render 1 --format webp --to ./preview
brender session save "$SESSION" --generation 1
brender session stop "$SESSION" --download-to ./final.blend
```

To recover a command result, use its printed command ID as `$COMMAND`. To
retrieve a confirmed save, use its SHA-256 as `$HASH`:

```sh
brender session result "$SESSION" "$COMMAND" --to ./recovered
brender scene download "$HASH" --to ./saved.blend
```

## Track and reconcile spend

Inspect estimated ledger spend, raw ledger lines, or reconciled actual cloud
provider bills using `brender spend`:

```sh
brender spend
brender spend --from 2026-12-01 --to 2026-12-31 --by pool
brender spend --from 2026-12-01 --to 2026-12-31 --lines
brender spend --from 2026-12-01 --to 2026-12-31 --actual
```

- `--from YYYY-MM-DD` and `--to YYYY-MM-DD` bound the inclusive date range.
- `--by` groups estimated spend by `day` (default), `month`, `project`, `job`,
  `session`, `label`, `pool`, or `gpu`.
- `--lines` prints raw ledger entries and signed corrections.
- `--actual` compares the ledger against the synced provider billing export
  (requires an admin key; mutually exclusive with `--by` and `--lines`).

## Fleet monitoring

Use `brender ps` to inspect hosts, pools, workers, and active jobs or sessions.
Run `brender ps --watch` for live Server-Sent Events updates, or add `--json`
or `--compact` for NDJSON output.

## Exit codes

| Code | Meaning |
| ---: | --- |
| 0 | Done |
| 1 | Failed or refused |
| 2 | Unreachable, unavailable, or timed out |
| 3 | Authentication, configuration, or usage error |
| 5 | Outcome unknown |
| 130 | Interrupted |
| 143 | MCP terminated by SIGTERM on Unix |

For an unknown outcome (`5`), check the reported ID before retrying. Reuse the
same `--idempotency-key` for the same submission, retry, or session start, or
the same `--id` for a session command.

## Client configuration

- Precedence for service URL: `--api-url`, then `BRENDER_API_URL`, then
  `BRENDER_URL`, then a matched `[[projects]]` rule's `api_url`, then top-level
  `api_url` in `brender.toml`.
- Precedence for API key: `BRENDER_API_KEY`, then `BRENDER_API_KEY_FILE`, then
  a matched `[[projects]]` rule's `api_key_file`, then top-level `api_key_file`
  or inline `api_key` (never both).
- Relative key paths in TOML resolve from the configuration file's directory
  (never from the working directory or project directory). Key file symlinks
  are rejected. Use HTTPS outside loopback and mode `0600` on Unix.
- Default config path: `~/.config/brender/brender.toml` or
  `$XDG_CONFIG_HOME/brender/brender.toml`. Override with `BRENDER_CONFIG`.
- Existing `default_pool` settings still work as an alias for `default_target`.
  The config file is optional when environment variables supply both service
  address and key.
- `brender init` always emits the absolute path of the current `brender` binary
  in its MCP configuration snippet. When upgrading an existing install, run
  `which -a brender` to ensure no older binary takes precedence on `PATH`.

### Per-directory `[[projects]]` routing

Add `[[projects]]` entries to `brender.toml` to route client commands and
`brender mcp` by working directory:

```toml
api_url = "https://render.example.org"
api_key_file = "default.key"
default_target = "draw"

[targets]
draw = ["mac-1", "gcp/l4"]

[[projects]]
dir = "~/work/studio-a"
api_key_file = "studio-a.key"
default_target = "mac-1"
targets = { mac-1 = "mac-1" }
```

- `dir` must be an absolute path or `~/...` without `..`, symlinks at the
  configured leaf, or duplicate normalized roots. The longest matching
  canonical directory prefix wins.
- `api_key_file` is required in every `[[projects]]` rule (inline `api_key` is
  forbidden), and `brender.toml` must not be group- or world-writable when
  `[[projects]]` rules are present.
- `brender mcp` evaluates `[[projects]]` once from its startup working
  directory. `brender host run` and `brender admin` intentionally ignore
  `[[projects]]` so working directories never switch host or admin credentials.
- Repo-local `.brender.toml` files are intentionally unsupported so untrusted
  repositories cannot redirect keys or cloud spend.
- Rules that keep the global origin inherit omitted `default_target` and
  `[targets]` (replacing the whole `[targets]` map when `targets` is set).
  Rules that change `api_url` origin reset top-level presets and require an
  explicit `default_target` (including `"auto"`).
- Origin binding prevents credential leakage: overriding `--api-url` /
  `BRENDER_API_URL` to a different origin without also overriding the key is
  rejected, as is overriding only the key when a matched rule changed origin.
  Overriding both URL and key to a new origin clears the matched rule's presets.
- `brender doctor` reports `project rule #N` on the `config` check and MCP
  `pool_info` includes `"project_rule": N` (or `null`) without exposing raw
  paths or key material.

## Rust client requests and waits

- Use one idempotency key per job submission, retry, or session start, and
  reuse it when repeating the same request after an uncertain outcome.
  `ClientError::is_outcome_unknown` signals an uncertain mutation; failed reads
  keep their transport or decoding errors.
- `BrenderApi::with_policy` shares the connection pool and scopes settings to
  the returned handle. The deadline bounds an RPC across retries; set it to
  `None` for an open-ended call without automatic retries. Byte transfers reset
  the idle timer on progress.
- Session, command, and job waits use their own overall budgets. On expiry,
  `WaitOutcome::StillRunning` carries the last observed answer; persistent
  transport or service failures return an error. Pass a submitted command
  answer to `wait_for_command_until` to resume from its cursor and verify
  identity, generation, sequence, and kind.
- `stop_and_reconcile` distinguishes a pending stop from a confirmed end. After
  an end it allows at least 60 seconds to check command history.
  `StopOutcome::EndedUnverified` preserves the terminal session if that check
  fails. Only started runs after the last confirmed save count as lost changes.
  Check warnings for incomplete saves and missing packed assets.
