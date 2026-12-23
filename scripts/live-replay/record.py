#!/usr/bin/env python3
"""Record a short window of one live feed for fault reproduction.

  LIVE_REPLAY_URL='<feed url>' record.py --label 'sports 1 freeze' --out ~/live-captures
  record.py --label 'news wrap' --out ~/live-captures     # then paste the URL on stdin

A diagnostic, not a recorder: it keeps at most 5 minutes (90 s by default) of a
feed you are already entitled to watch, so a start-up fault can be replayed
against the engine offline. It opens ONE connection, the same way the engine
does (same User-Agent), and writes the bytes and their arrival times.

The feed URL carries your provider login. It is read from $LIVE_REPLAY_URL or
stdin, never from the command line, and is never written anywhere: the capture
holds the label you type and a keyed hash of the URL (the key stays in a
separate file beside the captures). Response headers are reduced to a fixed
allow-list; error bodies and redirect targets are dropped.
"""

import argparse
import datetime
import hashlib
import hmac
import http.client
import os
import re
import socket
import sys
import time
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402

USER_AGENT = "IPTVSmarters"  # what the engine sends (UPSTREAM_USER_AGENT)
DEFAULT_SECONDS = 90.0
MAX_SECONDS = 300.0
HALF_OPEN_AFTER = 15.0  # the engine's -rw_timeout
MAX_BYTES = 512 * 1024 * 1024
MAX_REDIRECTS = 5


def clamp_seconds(value):
    return max(1.0, min(float(value), MAX_SECONDS))


def safe_label(text):
    text = re.sub(r"[^A-Za-z0-9 ._-]+", " ", text).strip()
    return re.sub(r"\s+", " ", text)[:60]


def looks_like_secret(label, url):
    """True when the label repeats part of the URL (a host, a login, the URL itself)."""
    low = label.lower()
    if "://" in low:
        return True
    parts = urllib.parse.urlsplit(url)
    pieces = [parts.hostname or ""] + [p for p in parts.path.split("/") if p]
    pieces += [v for vs in urllib.parse.parse_qs(parts.query).values() for v in vs]
    pieces = [re.sub(r"\.(ts|m3u8)$", "", p).lower() for p in pieces]
    return any(len(p) >= 4 and p not in ("live", "movie", "series") and p in low for p in pieces)


def source_hash(key, url):
    return hmac.new(key, url.encode("utf-8"), hashlib.sha256).hexdigest()[:16]


def load_key(root):
    path = os.path.join(root, ".hashkey")
    if os.path.exists(path):
        with open(path, "rb") as f:
            return f.read()
    key = os.urandom(32)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(key)
    return key


def open_feed(url, timeout):
    """Follow redirects by hand so no Location ever reaches the capture.

    Returns (socket, response, redirect_count).
    """
    for hops in range(MAX_REDIRECTS + 1):
        parts = urllib.parse.urlsplit(url)
        if parts.scheme not in ("http", "https") or not parts.hostname:
            raise ValueError("the feed URL must be http:// or https://")
        cls = http.client.HTTPSConnection if parts.scheme == "https" else http.client.HTTPConnection
        conn = cls(parts.hostname, parts.port, timeout=timeout)
        target = parts.path or "/"
        if parts.query:
            target += "?" + parts.query
        conn.request("GET", target, headers={"User-Agent": USER_AGENT, "Accept": "*/*",
                                             "Connection": "close"})
        sock = conn.sock  # getresponse() drops conn.sock on a close-delimited body
        resp = conn.getresponse()
        if resp.status in (301, 302, 303, 307, 308) and resp.getheader("Location"):
            url = urllib.parse.urljoin(url, resp.getheader("Location"))
            resp.close()
            conn.close()
            continue
        return sock, resp, hops
    raise ValueError("too many redirects")


