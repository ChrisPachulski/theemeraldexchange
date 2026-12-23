#!/usr/bin/env python3
"""Which seconds of a window did a recording miss? Judged from the file alone.

Every coded picture of the recording is identified by a hash of its slice data
and looked up in the source stream the tuner was broadcasting, so a picture
counts only if it is there bit for bit (a damaged one is missing). The tuner's
replay is a pure function of the wall clock (position = unix time modulo the
loop), so an identified picture has a broadcast time. Expected: every picture
whose last byte went out inside [start, stop], less the scripted outage. The
tuner's log settles only which lap of the loop a picture came from.

argv[1]: JSON {cache, recordings: [{served, on_disk, source, start_unix_ms,
stop_unix_ms, connections, uncarried}]}. Prints one verdict per recording.
"""
import hashlib
import json
import os
import pickle
import re
import subprocess
import sys

import numpy as np

PACKET = 188
WRAP = (1 << 33) * 300
CODECS = {0x01: "mpeg2", 0x02: "mpeg2", 0x1B: "h264", 0x24: "hevc"}


def packets(path):
    data = np.fromfile(path, np.uint8)
    for o in range(min(PACKET, len(data))):
        if (data[o:o + PACKET * 5:PACKET] == 0x47).all():
            break
    n = (len(data) - o) // PACKET
    return data[o:o + n * PACKET].reshape(n, PACKET)


def section(p):
    at = 4 + (1 + p[4] if p[3] & 0x20 else 0)
    return p[at + 1 + p[at]:]


def tables(pk, pid):
    """(video pid, codec, audio pid, pcr pid) from the first PAT and PMT."""
    starts = (pk[:, 1] & 0x40) != 0
    pat = section(pk[np.flatnonzero((pid == 0) & starts)[0]])
    pmt_pid = next((int(pat[i + 2]) & 0x1F) << 8 | int(pat[i + 3]) for i in range(8, 180, 4) if pat[i] or pat[i + 1])
    pmt = [int(b) for b in section(pk[np.flatnonzero((pid == pmt_pid) & starts)[0]])]
    end = 3 + ((pmt[1] & 0xF) << 8 | pmt[2]) - 4
    i = 12 + ((pmt[10] & 0xF) << 8 | pmt[11])
    video = codec = audio = None
    while i + 5 <= end:
        es = (pmt[i + 1] & 0x1F) << 8 | pmt[i + 2]
        if pmt[i] in CODECS and video is None:
            video, codec = es, CODECS[pmt[i]]
        elif pmt[i] not in CODECS and audio is None:
            audio = es
        i += 5 + ((pmt[i + 3] & 0xF) << 8 | pmt[i + 4])
    return video, codec, audio, (pmt[8] & 0x1F) << 8 | pmt[9]


def elementary(pk, pid, want):
    """The payload of one PID, and for each byte run the packet it came from."""
    idx = np.flatnonzero((pid == want) & ((pk[:, 3] & 0x10) != 0))
    raw = pk[idx].tobytes()
    parts, offs, src, at = [], [], [], 0
    for k, n in enumerate(idx):
        b = k * PACKET
        o = b + 4 + (1 + raw[b + 4] if raw[b + 3] & 0x20 else 0)
        if raw[b + 1] & 0x40 and raw[o:o + 3] == b"\0\0\1":
            o += 9 + raw[o + 8]
        if o >= b + PACKET:
            continue
        parts.append(raw[o:b + PACKET])
        offs.append(at)
        src.append(int(n))
        at += b + PACKET - o
    return b"".join(parts), np.array(offs), np.array(src)


