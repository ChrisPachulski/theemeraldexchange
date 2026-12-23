"""Deterministic scene sampling: N short scenes spread over a title."""
import math
import random


def pick_scene_starts(duration, count, scene_secs, seed=1, edge_frac=0.05):
    """Candidate start times (seconds), one per equal slice of the runtime.

    The first and last `edge_frac` (logos, credits) are skipped. Each slice
    gets one scene at a seeded random offset inside it, so the same title,
    seed and settings always give the same scenes and no two overlap.
    """
    if duration <= 0 or count <= 0 or scene_secs <= 0 or duration < scene_secs:
        return []
    lo = duration * edge_frac
    hi = duration * (1 - edge_frac) - scene_secs
    if hi <= lo:
        return [max(0.0, (duration - scene_secs) / 2)]
    count = max(1, min(count, int((hi - lo + scene_secs) // scene_secs)))
    width = (hi - lo + scene_secs) / count
    rng = random.Random(f"{seed}:{round(duration)}:{count}:{scene_secs}")
    slack = max(0.0, width - scene_secs)
    return [lo + i * width + rng.random() * slack for i in range(count)]


def snap_to_keyframe(candidate, keyframes, latest_start):
    """Whole-second start at or just after the first keyframe >= candidate.

    The transcoder seeks in whole seconds (`-ss N`), so the start is the
    first whole second at or after that keyframe: ffmpeg then decodes less
    than a second of lead-in. With no keyframe known the candidate is rounded.
    """
    after = [k for k in keyframes if k >= candidate - 1e-6]
    start = math.ceil(min(after) - 1e-6) if after else round(candidate)
    return max(0, min(start, math.floor(latest_start)))


def sample_scenes(duration, count, scene_secs, seed, keyframes_near):
    """Scene starts (whole seconds), keyframe-snapped, in order, no overlap.

    `keyframes_near(t)` returns keyframe times around t (may be empty).
    """
    latest = max(0.0, duration - scene_secs)
    starts = []
    for cand in pick_scene_starts(duration, count, scene_secs, seed):
        start = snap_to_keyframe(cand, keyframes_near(cand), latest)
        if not starts or start >= starts[-1] + scene_secs:
            starts.append(start)
    return starts
