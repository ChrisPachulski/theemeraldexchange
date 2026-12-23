#!/usr/bin/env python3
"""Run every capture in a set through the engine's ffmpeg command line.

  sweep.py --set DIR --seconds 50 --out /tmp/sweep [--pace burst8] [--only 101,104]

Starts an origin on a free port, launches the engine's ffmpeg arguments once
per stream id (no supervisor: nothing is killed or redialled), watches each
output playlist with score.py, and prints one line per capture plus a JSON
file per capture in --out. It answers: which fault shapes show up at the
ffmpeg level, and what would the supervisor's stderr reader have seen.
"""

import argparse
import concurrent.futures
import json
import os
import shutil
import sys
import threading

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402
import engine_ffmpeg  # noqa: E402
import origin  # noqa: E402
import score  # noqa: E402


def one(base, sid, out, seconds, reencode):
    work = os.path.join(out, sid)
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    url = "%s/live/u/p/%s.ts" % (base, sid)
    box = {}

    def watch():
        box["score"] = score.watch(os.path.join(work, "index.m3u8"), duration=seconds - 1,
                                   poll=0.5)

    th = threading.Thread(target=watch)
    th.start()
    eng = engine_ffmpeg.run(url, work, seconds, reencode=reencode)
    th.join()
    res = {"id": sid, "engine": eng, "score": box.get("score")}
    with open(os.path.join(out, "%s.json" % sid), "w") as f:
        json.dump(res, f, indent=1)
    for name in os.listdir(work):
        if name.endswith(".ts"):
            os.unlink(os.path.join(work, name))
    return res


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--set", required=True, help="a synth.py output directory")
    ap.add_argument("--out", required=True, help="scratch directory for HLS output and results")
    ap.add_argument("--seconds", type=float, default=50.0)
    ap.add_argument("--pace", type=origin.parse_pace, default=("recorded", 0.0))
    ap.add_argument("--only", help="comma-separated stream ids")
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--follow-reencode", action="store_true",
                    help="when the first launch asks for a re-encode, run a second launch that does")
    a = ap.parse_args(argv)
    if capture.inside_git_checkout(os.path.dirname(os.path.abspath(a.out))):
        ap.error("--out must be outside the git checkout")
    with open(os.path.join(a.set, "manifest.json")) as f:
        entries = json.load(f)["streams"]
    if a.only:
        entries = {k: v for k, v in entries.items() if k in set(a.only.split(","))}
    streams = {sid: origin.Stream(sid, capture.load(os.path.join(a.set, e["dir"])), a.pace)
               for sid, e in sorted(entries.items())}
    srv = origin.Origin(("127.0.0.1", 0), streams, hold_s=a.seconds + 30)
    threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.2}, daemon=True).start()
    base = "http://127.0.0.1:%d" % srv.server_address[1]
    os.makedirs(a.out, exist_ok=True)
    print("%-4s %-22s %7s %4s %6s %6s %-5s %s" % ("id", "capture", "first", "segs", "stalls",
                                                 "stall_s", "dec", "engine stderr reader / supervisor deadlines"))
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=a.jobs) as pool:
            jobs = [(sid, pool.submit(one, base, sid, a.out, a.seconds, False)) for sid in streams]
            for sid, job in jobs:
                r = job.result()
                rows = [("", r)]
                if a.follow_reencode and any(v["verdict"] == "reencode" for v in r["engine"]["verdicts"]):
                    again = one(base, sid, os.path.join(a.out, "reencode"), a.seconds, True)
                    rows.append(("re-encode: ", again))
                for prefix, row in rows:
                    e, s = row["engine"], row["score"] or {}
                    dec = (s.get("decode") or {}).get("ok")
                    notes = list(e["supervisor_would"])
                    if e["exit_code"] is not None:
                        notes.append("ffmpeg exit %s after %.1f s (provider_sent=%s%s)" % (
                            e["exit_code"], e["lived_s"], e["provider_sent"],
                            ", http %s" % e["http_status"] if e["http_status"] else ""))
                    print("%-4s %-22s %7s %4d %6s %6s %-5s %s" % (
                        sid, entries[sid]["dir"],
                        "-" if e["first_segment_ms"] is None else "%.1fs" % (e["first_segment_ms"] / 1000),
                        e["segments_opened"], s.get("stalls", "-"), s.get("stalled_s", "-"),
                        {True: "ok", False: "BAD", None: "-"}[dec], prefix + ("; ".join(notes) or "steady")))
                    sys.stdout.flush()
    finally:
        srv.shutdown()
        srv.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
