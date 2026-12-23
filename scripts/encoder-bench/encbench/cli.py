"""Command line: run, grade, report."""
import argparse
import fcntl
import fnmatch
import json
import os
import shlex
import signal
import sys
import tempfile
import time

from . import argvpatch, gate, media, report, runner, titles
from .journal import Journal

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_LABEL = "unlabelled run"


def _env(name, default):
    return os.environ.get(name) or default


def build_parser():
    p = argparse.ArgumentParser(
        prog="bench.py",
        description="VMAF and bitrate of the transcoder's real ffmpeg argv, per scene and arm.",
    )
    sub = p.add_subparsers(dest="command", required=True)

    def common(sp):
        sp.add_argument("--out-dir", default="encoder-bench-out")
        sp.add_argument("--anchor-family", default="h264",
                        help="family whose curve BD-rate is measured against")
        sp.add_argument("--vmaf-targets", default="93",
                        help="comma list of VMAF scores to price in kbps")

    def running(sp):
        common(sp)
        sp.add_argument("--arms-file", default=os.path.join(HERE, "arms.json"))
        sp.add_argument("--arms", default="*", help="comma list of arm-id globs to run")
        sp.add_argument("--encoder", default=_env("TRANSCODER_HW_ENCODER", "cpu"),
                        help="encoder family the transcoder resolved: cpu, vaapi or qsv")
        sp.add_argument("--no-vaapi-hw-decode", action="store_true",
                        help="the boot probe for the full-hardware pipeline failed")
        sp.add_argument("--ffmpeg-encode", default=_env("TRANSCODER_FFMPEG_BIN", "ffmpeg"))
        sp.add_argument("--ffmpeg-vmaf", default=_env("ENCODER_BENCH_FFMPEG_VMAF", ""),
                        help="ffmpeg with libvmaf (default: --ffmpeg-encode)")
        sp.add_argument("--ffprobe", default=_env("ENCODER_BENCH_FFPROBE", ""),
                        help="default: ffprobe next to --ffmpeg-encode")
        sp.add_argument("--print-args-cmd",
                        default=_env("ENCODER_BENCH_PRINT_ARGS", "transcoder print-args"))
        sp.add_argument("--scenes", type=int, default=6)
        sp.add_argument("--scene-secs", type=float, default=8.0)
        sp.add_argument("--seed", type=int, default=1)
        sp.add_argument("--vmaf-model", default="vmaf_v0.6.1")
        sp.add_argument("--vmaf-threads", type=int, default=2)
        sp.add_argument("--vmaf-nice", type=int, default=19)
        sp.add_argument("--nice", type=int, default=10, help="niceness of the encodes")
        sp.add_argument("--no-align-check", action="store_true")
        sp.add_argument("--until", default="", help="HH:MM (this machine's clock): hard stop")
        sp.add_argument("--max-minutes", type=float, default=0, help="hard stop after N minutes")
        sp.add_argument("--max-window-hours", type=float, default=8.0)
        sp.add_argument("--health-url", default=_env("ENCODER_BENCH_HEALTH_URL", ""),
                        help="transcoder /health URL; yield while it reports sessions")
        sp.add_argument("--max-active", type=int, default=0)
        sp.add_argument("--max-load", type=float, default=4.0,
                        help="yield while the 1-minute load average is above this (0: off)")
        sp.add_argument("--max-cpu-busy", type=float, default=0,
                        help="yield while this fraction of all CPUs is busy before a step (0: off)")
        sp.add_argument("--yield-on-process", action="append", default=[],
                        help="yield while a process with this text in its command line runs")
        sp.add_argument("--plex-url", default=_env("ENCODER_BENCH_PLEX_URL", ""),
                        help="Plex server URL; with the token in env "
                             "ENCODER_BENCH_PLEX_TOKEN, yield to ANY Plex session "
                             "(direct play included)")
        sp.add_argument("--yield-sleep", type=float, default=30.0)
        sp.add_argument("--tmp-dir", default="")
        sp.add_argument("--max-tmp-mb", type=int, default=4096)
        sp.add_argument("--min-free-mb", type=int, default=1024)
        sp.add_argument("--step-timeout", type=float, default=900.0)
        sp.add_argument("--retry-failed", action="store_true")
        sp.add_argument("--label", default=DEFAULT_LABEL,
                        help="stamped on every result, e.g. where and on what this ran")

    run = sub.add_parser("run", help="bench the titles the tuning work may see")
    running(run)
    run.add_argument("--titles-file", required=True)
    run.add_argument("--dry-run", action="store_true",
                     help="print each arm's argv; encode nothing")

    grade = sub.add_parser("grade", help="bench the sealed titles; per-class numbers only")
    running(grade)
    grade.add_argument("--sealed-titles-file", required=True)
    grade.add_argument("--round", required=True, help="name of this grading round")
    grade.add_argument("--force", action="store_true", help="regrade an existing round")
    grade.add_argument("--allow-partial", action="store_true",
                       help="write the grade from what finished, marked incomplete")

    rep = sub.add_parser("report", help="rebuild summary.json / summary.md from results.jsonl")
    common(rep)

    pick = sub.add_parser("pick-titles",
                          help="choose tuning and sealed titles from media-core's media.db")
    pick.add_argument("--db", required=True, help="media.db (opened read-only, immutable)")
    pick.add_argument("--titles-out", required=True)
    pick.add_argument("--sealed-out", required=True)
    pick.add_argument("--seed", type=int, default=1)
    pick.add_argument("--per-class", type=int, default=2)
    pick.add_argument("--sealed-per-class", type=int, default=1)
    pick.add_argument("--max-titles", type=int, default=10)
    pick.add_argument("--max-sealed", type=int, default=5)
    pick.add_argument("--min-minutes", type=float, default=10)
    pick.add_argument("--arms-file", default=os.path.join(HERE, "arms.json"))
    pick.add_argument("--encoder", default=_env("TRANSCODER_HW_ENCODER", "cpu"))
    pick.add_argument("--print-args-cmd",
                      default=_env("ENCODER_BENCH_PRINT_ARGS", "transcoder print-args"))

    bun = sub.add_parser("bundle", help="write the one results file (no titles, no paths)")
    bun.add_argument("--out-dir", default="encoder-bench-out")
    bun.add_argument("--file", required=True)
    bun.add_argument("--part", action="append", default=[], metavar="NAME=STATUS",
                     help="status of one part of the evening, recorded in the file")
    return p


