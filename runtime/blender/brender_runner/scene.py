# SPDX-License-Identifier: GPL-3.0-or-later
"""Opening a scene, pinning what decides the picture, and the checks that protect it."""

import glob
import os
import re
from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import bpy

from brender_runner import devices
from brender_runner.channel import RunnerError

LISTED_FILES_LIMIT = 20
# Up to this many pixels the supervisor packs a job's PNG, so Blender need not. It has the same
# number (brender/worker/png.py).
PACKED_PIXELS = 7680 * 4320
# Not sounds (they cannot be seen), and not the folders of modifier caches. The last four are for
# the files of nodes: light profiles and shader scripts.
FILE_TYPES = {
    "IMAGE",
    "LIBRARY",
    "FONT",
    "MOVIECLIP",
    "VOLUME",
    "CACHEFILE",
    "MATERIAL",
    "LIGHT",
    "WORLD",
    "NODETREE",
}
# A pinned setting: its owner, its name and the value.
Pin = tuple[Any, str, Any]


def blender_version() -> str:
    return "{}.{}.{}".format(*bpy.app.version)


@dataclass
class Session:
    """The open scene and what the job pins for it."""

    scene: Any
    device: str
    pins: list[Pin]
    picture_format: str

    def pin(self) -> None:
        """Set the pinned values. Blender clamps some without a word, so read them back."""
        for owner, name, value in self.pins:
            try:
                setattr(owner, name, value)
            except (TypeError, ValueError, OverflowError) as error:
                raise _refused(owner, name, value, str(error)) from error
        self.check_pins("Blender changed it")
        # Nobody collects the files of File Output nodes, and they would fill the memory. Looked up
        # each time, because a script can rebuild the nodes.
        for tree in bpy.data.node_groups:
            for node in tree.nodes:
                if node.type == "OUTPUT_FILE":
                    node.mute = True

    def check_pins(self, reason: str) -> None:
        for owner, name, value in self.pins:
            if getattr(owner, name) != value:
                raise _refused(owner, name, value, reason)

    def used(self) -> dict[str, Any]:
        """What Blender really has set."""
        render = self.scene.render
        image = render.image_settings
        formats = {"PNG": "PNG", "OPEN_EXR": "EXR", "OPEN_EXR_MULTILAYER": "EXR"}
        return {
            "blender_version": blender_version(),
            "engine": render.engine,
            "device": self.device,
            "device_names": devices.names(self.device),
            "test_only_cpu": self.device == "CPU",
            "resolution": [
                side * render.resolution_percentage // 100
                for side in (render.resolution_x, render.resolution_y)
            ],
            "samples": self.scene.cycles.samples,
            "camera": self.scene.camera.name if self.scene.camera else None,
            "format": formats.get(image.file_format, image.file_format),
            "color_mode": image.color_mode,
            "color_depth": image.color_depth,
        }


def open_scene(
    *,
    path: str,
    device: str,
    resolution: list[int] | None,
    samples: int | None,
    camera: str | None,
    picture_format: str,
    allow_scripts: bool,
) -> Session:
    load(path, device, allow_scripts)
    session = prepare(
        bpy.context.scene,
        device=device,
        resolution=resolution,
        samples=samples,
        camera=camera,
        picture_format=picture_format,
    )
    for curves, curve in animation_of(session.pins):
        curves.remove(curve)
    session.pin()
    default_to_gpu_denoise(session.scene)
    # A switch of the format changes these for good. Pinned now, when they fit the job's format.
    image = session.scene.render.image_settings
    session.pins += [(image, name, getattr(image, name)) for name in ("color_mode", "color_depth")]
    width, height = session.used()["resolution"]
    if picture_format == "PNG" and width * height <= PACKED_PIXELS:
        # Quick to write and large: the supervisor packs it again, beside the next render.
        session.pins.append((image, "compression", 0))
    check_files()
    check_scripts()
    return session


def default_to_gpu_denoise(scene: Any) -> bool:
    """Put the denoiser on the GPU where the scene says nothing, and tell whether it did.

    Blender's own default is the CPU, several times as slow. Not a pin, as it does not decide
    whether a picture is right: what the scene does afterwards wins.
    """
    if scene.cycles.is_property_set("denoising_use_gpu"):
        return False
    scene.cycles.denoising_use_gpu = True
    return True


