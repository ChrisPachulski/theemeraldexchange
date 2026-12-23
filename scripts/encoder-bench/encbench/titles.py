"""Pick bench titles from media-core's database, read-only and seeded.

Two disjoint lists come out: the tuning list (what `run` measures and the
tuning work may look at) and the sealed list (only `grade` reads it). A title
is eligible only if the transcoder would really re-encode its video for the
baseline arm's client, which is asked of `transcoder print-args`, not guessed.

Classes come from what the database knows. It stores the HDR format, codec
and height of each file and nothing about content, so HDR and Dolby Vision
get their own class and everything else is labelled by codec and size
(`sdr hevc 2160p`). Film grain, animation, sport and dark are NOT inferred:
the owner can edit the class column of a titles file.
"""
import json
import os
import random
import sqlite3

from . import media

QUERY = """
SELECT path, container, size_bytes, duration_secs, video_codec, video_height,
       video_profile, {tag} AS video_codec_tag, hdr_format, audio_tracks_json
FROM media_files
WHERE video_codec IS NOT NULL AND TRIM(video_codec) != ''
  AND duration_secs >= ?
ORDER BY path
"""


def classify(row):
    hdr = (row["hdr_format"] or "").strip().lower()
    if hdr.startswith("dolby vision"):
        return "dolby vision"
    if hdr:
        return "hdr"
    height = row["video_height"] or 0
    size = ("2160p" if height > 1088 else "1080p" if height > 720
            else "720p" if height > 576 else "sd")
    return f"sdr {str(row['video_codec']).strip().lower()} {size}"


def read_candidates(db_path, min_secs=600):
    """Rows of media_files that hold video, as dicts. Opens the DB immutable:
    no lock, no journal, nothing written next to it."""
    uri = "file:" + os.path.abspath(db_path).replace("?", "%3f") + "?mode=ro&immutable=1"
    con = sqlite3.connect(uri, uri=True)
    con.row_factory = sqlite3.Row
    try:
        cols = {r[1] for r in con.execute("PRAGMA table_info(media_files)")}
        tag = "video_codec_tag" if "video_codec_tag" in cols else "NULL"
        return [dict(r) for r in con.execute(QUERY.format(tag=tag), (min_secs,))]
    finally:
        con.close()


def grant_file(row):
    return {
        "path": row["path"], "container": row["container"],
        "size_bytes": row["size_bytes"] or 0, "duration_secs": row["duration_secs"],
        "video_codec": row["video_codec"], "video_height": row["video_height"],
        "video_profile": row["video_profile"], "video_codec_tag": row["video_codec_tag"],
        "hdr_format": row["hdr_format"],
        "audio_tracks_json": row["audio_tracks_json"] or "[]",
        "subtitle_tracks_json": "[]",
    }


def pick(rows, would_reencode, seed=1, tune_per_class=2, sealed_per_class=1,
         max_tune=10, max_sealed=5, max_checks_per_class=40, exists=os.path.exists):
    """(tuning, sealed): lists of (path, class), disjoint, deterministic.

    HDR and Dolby Vision come first, then the SDR classes from the largest
    down, so the caps cut the rarest SDR shapes.
    """
    by_class = {}
    for row in rows:
        by_class.setdefault(classify(row), []).append(row)
    order = sorted(by_class, key=lambda c: (c not in ("dolby vision", "hdr"),
                                            -len(by_class[c]), c))
    tuning, sealed = [], []
    for klass in order:
        pool = by_class[klass]
        random.Random(f"{seed}:{klass}").shuffle(pool)
        good, checks = [], 0
        for row in pool:
            if len(good) >= tune_per_class + sealed_per_class or checks >= max_checks_per_class:
                break
            if not exists(row["path"]):
                continue
            checks += 1
            if would_reencode(row):
                good.append(row["path"])
        # A class with a single usable title goes to tuning; sealed needs a spare.
        take = min(tune_per_class, max(1, len(good) - sealed_per_class)) if good else 0
        for path in good[:take]:
            if len(tuning) < max_tune:
                tuning.append((path, klass))
        for path in good[take:take + sealed_per_class]:
            if len(sealed) < max_sealed:
                sealed.append((path, klass))
    return tuning, sealed


def reencode_check(print_args_cmd, request, encoder):
    """Ask the transcoder whether the baseline arm re-encodes this file."""
    def check(row):
        req = dict(request, file=grant_file(row), encoder=encoder)
        try:
            return bool(media.print_args(print_args_cmd, req).get("reencodes_video"))
        except media.StepError:
            return False
    return check


def write_titles(path, titles, header):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(f"# {header}\n# path<TAB>class (edit the class if you know better)\n")
        for title, klass in titles:
            fh.write(f"{title}\t{klass}\n")


def bundle(out_dir, parts=None):
    """The one file to take away: part statuses, the summary, sealed grades,
    and the predictor's totals (grade-preencode.sh) when they are there.

    Refuses to produce anything that contains a path or file name from the
    private maps.
    """
    doc = {"parts": parts or {}, "summary": None, "grades": {}, "predictor": None}
    predictor = os.path.join(out_dir, "predictor.json")
    if os.path.exists(predictor):
        with open(predictor, encoding="utf-8") as fh:
            doc["predictor"] = json.load(fh)
    summary = os.path.join(out_dir, "summary.json")
    if os.path.exists(summary):
        with open(summary, encoding="utf-8") as fh:
            doc["summary"] = json.load(fh)
    for name in sorted(os.listdir(out_dir)) if os.path.isdir(out_dir) else []:
        if name.startswith("grade-") and name.endswith(".json"):
            with open(os.path.join(out_dir, name), encoding="utf-8") as fh:
                doc["grades"][name[len("grade-"):-len(".json")]] = json.load(fh)
    # First in the file: the one number the evening is for, from the tuning
    # titles and, separately, from the sealed ones nobody tuned on.
    doc = {"hevc_vs_h264": {
        "tuning": (doc["summary"] or {}).get("headline"),
        "sealed": next((g.get("headline") for g in doc["grades"].values()), None),
    }, **doc}
    text = json.dumps(doc, indent=1) + "\n"
    private = os.path.join(out_dir, "private")
    for name in os.listdir(private) if os.path.isdir(private) else []:
        if not name.endswith("title-map.json"):
            continue
        with open(os.path.join(private, name), encoding="utf-8") as fh:
            for entry in json.load(fh).get("titles", {}).values():
                for secret in (entry["path"], os.path.basename(entry["path"])):
                    if secret and secret in text:
                        raise ValueError("results would contain a title path; not written")
    return text