def pictures(es, codec):
    """[(hash of the picture's slice data, offset of its last byte)]."""
    out = []
    if codec == "mpeg2":
        marks = [(m.start(), es[m.start() + 3]) for m in re.finditer(rb"\x00\x00\x01[\x00\xb3\xb7\xb8]", es)]
        for (a, code), (b, _) in zip(marks, marks[1:] + [(len(es), 0)]):
            first = es.find(b"\0\0\1\1", a, b) if code == 0 else -1
            if first >= 0:
                body = es[first:b].rstrip(b"\0")
                out.append((hashlib.blake2b(body, digest_size=12).digest(), first + len(body) - 1))
        return out
    marks = [m.start() for m in re.finditer(rb"\x00\x00\x01", es)]
    h, last = None, 0
    for a, b in zip(marks, marks[1:] + [len(es)]):
        if b - a < 6:
            continue
        head = es[a + 3]
        if codec == "h264":
            slice_, first = (head & 31) in (1, 5), es[a + 4] & 0x80
        else:
            slice_, first = (head >> 1 & 63) < 32, es[a + 5] & 0x80
        if not slice_:
            continue
        if first and h is not None:
            out.append((h.digest(), last))
        if first or h is None:
            h = hashlib.blake2b(digest_size=12)
        body = es[a:b].rstrip(b"\0")
        h.update(body)
        last = a + len(body) - 1
    if h is not None:
        out.append((h.digest(), last))
    return out


def read(path):
    pk = packets(path)
    pid = (pk[:, 1].astype(np.int32) & 0x1F) << 8 | pk[:, 2]
    video, codec, audio, clock = tables(pk, pid)
    es, offs, src = elementary(pk, pid, video)
    pics = pictures(es, codec)
    last_packet = src[np.searchsorted(offs, [e for _, e in pics], side="right") - 1] if pics else np.array([])
    return pk, pid, audio, clock, [h for h, _ in pics], last_packet


