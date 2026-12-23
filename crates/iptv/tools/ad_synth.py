#!/usr/bin/env python3
"""Synthetic broadcasts for ad-eval that do NOT share the detector's assumptions.

    python3 ad_synth.py OUT_DIR [--only NAME ...] [--jobs N] [--set dev|held|all]

Writes OUT_DIR/<set>/<name>.ts and OUT_DIR/<set>/labels.csv (ad-eval's label
format; `name.ts,,` for a broadcast with no advertising). Two sets with
different seeds and layouts: `dev` to work against, `held` to look at only
when a change is finished.

What varies, on purpose: black+silent gaps of 0-1 s that are inside the spot's
slot or added on top of it, joins with no gap at all (hard cut, sound running
on), spots not on 5 s steps, advertising louder than the programme or not,
the logo's corner, size and opacity, picture sources shared by programme and
advertising, and broadcasts with no advertising: sport, news with full-screen
graphics, drama with fades to black and titles without the logo.

Still synthetic: it finds bugs and wrong assumptions, it is not a score.
"""
import argparse, os, random, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

W, H, FPS = 480, 270, 25
FR = 1.0 / FPS

def q(x):
    """Quantise to whole frames."""
    return round(x * FPS) / FPS

def picture(rng):
    """A moving picture source; the same pool serves programme and adverts."""
    seed = rng.randrange(1, 10**6)
    kind = rng.choice(["test", "test", "grad", "grad", "cell", "life", "bars"])
    hue = rng.randrange(0, 360)
    if kind == "test":
        z = rng.uniform(0.45, 0.9)
        x, y = rng.uniform(0, 1 - z), rng.uniform(0, 1 - z)
        src = (f"testsrc2=s={W}x{H}:r={FPS},crop=iw*{z:.3f}:ih*{z:.3f}:iw*{x:.3f}:ih*{y:.3f},"
               f"scale={W}:{H}:flags=fast_bilinear,hue=h={hue}")
    elif kind == "grad":
        typ = rng.choice(["linear", "radial", "circular", "spiral"])
        src = (f"gradients=s=240x136:r={FPS}:seed={seed}:speed={rng.uniform(0.01,0.08):.3f}:"
               f"nb_colors={rng.randrange(3,8)}:type={typ},scale={W}:{H}:flags=fast_bilinear")
    elif kind == "cell":
        src = (f"cellauto=s=160x90:r={FPS}:rule={rng.choice([18,30,45,73,105,110,150])}:seed={seed},"
               f"scale={W}:{H}:flags=neighbor,hue=h={hue}")
    elif kind == "life":
        src = (f"life=s=96x54:r=5:seed={seed}:mold=8:life_color=#C0D080:death_color=#402010,"
               f"fps={FPS},scale={W}:{H}:flags=bilinear,hue=h={hue}")
    else:
        src = (f"smptehdbars=s={W}x{H}:r={FPS},hue=h=t*{rng.uniform(20,90):.1f}+{hue},"
               f"noise=alls={rng.randrange(6,25)}:allf=t")
    return src

