# System architecture

`brender` uses one scheduler for interactive Blender sessions and batch renders.
This document defines the system design. For the crates available in this
checkout, see the [workspace manifest](../Cargo.toml).

## One authority per deployment

Each deployment has one authoritative state store and one blob store. All
pools share the same job queue, scene index and spend ledger. A scene's
SHA-256 identifies its contents, so workers can reuse an uploaded scene.

| Deployment | Authority | Host registration |
| --- | --- | --- |
| Local or LAN | `brender-server-local` with SQLite and a local blob directory | All Macs register with the same server. LAN connections require HTTPS. |
| Hybrid or cloud | Single Cloud Run API (`brender-api`) backed by Firestore Native and GCS via `brender-cloud` | Local Metal hosts, LAN hosts, Cloud Run GPU jobs and AWS EC2 workers connect to the single cloud API directly. No local scheduler manages the same pools. |

The scheduler considers pools in configured priority order. Before starting a
paid GPU it must atomically check daily and monthly limits and persist a spend
reservation. The reserved time includes `time_limit + kind_allowance + forced_stop`
on every backend. EC2 adds `max(900, start_deadline)` seconds. Use checked
integer arithmetic and record signed ledger corrections. Free pools remain
eligible when paid capacity is exhausted.

A failed provider or storage lookup must surface as an error. Treating it as
an idle worker, missing scene or zero balance could duplicate work or spend.

## Cargo workspace responsibilities

| Crate | Responsibility |
| --- | --- |
| `brender-cli` | Parse commands (including `spend`, `admin`, `host`, `worker`, `server`, `up` and `mcp`) and format text or JSON output. Delegate domain decisions to the shared client and server. |
| `brender-mcp` | Expose pool discovery and session start, execution, status, save and stop over MCP stdio. Use the client in process. |
| `brender-client` | Authenticate, enforce HTTPS outside loopback, bound retries and deadlines, preserve idempotency keys, stream FastCDC chunked uploads and resume four-way parallel downloads without overwriting published frames. |
| `brender-protocol` | Define wire types, validate messages, redact secrets and check compatibility with the [test vectors](../contracts/v4/README.md). |
| `brender-core` | Compute deterministic routing, frame chunks, leases, cleanup, spend reconciliation and ledger transitions without I/O. |
| `brender-cloud` | Pure-Rust GCP and AWS cloud adapters: Firestore Native state store with direct wire codec and consolidated `batchGet` views, GCS signed URLs and bounded-concurrent chunked storage, Cloud Run Jobs and AWS EC2 worker launch plus concurrent multi-pool and slot inspections (SigV4 + Workload Identity OIDC), BigQuery billing export queries, and a shared pooled TLS/HTTP client. |
| `brender-server-local` | Serve Client, Host, Worker and internal HTTP routes, persist state and blobs against either SQLite + local disk or Firestore + GCS (`brender-cloud`), run local or multi-cloud tick reconciliation, wake waiting tasks, and provide the standalone lean `brender-api` container binary. |
| `brender-host` | Poll for orders, start workers under an exclusive lock and verify PID, process group, start time and arguments before reaping an orphan. Keep active Macs awake and require explicit opt-in for idle wake locks. |
| `brender-worker` | Supervise render and session processes, validate results, asynchronously repack PNGs with adaptive filtering and lossless opaque-alpha stripping, encode pure-Rust WebP, losslessly strip JPEG metadata up to 7680 × 4320, transfer output using scoped credentials, and provide the standalone lean `brender-worker` container binary. |
| `brender-capture` | Capture bounded process output under supervisor control and isolate late writes from subsequent commands. |
| `xtask` | Enforce the [Rust source rules](adr/0001-zero-comment-and-rust-hygiene.md) across the workspace. |

The CLI and MCP server share Client HTTP v1. Hosts poll over Host HTTP v1,
and workers register and claim work over Worker HTTP v4. Only the worker
supervisor talks to the runner over Runner JSONL v1. The [wire specification](protocol-boundaries.md)
defines how each peer authenticates and validates messages.

## Container binaries and cloud deployment

