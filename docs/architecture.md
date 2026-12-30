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
| Hybrid or cloud | A single cloud API with shared state and object storage | Local, LAN and cloud pools use the cloud API directly. No local scheduler manages the same pools. |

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
| `brender-cli` | Parse commands and format text or JSON output. Delegate domain decisions to the shared client and server. |
| `brender-mcp` | Expose pool discovery and session start, execution, status, save and stop over MCP stdio. Use the client in process. |
| `brender-client` | Authenticate, enforce HTTPS outside loopback, bound retries and deadlines, preserve idempotency keys, stream uploads and resume four-way parallel downloads without overwriting published frames. |
| `brender-protocol` | Define wire types, validate messages, redact secrets and check compatibility with the [test vectors](../contracts/v4/README.md). |
| `brender-core` | Compute deterministic routing, frame chunks, leases, cleanup and ledger transitions without I/O. |
| `brender-server-local` | Serve HTTP, persist state and blobs, and wake waiting tasks after state changes. |
| `brender-host` | Poll for orders, start workers under an exclusive lock and verify PID, process group, start time and arguments before reaping an orphan. Keep active Macs awake and require explicit opt-in for idle wake locks. |
| `brender-worker` | Supervise render and session processes, validate results, asynchronously repack PNGs with lossless opaque-alpha stripping, encode pure-Rust WebP and losslessly strip JPEG metadata up to 7680 × 4320, and transfer output using scoped credentials. |
| `brender-capture` | Capture bounded process output under supervisor control and isolate late writes from subsequent commands. |
| `xtask` | Enforce the [Rust source rules](adr/0001-zero-comment-and-rust-hygiene.md) across the workspace. |

The CLI and MCP server share Client HTTP v1. Hosts poll over Host HTTP v1,
and workers register and claim work over Worker HTTP v4. Only the worker
supervisor talks to the runner over Runner JSONL v1. The [wire specification](protocol-boundaries.md)
defines how each peer authenticates and validates messages.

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
