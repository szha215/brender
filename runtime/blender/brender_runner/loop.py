# SPDX-License-Identifier: GPL-3.0-or-later
"""Says ready, then answers one request after the other."""

import os
import traceback
from typing import Any

from brender_runner import capture, frames, live, scene
from brender_runner.channel import Channel, RunnerError

PROTOCOL = 1
EXTENSIONS = {"PNG": ".png", "EXR": ".exr", "JPEG": ".jpeg"}


def serve(channel: Channel) -> None:
    """Returns after ``quit`` or when the socket closes."""
    runner = Runner()
    process = os.getpid()
    try:
        channel.send(
            {"event": "ready", "protocol": PROTOCOL, "blender_version": scene.blender_version()}
        )
        while True:
            request: dict[str, Any] = {}
            try:
                received = channel.receive()
                if received is None:
                    return
                request = received
                answer = {"id": request.get("id"), "ok": True, "result": runner.handle(request)}
            except RunnerError as error:
                answer = _failure(request, error)
            except Exception as error:
                traceback.print_exc()
                last_line = traceback.format_exception_only(error)[-1].strip()
                answer = _failure(request, RunnerError("internal_error", last_line))
            if os.getpid() != process:
                capture.flush()
                os._exit(int(not answer["ok"]))  # forked by a handler: one answers, not two
            channel.send(answer)
            if answer["ok"] and request.get("op") == "quit":
                return
    except ConnectionError:
        return


def _failure(request: dict[str, Any], error: RunnerError) -> dict[str, Any]:
    return {
        "id": request.get("id"),
        "ok": False,
        "error": {"code": error.code, "message": error.message, "details": error.details},
    }


class Runner:
    """What this Blender has done so far: it opens one scene, once, for a job or a session."""

    def __init__(self) -> None:
        self._open_tried = False
        self._session: scene.Session | None = None
        self._live_device: str | None = None  # set when a session is open

    def handle(self, request: dict[str, Any]) -> dict[str, Any]:
        _field(request, "id", int)
        operation = _field(request, "op", str)
        if operation == "open":
            return self._open(request)
        if operation == "render_frame":
            return self._render_frame(request)
        if operation == "open_live":
            return self._open_live(request)
        if operation == "run_code":
            return self._run_code(request)
        if operation == "render_preview":
            return self._render_preview(request)
        if operation == "save":
            return self._save(request)
        if operation == "quit":
            return {}
        raise RunnerError("bad_request", f"unknown op: {operation}", {"field": "op"})

    def _open(self, request: dict[str, Any]) -> dict[str, Any]:
        path, version, device = self._opening(request)
        picture = _picture(request)
        allow_scripts = _field(request, "allow_scripts", bool)
        self._try_open(version)
        self._session = scene.open_scene(
            path=path, device=device, allow_scripts=allow_scripts, **picture
        )
        return {"used": self._session.used()}

    def _open_live(self, request: dict[str, Any]) -> dict[str, Any]:
        path, version, device = self._opening(request)
        allow_scripts = _field(request, "allow_scripts", bool)
        self._try_open(version)
        scene.load(path, device, allow_scripts)
        self._live_device = device
        return {}

    def _opening(self, request: dict[str, Any]) -> tuple[str, str, str]:
        """The fields with which both open requests begin: scene, version and device."""
        if self._open_tried:
            raise RunnerError("bad_request", "this Blender already had an open request")
        if _field(request, "protocol", int) != PROTOCOL:
            raise _wrong("protocol")
        path = _path(request, "scene")
        version = _field(request, "blender_version", str)
        device = _field(request, "device", str)
        if device not in ("OPTIX", "METAL", "CPU"):
            raise _wrong("device")
        return path, version, device

    def _try_open(self, version: str) -> None:
        """All fields are good: from here on, this was the one open request of this Blender."""
        self._open_tried = True
        if version != scene.blender_version():
            raise RunnerError(
                "wrong_blender_version",
                f"the job pins Blender {version}, this is {scene.blender_version()}",
            )

    def _render_frame(self, request: dict[str, Any]) -> dict[str, Any]:
        if self._session is None:
            raise RunnerError("bad_request", "no scene is open")
        frame = _field(request, "frame", int)
        output = _output(request, EXTENSIONS[self._session.picture_format])
        return frames.render_frame(self._session, frame, output)

    def _run_code(self, request: dict[str, Any]) -> dict[str, Any]:
        self._live()
        return live.run_code(_field(request, "code", str))

    def _render_preview(self, request: dict[str, Any]) -> dict[str, Any]:
        device = self._live()
        frame = _field(request, "frame", int)
        picture = _picture(request)
        output = _output(request, EXTENSIONS[picture["picture_format"]])
        return live.render_preview(device, frame, output, **picture)

    def _save(self, request: dict[str, Any]) -> dict[str, Any]:
        self._live()
        return live.save(_output(request, ".blend"))

    def _live(self) -> str:
        """The device of the open session."""
        if self._live_device is None:
            raise RunnerError("bad_request", "no session is open")
        return self._live_device


def _picture(request: dict[str, Any]) -> dict[str, Any]:
    """The fields that say what the picture is to be."""
    resolution = _field(request, "resolution", list, type(None))
    if resolution is not None and [type(side) for side in resolution] != [int, int]:
        raise _wrong("resolution")
    samples = _field(request, "samples", int, type(None))
    camera = _field(request, "camera", str, type(None))
    picture_format = _field(request, "format", str)
    if picture_format not in EXTENSIONS:
        raise _wrong("format")
    return {
        "resolution": resolution,
        "samples": samples,
        "camera": camera,
        "picture_format": picture_format,
    }


def _output(request: dict[str, Any], extension: str) -> str:
    output = _path(request, "output")
    if not output.endswith(extension):
        raise _wrong("output")
    return output


def _field(request: dict[str, Any], name: str, *kinds: type) -> Any:
    # The exact type: JSON's true is not a number here, although Python's bool is an int.
    if name not in request or type(request[name]) not in kinds:
        raise _wrong(name)
    return request[name]


def _path(request: dict[str, Any], name: str) -> str:
    path: str = _field(request, name, str)
    if not os.path.isabs(path) or "\0" in path:
        raise _wrong(name)
    return path


def _wrong(name: str) -> RunnerError:
    return RunnerError("bad_request", f"missing or wrong field: {name}", {"field": name})
