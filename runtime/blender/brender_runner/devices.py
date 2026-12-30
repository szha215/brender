# SPDX-License-Identifier: GPL-3.0-or-later
"""Which device renders. Cycles takes the CPU without a word, so its settings are not trusted."""

from pathlib import Path

import _cycles  # type: ignore[import-not-found]
import bpy

from brender_runner.channel import RunnerError

# Made only by the test stage of the Dockerfile. Nothing else may allow the CPU.
CPU_MARKER = Path(__file__).resolve().parent.parent / "CPU_ALLOWED_FOR_TESTS"


def select(device: str) -> None:
    """Force the device, as Cycles' option ``--cycles-device`` does: it wins over all settings."""
    if device == "CPU":
        if not CPU_MARKER.is_file():
            raise RunnerError("cpu_not_allowed", "CPU rendering exists only in the test image")
    elif device in ("OPTIX", "METAL"):
        if not names(device):
            label = "OptiX" if device == "OPTIX" else "Metal"
            raise RunnerError("gpu_unavailable", f"no {label} device was found")
        # The denoiser does not follow the forced device but the preferences.
        preferences = bpy.context.preferences.addons["cycles"].preferences
        preferences.compute_device_type = device
        for entry in preferences.get_devices_for_type(device):
            entry.use = entry.type == device
    else:
        raise RunnerError("bad_request", f"unknown device: {device}", {"field": "device"})
    _cycles.set_device_override(device)


def names(device: str) -> list[str]:
    """The devices of this type. Blender lists the CPU for every type."""
    return [entry[0] for entry in _cycles.available_devices(device) if entry[1] == device]
