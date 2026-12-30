# Wire Protocol v4

The four interfaces are versioned independently. **Worker protocol 4 is the
only served worker version.** The `v1` in `/worker/v1/` identifies the HTTP
route family. It does not select the worker protocol.

| Interface | Transport or route prefix | Authentication |
| --- | --- | --- |
| Client HTTP v1 | `/v1/*` | Bearer API key |
| Host HTTP v1 | `/host/v1/pools/{pool_id}/*` | Per-host key |
| Worker HTTP v4 | `/worker/v1/*` | Start token for registration, then a scoped worker token |
| Runner JSONL v1 | Anonymous Unix socket pair | Local process channel with an untrusted peer |

Use HTTPS for HTTP connections. Plain HTTP is allowed only on loopback.
Networkless containers use the Unix socket relay at `/run/brender/api.sock`.
The [manifest](../contracts/v4/manifest.json) pins protocol constants and
runner file digests. The [conformance vectors](../contracts/v4/README.md)
cover accepted messages and specific failures.

## Client HTTP v1

The CLI and MCP server share the client. `BRENDER_API_KEY` takes precedence
over the configured key. Verify server health and authentication before using
a remote deployment.

Read-only dashboard credentials can fetch a snapshot with `GET /v1/fleet`
and follow Server-Sent Events with `GET /v1/fleet/events`. They cannot
access pictures. See the
[fleet telemetry contract](adr/0005-fleet-telemetry-contract.md) for event
types and cursor resumption.

Session previews use a `run` command with a `preview` field. The cumulative
inline picture limit per response is **614,400 decoded bytes**. Use signed
transfers for larger payloads.

## Host HTTP v1

Hosts send `POST /poll`, take orders at `/orders/{id}/take`, report completion
at `/orders/{id}/ended` and disconnect at `/disconnect`, all relative to the
pool prefix. Polls return immediately. Poll every 6 seconds while idle,
1.5 seconds when recently idle and 3 seconds while active.

The host advertises `worker_protocol` in the poll request. The server checks
it against the served versions before assigning work. An unsupported positive
version can pass model validation and still fail at the route with
`protocol_not_served`. The same check applies to worker registration.

## Worker HTTP v4

Register at `POST /worker/v1/register` using a start token of the form
`brt_<worker_id>_<secret>` and `protocol: 4`. The worker generates its secret
and uses `brw_<worker_id>_<secret>` for subsequent requests. Cloud Run can
also require a metadata JWT in `X-Brender-Worker-Identity`. Workers receive
no cloud IAM credentials.

- A `HeartbeatRequest` that reports `current_frame` must include a `lease`.
  Check the chunk index and epoch before accepting work against that lease.
- A `ClaimAnswer` contains exactly one of `chunk` and `end`.
- An `EndRequest` reports `scene_failed` if and only if it includes `report.failure`.
- Reject stale command generations. A `PictureIn` supplies either a stored
  `key` or both inline `data` and `md5`, never both forms.
- Send `FramePartsIn` in the `X-Brender-Frame-Parts` header.

## Runner JSONL v1

The supervisor and the Blender runner exchange newline-delimited JSON over
an anonymous `AF_UNIX` socket pair. The runner sends a `ready` event with the
protocol and Blender version. Validate both against the manifest.

Treat all input from Blender as untrusted. Limit each line to 1 MiB including
the final LF. Match each answer's `id` to its request. Error codes must fully
match `[a-z_]{1,40}`. A well-formed failure reply is a valid message.
Malformed replies, mismatched IDs and oversized lines are channel failures.
Enforce deadlines and reap the process group on failure.

Verify render settings even on a successful reply. A GPU request fails if
the runner reports `used.device` as `CPU` or sets `used.test_only_cpu` to true.

## Validation and redaction

- **Strict requests.** Reject unknown fields with `#[serde(deny_unknown_fields)]`.
  Distinguish missing fields from explicit `null`. Reject numeric strings for
  integer fields, including `NextCommandRequest.wait_seconds`.
- **Lenient answers.** Ignore unknown fields so a server can add information.
  Continue to validate known types, required fields and cross-field constraints.
- **Secrets.** Redact API keys, start and worker tokens, worker secrets,
  signed URLs, signed headers and inline picture data from `Debug`, `Display`,
  logs, diagnostic serialization and error messages. Apply redaction inside
  nested values and on deserialization failures. Send secrets only in their
  designated wire fields.

## Raw byte transfers

Signed non-zstd blob transfers stream raw scene and picture bytes without
automatic decompression, forwarding the exact signed upload headers.
Optional `Accept-Encoding: zstd` and `Content-Encoding: zstd` on compressible
blob downloads, large JSON responses, and FastCDC content-defined chunked
scene uploads (`/v1/scenes/chunks/*`) enforce strict bounded decompression
caps and verify the exact uncompressed size, MD5, and SHA-256 digests before
publishing. Publish downloads atomically without overwriting an existing
file. Failed or partial transfers must leave published files intact.
