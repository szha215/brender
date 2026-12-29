# ADR 0003 — Blender runner process boundary

**Accepted**

## Context

The runner uses Blender's embedded Python interpreter to access `bpy`.
Scene scripts execute in that same process. A script can crash Blender,
produce malformed output or attempt to access files outside the workspace.

## Decision

Keep a permanent process boundary between Blender and the Rust supervisor.
Only the GPL-3.0-or-later package in `runtime/blender/brender_runner/` may
import `bpy`. All Rust crates are independently written (`AGPL-3.0-or-later`
for the server, core, cloud, worker, capture, host, and CLI crates; `MIT` for
the protocol, client, MCP, and `xtask` crates).

The supervisor communicates with the runner over an anonymous Unix socket
pair using [Runner JSONL v1](../protocol-boundaries.md). Treat every message
as untrusted and limit each line to 1 MiB including the newline.

The supervisor launches the `brender-capture` helper (`AGPL-3.0-or-later`).
Keep the helper outside the executable paths allowed to Blender by macOS
Seatbelt. If file descriptors cannot be passed safely, use the runner's
`capture.py` without widening sandbox permissions.

## Consequences

The supervisor owns timeouts, output limits and process cleanup. It validates
the runner's version, reply IDs and render settings before accepting results.
A Blender crash must leave the supervisor able to report failure and clean
up the job.
