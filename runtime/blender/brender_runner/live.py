# SPDX-License-Identifier: GPL-3.0-or-later
"""A live session: run code, render a preview that changes nothing, and save."""

import contextlib
import os
import signal
import sys
import traceback
import types
from collections.abc import Iterator
from typing import Any

import bpy
import numpy

from brender_runner import capture, frames
from brender_runner.channel import RunnerError
from brender_runner.scene import (
    LISTED_FILES_LIMIT,
    animation_of,
    default_to_gpu_denoise,
    outside_files,
    prepare,
)

TRACEBACK_CHARACTERS = 16_000
NOT_RUN = (
    "the code did NOT run: the session has too many programs to start another command ({}). "
    "A save still works, a preview would end the session: save, stop, and start a new "
    "session from that save."
)
# Something that a preview puts back: its owner, its name and the value.
Kept = tuple[Any, str, Any]


def run_code(code: str) -> dict[str, Any]:
    """Run it as ``__main__`` with new variables. What it changes in Blender stays."""
    folder = os.getcwd()
    main = sys.modules["__main__"]
    module = types.ModuleType("__main__")
    module.__dict__["bpy"] = bpy
    failure: tuple[str, str] | None = None
    runner = os.getpid()
    status: object = None  # of a child that the code forked
    try:
        with capture.printed() as printed, _composites_on_cpu():
            sys.modules["__main__"] = module
            try:
                exec(compile(code, "<command>", "exec", dont_inherit=True), module.__dict__)  # noqa: S102
            except BaseException as error:  # also sys.exit(): the runner must go on
                # Without the first entry, which is this function.
                trace = error.__traceback__ and error.__traceback__.tb_next
                text = "".join(traceback.format_exception(type(error), error, trace))
                text = text.encode("utf-8", "backslashreplace").decode("utf-8")
                failure = type(error).__name__, text[-TRACEBACK_CHARACTERS:]
                status = error.code if isinstance(error, SystemExit) else 1
            finally:
                # A child that the code forked must end here: it shares the link to the reader.
                if os.getpid() != runner:
                    capture.flush()  # os._exit() drops what Python and C still hold
                    note = failure[1] if failure and failure[0] != "SystemExit" else ""
                    if status is not None and not isinstance(status, int):
                        note = f"{status}\n"  # sys.exit("text")
                    with contextlib.suppress(OSError):
                        os.write(2, note.encode("utf-8", "backslashreplace"))
                    os._exit(status & 0xFF if isinstance(status, int) else int(status is not None))
                signal.alarm(0)  # else it goes off later, in the middle of something else
                sys.modules["__main__"] = main
                os.chdir(folder)
    except capture.NotStarted as error:
        # The supervisor shows the traceback of a failed command, not its message.
        why = NOT_RUN.format(error)
        raise RunnerError("code_failed", why, {"output": "", "traceback": why}) from error
    if failure:
        name, text = failure
        raise RunnerError(
            "code_failed", f"the code raised {name}", {"output": printed.text, "traceback": text}
        )
    return {"output": printed.text}


@contextlib.contextmanager
def _composites_on_cpu() -> Iterator[None]:
    """Composite on the CPU in renders that code starts: on the GPU, Blender ends without graphics.

    Only while a render runs, so what the code reads, sets and saves is the scene's own.
    """
    moved: set[int] = set()

    def pin(*_: object) -> None:
        for scene in bpy.data.scenes:
            if scene.render.compositor_device == "GPU":
                scene.render.compositor_device = "CPU"
                moved.add(scene.session_uid)

    def unpin(*_: object) -> None:
        for scene in bpy.data.scenes:
            if scene.session_uid in moved:
                scene.render.compositor_device = "GPU"
        moved.clear()

    handlers = bpy.app.handlers
    hooks = [(handlers.render_init, pin), (handlers.render_complete, unpin)]
    hooks.append((handlers.render_cancel, unpin))
    for hook, function in hooks:
        # persistent: the code can open a file and then render it. Put back before the other
        # handlers run, so that a save in one of them holds the scene's value.
        hook.insert(0 if function is unpin else len(hook), handlers.persistent(function))
    try:
        yield
    finally:
        for hook, function in hooks:
            with contextlib.suppress(ValueError):  # the code cleared the list
                hook.remove(function)
        unpin()  # after a render that ended without saying so


