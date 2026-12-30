# SPDX-License-Identifier: GPL-3.0-or-later
"""Entry point of the runner: ``blender ... --python start.py -- <descriptor number>``."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from brender_runner.__main__ import main

main()
