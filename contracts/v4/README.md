# Wire Protocol v4 conformance vectors

These JSON files define examples for the four interfaces in the
[wire specification](../../docs/protocol-boundaries.md). Each file groups
named cases into `positive` and `negative` arrays.

| File | What it exercises |
| --- | --- |
| [Client HTTP v1](client_v1_fixtures.json) | Scene uploads, job settings, session commands, previews and query parameters |
| [Host HTTP v1](host_v1_fixtures.json) | Pool polling, taking orders, completion and disconnect |
| [Worker HTTP v4](worker_v4_fixtures.json) | Registration, leases, claims, command generations and picture transfers |
| [Runner JSONL v1](runner_v1_fixtures.json) | Startup events, request and answer pairs, line lengths and GPU validation |

[manifest.json](manifest.json) pins the interface versions, Blender version,
runner SHA-256 digests, transport constants and MCP tool inventory. The compact
schema character count includes server instructions and the JSON tool array
in `list_tools()` order with null fields omitted.

## HTTP cases

Decode `body` as the named `model`. For accepted messages check decoded values
and any fields listed in `normalized`. For rejected messages check both the
`error` category and the `loc` path. An empty path identifies a model-level
error. Use `secret_fields` to test redaction in direct and nested diagnostics,
including errors raised by malformed input.

Two distinctions matter when replaying the vectors.

- Model validation can accept a positive protocol number even when the host
  poll or worker register route rejects it with `protocol_not_served`.
  Only worker protocol 4 is served.
- The positive `coerced_wait` case records a conversion from `"4"` to `4`.
  Strict Rust decoding must reject the string at `wait_seconds`. Keep this
  case as an explicit exception when checking the positive array.

## Runner cases

Read an `event` or pair each `request` with its `answer`. A well-formed error
reply is a positive case. For negative cases, check the specified failure,
including the distinction between a broken channel and a failed render.

For `line_bytes`, encode compact JSON and pad with ASCII spaces before the
final LF. Include the LF in the byte count. The GPU fallback vectors request
Metal and independently test a reported CPU device and a true
`used.test_only_cpu` flag. Either must fail.
