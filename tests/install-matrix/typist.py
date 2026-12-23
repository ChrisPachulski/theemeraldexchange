"""Run a command on a terminal and type for it: typist.py <lines> <command...>
Each line of <lines> is typed when the installer asks its question."""

import os
import pty
import sys

lines = sys.argv[1].split("\n")
seen = b""


def read(fd):
    global seen
    data = os.read(fd, 4096)
    seen += data
    if lines and b"shows (e.g. /srv/media): " in seen:
        seen = b""
        os.write(fd, lines.pop(0).encode() + b"\n")
    return data


sys.exit(os.waitstatus_to_exitcode(pty.spawn(sys.argv[2:], read, lambda fd: b"")))