def load(path: str, device: str, allow_scripts: bool) -> None:
    """Select the device and open the file. Changes nothing in the scene."""
    devices.select(device)
    try:
        outcome = bpy.ops.wm.open_mainfile(filepath=path, load_ui=False, use_scripts=allow_scripts)
    except RuntimeError as error:
        raise RunnerError("scene_unreadable", str(error).strip()) from error
    if outcome != {"FINISHED"}:
        raise RunnerError("scene_unreadable", "Blender did not open the file")
    # Blender opens most newer files all the same, and drops what it does not know.
    if bpy.data.version[:2] > bpy.app.version[:2]:
        saved = "{}.{}".format(*bpy.data.version)
        raise RunnerError(
            "scene_unreadable",
            f"the file was saved by Blender {saved}, which is newer than the {blender_version()} "
            "that renders it: save it with an older Blender",
        )


def prepare(
    scene: Any,
    *,
    device: str,
    resolution: list[int] | None,
    samples: int | None,
    camera: str | None,
    picture_format: str,
) -> Session:
    """Check that the scene can make a picture, and say what to pin for it.

    Changes nothing, except that a named camera takes the cameras off the timeline markers.
    """
    if scene.render.engine != "CYCLES":
        raise RunnerError(
            "wrong_engine",
            f"scene '{scene.name}' renders with {scene.render.engine}, not Cycles",
        )
    check_one_scene(scene)
    _check_shaders()
    pinned_camera = _camera(scene, camera)
    pins = _pins(scene, resolution, samples, pinned_camera, picture_format)
    return Session(scene=scene, device=device, pins=pins, picture_format=picture_format)


def check_one_scene(scene: Any) -> None:
    """Only this scene may make the picture, and there must be one.

    Another scene in it has its own size, samples and engine, and fails silently.
    """
    editor = scene.sequence_editor
    strips = editor.strips_all if scene.render.use_sequencer and editor else []
    if any(strip.type != "SOUND" for strip in strips):
        raise RunnerError(
            "scene_unsupported",
            "the picture would come from the video sequencer: "
            "switch 'Sequencer' off in the output settings",
        )
    if scene.render.use_compositing:
        _check_compositing(scene)


def _check_compositing(scene: Any) -> None:
    # Blender runs these one after the other, each on the result of the one before.
    # A missing group is skipped, as Blender does: check_files() names its library.
    trees = [
        effect.node_group
        for effect in scene.compositor_effects
        if effect.enable_for_render and effect.node_group and not effect.node_group.is_missing
    ]
    for tree in trees:
        # Else the result is blank, and Blender calls that a success.
        if not any(
            n.type == "GROUP_OUTPUT" and n.is_active_output and _is_fed(n.inputs[0])
            for n in tree.nodes
        ):
            raise RunnerError(
                "scene_unsupported",
                f"no picture reaches the 'Group Output' of the compositing '{tree.name}', so it "
                "would be blank: link an image, or switch 'Compositing' off in the output settings",
            )
    # The list grows while it is read: node groups can be inside node groups.
    for tree in trees:
        for node in tree.nodes:
            if node.mute:
                continue
            _check_known(node, f"the compositing '{tree.name}'")
            shows = node.type == "R_LAYERS" or (
                node.type == "CRYPTOMATTE_V2" and node.source == "RENDER"
            )
            if shows and node.scene not in (None, scene):
                raise RunnerError(
                    "scene_unsupported", f"compositing shows another scene: '{node.scene.name}'"
                )
            inner = getattr(node, "node_tree", None)
            if inner and inner not in trees:
                trees.append(inner)


def _is_fed(socket: Any) -> bool:
    """Whether links bring a picture: none is muted, and reroutes and muted nodes have a source."""
    passed = set()
    while socket.is_linked:
        link = socket.links[0]
        node = link.from_node
        # Reroutes can form a ring, and Blender calls its links valid.
        if link.is_muted or node.name in passed:
            return False
        passed.add(node.name)
        if node.mute:
            # A muted node passes on only what its internal links say, and for some outputs nothing.
            inputs = [i.from_socket for i in node.internal_links if i.to_socket == link.from_socket]
            if not inputs:
                return False
            socket = inputs[0]
        elif node.type == "REROUTE":
            socket = node.inputs[0]
        else:
            return True
    return False