def source(cache, path):
    """The broadcast's pictures: hash -> places in the loop, when each is sent
    (seconds into the loop) and the loop length, as softtuner replays them."""
    st = os.stat(path)
    out = os.path.join(cache, f"{os.path.basename(path)}-{st.st_size}-{st.st_mtime_ns}.v1.pickle")
    if os.path.exists(out):
        with open(out, "rb") as f:
            return pickle.load(f)
    pk, pid, _, clock, hashes, last = read(path)
    has = np.flatnonzero((pid == clock) & ((pk[:, 3] & 0x20) != 0) & (pk[:, 4] > 6) & ((pk[:, 5] & 0x10) != 0))
    b = pk[has].astype(np.int64)
    pcr = ((b[:, 6] << 25) + (b[:, 7] << 17) + (b[:, 8] << 9) + (b[:, 9] << 1) + (b[:, 10] >> 7)) * 300 + ((b[:, 10] & 1) << 8) + b[:, 11]
    pcr = np.concatenate([[0], np.cumsum(np.diff(pcr) % WRAP)])
    rate = pcr[-1] / (has[-1] - has[0])  # ticks per packet, for the ends
    edge = np.array([0, len(pk)])
    at = np.interp(np.arange(len(pk) + 1), np.concatenate([[edge[0]], has, [edge[1]]]),
                   np.concatenate([[-has[0] * rate], pcr, [pcr[-1] + (len(pk) - has[-1]) * rate]]))
    at -= at[0]
    probe = json.loads(subprocess.check_output(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts", "-of", "json", path]))
    pts = sorted({int(p["pts"]) for p in probe["packets"] if "pts" in p})
    steps = np.diff(pts)
    frame = int(np.bincount(steps[steps < 90000]).argmax())
    loop = pts[-1] - pts[0] + frame
    if abs(loop - at[-1] / 300) >= 9000:
        loop = at[-1] / 300  # softtuner then loops on the PCR
    if at[-1] / 300 > loop:
        at *= loop * 300 / at[-1]
    places = {}
    for i, h in enumerate(hashes):
        places.setdefault(h, []).append(i)
    got = {"places": places, "sent": at[last] / 27e6, "loop": loop / 90e3, "n": len(hashes)}
    with open(f"{out}.{os.getpid()}", "wb") as f:
        pickle.dump(got, f)
    os.replace(f"{out}.{os.getpid()}", out)
    return got


def placed(hashes, src):
    """(place in the loop, lap counted from the file's start) per known picture."""
    out, prev, lap = [], None, 0
    for h in hashes:
        spots = src["places"].get(h)
        if not spots:
            continue
        i = spots[0] if prev is None else min(spots, key=lambda s: (s - prev - 1) % src["n"])
        # A step back of under 15 s is an overlap (a resumed recording that kept
        # what it had); further back is the loop starting over.
        if prev is not None and i < prev and (prev - i) * src["loop"] / src["n"] >= 15:
            lap += 1
        elif prev is not None and i > prev and (src["n"] - i + prev) * src["loop"] / src["n"] < 15 and lap > 0:
            lap -= 1
        out.append((i, lap))
        prev = i
    return out


def verdict(r):
    src = source(r["cache"], r["source"])
    n, loop, sent = src["n"], src["loop"], src["sent"]
    start, stop = r["start_unix_ms"] / 1000, r["stop_unix_ms"] / 1000
    want = set()
    for lap in range(int(start // loop) - 1, int(stop // loop) + 2):
        t = lap * loop + sent
        ok = (t >= start) & (t <= stop)
        for a, b in r["uncarried"]:
            ok &= ~((t >= a / 1000) & (t <= b / 1000))
        want.update((lap * n + np.flatnonzero(ok)).tolist())
    got, unknown, audio_s, served = set(), 0, 0.0, 0
    path = r["served"] or r["on_disk"]
    if path and os.path.getsize(path) > PACKET * 100:
        pk, pid, audio, _, hashes, _ = read(path)
        spots = placed(hashes, src)
        served, unknown = len(hashes), len(hashes) - len(spots)
        if audio:
            es, _, _ = elementary(pk, pid, audio)
            audio_s = round(ac3_seconds(es), 2)
        if spots:
            # A channel can be tuned long before and after it is recorded (watched,
            # or kept ready); only what lies about the window can be the file.
            m = r.get("margin_s", 4000)
            on = [(max(a / 1000 - 1.5, start - m), min(b / 1000 + 1.5, stop + m)) for a, b in r["connections"]]

            def fit(base):
                t = [(base + lap) * loop + sent[i] for i, lap in spots[:: max(1, len(spots) // 200)]]
                return sum(any(a <= x <= b for a, b in on) for x in t)

            base = max(range(int(start // loop) - 3, int(stop // loop) + 3), key=fit)
            got = {(base + lap) * n + i for i, lap in spots}
    have = want & got
    missing = sorted(want - got)
    # Gaps in seconds from the window's start; one picture alone is still a gap.
    when = [(m // n) * loop + sent[m % n] - start for m in missing]
    gaps, order = [], sorted(want)
    rank = {m: k for k, m in enumerate(order)}
    for m, t in zip(missing, when):
        if gaps and rank[m] == gaps[-1][2] + 1:
            gaps[-1][1:] = [t, rank[m]]
        else:
            gaps.append([t, t, rank[m]])
    per = loop / n
    return {
        "carried_s": round(len(want) * per, 2),
        # What a viewer lacks: a file the service will not play is no recording.
        "missing_s": round(len(want if not r["served"] else missing) * per, 2),
        "missing_if_file_were_played_s": round(len(missing) * per, 2),
        "covered_s": round(len(have) * per, 2),
        "outside_window_s": round(len(got - want) * per, 2),
        "pictures": served, "pictures_damaged_or_unknown": unknown, "audio_s": audio_s,
        "gaps": [[round(a, 1), round(b + per, 1)] for a, b, _ in gaps],
        "loop_s": round(loop, 3),
    }


AC3_WORDS = {  # frame size in 16-bit words at 48 kHz by frmsizecod / 2
    i: w for i, w in enumerate([64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768, 896, 1024, 1152, 1280])}


def ac3_seconds(es):
    at, n = es.find(b"\x0b\x77"), 0
    while 0 <= at < len(es) - 5:
        size = AC3_WORDS.get((es[at + 4] & 0x3F) >> 1, 0) * 2
        if es[at + 4] >> 6 == 0 and size and at + size <= len(es) and es[at + size:at + size + 2] in (b"\x0b\x77", b""):
            n, at = n + 1, at + size
        else:
            at = es.find(b"\x0b\x77", at + 2)
    return n * 1536 / 48000


def main():
    job = json.load(open(sys.argv[1]))
    json.dump([verdict({**r, "cache": job["cache"]}) if "connections" in r else None for r in job["recordings"]], sys.stdout)


if __name__ == "__main__":
    main()