def record(url, seconds, half_open_after=HALF_OPEN_AFTER, progress=None):
    """Read the feed. Returns (bytes, reads, facts); never includes the URL."""
    seconds = clamp_seconds(seconds)
    data = bytearray()
    reads = []
    facts = {"end": "cut", "response": {"status": 0, "headers": {}}, "redirects": 0}
    started = time.monotonic()
    try:
        sock, resp, hops = open_feed(url, timeout=half_open_after)
    except (OSError, http.client.HTTPException, ValueError) as e:
        # The message can quote the host; keep only the kind of failure.
        facts.update(end="closed", error=type(e).__name__,
                     end_ms=(time.monotonic() - started) * 1000.0)
        return bytes(data), reads, facts
    facts["redirects"] = hops
    facts["response"] = {
        "status": resp.status,
        "headers": {k.lower(): v for k, v in resp.getheaders() if k.lower() in capture.KEPT_HEADERS},
    }
    facts["connect_ms"] = round((time.monotonic() - started) * 1000.0, 1)
    try:
        if resp.status != 200:
            facts["end"] = "closed"
            facts["error_body_bytes"] = len(resp.read(65536))
            return bytes(data), reads, facts
        t0 = time.monotonic()
        last = t0
        while True:
            now = time.monotonic()
            if now - t0 >= seconds or len(data) >= MAX_BYTES:
                facts["end"] = "cut"
                break
            try:
                sock.settimeout(max(0.05, min(half_open_after - (now - last),
                                                   seconds - (now - t0))))
                chunk = resp.read1(65536)
            except socket.timeout:
                if time.monotonic() - last >= half_open_after:
                    facts["end"] = "half-open"
                    break
                continue
            except (OSError, http.client.HTTPException) as e:
                facts["end"], facts["error"] = "closed", type(e).__name__
                break
            now = time.monotonic()
            if not chunk:
                facts["end"] = "closed"
                break
            reads.append((round((now - t0) * 1000.0, 3), len(data), len(chunk)))
            data += chunk
            last = now
            if progress:
                progress(now - t0, len(data))
        facts["end_ms"] = round((time.monotonic() - t0) * 1000.0, 3)
    finally:
        resp.close()
        try:
            sock.close()
        except OSError:
            pass
    return bytes(data), reads, facts


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--label", required=True,
                    help="your own name for the channel and what went wrong (no URL, no login)")
    ap.add_argument("--out", required=True,
                    help="directory to hold captures; must be outside any git checkout")
    ap.add_argument("--seconds", type=float, default=DEFAULT_SECONDS,
                    help="how long to record (default 90, hard cap 300)")
    ap.add_argument("--fault", action="append", default=[],
                    help="fault tag you believe this shows, e.g. half-open (repeatable)")
    a = ap.parse_args(argv)

    url = os.environ.get("LIVE_REPLAY_URL", "").strip()
    if not url:
        if sys.stdin.isatty():
            sys.stderr.write("Feed URL (not echoed to any file): ")
            sys.stderr.flush()
        url = sys.stdin.readline().strip()
    if not url:
        ap.error("no feed URL: set LIVE_REPLAY_URL or pipe it on stdin")
    label = safe_label(a.label)
    if not label:
        ap.error("--label is empty after removing unsafe characters")
    if looks_like_secret(a.label, url):
        ap.error("--label repeats part of the feed URL; use a plain name")
    if a.seconds > MAX_SECONDS:
        sys.stderr.write("capping --seconds at %d\n" % MAX_SECONDS)

    out = os.path.abspath(os.path.expanduser(a.out))
    probe = out
    while not os.path.exists(probe):
        probe = os.path.dirname(probe)
    root = capture.inside_git_checkout(probe)
    if root:
        ap.error("refusing to write a capture inside the git checkout at %s" % root)
    os.makedirs(out, mode=0o700, exist_ok=True)
    key = load_key(out)

    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    name = "%s_%s" % (stamp, re.sub(r"[^A-Za-z0-9]+", "-", label).strip("-").lower())
    path = os.path.join(out, name)
    if os.path.exists(path):
        ap.error("%s already exists" % path)

    def progress(elapsed, size):
        if sys.stderr.isatty():
            sys.stderr.write("\r%5.1f s  %9d bytes" % (elapsed, size))

    data, reads, facts = record(url, a.seconds, progress=progress)
    if sys.stderr.isatty():
        sys.stderr.write("\n")
    meta = {
        "label": label,
        "source": "recorded",
        "recorded_at": stamp,
        "faults": [safe_label(f) for f in a.fault if safe_label(f)],
        "end": facts["end"],
        "end_ms": facts.get("end_ms", 0.0),
        "response": facts["response"],
        "redirects": facts["redirects"],
        "source_hash": source_hash(key, url),
        "feed_sha256": hashlib.sha256(data).hexdigest(),
        "requested_s": clamp_seconds(a.seconds),
    }
    for k in ("error", "error_body_bytes", "connect_ms"):
        if k in facts:
            meta[k] = facts[k]
    # Last line of defence: nothing from the URL may sit in the metadata.
    blob = repr([meta["label"], meta["faults"], meta["response"]]).lower()
    parts = urllib.parse.urlsplit(url)
    for piece in [parts.hostname or ""] + [p for p in parts.path.split("/") if len(p) >= 4]:
        if piece.lower() in blob and piece.lower() not in ("live", "movie", "series"):
            ap.error("internal check failed: part of the URL reached the metadata; nothing written")
    capture.write(path, data, reads, meta)
    sys.stderr.write("wrote %s  (%d bytes, %.1f s, status %s, end: %s)\n" % (
        path, len(data), meta["end_ms"] / 1000.0, facts["response"]["status"], facts["end"]))
    sys.stderr.write("delete it with:  rm -rf %s\n" % path)
    return 0


if __name__ == "__main__":
    sys.exit(main())
