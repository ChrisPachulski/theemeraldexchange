#!/usr/bin/env python3
"""Run on the NAS every five minutes. Preview until explicitly given --apply."""

import argparse
import fcntl
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import time
import unicodedata
from urllib.parse import urlencode

BASE = {"sonarr": "http://localhost:8989/tv", "radarr": "http://localhost:7878/movies"}
ROOT = Path("/mnt/user/data")
COMPLETE = PurePosixPath("/data/usenet/complete")


def request(service, path, method="GET", body=None):
    # The API key never leaves the container.
    command = r'''key=$(sed -n "s:.*<ApiKey>\(.*\)</ApiKey>.*:\1:p" /config/config.xml)
    test -n "$key" || exit 1
    exec curl -fsS --max-time 40 -H "X-Api-Key: $key" -H "Content-Type: application/json" "$@"'''
    args = [
        "docker",
        "exec",
        "-i",
        service,
        "sh",
        "-c",
        command,
        "_",
        "-X",
        method,
        BASE[service] + "/api/v3/" + path,
    ]
    if body is not None:
        args.extend(["--data-binary", "@-"])
    data = subprocess.check_output(args, input=json.dumps(body).encode(), timeout=50)
    return json.loads(data) if data.strip() else {}


def normalize(title):
    return re.sub("[^a-z0-9]", "", unicodedata.normalize("NFKD", title.lower()))


def match_episode(name, episodes):
    # Require the embedded episode title, never use the release's season offset.
    match = re.fullmatch(r"(.+?)\.S\d+E\d+\.(.+?)\.(?:480|576|720|1080|2160)p\..+", name, re.I)
    if not match:
        return None
    title = normalize(match[2])
    matches = [e for e in episodes if normalize(e.get("title") or "") == title]
    return matches[0] if len(title) >= 6 and len(matches) == 1 else None


def local(path):
    rel = PurePosixPath(path).relative_to("/data")
    target = ROOT / rel
    if ".." in rel.parts or target.resolve() != target:
        raise ValueError("unsafe path")
    return target


def probe(service, path):
    raw = subprocess.check_output(
        [
            "docker",
            "exec",
            service,
            f"/app/{service}/bin/ffprobe",
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,height,channels:stream_tags=language:format=duration",
            "-of",
            "json",
            str(path),
        ],
        timeout=35,
    )
    data = json.loads(raw)
    audio = [s for s in data["streams"] if s["codec_type"] == "audio"]
    height = max(s["height"] for s in data["streams"] if s["codec_type"] == "video")
    return dict(
        height=height,
        seconds=round(float(data["format"]["duration"])),
        audio=[s.get("tags", {}).get("language", "und") for s in audio],
        channels=max(s["channels"] for s in audio),
    )


def source(row):
    folder = PurePosixPath(row["outputPath"])
    if folder.parent != COMPLETE or folder.name != row["title"]:
        raise ValueError("unexpected folder")
    files = list(local(folder).iterdir())
    videos = [p for p in files if p.suffix.lower() in {".mkv", ".mp4", ".avi", ".m4v", ".ts"}]
    if (
        len(files) != 1
        or len(videos) != 1
        or videos[0].stem != row["title"]
        or videos[0].is_symlink()
        or not videos[0].is_file()
    ):
        raise ValueError("unexpected contents")
    if time.time() - videos[0].stat().st_mtime < 300:
        raise ValueError("file too recent")
    return folder / videos[0].name


def catalog(series_id):
    episodes = request("sonarr", f"episode?seriesId={series_id}")
    files = request("sonarr", f"episodefile?seriesId={series_id}")
    return episodes, {file["id"]: file for file in files}


def queue(service):
    page = request(service, "queue?pageSize=2000&includeSeries=true&includeEpisode=true")
    if page["totalRecords"] != len(page["records"]):
        raise ValueError("incomplete queue")
    return page["records"]


def action(incoming, existing):
    if min(incoming["seconds"], existing["seconds"]) < 300 or abs(
        incoming["seconds"] - existing["seconds"]
    ) > min(90, existing["seconds"] * 0.05):
        return "review"
    a, b = set(incoming["audio"]), set(existing["audio"])
    if "eng" not in a & b or "und" in a | b:
        return "review"
    if (
        incoming["height"] <= existing["height"]
        and a <= b
        and incoming["channels"] <= existing["channels"]
    ):
        return "keep"
    if (
        incoming["height"] >= 1080
        and existing["height"] <= 720
        and b <= a
        and incoming["channels"] >= existing["channels"]
    ):
        return "upgrade"
    return "review"


