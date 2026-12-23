"""Run on the NAS. Print only fixed labels, times, counts and HTTP statuses.

Off the NAS, score an exported copy of the launch summaries (a CSV with a
header row, e.g. `sqlite3 -header -csv iptv.db 'SELECT * FROM remux_runs'`,
or a copy of iptv.db):

    python3 scripts/live_timeline.py --remux-runs export.csv [since]
"""
from collections import deque
from contextlib import closing
import csv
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


RUN_COLUMNS = ("ended_ms", "lived_ms", "first_segment_ms", "first_listed_ms", "segments", "resumed", "outcome")
# A launch that ended because the picture stopped moving for the viewer.
STALLED = ("stall", "freeze")


def remux_runs(source, since=0):
    """Launch summaries from iptv.db (or a copy), or from a CSV export of the table."""
    source = Path(source)
    with open(source, "rb") as head:
        is_db = head.read(16) == b"SQLite format 3\0"
    if is_db:
        with closing(sqlite3.connect(source.resolve().as_uri() + "?mode=ro", uri=True, timeout=3)) as conn:
            if not conn.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='remux_runs'").fetchone():
                return []
            # Migration 0016 added first_listed_ms; an older copy lacks it.
            known = {r[1] for r in conn.execute("PRAGMA table_info(remux_runs)")}
            columns = [c for c in RUN_COLUMNS if c in known]
            found = [dict(zip(columns, row)) for row in conn.execute(
                "SELECT %s FROM remux_runs ORDER BY id" % ",".join(columns))]
    else:
        with open(source, newline="") as text:
            found = list(csv.DictReader(text))
    rows = []
    for row in found:
        first, listed = (None if v in (None, "", "NULL") else int(v)
                         for v in (row.get("first_segment_ms"), row.get("first_listed_ms")))
        run = {
            "ended_ms": int(row["ended_ms"]),
            "lived_ms": int(row["lived_ms"]),
            "first_segment_ms": first,
            "first_listed_ms": listed,
            "resumed": int(row.get("resumed") or 0),
            "outcome": str(row["outcome"]),
            # The table has no channel column. An export joined with one may.
            "channel": row.get("stream_id") or None,
        }
        if run["ended_ms"] >= since * 1000:
            rows.append(run)
    return rows


def percentile(values, p):
    """Linear interpolation between ranks, as the start benchmark computes it."""
    values = sorted(values)
    rank = p * (len(values) - 1)
    low = int(rank)
    high = min(low + 1, len(values) - 1)
    return values[low] + (values[high] - values[low]) * (rank - low)


def score(rows):
    """One line of start and stall figures for a set of launch summaries.

    For first launches only: first_segment_ms is the time from an ffmpeg
    launch to its first segment being opened (source connect and probe), and
    first_listed_ms to that segment being complete and in the playlist, the
    closest the engine gets to a picture ("-" before migration 0016). A
    "probe" launch published nothing and was repeated: its time is not in the
    percentiles, so long_probes says how many viewers waited twice. A relaunch is a resumed row (ffmpeg
    restarted in place under a viewer). The table has no channel column, so
    there is no per-channel figure.
    """
    starts = [r["first_segment_ms"] for r in rows if not r["resumed"] and r["first_segment_ms"] is not None]
    listed = [r["first_listed_ms"] for r in rows if not r["resumed"] and r["first_listed_ms"] is not None]
    long_probes = sum(1 for r in rows if r["outcome"] == "probe")
    launches = sum(1 for r in rows if not r["resumed"]) - long_probes
    relaunches = sum(1 for r in rows if r["resumed"])
    stalls = sum(1 for r in rows if r["outcome"] in STALLED)
    hours = sum(r["lived_ms"] for r in rows) / 3600000
    rate = lambda count: "%.2f" % (count / hours) if hours > 0 else "-"
    p50, p95, l50, l95 = ("%d" % round(percentile(v, p)) if v else "-" for v in (starts, listed) for p in (0.5, 0.95))
    return (f"launches={launches} relaunches={relaunches} first_segment_ms_p50={p50} first_segment_ms_p95={p95} "
            f"first_listed_ms_p50={l50} first_listed_ms_p95={l95} long_probes={long_probes} "
            f"started={len(starts)} startup_timeouts={sum(1 for r in rows if r['outcome'] == 'startup_timeout')} "
            f"stalls={stalls} viewing_hours={hours:.2f} stalls_per_hour={rate(stalls)} "
            f"relaunches_per_hour={rate(relaunches)}")


def summary(rows):
    """Overall, then per UTC day of the launch's end."""
    if not rows:
        return ["summary overall launches=0"]
    days = {}
    for row in rows:
        day = datetime.fromtimestamp(row["ended_ms"] / 1000, timezone.utc).strftime("%Y-%m-%d")
        days.setdefault(day, []).append(row)
    return ["summary overall " + score(rows)] + [f"summary {day} {score(days[day])}" for day in sorted(days)]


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
    for line in summary(remux_runs(Path(mount) / "iptv.db", since)):
        print(line)


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["--remux-runs"]:
            path, window = sys.argv[2], (sys.argv[3:4] or ["0"])[0]
            for line in summary(remux_runs(path, cutoff(window, time.time()))):
                print(line)
        else:
            main(*sys.argv[1:])
    except (OSError, RuntimeError, ValueError, KeyError, IndexError, OverflowError, csv.Error, sqlite3.Error,
            subprocess.SubprocessError):
        sys.exit("Timeline unavailable. Check the time window, containers and IPTV database (or the export file).")