def _check_shaders() -> None:
    data = bpy.data
    owners = (("material", data.materials), ("world", data.worlds), ("light", data.lights))
    trees = [(f"{kind} '{b.name}'", b.node_tree) for kind, all_of in owners for b in all_of]
    groups = (tree for tree in bpy.data.node_groups if tree.type == "SHADER")
    trees += [(f"the node group '{tree.name}'", tree) for tree in groups]
    for place, tree in trees:
        for node in tree.nodes if tree else ():
            _check_known(node, place)


def _check_known(node: Any, place: str) -> None:
    # A node that this Blender does not have (removed, or of an add-on) stays as an empty one, and
    # the picture comes out black or solid with success.
    missing = node.bl_idname == "NodeUndefined" and not node.mute
    if missing and any(output.is_linked for output in node.outputs):
        raise RunnerError(
            "scene_unsupported",
            f"{place} uses the node '{node.name}', which Blender {blender_version()} does not "
            "have, so the picture would be wrong: replace it",
        )


def check_scripts() -> None:
    """Blender renders on, with the wrong motion, when it blocks a script or a driver."""
    if bpy.app.autoexec_fail:
        raise RunnerError(
            "script_blocked",
            f"Blender blocked a script of the scene: {bpy.app.autoexec_fail_message}",
        )


def _samples(scene: Any) -> int:
    """The one number with which the scene would render all its view layers."""
    own: int = scene.cycles.samples
    mode = scene.cycles.use_layer_samples
    numbers = set()
    for layer in scene.view_layers:
        if layer.use:
            number = own if mode == "IGNORE" else layer.samples or own
            numbers.add(min(own, number) if mode == "BOUNDED" else number)
    if len(numbers) > 1:
        raise RunnerError(
            "setting_refused",
            "the view layers have different numbers of samples: give the job one number",
            {"setting": "samples", "asked": None, "real": sorted(numbers)},
        )
    return numbers.pop() if numbers else own