def _pick_titles(args, log):
    encoder = args.encoder.strip().lower()
    with open(args.arms_file, encoding="utf-8") as fh:
        arms = argvpatch.expand_arms(json.load(fh), encoder)
    baseline = next((a for a in arms if a["baseline"]), None)
    if baseline is None:
        raise SystemExit("arms file has no baseline arm")
    rows = titles.read_candidates(args.db, int(args.min_minutes * 60))
    tuning, sealed = titles.pick(
        rows,
        titles.reencode_check(shlex.split(args.print_args_cmd), baseline["request"], encoder),
        seed=args.seed, tune_per_class=args.per_class,
        sealed_per_class=args.sealed_per_class,
        max_tune=args.max_titles, max_sealed=args.max_sealed,
    )
    if not tuning:
        raise SystemExit("no title in the database would be re-encoded; nothing to bench")
    titles.write_titles(args.titles_out, tuning, f"tuning titles, seed {args.seed}")
    titles.write_titles(args.sealed_out, sealed,
                        f"SEALED titles, seed {args.seed}: only `grade` reads this")
    counts = {}
    for _, klass in tuning:
        counts[klass] = counts.get(klass, 0) + 1
    log(f"picked {len(tuning)} tuning and {len(sealed)} sealed titles from "
        f"{len(rows)} video files; tuning classes: {counts}")
    return 0


def _targets(args):
    return tuple(float(t) for t in args.vmaf_targets.split(",") if t.strip())


def write_summary(records, out_dir, args, stem="summary", include_titles=True, title=None,
                  extra=None):
    summary = report.summarise(records, args.anchor_family, _targets(args), include_titles)
    summary.update(extra or {})
    with open(os.path.join(out_dir, f"{stem}.json"), "w", encoding="utf-8") as fh:
        json.dump(summary, fh, indent=1, sort_keys=True)
        fh.write("\n")
    with open(os.path.join(out_dir, f"{stem}.md"), "w", encoding="utf-8") as fh:
        fh.write(report.markdown(summary, title or "Encoder bench summary"))
    return summary


def _config(args, log):
    ffprobe = args.ffprobe
    if not ffprobe:
        head, tail = os.path.split(args.ffmpeg_encode)
        ffprobe = os.path.join(head, "ffprobe") if head and tail == "ffmpeg" else "ffprobe"
    vmaf_bin = args.ffmpeg_vmaf or args.ffmpeg_encode
    now = time.time()
    deadline = None
    if args.until:
        deadline = gate.parse_until(args.until, max_hours=args.max_window_hours)
    if args.max_minutes > 0:
        deadline = min(deadline or float("inf"), now + args.max_minutes * 60)
    tmp_root = args.tmp_dir or os.path.join(
        os.environ.get("TRANSCODER_TMP_DIR") or tempfile.gettempdir(), "encoder-bench"
    )
    cfg = {
        "encoder": args.encoder.strip().lower(),
        "vaapi_hw_decode": not args.no_vaapi_hw_decode,
        "ffmpeg_encode": args.ffmpeg_encode,
        "ffmpeg_vmaf": vmaf_bin,
        "ffprobe": ffprobe,
        "print_args_cmd": shlex.split(args.print_args_cmd),
        "scenes": args.scenes,
        "scene_secs": args.scene_secs,
        "segment_secs": 2,
        "seed": args.seed,
        "vmaf_model": args.vmaf_model,
        "vmaf_threads": max(1, args.vmaf_threads),
        "vmaf_nice": args.vmaf_nice,
        "nice": args.nice,
        "align_check": not args.no_align_check,
        "deadline": deadline,
        "tmp_dir": tmp_root,
        "max_tmp_mb": args.max_tmp_mb,
        "min_free_mb": args.min_free_mb,
        "step_timeout": args.step_timeout,
        "retry_failed": args.retry_failed,
        "label": args.label,
        "dry_run": bool(getattr(args, "dry_run", False)),
    }
    if not cfg["dry_run"] and not media.has_filter(vmaf_bin, "libvmaf"):
        raise SystemExit(
            f"{vmaf_bin} has no libvmaf filter; pass --ffmpeg-vmaf (see README, 'The scorer')"
        )
    yield_gate = gate.YieldGate(
        health_url=args.health_url,
        max_active=args.max_active,
        max_load=args.max_load if args.max_load > 0 else None,
        max_cpu_busy=args.max_cpu_busy if args.max_cpu_busy > 0 else None,
        process_names=args.yield_on_process,
        plex_url=args.plex_url,
        plex_token=os.environ.get("ENCODER_BENCH_PLEX_TOKEN", ""),
        retry_secs=args.yield_sleep,
        log=log,
    )
    return cfg, yield_gate