def render_preview(
    device: str,
    frame: int,
    output: str,
    *,
    resolution: list[int] | None,
    samples: int | None,
    camera: str | None,
    picture_format: str,
) -> dict[str, Any]:
    """A frame of the scene as it is now. Afterwards the scene is as it was before."""
    _delete(output)  # also when a check fails before the render
    scene = bpy.context.scene
    window = bpy.context.window
    marker_cameras = [marker.camera for marker in scene.timeline_markers]
    try:
        session = prepare(
            scene,
            device=device,
            resolution=resolution,
            samples=samples,
            camera=camera,
            picture_format=picture_format,
        )
        # A render in Blender 4.5 dropped the pixels of every image that is not built in. 5.3
        # kept them on the CPU; the refusal stays until that is proven on a GPU too.
        lost = [
            image
            for image in _pack_pixels()
            if image.source not in ("GENERATED", "MOVIE")
            and not image.packed_file
            # A tiled image with a generated tile is built in too.
            and not (image.source == "TILED" and any(t.is_generated_tile for t in image.tiles))
        ]
        if lost:
            raise RunnerError("render_failed", _would_lose(lost))
        image = scene.render.image_settings
        # The order matters: the format, one of the pins, decides what the next three can be.
        settings = [(owner, name) for owner, name, _ in session.pins]
        settings += [(scene.render.ffmpeg, "format")]
        settings += [(image, "color_mode"), (image, "color_depth")]
        settings += [(image.linear_colorspace_settings, "name")]
        settings += [(scene.render, "filepath"), (scene, "camera")]
        kept: list[Kept] = [(window, "scene", scene), (window, "view_layer", window.view_layer)]
        for owner, name in settings:
            value = getattr(owner, name)
            # A choice that no longer exists reads as "" and cannot be written back.
            if value != "" or name == "filepath":
                kept.append((owner, name, value))
        current = scene.frame_current, scene.frame_subframe
        muted = {key: node.mute for key, node in _file_outputs()}
        curves = [curve for _, curve in animation_of(session.pins)]
        kept += [(curve, "mute", curve.mute) for curve in curves]
        defaulted = False
        failed = ""
        try:
            for curve in curves:
                curve.mute = True
            defaulted = default_to_gpu_denoise(scene)
            return frames.render_frame(session, frame, output)
        except Exception as error:
            failed = f"; and the render failed: {error}"
            raise
        finally:
            # Before the scene goes back, so that its handlers do not see our value. Not "set back
            # to False": that would count as said by the scene from then on.
            if defaulted:
                with contextlib.suppress(Exception):  # a script can remove the scene
                    scene.cycles.property_unset("denoising_use_gpu")
            changed = _restore(scene, kept, marker_cameras, muted, current)
            if changed:
                _delete(output)
                raise RunnerError(
                    "not_restored",
                    f"the preview could not put back: {', '.join(changed)}{failed}",
                    {"changed": changed},
                )
    finally:
        _put_back(_markers(scene, marker_cameras))


def _would_lose(lost: list[Any]) -> str:
    """Why there is no preview, and what the code can do about each image."""

    def named(images: list[Any]) -> str:
        return ", ".join(sorted(f"image '{image.name}'" for image in images))

    message = f"a render could throw away the changed pixels of: {named(lost)}."
    apart = [image for image in lost if image.library or image.source == "SEQUENCE"]
    if len(apart) < len(lost):
        which = "the other images" if apart else "these images"
        message += f" Save each of {which} to its file from the code, then preview again."
    # pack() of any other kind can lose the pixels without a word.
    if any(i.is_float and i.source == "FILE" and not i.library for i in lost):
        message += (
            " A float image that is one file, not linked, does not come back the same that way: "
            "call its pack(), then set its colorspace_settings.name to 'Linear Rec.709' and, "
            "if its alpha_mode is 'STRAIGHT', to 'PREMUL'."
        )
    if apart:
        message += (
            f" The painted pixels of {named(apart)} cannot be saved from the session; the code "
            "can write them to a file of their own with image.save(filepath=..., save_copy=True), "
            "then drop them here with image.reload() and use the new file as an image of its own."
        )
    return message


def save(output: str) -> dict[str, Any]:
    """Pack what can be packed and write a copy. The open file keeps its path."""
    try:
        _delete(output)  # so that it is there afterwards only if this save wrote it
        unpacked = {_unsaved(image) for image in _pack_pixels()}
        # It reports a file that it cannot pack as an error, after packing the others.
        with contextlib.suppress(RuntimeError):
            bpy.ops.file.pack_all()
        try:
            # Relative paths stay as they are: the copy is moved next to the open file.
            bpy.ops.wm.save_as_mainfile(
                filepath=output, copy=True, check_existing=False, relative_remap=False
            )
        except RuntimeError:
            # Blender renames a whole file into place, or leaves nothing. It also raises for a
            # report about a saved file, as when the file packs itself and one file is missing.
            if not os.path.isfile(output):
                raise
        size = os.path.getsize(output)
    except (RuntimeError, OSError) as error:
        raise RunnerError("save_failed", str(error).strip()) from error
    outside = sorted(unpacked) + sorted(outside_files() - unpacked)
    return {"bytes": size, "not_packed": outside[:LISTED_FILES_LIMIT], "count": len(outside)}


