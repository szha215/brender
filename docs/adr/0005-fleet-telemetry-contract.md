# ADR 0005 — Read-only fleet telemetry

**Accepted**

## Context

The CLI and dashboards need a consistent view of machines and work across
pools. A local deployment reads SQLite through `brender-server-local`. A cloud
deployment reads its own authoritative store. Both expose the same projection
through [Client HTTP v1](../protocol-boundaries.md), so in-repository and
external dashboards need no database access or provider-specific code.

## Decision

Both GET routes require a bearer API key and accept read-only dashboard
credentials. Return only hosts and work visible to that credential. Never
include secrets, signed URLs, scene contents, pictures or command output,
even in labels, cursors or errors. Report lookup failures as errors.

- `GET /v1/fleet` returns a JSON `FleetSnapshot` with `observed_at`, fleet-wide
  `paused`, and `hosts` and `workers` arrays. Omitted arrays default to empty.
  Host rows describe pool, GPU, status and capacity. Worker rows identify the
  pool, optional host and active work, tagged by `kind` as `job` or `session`.
- `GET /v1/fleet/events` returns Server-Sent Events (`text/event-stream`).
  Each UTF-8 record ends with a blank line and fits in 1 MiB including framing.
  Its `data` is a JSON object tagged by `type`. An optional SSE `event` field
  repeats that type. Ignore comments, unknown event types and extra JSON fields.

| Type | Payload alongside `type` | Consumer action |
| --- | --- | --- |
| `snapshot` | Complete fleet snapshot | Replace both lists and pause state |
| `host_updated` | Complete host row | Insert or replace by `host_id` |
| `worker_updated` | Complete worker row | Insert or replace by `worker_id` |
| `heartbeat` | `observed_at` | Refresh stream freshness |

A fresh stream starts with a snapshot. Send another on removals or changes
to fleet-wide pause state. Send heartbeats during quiet periods before the
client's 60-second idle timeout.

```text
id: 42
event: heartbeat
data: {"type":"heartbeat","observed_at":"2026-01-01T00:00:00Z"}

```

Keep the last applied opaque SSE `id` and reconnect with `Last-Event-ID`.
Resume after that cursor or send a fresh snapshot when replay is unavailable.
The client leaves reconnection to the caller and sets no total stream deadline.
`brender ps --watch` emits one `{id, event}` object per line in JSON modes.

## Compatibility

An HTTP 404 on either route means telemetry is unavailable. The client returns
`NotFound`. `brender ps` exits with status 1 and suggests `brender pools` and
`brender session list`. Dashboards should show the same limitation instead of
displaying an empty fleet.
