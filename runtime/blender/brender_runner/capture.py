# SPDX-License-Identifier: GPL-3.0-or-later
"""What a command prints: passed on to the real standard output, and its end kept for the answer.

Python, Blender's own C code and programs that the command starts all print, so descriptors 1 and 2
lead into a pipe. A program of its own reads it: this file, run as a script. A thread could not,
because Blender can print from C while it holds Python's lock, and would then wait for ever.
"""

import contextlib
import ctypes
import os
import select
import socket
import subprocess
import sys
import time
from collections.abc import Iterator
from dataclasses import dataclass
from typing import TextIO

CHARACTERS = 60_000
KEPT_BYTES = 4 * CHARACTERS + 4  # a character takes at most four bytes
CUT_LINE = f"(cut: only the last {CHARACTERS} characters are here)\n"
# A program that is left running may print for ever.
DRAIN_SECONDS = 0.5
# Read once: a command may change it.
PYTHON = sys.executable


class NotStarted(Exception):
    """The reader of the output cannot be started, so nothing may run."""


@dataclass
class Printed:
    text: str = ""


@contextlib.contextmanager
def printed() -> Iterator[Printed]:
    """Collect what is printed inside, and put back sys.stdout and sys.stderr afterwards."""
    result = Printed()
    streams = sys.stdout, sys.stderr
    flush()
    saved = os.dup(1), os.dup(2)
    link, reader_link = socket.socketpair()
    # A command can set a default timeout for all new sockets.
    link.setblocking(True)
    reader_link.setblocking(True)
    source, sink = os.pipe()
    with link:
        with reader_link:
            descriptor = reader_link.fileno()
            try:
                subprocess.Popen(  # noqa: S603
                    [PYTHON, "-I", "-S", __file__, str(descriptor), str(KEPT_BYTES)],
                    stdin=source,
                    stdout=saved[0],
                    pass_fds=(descriptor,),
                    # So that it outlives a crash and can still pass on the last words.
                    start_new_session=True,
                )
            except OSError as error:  # no room for another process, for example
                for number in (source, sink, *saved):
                    os.close(number)
                raise NotStarted(str(error)) from error
        os.close(source)
        os.dup2(sink, 1)
        os.dup2(sink, 2)
        os.close(sink)
        # New ones for each command: the last may have closed its own. They take half characters.
        own = [_stream(1), _stream(2)]
        sys.stdout, sys.stderr = own
        try:
            yield result
        finally:
            flush(*own)
            sys.stdout, sys.stderr = streams
            for number, original in zip((1, 2), saved, strict=True):
                os.dup2(original, number)
                os.close(original)
            link.shutdown(socket.SHUT_WR)
            result.text = _text(b"".join(iter(lambda: link.recv(65536), b"")))


def _stream(number: int) -> TextIO:
    """By lines, and with half characters written out."""
    return open(number, "w", 1, "utf-8", "backslashreplace", closefd=False)


def flush(*own: object) -> None:
    """Python's buffers and C's, so that each line lands on the side where it was printed."""
    for stream in (*own, sys.stdout, sys.stderr, sys.__stdout__, sys.__stderr__):
        with contextlib.suppress(BaseException):  # a command may have put anything there
            stream.flush()  # type: ignore[union-attr]
    ctypes.CDLL(None).fflush(None)


def _text(report: bytes) -> str:
    total, tail = int.from_bytes(report[:8], "big"), report[8:]
    text = tail.decode(errors="replace")
    if total <= len(tail) and len(text) <= CHARACTERS:
        return text
    return CUT_LINE + text[-CHARACTERS:]


def _pass_on(link: socket.socket, kept: int) -> None:
    """The other program: from standard input to standard output, until both ends are done."""
    tail = bytearray()
    total = 0

    def forward() -> bool:
        nonlocal total
        chunk = os.read(0, 65536)
        rest = memoryview(chunk)
        with contextlib.suppress(OSError):  # nobody reads any more: still keep the end
            while rest:
                rest = rest[os.write(1, rest) :]
        total += len(chunk)
        tail.extend(chunk)
        del tail[:-kept]
        return bool(chunk)

    # Not select(): it fails for a descriptor from 1024 on.
    poller = select.poll()
    poller.register(0, select.POLLIN)
    poller.register(link, select.POLLIN)
    # The runner closes its side of the link when the command is over.
    while link.fileno() not in dict(poller.poll()):
        if not forward():
            poller.unregister(0)
    poller.unregister(link)
    deadline = time.monotonic() + DRAIN_SECONDS
    while time.monotonic() < deadline and poller.poll(0) and forward():
        pass
    with contextlib.suppress(OSError):  # Blender is gone, and its last words are passed on
        link.sendall(total.to_bytes(8, "big") + tail)
    link.close()
    while forward():  # what a program that is still running prints later
        pass


if __name__ == "__main__":
    _pass_on(socket.socket(fileno=int(sys.argv[1])), int(sys.argv[2]))
