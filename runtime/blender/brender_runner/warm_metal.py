# SPDX-License-Identifier: GPL-3.0-or-later
"""Warm Cycles Metal + GPU-denoise shader pipelines once from a tiny built-in scene."""

import os
import sys

import _cycles  # type: ignore[import-not-found]
import bpy


def main() -> int:
    prefs = bpy.context.preferences.addons["cycles"].preferences
    prefs.compute_device_type = "METAL"
    devs = prefs.get_devices_for_type("METAL")
    if not any(d.type == "METAL" for d in devs):
        print("no Metal device found", file=sys.stderr)
        return 2
    for d in devs:
        d.use = d.type == "METAL"
    _cycles.set_device_override("METAL")

    scene = bpy.context.scene
    scene.render.engine = "CYCLES"
    scene.cycles.device = "GPU"
    scene.cycles.samples = 1
    scene.cycles.use_denoising = True
    scene.cycles.denoising_use_gpu = True
    scene.render.resolution_x = 16
    scene.render.resolution_y = 16
    scene.render.resolution_percentage = 100
    scene.render.compositor_device = "CPU"

    mat = bpy.data.materials.new("Warm")
    mat.use_nodes = True
    tree = mat.node_tree
    bsdf = tree.nodes["Principled BSDF"]
    ao = tree.nodes.new("ShaderNodeAmbientOcclusion")
    bevel = tree.nodes.new("ShaderNodeBevel")
    tree.links.new(ao.outputs["Color"], bsdf.inputs["Base Color"])
    tree.links.new(bevel.outputs["Normal"], bsdf.inputs["Normal"])
    bpy.data.objects["Cube"].data.materials.append(mat)

    out = os.environ["WARM_OUTPUT"]
    scene.render.filepath = out
    bpy.ops.render.render(write_still=True)
    if not os.path.isfile(out) or os.path.getsize(out) == 0:
        return 3
    return 0


if __name__ == "__main__":
    sys.exit(main())