Workstations and Apple Silicon hosts use the unified `brender` binary from
`brender-cli`. Cloud containers ship two dedicated lean binaries to minimize
image size, cold start latency and runtime memory:

- **`brender-api`** (`crates/brender-server-local/src/bin/brender-api.rs`,
  built by [deploy/api.Dockerfile](../deploy/api.Dockerfile)) — runs the HTTP
  control plane on `gcr.io/distroless/cc-debian13:nonroot` without CLI, MCP,
  host, or worker code.
- **`brender-worker`** (`crates/brender-worker/src/main.rs`, built by
  [deploy/worker.Dockerfile](../deploy/worker.Dockerfile)) — runs the worker
  supervisor alongside Blender 5.3.1 and the process-isolated GPL-3.0-or-later
  runner under `runtime/blender/` (default `production` target; `test` target
  enables CPU-only test markers).

Infrastructure-as-code templates live under `deploy/`:

- **Google Cloud ([deploy/gcp/README.md](../deploy/gcp/README.md)):** Pinned
  OpenTofu configuration provisioning least-privilege IAM, GCS blob storage,
  dedicated Firestore Native with weekly backups and composite indexes,
  Artifact Registry, the Cloud Run API service, four Cloud Run GPU job slots
  per pool, Cloud Scheduler triggers for `/internal/tick` and optional
  `POST /internal/bill` (enabled when BigQuery billing export is configured),
  an optional BigQuery billing export view, and monthly budget alerts.
- **AWS EC2 ([deploy/aws/build.sh](../deploy/aws/build.sh)):** Hardened Amazon
  Linux 2023 GPU worker AMI builder (`deploy/aws/`) with pinned NVIDIA open
  kernel drivers and container toolkit, IMDSv2 hop-limit and iptables metadata
  isolation (`brender-start`), `tmpfs` container metadata storage, and scoped
  IAM roles federated via GCP Workload Identity OIDC.

## SQLite integrity

- Set `PRAGMA secure_delete = ON` on every connection.
- Use `BEGIN` for snapshot reads and `BEGIN IMMEDIATE` for writes. Roll back on error.
- Bound busy waits to 30 seconds for writers and 2 seconds for optional reads.
  Map lock, disk and corruption failures to `StoreUnavailable`.
- Run blocking database calls via `tokio::task::spawn_blocking`. Close the
  transaction before waiting for network I/O or notifications. Recheck durable
  state and authorization on wake. In-process notifications only reach one server instance.
- Keep WAL disabled until contention, checkpointing, crash recovery and secret
  removal from `-wal` files are verified. Secure deletion in the database alone
  does not guarantee removal of old pages from the write-ahead log.

## Worker isolation

Scene scripts run inside Blender. Treat the process and all its output as
untrusted. Start it with a clean environment, restrict file access to the
workspace and required runtime files, and refuse to run if the sandbox check
fails. Workers receive scoped tokens and single-use signed URLs, never cloud
IAM credentials.

- **Linux** containers run Blender as an unprivileged user. A Unix socket
  relay at `/run/brender/api.sock` gives networkless workers access to the API.
- **macOS** hosts use a locked APFS clone, read-only runner files, an isolated
  Metal cache and a deny-by-default Seatbelt profile. The supervisor starts
  the capture helper outside Blender's executable allowlist.

Validate the count, type and ownership of file descriptors before handoff.
Retain at most 60,000 characters of UTF-8 output in a 240,004-byte ring
buffer, mark truncation and cap the final drain at 0.5 seconds. Clean up child processes
and close descriptors even if Blender crashes.

## Blender runner

The [runner process boundary](adr/0003-gpl-runner-process-boundary.md) is
permanent. Only the GPL-3.0-or-later runner in `runtime/blender/brender_runner/`
imports `bpy`. The AGPL-3.0-or-later Rust supervisor communicates with it through
an anonymous Unix socket pair and limits each JSON line to 1 MiB.

Reject incompatible scene versions, missing assets or baked caches, and
changes to pinned render settings. Batch renders pin Cycles and disable
persistent data to prevent stale frames. Verify the reported GPU device
before accepting either a batch frame or a session preview.
