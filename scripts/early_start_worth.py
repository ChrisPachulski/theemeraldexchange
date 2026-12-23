"""Is IPTV_EARLY_START=1 worth it for this household? Answers YES or NO.

    python3 scripts/early_start_worth.py remux-runs.csv

Reads an export of the launch summaries (`remux_runs`, as CSV or a copy of
iptv.db) saved while early starts were off. It weighs the seconds of waiting
that early starts would save in a week against the seconds of stall they would
add when a feed fails, and says YES only when the smallest saving beats the
largest cost.

The table names no channel, on purpose, so there is one answer for the whole
household. If the export has been given a `stream_id` column, the engine's rule
for earning and losing an early start is applied to each channel and every
channel gets its own line.
"""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from live_timeline import remux_runs

# Lab figures, seconds: (least, most). A start saves what separates today's
# engine from an early start over four synthetic feeds; a failing feed costs
# the extra stall over the held-back faults that got worse. Apple TV figures
# are from a player model.
PLAYERS = {
    "web": {"saves": (5.6, 8.3), "costs": (0.4, 5.2)},
    "Apple TV": {"saves": (1.4, 5.9), "costs": (0.3, 2.7)},
}
# Share of starts on channels that have earned it, from a model of viewing
# habits: a light first week, and a regular household from the third.
SHARE = (0.36, 0.88)
FAILED = ("stall", "freeze", "eof", "error")
# The engine's rule (crates/iptv/src/remux/delivery.rs).
STEADY_MS = 600_000
DAY_MS = 86_400_000
# A provider's off-air clip, not a feed that failed under a viewer.
CLIP_MS = 20_000
MIN_STARTS = 30
MIN_DAYS = 2


def played(rows):
    """First launches that showed a picture, oldest first."""
    return sorted((r for r in rows if not r["resumed"] and r["first_segment_ms"] is not None
                   and r["outcome"] not in ("probe", "reencode", "film")
                   and not (r["outcome"] == "eof" and r["lived_ms"] < CLIP_MS)),
                  key=lambda r: r["ended_ms"] - r["lived_ms"])


def earned(rows):
    """The starts of one channel that would have been early ones."""
    steady, bad_until, early = 0, -1, []
    for r in rows:
        day = (r["ended_ms"] - r["lived_ms"]) // DAY_MS
        if steady >= STEADY_MS and day > bad_until:
            early.append(r)
        steady += r["lived_ms"]
        if r["outcome"] in FAILED:
            bad_until = r["ended_ms"] // DAY_MS + 1
    return early


def weigh(starts, player, share=(1, 1), weeks=1.0):
    """Seconds a week: ((least, most) saved, (least, most) of extra stall)."""
    lab = PLAYERS[player]
    # A start cannot save more than it took to open its first segment.
    saved = [sum(min(s, r["first_segment_ms"] / 1000) for r in starts) * k / weeks
             for s, k in zip(lab["saves"], share)]
    faults = sum(r["outcome"] in FAILED for r in starts)
    return saved, [faults * c * k / weeks for c, k in zip(lab["costs"], share)]


def verdict(starts, player):
    """Both sides grow with the share of early starts, so it cancels out."""
    saved, extra = weigh(starts, player)
    return saved[0] > extra[1]


def line(name, starts, share, weeks):
    faults = sum(r["outcome"] in FAILED for r in starts)
    out = [f"{name}: {len(starts)} starts, {faults} of them ended by a fault"]
    for player in PLAYERS:
        saved, extra = weigh(starts, player, share, weeks)
        out.append(f"  {player}: saves {saved[0]:.0f} to {saved[1]:.0f} s a week, "
                   f"adds {extra[0]:.0f} to {extra[1]:.0f} s of stall: "
                   f"{'YES' if verdict(starts, player) else 'NO'}")
    return out


def report(rows):
    starts = played(rows)
    if not starts:
        return ["ANSWER: NO. The export has no launch that showed a picture."]
    days = max((max(r["ended_ms"] for r in rows) - min(r["ended_ms"] for r in rows)) / DAY_MS, 1)
    weeks = days / 7
    channels = {}
    for r in starts:
        channels.setdefault(r["channel"], []).append(r)
    named = None not in channels
    counted, share = starts, SHARE
    out = []
    if named:
        early = {c: earned(rs) for c, rs in channels.items()}
        counted, share = [r for rs in early.values() for r in rs], (1, 1)
        for c, rs in sorted(early.items(), key=lambda kv: -len(kv[1])):
            if rs:
                out += line(f"channel {c}", rs, share, weeks)
        out.append(f"{len(counted)} of {len(starts)} starts would have been early ones.")
    out += line("household", counted, share, weeks)
    if not named:
        out.append("No figure per channel: the launch summaries do not name channels.")
    if len(starts) < MIN_STARTS or days < MIN_DAYS:
        return out + [f"ANSWER: NO, not yet. {len(starts)} starts over {days:.1f} days is too little to go on."]
    yes = bool(counted) and all(verdict(counted, p) for p in PLAYERS)
    if yes:
        # Today's engine saves nothing about a pause that ends within 12 s.
        spare = min((weigh(counted, p)[0][0] - weigh(counted, p)[1][1]) / PLAYERS[p]["costs"][1] for p in PLAYERS)
        if any(r["outcome"] in FAILED for r in counted):
            worst = min(weigh(counted, p)[0][0] / weigh(counted, p)[1][1] for p in PLAYERS)
            out.append("This counts a second of stall like a second of waiting. The answer turns to NO if a "
                       f"stall bothers you more than {worst:.1f} times as much.")
        out.append(f"Pauses under 12 s are not in the export. YES holds for up to {spare * share[0] / weeks:.0f} "
                   "of them a week on early starts.")
    return out + ["ANSWER: YES" if yes else
                  "ANSWER: NO. At worst the added stall outweighs the time saved on one of the players."]


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__.split("\n\n")[1].strip())
    try:
        print("\n".join(report(remux_runs(sys.argv[1]))))
    except (OSError, KeyError, ValueError) as error:
        sys.exit(f"cannot read the export: {type(error).__name__}: {error}")
