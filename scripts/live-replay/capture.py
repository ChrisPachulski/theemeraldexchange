"""The capture format shared by record.py, synth.py and origin.py.

A capture is a directory:

  feed.ts       the bytes exactly as received
  timing.jsonl  one line per read: {"t_ms": arrival, "off": byte offset, "len": n}
                and a final {"t_ms": end, "off": total, "len": 0} end marker
  meta.json     label, duration, fault tags, response status/headers, end condition

See README.md in this folder.
"""

import json
import os

FORMAT = "live-replay-capture/1"
ENDS = ("closed", "half-open", "cut")
# Response headers worth replaying. Nothing that can name a host or a login.
KEPT_HEADERS = ("content-type", "content-length", "transfer-encoding", "connection",
                "accept-ranges", "cache-control", "pragma")


class Capture:
    def __init__(self, data, reads, meta, path=None):
        self.data = data
        self.reads = reads  # [(t_ms, off, len)], len > 0, time-ordered
        self.meta = meta
        self.path = path

    @property
    def end(self):
        return self.meta.get("end", "cut")

    @property
    def status(self):
        return int(self.meta.get("response", {}).get("status", 200))

    @property
    def end_ms(self):
        """When the recording ended: the end marker, else the last read."""
        return float(self.meta.get("end_ms", self.reads[-1][0] if self.reads else 0.0))


def reads_from_times(times_s, packet_bytes=188, chunk_ms=20.0, max_bytes=65536):
    """Group per-packet arrival times into reads of about ``chunk_ms``.

    Each read is stamped with the arrival time of its LAST packet: a socket
    read returns once the bytes are there.
    """
    reads = []
    start = 0
    n = len(times_s)
    while start < n:
        limit = times_s[start] + chunk_ms / 1000.0
        stop = start + 1
        while (stop < n and times_s[stop] <= limit
               and (stop - start + 1) * packet_bytes <= max_bytes):
            stop += 1
        reads.append((round(times_s[stop - 1] * 1000.0, 3), start * packet_bytes,
                      (stop - start) * packet_bytes))
        start = stop
    return reads


def write(path, data, reads, meta):
    """Write a capture directory (0700, files 0600)."""
    os.makedirs(path, mode=0o700, exist_ok=True)
    total = len(data)
    end_ms = float(meta.get("end_ms", reads[-1][0] if reads else 0.0))
    meta = dict(meta)
    meta["format"] = FORMAT
    meta["bytes"] = total
    meta["end_ms"] = round(end_ms, 3)
    meta.setdefault("duration_s", round(end_ms / 1000.0, 3))
    if meta.get("end") not in ENDS:
        raise ValueError("meta.end must be one of %s" % (ENDS,))

    def opener(p, flags):
        return os.open(p, flags, 0o600)

    with open(os.path.join(path, "feed.ts"), "wb", opener=opener) as f:
        f.write(data)
    with open(os.path.join(path, "timing.jsonl"), "w", opener=opener) as f:
        for t_ms, off, ln in reads:
            f.write('{"t_ms": %s, "off": %d, "len": %d}\n' % (repr(round(t_ms, 3)), off, ln))
        f.write('{"t_ms": %s, "off": %d, "len": 0}\n' % (repr(round(end_ms, 3)), total))
    with open(os.path.join(path, "meta.json"), "w", opener=opener) as f:
        json.dump(meta, f, indent=2, sort_keys=True)
        f.write("\n")
    return meta


def load(path):
    with open(os.path.join(path, "meta.json")) as f:
        meta = json.load(f)
    if meta.get("format") != FORMAT:
        raise ValueError("%s: not a %s capture" % (path, FORMAT))
    with open(os.path.join(path, "feed.ts"), "rb") as f:
        data = f.read()
    reads = []
    with open(os.path.join(path, "timing.jsonl")) as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            r = json.loads(line)
            if r["len"] > 0:
                reads.append((float(r["t_ms"]), int(r["off"]), int(r["len"])))
            else:
                meta["end_ms"] = float(r["t_ms"])
    pos = 0
    for _t, off, ln in reads:
        if off != pos:
            raise ValueError("%s: timing.jsonl has a gap at byte %d" % (path, pos))
        pos += ln
    if pos != len(data):
        raise ValueError("%s: timing covers %d bytes, feed.ts has %d" % (path, pos, len(data)))
    return Capture(data, reads, meta, path)


def inside_git_checkout(path):
    """The enclosing checkout's root when ``path`` is inside one, else None."""
    cur = os.path.realpath(path)
    while True:
        if os.path.exists(os.path.join(cur, ".git")):
            return cur
        parent = os.path.dirname(cur)
        if parent == cur:
            return None
        cur = parent