def _load_arms(args, encoder):
    with open(args.arms_file, encoding="utf-8") as fh:
        doc = json.load(fh)
    globs = [g.strip() for g in args.arms.split(",") if g.strip()]
    arms = [
        a for a in argvpatch.expand_arms(doc, encoder)
        if any(fnmatch.fnmatch(a["id"], g) for g in globs)
    ]
    if not arms:
        raise SystemExit("no arms selected")
    return arms, doc.get("reference", {})


def _run(args, titles_file, journal_path, private_path, log):
    cfg, yield_gate = _config(args, log)
    arms, reference = _load_arms(args, cfg["encoder"])
    titles = runner.read_titles(titles_file)
    os.makedirs(cfg["tmp_dir"], exist_ok=True)
    # One bench per temp root, so two runs can never encode at the same time.
    lock = open(os.path.join(cfg["tmp_dir"], "encoder-bench.lock"), "w")  # noqa: SIM115
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        raise SystemExit("another encoder bench is running on this temp dir") from None
    journal = Journal(journal_path)
    bench = runner.Bench(
        cfg, arms, reference, journal, runner.PrivateMap(private_path), yield_gate, log
    )
    log(f"{len(titles)} titles, {len(arms)} arms, encoder {cfg['encoder']}, "
        f"label: {cfg['label']}")
    try:
        why = bench.run(titles)
    except KeyboardInterrupt:
        why = "interrupted"
    return journal, why, yield_gate


def main(argv=None):
    args = build_parser().parse_args(argv)

    def on_term(_signum, _frame):  # `docker stop`: unwind like Ctrl-C, cleaning up
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, on_term)

    def log(msg):
        print(f"{time.strftime('%H:%M:%S')} {msg}", flush=True)

    if args.command == "pick-titles":
        return _pick_titles(args, log)
    out = args.out_dir
    os.makedirs(out, exist_ok=True)
    if args.command == "bundle":
        parts = dict(p.split("=", 1) for p in args.part if "=" in p)
        text = titles.bundle(out, parts)
        with open(args.file, "w", encoding="utf-8") as fh:
            fh.write(text)
        log(f"wrote {args.file}")
        return 0
    if args.command == "report":
        journal = Journal(os.path.join(out, "results.jsonl"))
        write_summary(journal.all(), out, args)
        log(f"wrote {out}/summary.json and summary.md")
        return 0

    private = os.path.join(out, "private")
    if args.command == "run":
        journal, why, yg = _run(
            args, args.titles_file, os.path.join(out, "results.jsonl"),
            os.path.join(private, "title-map.json"), log,
        )
        if not args.dry_run:
            write_summary(journal.all(), out, args)
        log(f"finished: {why}; yielded {yg.waited_secs:.0f}s; results in {out}/")
        # 0: everything done. 4: stopped early (results so far are written).
        return 0 if why == "done" else 4

    # grade: per-title results stay under private/, only class numbers leave.
    stem = f"grade-{args.round}"
    if os.path.exists(os.path.join(out, f"{stem}.json")) and not args.force:
        raise SystemExit(f"round {args.round} is already graded (one grade per round)")
    journal, why, yg = _run(
        args, args.sealed_titles_file,
        os.path.join(private, f"sealed-{args.round}.jsonl"),
        os.path.join(private, "sealed-title-map.json"), lambda msg: None,
    )
    if why != "done" and not (args.allow_partial and journal.all()):
        log(f"sealed run incomplete ({why}); run the same command again to resume. "
            "No grade written.")
        return 3
    summary = write_summary(
        journal.all(), out, args, stem=stem, include_titles=False,
        title=f"Sealed-set grade, round {args.round}"
        + ("" if why == "done" else f" (INCOMPLETE: {why})"),
        extra={"complete": why == "done"},
    )
    log(f"graded {summary['counts']['titles']} sealed titles; wrote {out}/{stem}.json and .md")
    return 0 if why == "done" else 4


if __name__ == "__main__":
    sys.exit(main())