def corrupt(service, path):
    # A missing tool, IO outage or timeout is never evidence of bad media.
    result = subprocess.run(
        [
            "docker",
            "exec",
            service,
            f"/app/{service}/bin/ffprobe",
            "-v",
            "error",
            "-show_format",
            str(path),
        ],
        capture_output=True,
        timeout=35,
    )
    return result.returncode == 1 and b"Invalid data found when processing input" in result.stderr


def plan(service, row, catalogs):
    reasons = [m for group in row.get("statusMessages", []) for m in group["messages"]]
    if row.get("protocol") != "usenet" or row.get("downloadClient") != "SABnzbd":
        return {"action": "review"}
    if (row["trackedDownloadState"] == "importPending" and not reasons) or (
        reasons
        and all(
            re.search("temporarily unavailable|file is in use|locked by another process", m, re.I)
            for m in reasons
        )
    ):
        return {"action": "retry"}
    if len(reasons) == 1 and re.search(r"corrupt|invalid (?:video|media) file", reasons[0], re.I):
        path = source(row)
        info = local(path).stat()
        if (
            info.st_size
            and time.time() - info.st_mtime > 3600
            and corrupt(service, path)
            and len(list(local(path.parent).iterdir())) == 1
        ):
            return dict(
                action="quarantine", path=str(path), size=info.st_size, modified=info.st_mtime_ns
            )
    if service != "sonarr":
        return {"action": "review"}
    if len(reasons) != 1 or "release was matched to series by ID" not in reasons[0]:
        return {"action": "review"}
    sid = row["seriesId"]
    if sid not in catalogs:
        catalogs[sid] = catalog(sid)
    episodes, files = catalogs[sid]
    episode = match_episode(row["title"], episodes)
    prefix = normalize(re.split(r"\.S\d+E\d+\.", row["title"], flags=re.I)[0])
    series = normalize(row["series"]["title"])
    if (
        not episode
        or not episode["hasFile"]
        or len(series) < 4
        or not (prefix == series or prefix.startswith(series + "theseries"))
    ):
        return {"action": "review"}
    old = files[episode["episodeFileId"]]
    if sum(e.get("episodeFileId") == old["id"] for e in episodes) != 1:
        return {"action": "review"}
    src = source(row)
    if (
        not old["path"].startswith("/data/media/")
        or local(old["path"]).stat().st_size != old["size"]
    ):
        return {"action": "review"}
    a, b = probe("sonarr", src), probe("sonarr", old["path"])
    return dict(
        action=action(a, b),
        episode=episode["id"],
        previous=old["id"],
        path=str(src),
        library=old["path"],
        incoming=a,
        existing=b,
    )


def command(service, body):
    job = request(service, "command", "POST", body)
    for _ in range(45):
        time.sleep(2)
        result = request(service, f"command/{job['id']}")
        if result["status"] == "completed":
            return
        if result["status"] in ("failed", "aborted", "cancelled"):
            break
    raise RuntimeError("command incomplete")


def upgrade(row, decision):
    candidates = request(
        "sonarr",
        "manualimport?"
        + urlencode({"downloadId": row["downloadId"], "filterExistingFiles": "false"}),
    )
    (candidate,) = candidates
    if (
        candidate["path"] != decision["path"]
        or candidate["rejections"]
        or candidate["quality"]["quality"]["resolution"] != decision["incoming"]["height"]
        or candidate["series"]["id"] != row["seriesId"]
    ):
        raise ValueError("manual import mismatch")
    old = local(decision["library"])
    backup = local(f"/data/quarantine/import-recovery/{int(decision['previous'])}")
    backup.mkdir(parents=True, exist_ok=True)
    # A hard link survives Sonarr replacing the library entry.
    saved = backup / old.name
    if not saved.exists():
        os.link(old, saved)
    if saved.is_symlink() or not saved.samefile(old):
        raise ValueError("backup conflict")
    item = {k: candidate[k] for k in ("path", "quality", "languages", "releaseGroup")}
    item.update(seriesId=row["seriesId"], episodeIds=[decision["episode"]])
    command("sonarr", {"name": "ManualImport", "files": [item], "importMode": "copy"})
    new = request("sonarr", f"episode/{decision['episode']}")["episodeFileId"]
    file = request("sonarr", f"episodefile/{new}")
    if new == decision["previous"] or probe("sonarr", file["path"]) != decision["incoming"]:
        raise RuntimeError("replacement not verified")


def current(service, row):
    rows = [r for r in queue(service) if r.get("downloadId") == row["downloadId"]]
    keys = (
        "id",
        "status",
        "trackedDownloadState",
        "title",
        "outputPath",
        "seriesId",
        "episodeId",
        "movieId",
    )
    return len(rows) == 1 and all(rows[0].get(k) == row.get(k) for k in keys)


