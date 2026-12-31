import json
import os
import random
import socket
import struct
import sys
import time
import zlib
from pathlib import Path

mode, probe, *args = sys.argv[1:]
assert args[:6] == ["--background", "--factory-startup", "--disable-autoexec",
                    "--offline-mode", "--python-exit-code", "1"]
assert args[-2:] == ["--", "3"]
assert os.getpid() == os.getpgrp()
assert not any(k.startswith("BRENDER_") for k in os.environ)
assert os.stat(os.environ["HOME"]).st_mode & 0o777 == 0o700
if mode == "environment":
    assert os.environ["WRAPPER_SENTINEL"] == "present"
    assert "USER" not in os.environ
if "CHECK_EMPTY_GROUPS" in os.environ:
    assert os.getgroups() == []
channel = socket.socket(fileno=3)


def send(value):
    channel.sendall(json.dumps(value).encode() + b"\n")


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def render(frame, width, height):
    rng = random.Random(frame)
    image = b"".join(b"\0" + rng.randbytes(width * 3) for _ in range(height))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"tEXt", b"hidden\0untrusted")
            + chunk(b"IDAT", zlib.compress(image, 0))
            + chunk(b"IEND", b""))


def render_jpeg(width, height):
    com = b"\xff\xfe\x00\x0eBlender:File"
    sof = b"\xff\xc0\x00\x0b\x08" + struct.pack(">HH", height, width) + b"\x01\x01\x11\x00"
    sos = b"\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\x2a"
    return b"\xff\xd8" + com + sof + sos + b"\xff\xd9"


reported_version = {
    "version": "5.3.0",
    "version_532": "5.3.2",
    "version_540": "5.4.0",
}.get(mode, "5.3.1")


def used(size, fmt="PNG"):
    return dict(resolution=size, samples=4, camera="Camera", format=fmt,
                blender_version=reported_version, engine="CYCLES", device="CPU" if mode == "cpu" else "METAL",
                device_names=["GPU"], test_only_cpu=mode == "flag", color_mode="RGB", color_depth="8")


if mode == "oversize":
    channel.sendall(b" " * (1 << 20) + b"\n")
    sys.exit()
if mode == "flood":
    os.write(2, b"\xff" * 200000 + b"\n")
    os.write(1, b"\n".join([b"x" * 3000] * 210) + b"\nlast\n")
send(dict(event="ready", protocol=1, blender_version=reported_version))
opened_format = "PNG"
for line in channel.makefile("rb"):
    req = json.loads(line)
    op, ident = req["op"], req["id"]
    result = {}
    if mode == "hang":
        if not os.fork():
            time.sleep(0.7)
            Path(probe).write_text("survived")
            os._exit(0)
        Path(probe).write_text("forked")
        time.sleep(30)
    if mode == "bad_error":
        send(dict(id=ident, ok=False, error=dict(code="bad-code", message="brw_hidden")))
        continue
    if mode in ("quit_crash", "markers") and op == "quit":
        os._exit(2)
    if op in ("open", "open_live"):
        if mode == "wrong_engine_open":
            send(dict(id=ident, ok=False, error=dict(code="wrong_engine", message="界" * 1500)))
            continue
        if mode in ("cpu", "flag"):
            os.write(2, b"device check brw_hidden\n")
        scene = Path(req["scene"]).read_bytes()
        assert scene in (b"BLENDER-initial", b"BLENDER-saved")
        if mode == "reopen" and scene == b"BLENDER-saved":
            os._exit(2)
        assert (
            req["device"] == "METAL"
            and req["protocol"] == 1
            and req["blender_version"] == reported_version
        )
        if op == "open":
            opened_format = req.get("format", "PNG")
            result = dict(used=used([16, 16], opened_format))
    elif op == "run_code":
        if req["code"] == "sleep":
            time.sleep(30)
        if req["code"] == "fail":
            send(dict(id=ident, ok=False, error=dict(code="code_failed", message="brw_hidden",
                      details=dict(output="before failure", traceback="trace https://hidden.invalid/secret"))))
            continue
        if req["code"] == "crash":
            os._exit(2)
        result = dict(output=scene.decode() if req["code"] == "read" else "printed")
    elif op in ("render_frame", "render_preview"):
        if mode == "refuse_render":
            send(dict(id=ident, ok=False, error=dict(code="render_failed", message="could not write https://secret.example/x")))
            continue
        if mode == "refuse_auth":
            send(dict(id=ident, ok=False, error=dict(code="authorization", message="Bearer topsecret")))
            continue
        if mode == "wrong_engine":
            send(dict(id=ident, ok=False, error=dict(code="wrong_engine", message="scene uses BLENDER_EEVEE_NEXT " + "界" * 1500)))
            continue
        if mode == "lease":
            time.sleep(30)
        frame = req["frame"]
        if mode == "preview_crash" and frame == 2:
            os._exit(2)
        size = [16, 16] if op == "render_frame" else [512, {1: 200, 2: 201, 3: 420}[frame]]
        fmt = opened_format if op == "render_frame" else req.get("format", "PNG")
        image = render_jpeg(*size) if fmt == "JPEG" else render(frame, *size)
        Path(req["output"]).write_bytes(image)
        result = dict(frame=frame, seconds=0.01, bytes=len(image), used=used(size, fmt),
                      parts=dict(prepare_ms=2, sampling_ms=3, save_ms=1))
        if mode == "markers":
            result["used"]["camera"] = f"Camera-{frame}"
    elif op == "save":
        data = b"BLENDER-saved"
        Path(req["output"]).write_bytes(data)
        result = dict(bytes=len(data), not_packed=[], count=0)
    send(dict(id=ident + int(mode == "wrong_id"), ok=True, result=result))
    if op == "quit":
        break
