"""Run on the NAS. Print only fixed labels, times, counts and HTTP statuses."""
from collections import deque
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import time


def cutoff(value, now):
    if re.fullmatch(r"(?:\d+[hms])+", value):
        return max(0, int(now) - sum(int(n) * {"h": 3600, "m": 60, "s": 1}[unit]
                                    for n, unit in re.findall(r"(\d+)([hms])", value)))
    if value.isdigit():
        return int(value)
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    return int((parsed if parsed.tzinfo else parsed.replace(tzinfo=timezone.utc)).timestamp())


REQUEST = re.compile(r"--> (GET|POST|DELETE) /api/iptv/([^?\s]+)(?:\?\S*)? ([1-5]\d\d) (\d+)ms\b")
WORKER = (
    ("relaunching ffmpeg in place", "retry on same feed"),
    ("no first segment", "startup timeout"),
    ("no new segment", "segment stall"),
    ("watching segment progress", "clock warning"),
    ("static picture without corroborated", "static picture"),
    ("clean EOF; tagging", "early EOF"),
    ("no video from this feed", "trying another feed next"),
    ("remux session stopped", "stopped"),
    ("ffmpeg exited", "exited"),
    ("retrying transient catalog read", "catalog retry"),
    ("episode lookups paused", "episode lookups paused"),
    ("resuming interrupted guide refresh", "guide recovery started"),
    ("interrupted guide refresh completed", "guide recovery finished"),
    ("feed check sweep failed", "idle check failed"),
    ("idle sweep paused", "idle checks paused"),
    ("stopping optional picture check", "memory pressure"),
)


def events(lines, worker):
    for line in lines:
        if not re.match(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z ", line):
            continue
        stamp = line[:23] + "Z"
        if worker:
            for key, label in WORKER:
                if key in line:
                    yield stamp, "worker " + label
                    break
        elif re.search(r"<-- POST /api/iptv/stream/live/\d+/grant\b", line):
            yield stamp, "grant requested"
        else:
            response = REQUEST.search(line)
            if not response:
                continue
            method, path, status, elapsed = response.groups()
            if path.startswith("sessions/") and method == "DELETE":
                label = "release"
            elif path.startswith("stream/live/"):
                label = {"grant": "grant", "index.m3u8": "playlist", "seg": "segment"}.get(
                    path.rsplit("/", 1)[-1], "stream")
                if label == "segment" and int(status) < 400:
                    continue
            else:
                continue
            yield stamp, f"{label} HTTP {status} {elapsed}ms"


def history(database, since):
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=3)) as conn:
        if not conn.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='remux_runs'").fetchone():
            return  # The first rollout may still have the previous schema.
        # Migration 0015 added what the provider sent; a rollback lacks it.
        known = {r[1] for r in conn.execute("PRAGMA table_info(remux_runs)")}
        sent = "provider_sent,http_status" if "provider_sent" in known else "NULL,NULL"
        for row in conn.execute(
            "SELECT ended_ms,lived_ms,first_segment_ms,segments,clock_warning,static_picture,"
            f"resumed,retry_spawned,outcome,{sent} FROM remux_runs WHERE ended_ms >= ? ORDER BY id",
            (since * 1000,),
        ):
            end, age, first, segments, clock, still, resumed, retry, outcome, sent, http = row
            when = datetime.fromtimestamp(end / 1000, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:23] + "Z"
            yield when, (f"saved {outcome} lived_ms={age} first_segment_ms={first if first is not None else '-'} "
                         f"segments={segments} clock_warning={clock} static={still} resumed={resumed} retry={retry} "
                         f"provider_sent={sent or '-'} http={http if http is not None else '-'}")


def provider_checks(database, since):
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=3)) as conn:
        if not conn.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_checks'").fetchone():
            return  # The first rollout may still have the previous schema.
        for at, took, cause, status, retry, tried in conn.execute(
            "SELECT at_ms,took_ms,cause,http_status,retry_after_s,tried FROM provider_checks "
            "WHERE at_ms >= ? ORDER BY id",
            (since * 1000,),
        ):
            when = datetime.fromtimestamp(at / 1000, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:23] + "Z"
            yield when, (f"provider check failed cause={cause} http={status if status is not None else '-'} "
                         f"retry_after_s={retry if retry is not None else '-'} took_ms={took} "
                         f"playback={'tried' if tried else 'refused'}")


def main(window, gateway, iptv):
    since = cutoff(window, time.time())
    timeline = []
    for container in (gateway, iptv):
        cmd = ["docker", "logs", "--since", str(since), "--timestamps", container]
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, errors="replace") as reader:
            recent = deque(events(reader.stdout, container == iptv), maxlen=5001)
            if reader.wait():
                raise RuntimeError("container log unavailable")
            if len(recent) > 5000:
                recent.popleft()
                print("Showing the last 5000 events from a busy container", file=sys.stderr)
            timeline.extend(recent)
    mount = subprocess.check_output(
        ["docker", "inspect", "--format", '{{range .Mounts}}{{if eq .Destination "/data"}}{{.Source}}{{end}}{{end}}', iptv],
        text=True, stderr=subprocess.DEVNULL).strip()
    timeline.extend(history(Path(mount) / "iptv.db", since))
    timeline.extend(provider_checks(Path(mount) / "iptv.db", since))
    for stamp, label in sorted(timeline, key=lambda row: row[0]):
        print(stamp, label)


if __name__ == "__main__":
    try:
        main(*sys.argv[1:])
    except (OSError, RuntimeError, ValueError, OverflowError, sqlite3.Error, subprocess.SubprocessError):
        sys.exit("Timeline unavailable. Check the time window, containers and IPTV database.")
