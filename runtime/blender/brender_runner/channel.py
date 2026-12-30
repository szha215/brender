# SPDX-License-Identifier: GPL-3.0-or-later
"""The protocol's messages: one JSON object per line on a socket of its own."""

import json
import socket
from typing import Any

LINE_LIMIT = 1024 * 1024
# Keeps every answer far below the line limit, whatever a scene puts into a name.
MESSAGE_LIMIT = 2000


class RunnerError(Exception):
    """A request that is answered with ``ok: false``."""

    def __init__(self, code: str, message: str, details: dict[str, Any] | None = None) -> None:
        super().__init__(message)
        self.code = code
        self.message = message[:MESSAGE_LIMIT]
        self.details = details or {}


class Channel:
    def __init__(self, connection: socket.socket) -> None:
        self._connection = connection
        self._reader = connection.makefile("rb")

    def receive(self) -> dict[str, Any] | None:
        """The next request, or ``None`` when the other side is gone."""
        line = self._read_line()
        if not line.endswith(b"\n"):
            if len(line) <= LINE_LIMIT:
                return None
            while line and not line.endswith(b"\n"):
                line = self._read_line()
            raise RunnerError("bad_request", "the line is longer than 1 MiB")
        if len(line) > LINE_LIMIT:
            raise RunnerError("bad_request", "the line is longer than 1 MiB")
        try:
            message = json.loads(line.decode("utf-8"))
        except ValueError as error:
            raise RunnerError("bad_request", f"the line is not JSON: {error}") from error
        if not isinstance(message, dict):
            raise RunnerError("bad_request", "the line is not a JSON object")
        return message

    def send(self, message: dict[str, Any]) -> None:
        self._connection.sendall(json.dumps(message).encode("utf-8") + b"\n")

    def _read_line(self) -> bytes:
        try:
            return self._reader.readline(LINE_LIMIT + 1)
        except ConnectionError:
            return b""