def logo_filter(logo):
    """The channel logo: an outlined box with a bar in it, drawn on a scene."""
    if logo is None:
        return ""
    w, h, op = logo["w"], logo["h"], logo["opacity"]
    mx, my = logo["mx"], logo["my"]
    x = mx if logo["corner"] in (0, 2) else W - mx - w
    y = my if logo["corner"] in (0, 1) else H - my - h
    t = max(2, h // 8)
    return (f",drawbox=x={x}:y={y}:w={w}:h={h}:color=white@{op}:t={t}"
            f",drawbox=x={x + w // 4}:y={y + h // 3}:w={w // 2}:h={h // 3}:color=white@{op}:t=fill")

def sound(rng, db):
    """A sound source at `db` (0 = programme level)."""
    seed = rng.randrange(1, 10**6)
    kind = rng.choice(["melody", "melody", "noise", "chord"])
    a, b = seed * 12.9898 % 97 + 1.7, seed * 78.233 % 89 + 0.3
    if kind == "melody":
        src = (f"aevalsrc='0.25*sin(2*PI*(250+{rng.randrange(60,160)}*floor(7*abs(sin(floor(t*{rng.choice([3,4,5,6])})*{a:.4f}+{b:.4f}))))*t)"
               f"+0.15*sin(2*PI*(700+{rng.randrange(80,220)}*floor(5*abs(sin(floor(t*3)*{b:.4f}+{a:.4f}))))*t)':s=22050")
    elif kind == "noise":
        src = (f"anoisesrc=c={rng.choice(['pink','brown','white'])}:r=22050:a=0.5:seed={seed},"
               f"bandpass=f={rng.randrange(400,2500)}:w={rng.randrange(600,1800)},"
               f"dynaudnorm=f=150:g=5:p=0.35:m=40,tremolo=f={rng.uniform(2,9):.2f}:d=0.85,volume=14dB,alimiter=limit=0.8")
    else:
        f0 = rng.randrange(110, 440)
        src = (f"aevalsrc='0.2*sin(2*PI*{f0}*t)*(0.6+0.4*sin(2*PI*{rng.uniform(0.5,3):.2f}*t))"
               f"+0.15*sin(2*PI*{f0*1.5:.1f}*t)+0.1*sin(2*PI*{f0*2.01:.1f}*t)*abs(sin(2*PI*{rng.uniform(1,4):.2f}*t))':s=22050")
    return src + f",volume={db:.1f}dB,aformat=sample_rates=22050:channel_layouts=mono"

SILENCE = "anullsrc=r=22050:cl=mono"

class Broadcast:
    def __init__(self, name, seed, logo):
        self.name, self.rng, self.logo = name, random.Random(seed), logo
        self.video, self.audio, self.truth = [], [], []
        self.vt = self.at = 0.0
        self.lead = 0.0          # sound already spent as silence at the next piece's head

    # -- low level
    def v(self, src, dur, with_logo):
        dur = q(dur)
        self.video.append((src + (logo_filter(self.logo) if with_logo else "") + ",setsar=1,format=yuv420p", dur))
        self.vt += dur

    def a(self, src, dur):
        dur -= self.lead
        self.lead = 0.0
        assert dur > 0.05, (self.name, dur)
        self.audio.append((src, dur))
        self.at += dur

    def scenes(self, total, lo, hi, with_logo):
        total = q(total)
        left = total
        while left > 1e-6:
            d = q(self.rng.uniform(lo, hi))
            if left - d < lo:
                d = left
            self.v(picture(self.rng), d, with_logo)
            left -= d
        return total

    # -- pieces
    def programme(self, total, scene=(4, 30), db=0.0, logo=True, late=0.0):
        """Programme under one unbroken sound; with `late`, its first
        seconds run without the logo (it comes back on a scene change)."""
        lead = self.scenes(late, min(scene[0], late), late, False) if late else 0.0
        total = lead + self.scenes(total - lead, scene[0], scene[1], logo)
        self.a(sound(self.rng, db), total)

    def spot(self, dur, scene=(1.5, 6), db=0.0):
        dur = self.scenes(dur, scene[0], min(scene[1], dur), False)
        self.a(sound(self.rng, db), dur)

    def black(self, dur, silent=True, margin=0.0):
        """Black for `dur`; silent from `margin` before to `margin` after."""
        dur = q(dur)
        self.v(f"color=c=black:s={W}x{H}:r={FPS}", dur, False)
        if silent:
            self.quiet(dur, margin)
        else:
            self.a(sound(self.rng, -6.0), dur)

    def quiet(self, dur, margin=0.0):
        """Silence for `dur` of picture time, plus `margin` taken either side."""
        if margin and self.audio:
            src, d = self.audio[-1]
            self.audio[-1] = (src, d - margin)
            self.at -= margin
            self.audio.append((SILENCE, dur + 2 * margin))
            self.at += dur + 2 * margin
            self.lead = margin
        else:
            self.audio.append((SILENCE, dur))
            self.at += dur

    def silent_cut(self, width):
        """A silence of `width` centred on the cut at the current position."""
        self.quiet(0.0, width / 2)

    def ad_break(self, spots, gap=(0.0, 0.0), gap_in_slot=False, db=0.0, margin=0.04,
                 silent_join=0.0, scene=(1.5, 6)):
        """Spots joined by black+silent gaps of gap[0]..gap[1] s (0: hard cut;
        with `silent_join` a silence of that width on the cut). The gap is
        taken out of the spot's slot or added to it."""
        def join():
            g = q(self.rng.uniform(*gap)) if gap[1] > 0 else 0.0
            start = self.vt
            if g >= FR:
                self.black(g, margin=margin)
            elif silent_join:
                self.silent_cut(silent_join)
            return g, (start + self.vt) / 2
        g, mid = join()
        begin = mid
        for i, dur in enumerate(spots):
            self.spot(dur - g if gap_in_slot else dur, scene=scene, db=db)
            g, mid = join()
        self.truth.append((begin, mid))

    def encode(self, out_dir):
        assert abs(self.vt - (self.at - self.lead)) < 0.02, (self.name, self.vt, self.at)
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin"]
        graph = ""
        for i, (src, dur) in enumerate(self.video):
            cmd += ["-f", "lavfi", "-t", f"{dur:.3f}", "-i", src]
            graph += f"[{i}:v]"
        graph += f"concat=n={len(self.video)}:v=1:a=0[v];"
        for i, (src, dur) in enumerate(self.audio):
            cmd += ["-f", "lavfi", "-t", f"{dur:.4f}", "-i", src]
            graph += f"[{len(self.video) + i}:a]"
        graph += f"concat=n={len(self.audio)}:v=0:a=1[a]"
        out = os.path.join(out_dir, self.name + ".ts")
        cmd += ["-filter_complex", graph, "-map", "[v]", "-map", "[a]",
                "-c:v", "libx264", "-preset", "ultrafast", "-g", "50", "-bf", "2", "-crf", "30",
                "-threads", "2", "-c:a", "aac", "-b:a", "96k", "-ac", "1", "-f", "mpegts", "-y", out]
        r = subprocess.run(cmd, capture_output=True, text=True)
        if r.returncode:
            sys.exit(f"ffmpeg failed for {self.name}: {r.stderr[-600:]}")
        return out

def logo_of(rng):
    w = rng.choice([28, 40, 56, 72])
    return dict(corner=rng.randrange(4), w=w, h=int(w * rng.uniform(0.45, 0.8)),
                opacity=rng.choice([0.4, 0.55, 0.7, 0.9]), mx=rng.randrange(10, 28), my=rng.randrange(8, 22))

# ---- the broadcasts -------------------------------------------------------------------

def gaps_added(name, seed):
    """Standard spots; each black+silent gap comes on top of the slot."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(r.uniform(70, 110))
    b.ad_break([30, 15, 30, 20][: r.randrange(3, 5)], gap=(0.3, 0.8), db=r.choice([0, 3, 6]))
    b.programme(r.uniform(90, 130))
    b.ad_break([15, 30, 10, 30, 15], gap=(0.3, 0.8), db=r.choice([0, 4]))
    b.programme(r.uniform(60, 90))
    return b

def gaps_inside(name, seed):
    """Standard slots with the gap inside; gap widths 0.1-1 s."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(r.uniform(60, 100))
    b.ad_break([20, 30, 30, 10], gap=(0.12, 1.0), gap_in_slot=True, db=r.choice([0, 5]))
    b.programme(r.uniform(100, 140))
    b.ad_break([30, 15, 15, 30], gap=(0.12, 1.0), gap_in_slot=True)
    b.programme(r.uniform(50, 80))
    return b

def hard_cuts(name, seed):
    """No black and no silence anywhere: hard cuts, sound running on. The
    logo goes for the break; adverts cut faster and are 7 dB louder."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(r.uniform(80, 120), scene=(6, 30))
    b.ad_break([r.choice([15, 20, 30]) for _ in range(r.randrange(3, 6))], db=7.0, scene=(1.2, 4))
    b.programme(r.uniform(100, 150), scene=(6, 30))
    b.ad_break([30, 28, 15, 30], db=7.0, scene=(1.2, 4))
    b.programme(r.uniform(60, 90), scene=(6, 30))
    return b

def odd_spots(name, seed):
    """Spots not on 5 s steps, gaps of 0-1 s added, some joins with no gap."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(r.uniform(70, 100))
    b.ad_break([q(r.uniform(8, 42)) for _ in range(4)], gap=(0.0, 1.0), db=r.choice([2, 6]))
    b.programme(r.uniform(90, 130))
    b.ad_break([q(r.uniform(11, 33)) for _ in range(5)], gap=(0.0, 1.0), db=r.choice([0, 6]))
    b.programme(r.uniform(60, 80))
    return b

def silent_joins(name, seed):
    """No black: every join a hard cut in 0.1-0.3 s of silence."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(r.uniform(70, 110))
    b.ad_break([15, 30, 30, 15, 10], silent_join=r.uniform(0.1, 0.3), db=r.choice([0, 5]))
    b.programme(r.uniform(90, 130))
    b.ad_break([q(r.uniform(12, 31)) for _ in range(4)], silent_join=r.uniform(0.1, 0.3), db=3)
    b.programme(r.uniform(60, 80))
    return b

def sport(name, seed):
    """No advertising: fast cuts, brief silences at many, logo up, loud crowd spells."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    while b.vt < 400:
        b.programme(r.uniform(15, 60), scene=(1.2, 6), db=r.choice([0, 0, 5, 7]))
        if r.random() < 0.5:
            b.silent_cut(r.uniform(0.15, 0.4))
    return b

def news(name, seed):
    """No advertising: full-screen graphics and reports with no logo for
    20-60 s, entered and left on hard cuts, some louder and faster."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(r.uniform(50, 90))
    for _ in range(4):
        b.programme(q(r.uniform(20, 60)), scene=r.choice([(1.5, 5), (5, 20)]), db=r.choice([0, 4, 7]), logo=False)
        b.programme(r.uniform(40, 90))
    return b

def drama(name, seed):
    """No advertising: black+silent scene changes (some scenes of exactly a
    spot length), titles and credits without the logo between fades."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(q(r.uniform(25, 55)), logo=False, db=4)          # cold open and titles
    b.black(q(r.uniform(0.3, 0.9)), margin=0.04)
    for d in [r.uniform(40, 120), 30.0, 60.0, r.uniform(20, 90), 15.0, r.uniform(50, 110)]:
        b.programme(q(d))
        b.black(q(r.uniform(0.2, 1.0)), margin=0.04)
    b.programme(q(r.uniform(30, 58)), scene=(8, 30), logo=False, db=3)   # credits
    return b

def late_logo(name, seed):
    """Breaks with gaps; the logo returns 4-12 s after the programme does."""
    r = random.Random(seed); b = Broadcast(name, seed, logo_of(r))
    b.programme(r.uniform(70, 100))
    b.ad_break([30, 20, 30, 15], gap=(0.2, 0.6), db=5)
    b.programme(r.uniform(95, 130), late=q(r.uniform(4, 12)))
    b.ad_break([q(r.uniform(10, 35)) for _ in range(4)], gap=(0.2, 0.6), gap_in_slot=True, db=5)
    b.programme(r.uniform(65, 90), late=q(r.uniform(4, 12)))
    return b

KINDS = [gaps_added, gaps_inside, hard_cuts, odd_spots, silent_joins, sport, news, drama, late_logo]
SETS = {"dev": 1000, "held": 7000, "held2": 23000}

def build(args):
    kind, set_name, seed, out_dir = args
    b = kind(kind.__name__, seed)
    out = os.path.join(out_dir, b.name + '.ts')
    # Same seed, same broadcast: an existing file is kept.
    if not (os.path.exists(out) and os.path.getsize(out) > 0):
        b.encode(out_dir)
    return b

def main():
    p = argparse.ArgumentParser()
    p.add_argument("out"); p.add_argument("--only", nargs="*"); p.add_argument("--jobs", type=int, default=3)
    p.add_argument("--set", default="all")
    a = p.parse_args()
    for set_name, base in SETS.items():
        if a.set not in ("all", set_name):
            continue
        out_dir = os.path.join(a.out, set_name)
        os.makedirs(out_dir, exist_ok=True)
        jobs = [(k, set_name, base + 17 * i, out_dir) for i, k in enumerate(KINDS)
                if not a.only or k.__name__ in a.only]
        with ThreadPoolExecutor(a.jobs) as pool:
            done = list(pool.map(build, jobs))
        rows = {}
        path = os.path.join(out_dir, "labels.csv")
        if os.path.exists(path):
            for line in open(path):
                rows.setdefault(line.split(",")[0], []).append(line)
        for b in done:
            rows[b.name + ".ts"] = ([f"{b.name}.ts,{s:.3f},{e:.3f}\n" for s, e in b.truth]
                                    or [f"{b.name}.ts,,\n"])
        with open(path, "w") as f:
            for k in sorted(rows):
                f.writelines(rows[k])
        for b in done:
            print(set_name, b.name, f"{b.vt:.1f}s", b.truth, b.logo, file=sys.stderr)

if __name__ == "__main__":
    main()
