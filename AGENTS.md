# Contributing to brender

These rules apply to all contributors and automated tools. Before changing
code, read the [architecture](docs/architecture.md), the
[wire specification](docs/protocol-boundaries.md) and the decisions on
[Rust hygiene](docs/adr/0001-zero-comment-and-rust-hygiene.md) and the
[Blender runner](docs/adr/0003-gpl-runner-process-boundary.md).
The architecture is authoritative if design notes disagree.

## Public-Only Repository Surface

**Only commit code, tests and documentation a public user or contributor needs.**
Never commit internal process docs, planning roadmaps, task logs, agent staffing
notes or test-run chronicles. Keep them, benchmark artifacts and scratch data
in gitignored `local/`. Never force-add anything from `local/`.

## Rust source rules

### Zero comments and documentation assignments

- Ban every Rust comment, including `//`, `/* ... */`, `///`, `//!` and
  `/** ... */`. This includes file headers and all examples, tests, build
  scripts, benches and workspace tools.
- Ban `#[doc = ...]`, `#![doc = ...]` and doc assignments inside
  `#[cfg_attr(..., doc = ...)]`, including nested `cfg_attr`.
  `cargo xtask check-no-comments` scans every `.rs` file using an Edition 2024
  lexer. String literals and metadata such as `#[doc(hidden)]` are allowed.
- Encode units, bounds and secrecy in domain types such as `Seconds`,
  `Milliseconds`, `NanoUsd`, `FrameNumber`, `Sha256` and `SecretToken`.
  Use enums or typestates for mutually exclusive states. Avoid boolean pairs
  and nullable fields that permit invalid combinations.
- Keep functions small, flat and descriptively named. Use `clap` attributes
  such as `#[arg(help = "...")]` for CLI help and `rmcp` attributes such as
  `#[tool(description = "...")]` for MCP tool descriptions.
- Put copyright and licensing metadata in `REUSE.toml` and `LICENSES/`.
  Record platform and protocol constraints in named regression tests and
  architecture decision records under `docs/adr/`.

### Zero unsafe code

Every crate must inherit `[workspace.lints]` via `[lints] workspace = true`.
Keep `unsafe_code = "forbid"` in `[workspace.lints.rust]`. Never bypass
`#![forbid(unsafe_code)]` with `#[allow(unsafe_code)]` or hidden FFI shims.
Use audited safe APIs such as `rustix` or `nix` for OS integration. If no
safe API supports an operation, stop and obtain an explicit owner-approved
architecture decision before writing any unsafe code.

### Required checks

Use Rust Edition 2024 with the pinned [toolchain](rust-toolchain.toml).
Run [scripts/check.sh](scripts/check.sh) from the repository root.
All crates must pass with zero warnings.

- Run `cargo fmt --all -- --check` and
  `cargo clippy --locked --workspace --all-targets -- -D warnings`.
- Deny Clippy's `pedantic`, `unwrap_used`, `expect_used`, `panic`, `todo`,
  `unimplemented`, `dbg_macro`, `cognitive_complexity`, `too_many_lines` and
  `indexing_slicing`. Limit functions to 60 lines as configured in
  [clippy.toml](clippy.toml). Use checked `.get(...)` or iterators.
- Allow `missing_errors_doc` and `missing_panics_doc` workspace-wide because
  their required Rust doc comments are banned. Keep public APIs visible.
- Pass the privacy and tracked path checks, `cargo xtask check-no-comments`,
  `cargo test --locked --workspace`, `reuse lint` (REUSE 3.3) and
  `cargo deny check` (dependency policy and advisories).
- No dead code, placeholder stubs or unused dependencies. Any lint exception
  requires explicit justification in pull request review.

## Testing rules

**Zero filler tests.** Every bug fix requires a focused regression test that
fails before the fix and passes afterward.

### Prohibited tests

1. Trivial getter, constructor or field checks, including tests of derived
   `Clone`, `PartialEq` or `Debug` unless verifying secret redaction.
2. Mirror tests that repeat production arithmetic instead of using independent
   examples and invariants.
3. Mock tests that only echo a configured value without checking the request,
   error handling, retry behavior or state transitions.
4. Smoke tests that only check `result.is_ok()` and ignore output, persisted
   state, file integrity, cleanup or exit semantics.
5. Coverage duplicates that change only cosmetic inputs.
6. Bare negative assertions such as `assert!(res.is_err())`. Assert the
   specific error variant, code or rejected field.
7. Unapproved `#[ignore]` attributes. Obtain explicit approval before ignoring a test.

### Required evidence

Each test must establish at least one of the following.

- **Invariant or boundary.** Check overflow, forced stop on every backend,
  the EC2 startup allowance or free pool eligibility at a spend limit.
- **Wire behavior.** Cover valid and invalid messages, strict requests,
  lenient answers, missing fields versus explicit `null`, rejected coercions,
  mutually exclusive fields, lease, epoch or generation mismatches and secret
  redaction across formatting, serialization and error messages.
- **Failure and cleanup.** Check unavailable stores, partial transfers without
  clobbering published files, bounded pipes and buffers under floods or invalid
  UTF-8, process-group reaping, timeouts, crashes and rollback.
- **Property and differential checks.** Use `proptest`, black-box HTTP contract
  tests or deterministic event replay. Compare decisions, writes, refusals and
  ledger totals for identical events, clocks and failure inputs.

## Safety, spending and licensing

- Persist an atomic spend reservation using checked integer arithmetic before
  every paid GPU launch.
- Report storage, network and provider failures explicitly. Never interpret a
  failed lookup as missing data, an idle worker or zero spend.
- Fail closed when the requested GPU is unavailable. Never silently fall back to CPU.
- Workers receive only scoped worker tokens (`brw_*`) and single-use signed
  URLs. Never give workers cloud IAM credentials.
- Use one state store and one blob store per deployment. Never split authority
  between local and cloud databases, including for hybrid pools.
- Set SQLite `PRAGMA secure_delete = ON` on every connection. Use snapshot
  reads, `BEGIN IMMEDIATE` writes, bounded busy timeouts, rollback on error and
  explicit `StoreUnavailable` errors. Keep blocking calls off async executors.
  Never enable WAL without verifying contention, checkpointing, crash recovery
  and secret scrubbing in `-wal` files.
- Only the GPL-3.0-or-later runner under `runtime/blender/` may import `bpy`.
  All Rust crates are independently written (`AGPL-3.0-or-later` for server,
  core, cloud, worker, capture, host, and CLI crates; `MIT` for protocol,
  client, MCP, and `xtask` crates) and must communicate with Blender strictly
  across the process and socket boundary.

## Privacy, Git identity and review

- Never include private names, cloud project IDs, bucket names, personal home
  paths, company names, customer names or private project names in tracked
  files, commit messages, branch names, pull requests, issues or CI logs.
- Both author and committer on every commit, including merges, must be
  `szha215 <22164048+szha215@users.noreply.github.com>`.
  No `Co-Authored-By` or `Generated with` lines.
- Use a branch and pull request for every change. Require a passing
  `scripts/check.sh`, independent cold review and green GitHub CI on the exact
  reviewed commit before merging. Never merge unreviewed code or force-push
  `main`.