def _pins(
    scene: Any,
    resolution: list[int] | None,
    samples: int | None,
    camera: Any,
    picture_format: str,
) -> list[Pin]:
    render = scene.render
    image = render.image_settings
    file_format = picture_format
    if picture_format == "EXR":
        multilayer = image.file_format == "OPEN_EXR_MULTILAYER"
        file_format = "OPEN_EXR_MULTILAYER" if multilayer else "OPEN_EXR"
    # What the job leaves open is pinned too, to what the file says: every worker reads the same.
    width, height = resolution or (render.resolution_x, render.resolution_y)
    percentage = 100 if resolution else render.resolution_percentage
    if samples is None:
        samples = _samples(scene)
    pins: list[Pin] = [
        # Writing it, even with the same value, makes Blender drop the data that it kept from the
        # frame before (use_persistent_data). Without that, pictures can be old.
        (render, "engine", "CYCLES"),
        # Blender 5 sets new scenes to composite on the GPU, and crashes without graphics
        # libraries, which the image does not have.
        (render, "compositor_device", "CPU"),
        (scene.cycles, "samples", samples),
        (scene.cycles, "use_sample_subset", False),
        (scene.cycles, "use_layer_samples", "IGNORE"),
        (scene.cycles, "time_limit", 0.0),
        (render, "resolution_x", width),
        (render, "resolution_y", height),
        (render, "resolution_percentage", percentage),
        (render, "use_border", False),
        (render, "use_multiview", False),
        (render, "use_single_layer", False),
        # The picture is written to exactly the path that was asked for.
        (render, "use_file_extension", False),
        # Before the format: it decides which formats there are.
        (image, "media_type", "MULTI_LAYER_IMAGE" if "MULTILAYER" in file_format else "IMAGE"),
        (image, "file_format", file_format),
    ]
    if picture_format == "JPEG":
        # Blender itself turns RGBA into RGB with the format, as JPEG has no alpha.
        # A small preview is for looking at, and every byte of it takes time to the client.
        # Blender rounds each side down.
        small = (width * percentage // 100) * (height * percentage // 100) <= 960 * 540
        pins.append((image, "quality", 72 if small else 90))
    space = image.linear_colorspace_settings
    if picture_format == "EXR" and space.name:
        # Every write of the format sets it back, so it comes after the format.
        pins.append((space, "name", space.name))
    if camera is not None:
        pins.append((scene, "camera", camera))
    return pins


def _refused(owner: Any, name: str, asked: Any, reason: str) -> RunnerError:
    # A camera is an object: its name stands for it.
    real = getattr(owner, name)
    asked, real = getattr(asked, "name", asked), getattr(real, "name", real)
    return RunnerError(
        "setting_refused",
        f"Blender does not have {name} = {asked}: {reason}",
        {"setting": name, "asked": asked, "real": real},
    )


def _camera(scene: Any, name: str | None) -> Any:
    """The pinned camera, or ``None`` when the scene and its timeline markers choose."""
    if name is None:
        if scene.camera is None and not any(marker.camera for marker in scene.timeline_markers):
            raise RunnerError("camera_missing", "the scene has no camera")
        return None
    camera = scene.objects.get(name)
    if camera is None or camera.type != "CAMERA":
        raise RunnerError("camera_missing", f"the scene has no camera named '{name}'")
    # Else a change of frame would switch back to the marker's camera.
    for marker in scene.timeline_markers:
        marker.camera = None
    return camera


def animation_of(pins: list[Pin]) -> list[tuple[Any, Any]]:
    """The animations and drivers that would beat a pinned value, each with its collection."""
    paths = {owner.path_from_id(name) for owner, name, _ in pins}
    collections = [
        channels.fcurves
        for action in bpy.data.actions
        for layer in action.layers
        for strip in layer.strips
        for channels in strip.channelbags
    ]
    owners = {owner.id_data for owner, _, _ in pins}
    collections += [owner.animation_data.drivers for owner in owners if owner.animation_data]
    return [
        (curves, curve) for curves in collections for curve in curves if curve.data_path in paths
    ]


def check_files() -> None:
    """Blender renders a picture without a missing file and calls it success."""
    _refuse_missing(file for file in outside_files() if not os.path.isfile(file))


def check_caches(scene: Any) -> None:
    """For the frame that is set: whether renders show an object or modifier can be animated."""
    _refuse_missing(_lost_caches(scene))


def _refuse_missing(files: Iterable[str]) -> None:
    missing = sorted(files)
    if missing:
        raise RunnerError(
            "files_missing",
            f"files that the picture needs are not there: {len(missing)}",
            {"files": missing[:LISTED_FILES_LIMIT], "count": len(missing)},
        )


def outside_files() -> set[str]:
    """The files that the picture needs and that are not inside the .blend file."""
    files: set[str] = set()
    for block, paths in bpy.data.file_path_map(key_types=FILE_TYPES).items():
        for path in paths:
            # "//" means: next to the file, or next to the library that the data comes from.
            absolute = bpy.path.abspath(path, library=block.library)
            files.update(_tiles(block, absolute))
    # A tiled image with only some tiles packed counts as packed above. Blender drops those when it
    # next loads the image, and reads all tiles from disk.
    for image in bpy.data.images:
        if image.source == "TILED" and 0 < len(image.packed_files) < len(image.tiles):
            path = bpy.path.abspath(image.filepath, library=image.library)
            files.update(_tiles(image, path))
    # Blender reads a volume from its path only, also when the file is packed.
    files.update(
        bpy.path.abspath(volume.filepath, library=volume.library)
        for volume in bpy.data.volumes
        if volume.filepath
    )
    # Data that a library should hold but does not. user_map() lists every data-block.
    for block in bpy.data.user_map():
        if block.is_missing and block.library:
            library = bpy.path.abspath(block.library.filepath, library=block.library.parent)
            if os.path.isfile(library):
                files.add(f"{library} ({type(block).__name__} '{block.name}')")
            else:
                files.add(library)
    return files


def _tiles(block: Any, path: str) -> list[str]:
    """One path for each tile of a tiled image, else the path itself."""
    if getattr(block, "source", None) != "TILED":
        return [path]
    files = []
    for tile in block.tiles:
        row, column = divmod(tile.number - 1001, 10)
        uv_tile = f"u{column + 1}_v{row + 1}"
        files.append(path.replace("<UDIM>", str(tile.number)).replace("<UVTILE>", uv_tile))
    return files


def _lost_caches(scene: Any) -> set[str]:
    """Baked caches on disk without their files: Blender renders as if nothing had been baked."""
    return {
        f"{path} (Object '{thing.name}')"
        for thing in _rendered_objects(scene)
        for modifier in thing.modifiers
        if modifier.show_render
        for path in _lost_paths(modifier, thing.library)
    }


def _rendered_objects(scene: Any) -> set[Any]:
    """The objects that renders show, in a view layer or through collection instances."""
    layers = [layer.layer_collection for layer in scene.view_layers if layer.use]
    objects = []
    # Both lists grow while they are read.
    for layer in layers:
        # Hiding is inherited, exclusion is not: a child of an excluded collection can be on.
        if not layer.collection.hide_render:
            if not layer.exclude:
                objects += layer.collection.objects
            layers += layer.children
    rendered = set()
    walked = set()
    for thing in objects:
        if thing.hide_render or thing in rendered:
            continue
        rendered.add(thing)
        instanced = thing.instance_collection if thing.instance_type == "COLLECTION" else None
        collections = [instanced] if instanced else []
        for collection in collections:
            # Once: many instances can share one, at every level of nesting.
            if collection not in walked and not collection.hide_render:
                walked.add(collection)
                objects += collection.objects
                collections += collection.children
    return rendered


def _lost_paths(modifier: Any, library: Any) -> Iterator[str]:
    """Where the modifier's baked caches should be, for each one that has no files left."""
    folder = None
    caches = []
    if modifier.type == "MESH_CACHE" and modifier.filepath and modifier.factor:
        path = bpy.path.abspath(modifier.filepath, library=library)
        if not os.path.isfile(path):
            yield path
    elif modifier.type == "OCEAN" and modifier.is_cached:
        folder = modifier.filepath
    elif modifier.type == "FLUID" and modifier.fluid_type == "DOMAIN":
        domain = modifier.domain_settings
        # A replayed cache is simulated again.
        if domain.cache_type != "REPLAY" and domain.has_cache_baked_any:
            folder = domain.cache_directory
    elif modifier.type in {"CLOTH", "SOFT_BODY"}:
        caches = [modifier.point_cache]
    elif modifier.type == "PARTICLE_SYSTEM":
        particles = modifier.particle_system
        if particles.settings.type != "HAIR" or particles.use_hair_dynamics:
            caches = [particles.point_cache]
    elif modifier.type == "DYNAMIC_PAINT" and modifier.canvas_settings:
        surfaces = modifier.canvas_settings.canvas_surfaces
        caches = [surface.point_cache for surface in surfaces if surface.is_active]
    if folder is not None:
        folder = bpy.path.abspath(folder, library=library)
        if not any(files for _, _, files in os.walk(folder)):
            yield folder
    for cache in caches:
        yield from _lost_point_cache(cache, library)


def _lost_point_cache(cache: Any, library: Any) -> Iterator[str]:
    if not cache.is_baked or not (cache.use_disk_cache or cache.use_external):
        return
    library = library if cache.use_library_path else None
    if cache.use_external:
        # `info` is saved in the file and not counted again, so only the folder tells.
        folder = bpy.path.abspath(cache.filepath, library=library)
        # Blender's whole file name (name, frame, index), so that no other cache here counts.
        index = f"_{cache.index:02d}" if cache.index >= 0 else r"(_\d+)?"
        own = re.compile(rf"{re.escape(cache.name)}_-?\d{{5,}}{index}\.bphys")
        # A folder that cannot be read has no files here.
        files = glob.glob("*.bphys", root_dir=folder, include_hidden=True)
        if not any(own.fullmatch(file) for file in files):
            yield folder
    # Counted at each load.
    elif cache.info.startswith("0 frames on disk"):
        blend = Path(library.filepath if library else bpy.data.filepath)
        yield bpy.path.abspath(f"//blendcache_{blend.stem}", library=library)