def quarantine(service, row, decision):
    path = source(row)
    info = local(path).stat()
    if (
        str(path) != decision["path"]
        or info.st_size != decision["size"]
        or info.st_mtime_ns != decision["modified"]
        or not corrupt(service, path)
    ):
        raise ValueError("file changed")
    directory = local(f"/data/quarantine/import-recovery/{service}-{int(row['id'])}")
    directory.mkdir(parents=True, exist_ok=False)
    local(path.parent).rename(directory / path.parent.name)
    # Preserve the original payload even if the API call fails. Never
    # submit a second replacement request for this job after a timeout.
    request(
        service,
        f"queue/{row['id']}?removeFromClient=false&blocklist=true&skipRedownload=false",
        "DELETE",
    )


def perform(service, row, decision):
    if not current(service, row):
        raise ValueError("queue changed")
    if decision["action"] == "quarantine":
        quarantine(service, row, decision)
        return
    if decision["action"] == "retry":
        source(row)
        name = "DownloadedEpisodesScan" if service == "sonarr" else "DownloadedMoviesScan"
        command(
            service,
            {"name": name, "path": row["outputPath"], "downloadClientId": row["downloadId"]},
        )
        return
    if decision["action"] not in ("keep", "upgrade") or service != "sonarr":
        raise ValueError("manual review required")
    episode = request(service, f"episode/{decision['episode']}")
    if episode["episodeFileId"] != decision["previous"]:
        raise ValueError("library changed")
    if source(row) != PurePosixPath(decision["path"]):
        raise ValueError("source changed")
    if decision["action"] == "upgrade":
        upgrade(row, decision)
        if not current(service, row):
            return
    # Ignore only this completed job. Never purge SAB history or files.
    request(
        service,
        f"queue/{row['id']}?removeFromClient=false&blocklist=false&skipRedownload=true",
        "DELETE",
    )


DELAYS = [600, 1800, 7200]


def run(args):
    state_file = args.state / "state.json"
    last = state_file.read_text() if state_file.exists() else "{}"
    state = json.loads(last)
    now = int(time.time())
    checked = 0
    errors = 0
    catalogs = {}

    def save():
        nonlocal last
        encoded = json.dumps(state)
        if encoded == last:
            return
        tmp = state_file.with_suffix(".tmp")
        tmp.write_text(encoded)
        tmp.replace(state_file)
        last = encoded

    def record(**event):
        line = json.dumps(dict(time=int(time.time()), **event))
        print(line, flush=True)
        if args.apply:
            with (args.state / "activity.jsonl").open("a") as log:
                print(line, file=log)

    for service in BASE:
        if args.service and service != args.service:
            continue
        try:
            rows = queue(service)
        except Exception as exc:
            record(service=service, error=type(exc).__name__)
            errors += 1
            continue
        for row in rows:
            download = row.get("downloadId")
            if (
                row.get("trackedDownloadState") not in ("importPending", "importBlocked")
                or row.get("status") != "completed"
                or not download
                or (args.only and row["id"] not in args.only)
            ):
                continue
            key = f"{service}/{download}/{row['id']}"
            entry = state.setdefault(key, dict(due=now + 600, attempts=0))
            entry["seen"] = now
            if args.apply and (entry.get("done") or (not args.only and entry["due"] > now)):
                continue
            if checked >= args.limit:
                break
            checked += 1
            try:
                result = plan(service, row, catalogs)
                op = result["action"]
                if entry["attempts"] >= len(DELAYS):
                    op = result["action"] = "review"
                if op == "review":
                    entry["due"] = now + 86400
                record(key=key, title=row["title"], **result)
                if args.apply and op != "review":
                    entry["due"] = now + DELAYS[min(entry["attempts"], len(DELAYS) - 1)]
                    entry["attempts"] += 1
                    save()
                    perform(service, row, result)
                    entry["done"] = op != "retry"
                    record(key=key, submitted=op)
            except Exception as exc:
                entry["due"] = now + 3600
                errors += 1
                record(key=key, error=type(exc).__name__)
            if args.apply:
                save()
    if args.apply:
        state = {k: v for k, v in state.items() if now - v["seen"] < 30 * 86400}
        save()
    print("checked", checked, "errors", errors)
    return int(bool(errors))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state", type=Path, required=True)
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--only", type=int, nargs="+")
    parser.add_argument("--service", choices=BASE)
    parser.add_argument("--limit", type=int, default=8)
    args = parser.parse_args()
    if args.only and not args.service:
        parser.error("--only needs --service")
    if not 1 <= args.limit <= 100:
        parser.error("--limit must be between 1 and 100")
    os.umask(0o077)
    args.state.mkdir(parents=True, exist_ok=True)
    with (args.state / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        raise SystemExit(run(args))
