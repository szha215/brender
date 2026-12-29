# ADR 0001 — Rust source and workspace hygiene

**Accepted**

## Context

A render queue must distinguish units, protect credentials and handle partial
failures. Types and tests make those requirements visible to the compiler and
reviewers. Platform constraints also need a durable explanation that can be
read independently of a particular function.

## Decision

- Ban comments in every `.rs` file, including doc comments, file headers and
  examples. Ban `#[doc = ...]`, `#![doc = ...]` and doc assignments inside
  nested `cfg_attr`. Enforce these rules with the Edition 2024 lexer in
  `cargo xtask check-no-comments`.
- Require every crate to inherit `unsafe_code = "forbid"` through
  `[lints] workspace = true`. Use safe OS wrappers. If they cannot support a
  required operation, stop for an explicit owner-approved architecture decision.
- Run rustfmt and Clippy with the [workspace lints](../../Cargo.toml) and
  `-D warnings`. Limit functions to 60 lines.
- Require tests to establish an invariant, wire behavior or failure path.
  The [contribution rules](../../AGENTS.md) prohibit filler tests.
- Use `REUSE.toml` and `LICENSES/` for licensing. Check REUSE 3.3 compliance
  with `reuse lint` and dependency policy with `cargo deny check`.

## Consequences

Use domain types for units and secrets, and enums for mutually exclusive
states. Put CLI help and MCP tool descriptions in attribute strings.
Give regression tests names that identify the behavior they protect.
Explain decisions about external systems in architecture decision records.
