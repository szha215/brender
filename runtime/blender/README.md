# Blender runner (`GPL-3.0-or-later`)

This directory contains the process-isolated Python runner executed inside
Blender's embedded interpreter. It is the only code in this repository that
imports `bpy`, so it is licensed under `GPL-3.0-or-later`
([LICENSE](LICENSE)).

All Rust crates outside `runtime/blender/` are independently written — the
server, core, cloud, worker, capture, host, and unified CLI crates plus
deployment files use [AGPL-3.0-or-later](../../LICENSES/AGPL-3.0-or-later.txt),
while the protocol, client, MCP, and `xtask` crates plus contracts, scripts,
and documentation use [MIT](../../LICENSES/MIT.txt). The supervisor communicates
with this runner strictly across an anonymous Unix socket pair using
[Runner JSONL v1](../../docs/protocol-boundaries.md). See
[REUSE.toml](../../REUSE.toml) and the
[runner boundary decision](../../docs/adr/0003-gpl-runner-process-boundary.md)
for details.

The exact SHA-256 digests of the 11 Python files below are pinned in the
[protocol manifest](../../contracts/v4/manifest.json):

- `start.py` and `brender_runner/__main__.py`: entry points invoked by Blender.
- `brender_runner/loop.py` and `channel.py`: Runner JSONL v1 request loop and
  framed socket channel.
- `brender_runner/scene.py`, `devices.py`, and `frames.py`: scene loading,
  pinned Cycles settings, GPU verification, and batch frame rendering.
- `brender_runner/live.py` and `capture.py`: interactive session execution,
  preview rendering, saving, and bounded output capture.
- `brender_runner/warm_metal.py`: Metal shader cache warm-up helper for Apple
  Silicon hosts.
