# brender-capture

Start the helper from the supervisor, outside the Blender sandbox. Give each
command a fresh pipe. Only the write end goes to the command.

```rust
let capture = CaptureSession::spawn(helper, Stdio::inherit())?;
let status = Command::new(program)
    .stdout(capture.writer()?)
    .stderr(capture.writer()?)
    .status()?;
let output = capture.finish()?;
```

While the command runs, the helper waits for slow stdout readers and forwards
every byte. A broken stdout pipe leaves capture running. The helper retains
at most 240,004 bytes, marks truncated text and keeps the last 60,000 Unicode
scalars.

`finish` consumes the session and returns the byte count, lossy UTF-8 text and
truncation flag. It interrupts a stalled stdout write. From that point on,
the helper skips output that would block and drains late writes until all
writers close. A background thread then reaps the helper. Dropping an
unfinished session stops and reaps the helper immediately.

## Standalone invocation

`brender-capture --control-socket <path> [kept-bytes]` reads stdin and
forwards to stdout. The byte limit defaults to 240,004 and must be between
1 and 240,004 inclusive. Usage errors exit with status 2 and runtime errors
with status 1.

The supervisor binds a Unix stream socket in a private directory, starts the
helper in its own process group, verifies the connecting PID and removes the
socket path. It shuts down the write half to signal completion. The helper
drains immediately available input for up to 500 ms, sends the total byte
count as a big-endian unsigned 64-bit integer followed by the retained bytes,
then closes the connection. Read the report to EOF before calling
`decode_report`.