def _restore(
    scene: Any,
    kept: list[Kept],
    marker_cameras: list[Any],
    muted: dict[tuple[int, str], bool],
    current: tuple[int, float],
) -> list[str]:
    """Put each thing back on its own, and name those that are different all the same."""

    def things() -> list[Kept]:
        # File Outputs first: Blender 4.5 could crash if one that a script rebuilt was set right
        # after the active scene. A script may have added one, which pinning muted as well.
        outputs = [(n, "mute", muted.get(key, False)) for key, n in _file_outputs()]
        return outputs + kept + _markers(scene, marker_cameras)

    _put_back(things())
    # The handlers of the scene run here and see the real settings. What they or an animation
    # then set is put back once more.
    with contextlib.suppress(Exception):
        scene.frame_set(current[0], subframe=current[1])
    _put_back(things())
    changed = {f"{type(o).__name__}.{name}" for o, name, v in things() if not _is(o, name, v)}
    if (scene.frame_current, scene.frame_subframe) != current:
        changed.add("frame")
    return sorted(changed)


def _put_back(things: list[Kept]) -> None:
    for owner, name, value in things:
        # Only what differs: every write makes Blender update what hangs on it. A script of the
        # scene can remove what was there: the others must still go back.
        if not _is(owner, name, value):
            with contextlib.suppress(Exception):
                setattr(owner, name, value)


def _is(owner: Any, name: str, value: Any) -> bool:
    try:
        return bool(getattr(owner, name) == value)
    except Exception:  # what is gone is not as it was
        return False


def _markers(scene: Any, cameras: list[Any]) -> list[Kept]:
    return [
        (m, "camera", camera) for m, camera in zip(scene.timeline_markers, cameras, strict=False)
    ]


def _pack_pixels() -> list[Any]:
    """Pack the images whose pixels code made or changed: Blender would not save those.

    Only an image that reads the same afterwards counts as packed. Some kinds are not even tried,
    because a try changes them: float pixels in a colour space are converted once more when they
    are read, and ``pack()`` of a tiled image can drop tiles. Returns all other changed images.
    """
    unpacked = []
    for image in bpy.data.images:
        if not image.is_dirty or image.source == "VIEWER":
            continue
        one_file = not image.library and image.source in ("GENERATED", "FILE")
        same_kind = not image.is_float or image.colorspace_settings.is_data
        if not (one_file and same_kind and _pack_the_same(image)):
            unpacked.append(image)
    return unpacked


def _pack_the_same(image: Any) -> bool:
    """Pack, and read the pixels again from what was packed. If they differ, put them back.

    The image is then changed as before, and renders keep it, because it now has a packed file.
    """
    painted = _pixels(image)
    with contextlib.suppress(RuntimeError):
        image.pack()
    if image.is_dirty:
        return False  # nothing was packed: what is in memory is the only copy
    image.buffers_free()
    packed = _pixels(image)
    # Bytes must be the same. A file of half floats rounds the 32-bit floats that are in memory.
    if image.is_float and painted.shape == packed.shape:
        same = numpy.allclose(painted, packed, rtol=1e-3, atol=1e-6)
    else:
        same = numpy.array_equal(painted, packed)
    if same:
        return True
    image.pixels.foreach_set(painted)
    return False


def _pixels(image: Any) -> Any:
    pixels = numpy.empty(len(image.pixels), dtype=numpy.float32)
    image.pixels.foreach_get(pixels)
    return pixels


def _unsaved(image: Any) -> str:
    """The name of a changed image whose new pixels are not saved, and what would help."""
    # Code can paint transparency into a picture that has no channel for it. A linked, tiled or
    # float image is named for another reason.
    tried = not image.library and image.source in ("GENERATED", "FILE") and not image.is_float
    flat = tried and image.depth in (8, 24)
    hint = " (no alpha channel: make it with alpha=True)" if flat else ""
    return f"image '{image.name}'{hint}"


def _delete(path: str) -> None:
    with contextlib.suppress(FileNotFoundError):
        os.remove(path)


def _file_outputs() -> list[tuple[tuple[int, str], Any]]:
    """The File Output nodes, which pinning mutes. By name: a script can rebuild them."""
    return [
        ((tree.as_pointer(), node.name), node)
        for tree in bpy.data.node_groups
        for node in tree.nodes
        if node.type == "OUTPUT_FILE"
    ]
