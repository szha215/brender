# ADR 0004 — Strict wire deserialization

**Accepted**

## Context

Job, session and retry requests share four top-level placement fields.
Serde does not support combining `flatten` with `deny_unknown_fields`.
A misspelled filter could change which pool runs paid work.

## Decision

`placed_request!` emits the fields directly into each strict request and
checks that a pool and filters never coexist. `checked_struct!` derives a
private deserializer from the same field list and runs cross-field checks
before returning the public type. This keeps omission, null and default
rules on the fields and prevents callers from skipping validation at the
wire boundary. Answers remain open to additional fields.

## Verification

`placed_requests_reject_unknown_fields_despite_shared_placement` checks all
three request shapes against an otherwise valid payload with a typo.
