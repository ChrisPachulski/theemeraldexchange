#!/usr/bin/env python3
"""Replay captures as a local stand-in for an IPTV provider.

  origin.py --set DIR                       # every capture in a synth set
  origin.py --map 101=DIR --map 102=DIR     # or pick captures by stream id
  origin.py --manifest manifest.json

Serves on 127.0.0.1 only, at the URL shape the engine dials:

  GET /live/<user>/<pass>/<id>.ts    the capture, byte for byte, on its recorded clock
  GET /__captures                    {"<id>": {"label": ..., "faults": [...], ...}}

Each new connection replays the capture from its first byte, so a redial meets
the same fault again. With --live-clock the position follows wall time since
the origin started instead, as a real live feed does across reconnects.

The first stdout line is ``LIVESTART_ORIGIN=http://127.0.0.1:PORT``.
"""

import argparse
import json
import os
import select
import socket
import socketserver
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402
import tslib  # noqa: E402

REASONS = {200: "OK", 401: "Unauthorized", 403: "Forbidden", 404: "Not Found",
           406: "Not Acceptable", 500: "Internal Server Error", 502: "Bad Gateway",
           503: "Service Unavailable", 509: "Bandwidth Limit Exceeded"}


def parse_pace(text):
    """'recorded' | 'realtime' | 'burstN' (N seconds sent at once, then recorded pace)."""
    if text in ("recorded", "realtime"):
        return (text, 0.0)
    if text.startswith("burst"):
        try:
            n = float(text[5:])
        except ValueError:
            n = -1.0
        if n > 0:
            return ("burst", n)
    raise argparse.ArgumentTypeError("pace must be recorded, realtime or burstN (e.g. burst8)")


def realtime_reads(cap):
    """Reads paced by the stream's own PCR clock; an even bitrate when it has none."""
    data = cap.data
    if tslib.is_aligned(data):
        times = tslib.packet_times(data)
        if times:
            return capture.reads_from_times(times)
    total = len(data)
    span_ms = max(cap.end_ms, 1.0)
    reads, off, step = [], 0, 188 * 28
    while off < total:
        ln = min(step, total - off)
        reads.append((span_ms * (off + ln) / total, off, ln))
        off += ln
    return reads


def schedule(cap, pace):
    """[(t_ms, off, len)] and the end time for a capture under a pace override."""
    kind, n = pace
    if kind == "realtime":
        reads = realtime_reads(cap)
        end_ms = max(cap.end_ms - (cap.reads[-1][0] if cap.reads else 0.0), 0.0) + (
            reads[-1][0] if reads else 0.0)
        return reads, end_ms
    reads = list(cap.reads)
    end_ms = cap.end_ms
    if kind == "burst":
        cut = n * 1000.0
        reads = [(max(t - cut, 0.0), off, ln) for t, off, ln in reads]
        end_ms = max(end_ms - cut, reads[-1][0] if reads else 0.0)
    return reads, end_ms


