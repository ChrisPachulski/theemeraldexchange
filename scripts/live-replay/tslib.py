"""MPEG-TS reading and in-place surgery for the live replay rig.

Dependency-free (python3 >= 3.9). A transport stream is a run of 188-byte
packets. Timestamps live in two places: PCR in the adaptation field (33-bit
base at 90 kHz plus a 9-bit extension) and PTS/DTS in PES headers (33 bits at
90 kHz). Everything here works on a ``bytearray`` holding whole packets.
"""

import struct

PKT = 188
SYNC = 0x47
NULL_PID = 0x1FFF
WRAP = 1 << 33
HZ = 90000

H264_TYPES = (0x1B,)
HEVC_TYPES = (0x24,)
VIDEO_TYPES = (0x01, 0x02, 0x1B, 0x24)
AUDIO_TYPES = (0x03, 0x04, 0x0F, 0x11, 0x81, 0x87)


class TsError(ValueError):
    pass


def check(buf):
    """Raise unless ``buf`` is whole, sync-aligned packets."""
    if len(buf) % PKT:
        raise TsError("length %d is not a multiple of 188" % len(buf))
    for off in range(0, len(buf), PKT):
        if buf[off] != SYNC:
            raise TsError("lost sync at byte %d" % off)


def is_aligned(buf):
    if not buf or len(buf) % PKT:
        return False
    step = max(1, (len(buf) // PKT) // 64) * PKT
    return all(buf[off] == SYNC for off in range(0, len(buf), step))


def count(buf):
    return len(buf) // PKT


def pid_of(buf, off):
    return ((buf[off + 1] & 0x1F) << 8) | buf[off + 2]


def header(buf, off):
    """(pid, pusi, tei, afc, cc, payload_offset or None)."""
    b1, b2, b3 = buf[off + 1], buf[off + 2], buf[off + 3]
    pid = ((b1 & 0x1F) << 8) | b2
    afc = (b3 >> 4) & 3
    payload = None
    if afc & 1:
        payload = off + 4
        if afc & 2:
            payload += 1 + buf[off + 4]
        if payload >= off + PKT:
            payload = None
    return pid, bool(b1 & 0x40), bool(b1 & 0x80), afc, b3 & 0x0F, payload


def pcr_offset(buf, off):
    """Byte offset of the 6-byte PCR field, or None."""
    if (buf[off + 3] >> 4) & 2 and buf[off + 4] >= 7 and buf[off + 5] & 0x10:
        return off + 6
    return None


def read_pcr(buf, at):
    """(base 90 kHz, extension 27 MHz remainder)."""
    b = buf[at:at + 6]
    base = (b[0] << 25) | (b[1] << 17) | (b[2] << 9) | (b[3] << 1) | (b[4] >> 7)
    return base, ((b[4] & 1) << 8) | b[5]


def write_pcr(buf, at, base, ext):
    base %= WRAP
    buf[at] = (base >> 25) & 0xFF
    buf[at + 1] = (base >> 17) & 0xFF
    buf[at + 2] = (base >> 9) & 0xFF
    buf[at + 3] = (base >> 1) & 0xFF
    buf[at + 4] = ((base & 1) << 7) | 0x7E | ((ext >> 8) & 1)
    buf[at + 5] = ext & 0xFF


def read_ts(buf, at):
    """Decode a 5-byte PTS/DTS field."""
    return (
        ((buf[at] >> 1) & 0x07) << 30
        | buf[at + 1] << 22
        | (buf[at + 2] >> 1) << 15
        | buf[at + 3] << 7
        | buf[at + 4] >> 1
    )


def write_ts(buf, at, value):
    """Encode a 5-byte PTS/DTS field, keeping the 4-bit prefix."""
    value %= WRAP
    buf[at] = (buf[at] & 0xF0) | ((value >> 30) & 0x07) << 1 | 1
    buf[at + 1] = (value >> 22) & 0xFF
    buf[at + 2] = ((value >> 15) & 0x7F) << 1 | 1
    buf[at + 3] = (value >> 7) & 0xFF
    buf[at + 4] = (value & 0x7F) << 1 | 1


def pes_fields(buf, off):
    """For a packet that starts a PES: (pts_at, dts_at, es_offset).

    Offsets are absolute; ``pts_at``/``dts_at`` are None when absent. Returns
    None when the packet does not begin a PES whose header fits inside it.
    """
    pid, pusi, _tei, _afc, _cc, p = header(buf, off)
    end = off + PKT
    if not pusi or p is None or p + 9 > end:
        return None
    if buf[p] != 0 or buf[p + 1] != 0 or buf[p + 2] != 1:
        return None
    if (buf[p + 6] & 0xC0) != 0x80:
        return None
    flags = buf[p + 7] >> 6
    hlen = buf[p + 8]
    es = p + 9 + hlen
    if es > end:
        return None
    pts_at = p + 9 if flags & 2 and hlen >= 5 else None
    dts_at = p + 14 if flags == 3 and hlen >= 10 else None
    return pts_at, dts_at, es


def programs(buf, limit=20000):
    """Parse the first PAT and PMT: {pmt_pid, pcr_pid, streams{pid: type}}."""
    pmt_pid = None
    out = {"pmt_pid": None, "pcr_pid": None, "streams": {}}
    for i in range(min(count(buf), limit)):
        off = i * PKT
        pid, pusi, _tei, _afc, _cc, p = header(buf, off)
        if not pusi or p is None:
            continue
        if pid == 0 and pmt_pid is None:
            s = p + 1 + buf[p]
            slen = ((buf[s + 1] & 0x0F) << 8) | buf[s + 2]
            q = s + 8
            while q + 4 <= s + 3 + slen - 4:
                prog = (buf[q] << 8) | buf[q + 1]
                if prog:
                    pmt_pid = ((buf[q + 2] & 0x1F) << 8) | buf[q + 3]
                    break
                q += 4
        elif pmt_pid is not None and pid == pmt_pid:
            s = p + 1 + buf[p]
            if buf[s] != 0x02:
                continue
            slen = ((buf[s + 1] & 0x0F) << 8) | buf[s + 2]
            out["pmt_pid"] = pmt_pid
            out["pcr_pid"] = ((buf[s + 8] & 0x1F) << 8) | buf[s + 9]
            q = s + 12 + (((buf[s + 10] & 0x0F) << 8) | buf[s + 11])
            stop = min(s + 3 + slen - 4, off + PKT)
            while q + 5 <= stop:
                epid = ((buf[q + 1] & 0x1F) << 8) | buf[q + 2]
                out["streams"][epid] = buf[q]
                q += 5 + (((buf[q + 3] & 0x0F) << 8) | buf[q + 4])
            return out
    return out


def pids_by_kind(buf):
    """(video_pid, audio_pid, info) from the PMT; either may be None."""
    info = programs(buf)
    video = next((p for p, t in info["streams"].items() if t in VIDEO_TYPES), None)
    audio = next((p for p, t in info["streams"].items() if t in AUDIO_TYPES), None)
    return video, audio, info


def pcrs(buf, pid=None):
    """[(packet_index, base90k)] for every PCR (on ``pid`` when given)."""
    out = []
    for i in range(count(buf)):
        off = i * PKT
        at = pcr_offset(buf, off)
        if at is not None and (pid is None or pid_of(buf, off) == pid):
            out.append((i, read_pcr(buf, at)[0]))
    return out


def stamps(buf, pid):
    """[(packet_index, pts, dts)] for each PES start on ``pid`` (raw 33-bit)."""
    out = []
    for i in range(count(buf)):
        off = i * PKT
        if pid_of(buf, off) != pid:
            continue
        f = pes_fields(buf, off)
        if f is None or f[0] is None:
            continue
        pts = read_ts(buf, f[0])
        out.append((i, pts, read_ts(buf, f[1]) if f[1] is not None else pts))
    return out


def unwrap(values):
    """Undo 33-bit wraps so a wrapped clock reads as continuous."""
    out, add, prev = [], 0, None
    for v in values:
        if prev is not None:
            if v - prev < -WRAP // 2:
                add += WRAP
            elif v - prev > WRAP // 2:
                add -= WRAP
        prev = v
        out.append(v + add)
    return out


def packet_times(buf, pid=None):
    """Seconds since the first PCR for every packet, PCR-interpolated.

    Packets before the first PCR get 0; after the last they extrapolate at the
    final measured rate. Returns [] when the stream carries fewer than two PCRs.
    """
    marks = pcrs(buf, pid)
    if len(marks) < 2:
        return []
    idx = [m[0] for m in marks]
    val = unwrap([m[1] for m in marks])
    n = count(buf)
    out = [0.0] * n
    base = val[0]
    for k in range(len(idx) - 1):
        i0, i1 = idx[k], idx[k + 1]
        t0, t1 = (val[k] - base) / HZ, (val[k + 1] - base) / HZ
        step = (t1 - t0) / (i1 - i0)
        for i in range(i0, i1):
            out[i] = t0 + step * (i - i0)
    # The tail keeps the mean rate, not the last (noisy) interval.
    rate = ((val[-1] - base) / HZ) / max(1, idx[-1] - idx[0])
    last_t = (val[-1] - base) / HZ
    for i in range(idx[-1], n):
        out[i] = last_t + rate * (i - idx[-1])
    return out


def packet_at(times, seconds):
    """First packet index whose time is >= ``seconds``."""
    lo, hi = 0, len(times)
    while lo < hi:
        mid = (lo + hi) // 2
        if times[mid] < seconds:
            lo = mid + 1
        else:
            hi = mid
    return lo


def shift_timestamps(buf, delta, start=0, end=None):
    """Add ``delta`` 90 kHz ticks (mod 2^33) to every PCR, PTS and DTS in
    packets [start, end). Returns the number of fields rewritten."""
    n = count(buf)
    end = n if end is None else min(end, n)
    changed = 0
    for i in range(start, end):
        off = i * PKT
        at = pcr_offset(buf, off)
        if at is not None:
            base, ext = read_pcr(buf, at)
            write_pcr(buf, at, base + delta, ext)
            changed += 1
        if buf[off + 1] & 0x40:
            f = pes_fields(buf, off)
            if f is not None:
                for field in f[:2]:
                    if field is not None:
                        write_ts(buf, field, read_ts(buf, field) + delta)
                        changed += 1
    return changed


def make_null(buf, i):
    off = i * PKT
    buf[off:off + 4] = b"\x47\x1f\xff\x10"
    buf[off + 4:off + PKT] = b"\xff" * (PKT - 4)


def null_pid(buf, pids, start=0, end=None):
    """Replace packets on ``pids`` in [start, end) with null packets, keeping
    every byte offset (and so the pacing) unchanged. Returns the count."""
    pids = set(pids)
    n = count(buf)
    end = n if end is None else min(end, n)
    hit = 0
    for i in range(start, end):
        if pid_of(buf, i * PKT) in pids:
            make_null(buf, i)
            hit += 1
    return hit


def renumber_cc(buf, pid):
    """Rewrite continuity counters on ``pid`` so they run without a gap."""
    cc = None
    for i in range(count(buf)):
        off = i * PKT
        if pid_of(buf, off) != pid:
            continue
        has_payload = (buf[off + 3] >> 4) & 1
        if cc is None:
            cc = buf[off + 3] & 0x0F
        elif has_payload:
            cc = (cc + 1) & 0x0F
        buf[off + 3] = (buf[off + 3] & 0xF0) | cc


def cc_errors(buf):
    """Count continuity-counter breaks per PID (nulls and duplicates ignored)."""
    last, errors = {}, {}
    for i in range(count(buf)):
        off = i * PKT
        pid = pid_of(buf, off)
        if pid == NULL_PID or not (buf[off + 3] >> 4) & 1:
            continue
        cc = buf[off + 3] & 0x0F
        if pid in last and cc != ((last[pid] + 1) & 0x0F) and cc != last[pid]:
            errors[pid] = errors.get(pid, 0) + 1
        last[pid] = cc
    return errors


def drop_packets(buf, indices):
    """A new bytearray without the given packet indices."""
    gone = set(indices)
    out = bytearray()
    for i in range(count(buf)):
        if i not in gone:
            out += buf[i * PKT:(i + 1) * PKT]
    return out


def pes_units(buf, pid, start=0, end=None):
    """Elementary-stream extents per PES on ``pid``.

    Yields (first_packet_index, [(absolute_offset, length), ...]).
    """
    n = count(buf)
    end = n if end is None else min(end, n)
    cur = None
    for i in range(start, end):
        off = i * PKT
        ppid, pusi, _tei, _afc, _cc, p = header(buf, off)
        if ppid != pid or p is None:
            continue
        if pusi:
            if cur is not None:
                yield cur
            f = pes_fields(buf, off)
            es = f[2] if f is not None else p
            cur = (i, [(es, off + PKT - es)] if es < off + PKT else [])
        elif cur is not None:
            cur[1].append((p, off + PKT - p))
    if cur is not None:
        yield cur


def _nal_type(codec, byte):
    return (byte >> 1) & 0x3F if codec == "hevc" else byte & 0x1F


def nal_positions(buf, extents, codec):
    """[(absolute_offset_of_header_byte, nal_type)] inside one PES."""
    data = bytearray()
    for at, ln in extents:
        data += buf[at:at + ln]
    out = []
    pos = data.find(b"\x00\x00\x01")
    while pos != -1 and pos + 3 < len(data):
        want = pos + 3
        for at, ln in extents:
            if want < ln:
                out.append((at + want, _nal_type(codec, data[pos + 3])))
                break
            want -= ln
        pos = data.find(b"\x00\x00\x01", pos + 3)
    return out


# H.264: 7 SPS, 8 PPS -> 12 filler. HEVC: 32 VPS, 33 SPS, 34 PPS -> 38 filler.
PARAM_SETS = {"h264": (7, 8), "hevc": (32, 33, 34)}
FILLER = {"h264": 12, "hevc": 38}
KEYFRAME_NALS = {"h264": (5,), "hevc": (16, 17, 18, 19, 20, 21)}


def neuter_param_sets(buf, pid, codec, start=0, end=None):
    """Retype every parameter-set NAL in [start, end) as filler data.

    One header byte changes per NAL, so packet layout, pacing and timestamps
    stay intact while a decoder sees no SPS/PPS (or VPS) until ``end``.
    """
    hit = 0
    for _first, extents in pes_units(buf, pid, start, end):
        for at, kind in nal_positions(buf, extents, codec):
            if kind in PARAM_SETS[codec]:
                if codec == "hevc":
                    buf[at] = (buf[at] & 0x81) | (FILLER[codec] << 1)
                else:
                    buf[at] = (buf[at] & 0xE0) | FILLER[codec]
                hit += 1
    return hit


def keyframes(buf, pid, codec):
    """Packet indices of PES starts that carry a keyframe slice."""
    out = []
    for first, extents in pes_units(buf, pid):
        kinds = [k for _at, k in nal_positions(buf, extents, codec)]
        if any(k in KEYFRAME_NALS[codec] for k in kinds):
            out.append(first)
    return out


def param_set_packets(buf, pid, codec):
    """Packet indices of PES starts that carry a decodable parameter set."""
    out = []
    for first, extents in pes_units(buf, pid):
        kinds = [k for _at, k in nal_positions(buf, extents, codec)]
        if any(k in PARAM_SETS[codec] for k in kinds):
            out.append(first)
    return out


def corrupt(buf, rng, start, end, drop_rate=0.02, flip_rate=0.01, protect=(0,)):
    """Damage packets in [start, end): drop some (continuity errors), flip
    payload bytes in others, and set transport_error on a few. PAT stays whole.
    Returns (new_buffer, kept_indices, stats)."""
    drops, flips, tei = set(), 0, 0
    protect = set(protect)
    for i in range(start, min(end, count(buf))):
        off = i * PKT
        pid = pid_of(buf, off)
        if pid in protect or pid == NULL_PID:
            continue
        r = rng.random()
        if r < drop_rate:
            drops.add(i)
        elif r < drop_rate + flip_rate:
            _pid, _pusi, _tei, _afc, _cc, p = header(buf, off)
            if p is None or p + 24 >= off + PKT:
                continue
            for _ in range(rng.randint(1, 6)):
                at = rng.randrange(p + 20, off + PKT)
                buf[at] ^= 1 << rng.randrange(8)
            flips += 1
            if rng.random() < 0.3:
                buf[off + 1] |= 0x80
                tei += 1
    kept = [i for i in range(count(buf)) if i not in drops]
    return drop_packets(buf, drops), kept, {
        "dropped_packets": len(drops), "bit_flipped_packets": flips, "transport_error_packets": tei,
    }


def summary(buf):
    """Cheap facts for meta.json: pids, PCR span, raw clock regressions."""
    video, audio, info = pids_by_kind(buf)
    marks = pcrs(buf, info["pcr_pid"])
    span = 0.0
    if len(marks) >= 2:
        v = unwrap([m[1] for m in marks])
        span = (v[-1] - v[0]) / HZ
    return {
        "packets": count(buf),
        "video_pid": video,
        "audio_pid": audio,
        "stream_types": {str(p): "0x%02x" % t for p, t in sorted(info["streams"].items())},
        "pcr_span_s": round(span, 3),
    }


def build_packet(pid, payload, cc=0, pusi=False, pcr=None):
    """One packet (tests and the keepalive synth); stuffs via the adaptation field."""
    room = PKT - 4 - len(payload)
    af = b""
    if pcr is not None:
        if room < 8:
            raise TsError("payload too long for a PCR packet")
        field = bytearray(b"\x10" + b"\x00" * 6)
        write_pcr(field, 1, pcr, 0)
        af = bytes([room - 1]) + bytes(field) + b"\xff" * (room - 8)
    elif room < 0:
        raise TsError("payload too long for one packet")
    elif room == 1:
        af = b"\x00"
    elif room >= 2:
        af = bytes([room - 1, 0]) + b"\xff" * (room - 2)
    ctl = (0x30 if af else 0x10) | (cc & 0x0F)
    return struct.pack(">BHB", SYNC, (0x4000 if pusi else 0) | pid, ctl) + af + bytes(payload)


def build_pes(stream_id, pts, dts=None, es=b""):
    flags = 0xC0 if dts is not None else 0x80
    hlen = 10 if dts is not None else 5
    body = bytearray(b"\x00\x00\x01" + bytes([stream_id]) + b"\x00\x00\x80" + bytes([flags, hlen]))
    body += bytes([0x31 if dts is not None else 0x21]) + b"\x00" * 4
    write_ts(body, 9, pts)
    if dts is not None:
        body += b"\x11" + b"\x00" * 4
        write_ts(body, 14, dts)
    return bytes(body + es)
