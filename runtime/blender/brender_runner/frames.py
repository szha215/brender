# SPDX-License-Identifier: GPL-3.0-or-later
"""Rendering one frame into one file."""

import contextlib
import os
import re
import time
from collections.abc import Iterator
from typing import Any

import bpy

from brender_runner import devices
from brender_runner.channel import RunnerError
from brender_runner.scene import Session, check_caches, check_files, check_one_scene, check_scripts

# Status lines of Blender 5.3.1. A sample line has only memory and time before its last part: an
# object's name, which can be any text, comes after "Synchronizing object".
_SAMPLE = re.compile(r"(?:Rendered \d+/\d+ Tiles, )?Sample (\d+)/\d+$")
_BEFORE_SAMPLE = ("Mem: ", "Remaining: ")
_SAVING = re.compile(r"^Time: .*\(Saving: ([0-9:.]+)\)")


def render_frame(session: Session, frame: int, output: str) -> dict[str, Any]:
    """The file is valid only if this returns: after any error it is deleted."""
    _delete(output)
    try:
        seconds, used, parts = _render(session, frame, output)
        if not os.path.isfile(output) or os.path.getsize(output) == 0:
            raise RunnerError("no_image", "Blender reports success, but there is no picture")
        return {
            "frame": frame,
            "seconds": round(seconds, 3),
            "bytes": os.path.getsize(output),
            "used": used,
            "parts": parts,
        }
    except BaseException:
        _delete(output)
        raise


def _render(
    session: Session, frame: int, output: str
) -> tuple[float, dict[str, Any], dict[str, int]]:
    scene = session.scene
    started = time.monotonic()
    try:
        scene.frame_set(frame)
    except (ValueError, OverflowError) as error:
        raise RunnerError("bad_request", f"wrong frame: {error}", {"field": "frame"}) from error
    if scene.frame_current != frame:
        raise RunnerError("bad_request", "frame is out of Blender's range", {"field": "frame"})
    # A frame change runs scene scripts: force the device and pin only now.
    devices.select(session.device)
    session.pin()
    check_caches(scene)  # before the render: a refused frame costs none
    scene.render.filepath = output
    with _measured(started) as parts:
        used = _render_and_look(session, frame)
    seconds = time.monotonic() - started
    # A driver is only evaluated when something needs it, so this can be new after any frame.
    check_scripts()
    check_files()
    return seconds, used, parts


@contextlib.contextmanager
def _measured(started: float) -> Iterator[dict[str, int]]:
    """Where the time of the render inside goes, filled in at its end, from Blender's status lines.

    Whatever goes wrong here, the frame is delivered without parts.
    """
    parts: dict[str, int] = {}
    marks: dict[str, float] = {}

    def mark(line: str, *_: Any) -> None:  # Blender only prints what a handler raises
        *before, last = line.split(" | ")
        sample = _SAMPLE.match(last)
        if sample and all(part.startswith(_BEFORE_SAMPLE) for part in before):
            marks.setdefault("first_sample", time.monotonic())
            marks["renders"] = marks.get("renders", 0) + (sample[1] == "0")
        elif saving := _SAVING.search(line):
            seconds = 0.0
            for field in saving[1].split(":"):  # [hours:]minutes:seconds
                seconds = 60 * seconds + float(field)
            marks["saving"] = seconds

    with contextlib.suppress(Exception):
        bpy.app.handlers.render_stats.append(mark)
    try:
        yield parts
    finally:
        with contextlib.suppress(Exception):
            _detach(mark)
            parts.update(_parts(started, time.monotonic(), marks))


def _detach(mark: Any) -> None:
    """By identity: `list.remove` would ask the `__eq__` of the scene's own handlers."""
    handlers = bpy.app.handlers.render_stats
    for index in reversed(range(len(handlers))):
        if handlers[index] is mark:
            del handlers[index]


def _parts(started: float, ended: float, marks: dict[str, float]) -> dict[str, int]:
    """In milliseconds. What Blender did not tell is left out."""
    parts = {}
    if "saving" in marks:
        parts["save_ms"] = round(marks["saving"] * 1000)
    # Sampling begins once for each render and view layer. After a second beginning, where
    # preparing ends and rendering begins has no one answer.
    if "first_sample" in marks and marks["renders"] <= 1:
        sampling = ended - marks["first_sample"] - marks.get("saving", 0.0)
        parts["prepare_ms"] = round((marks["first_sample"] - started) * 1000)
        parts["sampling_ms"] = max(0, round(sampling * 1000))
    return parts


def _render_and_look(session: Session, frame: int) -> dict[str, Any]:
    """Render, check what the picture was made with, and return it as ``used``."""
    found: list[dict[str, Any] | RunnerError] = []

    def look(rendered: Any, *_: Any) -> None:
        if rendered != session.scene:
            return  # a scene script renders something else on the way
        try:
            # Blender takes the frame from the window's scene, which a script can switch.
            if rendered.frame_current != frame:
                raise RunnerError("render_failed", f"frame {rendered.frame_current} was rendered")
            session.check_pins("a scene script changed it while the frame rendered")
            check_one_scene(session.scene)
            found.append(session.used())
        except RunnerError as error:
            found.append(error)  # Blender would only print it

    # First in the list: the scene's own handlers may put back what they changed. The picture
    # is already rendered and written here, so later changes do not matter.
    bpy.app.handlers.render_post.insert(0, look)
    try:
        outcome = bpy.ops.render.render(write_still=True, scene=session.scene.name)
    except RuntimeError as error:
        raise RunnerError("render_failed", str(error).strip()) from error
    finally:
        with contextlib.suppress(ValueError):
            bpy.app.handlers.render_post.remove(look)
    if outcome != {"FINISHED"} or not found:
        raise RunnerError("render_failed", "Blender did not finish the render")
    if isinstance(found[0], RunnerError):
        raise found[0]
    return found[0]


def _delete(path: str) -> None:
    with contextlib.suppress(FileNotFoundError):
        os.remove(path)