def live_position(reads, lap_ms, elapsed_ms, loop, aligned):
    """Where a connection joining ``elapsed_ms`` after origin start begins.

    Returns (lap, index into reads, byte offset, schedule time) or None when
    the feed is already over.
    """
    if lap_ms <= 0 or not reads:
        return None
    lap = int(elapsed_ms // lap_ms) if loop else 0
    pos = elapsed_ms - lap * lap_ms
    if not loop and elapsed_ms >= lap_ms:
        return None
    for i, (t, off, _ln) in enumerate(reads):
        if t >= pos:
            if aligned and off % 188:
                off += 188 - off % 188
            return lap, i, off, pos
    return lap, len(reads), None, pos


class Stream:
    """One capture, ready to serve."""

    def __init__(self, sid, cap, pace):
        self.sid = sid
        self.cap = cap
        self.reads, self.end_ms = schedule(cap, pace)
        self.aligned = tslib.is_aligned(cap.data)
        # A lap lasts as long as its media, so a looped clock stays continuous.
        self.lap_ticks = 0
        self.lap_ms = self.end_ms
        if self.aligned:
            marks = tslib.pcrs(cap.data)
            if len(marks) >= 2:
                vals = tslib.unwrap([m[1] for m in marks])
                self.lap_ticks = int((vals[-1] - vals[0]) * len(marks) / (len(marks) - 1))
                self.lap_ms = max(self.lap_ms, self.lap_ticks / 90.0)
        self._laps = {0: cap.data}
        self._lock = threading.Lock()

    def lap_data(self, lap):
        """The capture's bytes with timestamps moved on by ``lap`` laps."""
        if lap == 0 or not self.lap_ticks:
            return self.cap.data
        with self._lock:
            if lap not in self._laps:
                buf = bytearray(self.cap.data)
                tslib.shift_timestamps(buf, self.lap_ticks * lap)
                for old in [k for k in self._laps if k and k < lap - 1]:
                    del self._laps[old]
                self._laps[lap] = bytes(buf)
            return self._laps[lap]

    def describe(self):
        m = self.cap.meta
        return {"label": m.get("label", ""), "faults": m.get("faults", []),
                "end": self.cap.end, "status": self.cap.status,
                "duration_s": round(self.end_ms / 1000.0, 3), "bytes": len(self.cap.data),
                "source": m.get("source", "")}


class Origin(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True
    request_queue_size = 64

    def __init__(self, addr, streams, loop=False, live_clock=False, hold_s=900.0, log=None):
        self.streams = streams
        self.loop = loop
        self.live_clock = live_clock
        self.hold_s = hold_s
        self.started = time.monotonic()
        self.stop = threading.Event()
        self.log = log
        self._seq = 0
        self._seq_lock = threading.Lock()
        super().__init__(addr, Handler)

    def next_conn(self):
        with self._seq_lock:
            self._seq += 1
            return self._seq

    def event(self, **fields):
        if self.log is not None:
            fields["t"] = round(time.monotonic() - self.started, 3)
            self.log.write(json.dumps(fields, sort_keys=True) + "\n")
            self.log.flush()

    def shutdown(self):
        self.stop.set()
        super().shutdown()


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        sock = self.request
        sock.settimeout(10)
        try:
            head = b""
            while b"\r\n\r\n" not in head and len(head) < 16384:
                chunk = sock.recv(4096)
                if not chunk:
                    return
                head += chunk
            line = head.split(b"\r\n", 1)[0].decode("latin-1")
            parts = line.split(" ")
            if len(parts) < 2:
                return
            method, target = parts[0], parts[1].split("?", 1)[0]
            sock.settimeout(None)
            if target == "/__captures":
                body = {sid: s.describe() for sid, s in sorted(self.server.streams.items())}
                return self.simple(200, json.dumps(body, indent=1, sort_keys=True).encode(),
                                   "application/json")
            if target == "/__health":
                return self.simple(200, b'{"ok": true}', "application/json")
            seg = target.split("/")
            # /live/<user>/<pass>/<id>.ts
            if len(seg) == 5 and seg[1] == "live" and seg[2] and seg[3] and seg[4].endswith(".ts"):
                stream = self.server.streams.get(seg[4][:-3])
                if stream is None:
                    return self.simple(404, b"", "text/plain")
                if method == "HEAD":
                    return self.send_head(stream.cap.status, stream)
                return self.replay(stream)
            return self.simple(404, b"", "text/plain")
        except (BrokenPipeError, ConnectionResetError, socket.timeout, OSError):
            return

    def simple(self, status, body, ctype):
        self.request.sendall(("HTTP/1.1 %d %s\r\nContent-Type: %s\r\nContent-Length: %d\r\n"
                              "Connection: close\r\n\r\n" % (status, REASONS.get(status, "Error"),
                                                             ctype, len(body))).encode() + body)

    def send_head(self, status, stream):
        headers = dict(stream.cap.meta.get("response", {}).get("headers", {}))
        headers.setdefault("content-type", "video/mp2t")
        # The body is close-delimited, as providers send it: no length, no chunking.
        for drop in ("content-length", "transfer-encoding", "connection"):
            headers.pop(drop, None)
        if status != 200:
            headers["content-length"] = "0"
        lines = ["HTTP/1.1 %d %s" % (status, REASONS.get(status, "Error"))]
        lines += ["%s: %s" % (k.title(), v) for k, v in sorted(headers.items())]
        lines += ["Connection: close", "", ""]
        self.request.sendall("\r\n".join(lines).encode("latin-1"))

    def gone(self):
        """True once the client has closed its side."""
        r, _w, _x = select.select([self.request], [], [], 0)
        if not r:
            return False
        try:
            return self.request.recv(4096, socket.MSG_PEEK) == b""
        except OSError:
            return True

    def wait_until(self, deadline):
        """Sleep to ``deadline`` (monotonic). False if the client left or we stop."""
        srv = self.server
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return True
            if srv.stop.wait(min(left, 0.25)):
                return False
            if left > 0.25 and self.gone():
                return False

    def replay(self, stream):
        srv = self.server
        conn = srv.next_conn()
        cap = stream.cap
        sent = 0
        reason = "closed"
        t0 = opened = time.monotonic()
        lap, first, first_off = 0, 0, None
        if srv.live_clock:
            pos = live_position(stream.reads, stream.lap_ms, (t0 - srv.started) * 1000.0,
                                srv.loop and cap.end == "cut", stream.aligned)
            if pos is None:
                first, t0 = len(stream.reads), srv.started
            else:
                lap, first, first_off, at_ms = pos
                t0 -= at_ms / 1000.0
        srv.event(event="open", conn=conn, id=stream.sid, lap=lap, read=first)
        try:
            self.send_head(cap.status, stream)
            if cap.status != 200:
                reason = "http-error"
                return
            while True:
                data = stream.lap_data(lap)
                for t_ms, off, ln in stream.reads[first:]:
                    if not self.wait_until(t0 + t_ms / 1000.0):
                        reason = "client-left"
                        return
                    if first_off is not None:
                        ln -= max(first_off - off, 0)
                        off = max(off, first_off)
                        first_off = None
                        if ln <= 0:
                            continue
                    self.request.sendall(data[off:off + ln])
                    sent += ln
                if not self.wait_until(t0 + stream.lap_ms / 1000.0 if srv.loop and cap.end == "cut"
                                       else t0 + stream.end_ms / 1000.0):
                    reason = "client-left"
                    return
                if srv.loop and cap.end == "cut" and stream.reads:
                    lap += 1
                    first = 0
                    t0 += stream.lap_ms / 1000.0
                    continue
                break
            if cap.end == "half-open":
                # Bytes stop; the socket stays open and silent.
                reason = "half-open-held"
                if not self.wait_until(time.monotonic() + srv.hold_s):
                    reason = "half-open-client-left"
            else:
                reason = "closed" if cap.end == "closed" else "cut"
        except (BrokenPipeError, ConnectionResetError, OSError):
            reason = "client-left"
        finally:
            srv.event(event="close", conn=conn, id=stream.sid, bytes=sent, reason=reason,
                      secs=round(time.monotonic() - opened, 3))


def load_streams(a):
    pairs = {}
    if a.set:
        with open(os.path.join(a.set, "manifest.json")) as f:
            for sid, entry in json.load(f)["streams"].items():
                pairs[sid] = os.path.join(a.set, entry["dir"])
    if a.manifest:
        base = os.path.dirname(os.path.abspath(a.manifest))
        with open(a.manifest) as f:
            for sid, entry in json.load(f)["streams"].items():
                d = entry["dir"] if isinstance(entry, dict) else entry
                pairs[sid] = d if os.path.isabs(d) else os.path.join(base, d)
    for item in a.map or []:
        sid, _eq, d = item.partition("=")
        if not sid or not d:
            raise SystemExit("--map wants ID=DIR, got %r" % item)
        pairs[sid] = d
    if a.only:
        keep = set(a.only.split(","))
        pairs = {k: v for k, v in pairs.items() if k in keep}
    if not pairs:
        raise SystemExit("no captures: give --set DIR, --manifest FILE or --map ID=DIR")
    return {sid: Stream(sid, capture.load(d), a.pace) for sid, d in sorted(pairs.items())}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--set", help="a synth.py output directory (uses its manifest.json)")
    ap.add_argument("--manifest", help='JSON: {"streams": {"<id>": "<capture dir>"}}')
    ap.add_argument("--map", action="append", metavar="ID=DIR", help="serve DIR as stream ID (repeatable)")
    ap.add_argument("--only", help="comma-separated stream ids to keep")
    ap.add_argument("--port", type=int, default=0, help="0 picks a free port (default)")
    ap.add_argument("--pace", type=parse_pace, default=("recorded", 0.0),
                    help="recorded (default) | realtime (the stream's own PCR clock) | "
                         "burstN (first N s sent at once, then recorded pace)")
    ap.add_argument("--loop", action="store_true",
                    help="captures that were cut while still live replay forever, clock continuous")
    ap.add_argument("--live-clock", action="store_true",
                    help="position follows wall time since origin start, across reconnects")
    ap.add_argument("--hold", type=float, default=900.0,
                    help="seconds a half-open ending keeps the silent socket open (default 900)")
    ap.add_argument("--quiet", action="store_true", help="no per-connection log on stderr")
    a = ap.parse_args(argv)
    streams = load_streams(a)
    srv = Origin(("127.0.0.1", a.port), streams, loop=a.loop, live_clock=a.live_clock,
                 hold_s=a.hold, log=None if a.quiet else sys.stderr)
    print("LIVESTART_ORIGIN=http://127.0.0.1:%d" % srv.server_address[1], flush=True)
    for sid, s in streams.items():
        d = s.describe()
        print("  %s  %-28s %7.1fs  %-9s %s" % (sid, d["label"], d["duration_s"], d["end"],
                                               ",".join(d["faults"]) or "clean"), flush=True)
    try:
        srv.serve_forever(poll_interval=0.2)
    except KeyboardInterrupt:
        pass
    finally:
        srv.stop.set()
        srv.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
