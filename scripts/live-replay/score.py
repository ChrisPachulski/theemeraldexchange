#!/usr/bin/env python3
"""Watch an HLS playlist the way a simple player would and score the watch.

  score.py http://127.0.0.1:PORT/.../index.m3u8 --duration 60
  score.py /path/to/index.m3u8 --duration 60          # a directory ffmpeg is writing

The model: poll the playlist, fetch new segments in order, start playing when
the start rule is met, then move the playhead in real time. Running into the
end of what has been fetched is a stall; it ends when enough is buffered again.
After the watch every fetched segment is read with ffprobe: video and audio
present, starts on a keyframe, and timestamps continue from the segment before
unless the playlist declared a discontinuity. Prints one JSON object.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request


def is_url(s):
    return s.startswith("http://") or s.startswith("https://")


class Source:
    """Fetch the playlist and its segments from a URL or a local directory."""

    def __init__(self, target, headers, timeout):
        self.target, self.headers, self.timeout = target, headers, timeout
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({})) \
            if is_url(target) and urllib.parse.urlsplit(target).hostname in ("127.0.0.1", "localhost", "::1") \
            else urllib.request.build_opener()

    def get(self, ref=None):
        if is_url(self.target):
            url = urllib.parse.urljoin(self.target, ref) if ref else self.target
            req = urllib.request.Request(url, headers=self.headers)
            with self.opener.open(req, timeout=self.timeout) as r:
                return r.read()
        path = os.path.join(os.path.dirname(self.target), ref) if ref else self.target
        with open(path, "rb") as f:
            return f.read()


def parse_playlist(text):
    """(first media sequence, target duration, [(duration, uri, discontinuity)], ended)."""
    seq, target, segs, ended = 0, 2.0, [], False
    dur, disc = None, False
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("#EXT-X-MEDIA-SEQUENCE:"):
            seq = int(line.split(":", 1)[1])
        elif line.startswith("#EXT-X-TARGETDURATION:"):
            target = float(line.split(":", 1)[1])
        elif line.startswith("#EXTINF:"):
            dur = float(line.split(":", 1)[1].split(",", 1)[0])
        elif line == "#EXT-X-DISCONTINUITY":
            disc = True
        elif line == "#EXT-X-ENDLIST":
            ended = True
        elif line and not line.startswith("#") and dur is not None:
            segs.append((dur, line, disc))
            dur, disc = None, False
    return seq, target, segs, ended


class Player:
    """The playhead model, separate from I/O so it can be tested on a fake clock."""

    def __init__(self, start_segments=3, start_buffer=None, resume_buffer=0.0):
        self.start_segments, self.start_buffer, self.resume_buffer = (
            start_segments, start_buffer, resume_buffer)
        self.buffered = 0.0   # seconds fetched, on the player's own timeline
        self.playhead = 0.0
        self.fetched = 0
        self.started_at = None
        self.stall_since = None
        self.stalls = []
        self.clock = None

    def add_segment(self, duration, now):
        self.advance(now)
        self.buffered += duration
        self.fetched += 1
        self.advance(now)

    def _ready(self):
        if self.start_buffer is not None:
            return self.buffered >= self.start_buffer
        return self.fetched >= self.start_segments

    def advance(self, now, ended=False):
        last, self.clock = self.clock, now
        if self.started_at is None:
            if self._ready() or (ended and self.fetched):
                self.started_at = now
            return
        if self.stall_since is not None:
            if self.buffered - self.playhead > self.resume_buffer or (
                    ended and self.buffered > self.playhead):
                self.stalls.append({"at_s": round(self.stall_since, 3),
                                    "seconds": round(now - self.stall_since, 3),
                                    "playhead_s": round(self.playhead, 3)})
                self.stall_since = None
            return
        dt = now - (last if last is not None else now)
        room = self.buffered - self.playhead
        if dt < room:
            self.playhead += dt
        else:
            self.playhead = self.buffered
            if not ended:
                self.stall_since = last + room if last is not None else now

    def finish(self, now, ended=False):
        self.advance(now, ended)
        if self.stall_since is not None and not ended:
            self.stalls.append({"at_s": round(self.stall_since, 3),
                                "seconds": round(now - self.stall_since, 3),
                                "playhead_s": round(self.playhead, 3), "open": True})
            self.stall_since = None


def probe_segment(path):
    """Per-stream packet facts for one segment, or {'error': ...}."""
    try:
        r = subprocess.run(
            ["ffprobe", "-v", "error", "-show_entries",
             "packet=codec_type,pts_time,dts_time,duration_time,flags", "-of", "csv=p=0", path],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=30)
    except (OSError, subprocess.TimeoutExpired) as e:
        return {"error": type(e).__name__}
    out = {"video": [], "audio": []}
    for line in r.stdout.decode("utf-8", "replace").splitlines():
        p = line.split(",")
        if len(p) < 5 or p[0] not in out:
            continue
        try:
            pts = float(p[1])
            dts = float(p[2]) if p[2] != "N/A" else pts
            dur = float(p[3]) if p[3] != "N/A" else 0.0
        except ValueError:
            continue
        out[p[0]].append((pts, dts, dur, "K" in p[4]))
    facts = {"stderr_lines": len(r.stderr.splitlines())}
    for kind in ("video", "audio"):
        pk = out[kind]
        if not pk:
            facts[kind] = None
            continue
        end = max(pts + dur for pts, _d, dur, _k in pk)
        facts[kind] = {
            "packets": len(pk), "first_pts": min(p[0] for p in pk), "end_pts": end,
            "dts_monotonic": all(b[1] >= a[1] for a, b in zip(pk, pk[1:])),
            "starts_on_keyframe": pk[0][3],
        }
    return facts


def judge(records, gap_tolerance=1.0, overlap_tolerance=0.1):
    """Decode verdict over the fetched segments, in play order."""
    res = {"segments_probed": 0, "video_missing": [], "audio_missing": [], "unreadable": [],
           "not_keyframe_start": [], "dts_not_monotonic": [], "timeline_breaks": [],
           "undeclared_breaks": 0, "av_offset_max_s": 0.0}
    prev = None
    for rec in records:
        f = rec.get("probe")
        if f is None:
            continue
        res["segments_probed"] += 1
        name = rec["uri"]
        if "error" in f:
            res["unreadable"].append(name)
            prev = None
            continue
        v, a = f.get("video"), f.get("audio")
        if not v:
            res["video_missing"].append(name)
        if not a:
            res["audio_missing"].append(name)
        if v and not v["starts_on_keyframe"]:
            res["not_keyframe_start"].append(name)
        for kind, s in (("video", v), ("audio", a)):
            if s and not s["dts_monotonic"]:
                res["dts_not_monotonic"].append("%s:%s" % (name, kind))
        if v and a:
            res["av_offset_max_s"] = round(max(res["av_offset_max_s"],
                                               abs(a["first_pts"] - v["first_pts"])), 3)
        if prev is not None and not rec["skipped_before"]:
            for kind in ("video", "audio"):
                s, p = f.get(kind), prev.get(kind)
                if not s or not p:
                    continue
                step = s["first_pts"] - p["end_pts"]
                if step > gap_tolerance or step < -overlap_tolerance:
                    declared = bool(rec["discontinuity"])
                    res["timeline_breaks"].append({"segment": name, "stream": kind,
                                                   "step_s": round(step, 3), "declared": declared})
                    if not declared:
                        res["undeclared_breaks"] += 1
        prev = f
    res["ok"] = bool(res["segments_probed"]) and not (
        res["video_missing"] or res["audio_missing"] or res["unreadable"]
        or res["dts_not_monotonic"] or res["undeclared_breaks"])
    return res


def watch(target, duration=60.0, start_segments=3, start_buffer=None, resume_buffer=0.0,
          live_edge=3, poll=1.0, headers=None, timeout=10.0, probe=True, keep=None):
    src = Source(target, headers or {}, timeout)
    player = Player(start_segments, start_buffer, resume_buffer)
    tmp = keep or tempfile.mkdtemp(prefix="live-replay-score-")
    os.makedirs(tmp, exist_ok=True)
    t0 = time.monotonic()
    now = lambda: time.monotonic() - t0  # noqa: E731
    records, next_seq, last_poll = [], None, -1e9
    known, ended = {}, False
    first_playlist_ms = first_segment_ms = None
    playlist_errors = segment_errors = skipped = discontinuities = 0
    pending_skip = False
    first_seq = 0
    while now() < duration:
        t = now()
        if t - last_poll >= poll and not ended:
            last_poll = t
            try:
                seq, _target, segs, ended = parse_playlist(src.get().decode("utf-8", "replace"))
                if segs:
                    if first_playlist_ms is None:
                        first_playlist_ms = int(now() * 1000)
                    first_seq = seq
                    known = {seq + i: s for i, s in enumerate(segs)}
                    if next_seq is None:
                        next_seq = max(seq, seq + len(segs) - live_edge)
            except (OSError, urllib.error.URLError, ValueError):
                playlist_errors += 1
        if next_seq is not None and known:
            if next_seq < first_seq:
                # The window moved past us: a real player jumps forward.
                skipped += first_seq - next_seq
                next_seq, pending_skip = first_seq, True
            if next_seq in known:
                dur, uri, disc = known[next_seq]
                try:
                    body = src.get(uri)
                    path = os.path.join(tmp, "%06d_%s" % (next_seq, os.path.basename(uri.split("?")[0])))
                    with open(path, "wb") as f:
                        f.write(body)
                    t = now()
                    if first_segment_ms is None:
                        first_segment_ms = int(t * 1000)
                    elif disc:
                        discontinuities += 1
                    records.append({"seq": next_seq, "uri": uri, "extinf": dur, "bytes": len(body),
                                    "fetched_at_s": round(t, 3), "discontinuity": disc,
                                    "skipped_before": pending_skip, "path": path})
                    pending_skip = False
                    player.add_segment(dur, t)
                    next_seq += 1
                    continue
                except (OSError, urllib.error.URLError):
                    segment_errors += 1
        player.advance(now(), ended and next_seq is not None and next_seq not in known)
        if ended and next_seq is not None and next_seq not in known and \
                player.playhead >= player.buffered:
            break
        time.sleep(0.05)
    end = now()
    player.finish(end, ended)
    if probe and shutil.which("ffprobe"):
        for rec in records:
            rec["probe"] = probe_segment(rec["path"])
    decode = judge(records) if probe else None
    if keep is None:
        shutil.rmtree(tmp, ignore_errors=True)
    return {
        "watched_s": round(end, 3),
        "time_to_first_playlist_ms": first_playlist_ms,
        "time_to_first_segment_ms": first_segment_ms,
        "time_to_start_ms": None if player.started_at is None else int(player.started_at * 1000),
        "started": player.started_at is not None,
        "stalls": len(player.stalls),
        "stalled_s": round(sum(s["seconds"] for s in player.stalls), 3),
        "stall_events": player.stalls,
        "discontinuities": discontinuities,
        "segments_fetched": len(records),
        "segments_skipped": skipped,
        "media_fetched_s": round(player.buffered, 3),
        "media_played_s": round(player.playhead, 3),
        "playlist_errors": playlist_errors,
        "segment_errors": segment_errors,
        "playlist_ended": ended,
        "decode": decode,
        "rule": {"start_segments": start_segments, "start_buffer_s": start_buffer,
                 "resume_buffer_s": resume_buffer, "live_edge_segments": live_edge},
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("playlist", help="playlist URL, or a path to a playlist file being written")
    ap.add_argument("--duration", type=float, default=60.0, help="seconds to watch (default 60)")
    ap.add_argument("--start-segments", type=int, default=3,
                    help="start playing once this many segments are fetched (default 3)")
    ap.add_argument("--start-buffer", type=float,
                    help="start once this many seconds are fetched instead")
    ap.add_argument("--resume-buffer", type=float, default=0.0,
                    help="seconds needed to leave a stall (default: any new segment)")
    ap.add_argument("--live-edge", type=int, default=3,
                    help="join this many segments back from the newest (default 3)")
    ap.add_argument("--poll", type=float, default=1.0, help="playlist poll interval in seconds")
    ap.add_argument("--header", action="append", default=[], metavar="'Name: value'",
                    help="request header (repeatable)")
    ap.add_argument("--header-env", action="append", default=[], metavar="Name=ENVVAR",
                    help="request header whose value is read from an environment variable")
    ap.add_argument("--no-probe", action="store_true", help="skip the ffprobe decode check")
    ap.add_argument("--keep", help="keep fetched segments in this directory")
    a = ap.parse_args(argv)
    headers = {}
    for h in a.header:
        k, _c, v = h.partition(":")
        headers[k.strip()] = v.strip()
    for h in a.header_env:
        k, _e, var = h.partition("=")
        headers[k.strip()] = os.environ.get(var, "")
    res = watch(a.playlist, a.duration, a.start_segments, a.start_buffer, a.resume_buffer,
                a.live_edge, a.poll, headers, probe=not a.no_probe, keep=a.keep)
    json.dump(res, sys.stdout, indent=1)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
