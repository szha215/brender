# SPDX-License-Identifier: GPL-3.0-or-later
"""Entry point of the runner: ``blender ... --python brender_runner/__main__.py -- <fd>``."""

import os
import resource
import socket
import sys


def main() -> None:
    # A crash would lose everything that is still in a buffer, including the lines that explain it.
    sys.stdout.reconfigure(line_buffering=True)  # type: ignore[union-attr]
    package_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    if package_root not in sys.path:
        sys.path.insert(0, package_root)

    from brender_runner.channel import Channel
    from brender_runner.loop import serve

    # The container's disk is its memory, so a crash must not dump a core onto it.
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    descriptor = int(sys.argv[sys.argv.index("--") + 1])
    # Programs that a scene script starts must not be able to speak the protocol.
    os.set_inheritable(descriptor, False)
    with socket.socket(fileno=descriptor) as connection:
        serve(Channel(connection))


if __name__ == "__main__":
    main()
