#!/usr/bin/env python3
"""Generate synthetic test sources with ffmpeg's lavfi, plus a titles file.

For finding bugs in the bench where no real video is at hand. These are NOT
real content: the numbers they give say nothing about a film library. Sources
are HEVC, as most titles that reach the re-encode path are, so the web
client's H.264-only caps force a real video encode.

    make_test_clips.py OUT_DIR [--secs 30] [--ffmpeg ffmpeg]
"""
import argparse
import os
import subprocess

SIZE = "1920x1080"
CLIPS = {
    # name: (class, lavfi source, filter chain)
    "anim": ("animation", "testsrc2=s={size}:r=24", "format=yuv420p"),
    "grain": (
        "film grain",
        "mandelbrot=s={size}:r=24:end_scale=0.05",
        "noise=alls=10:allf=t,format=yuv420p",
    ),
    "sport": (
        "sport",
        "mandelbrot=s={size}:r=24:end_scale=0.002:start_scale=2.5",
        "scroll=h=0.012:v=0.004,format=yuv420p",
    ),
    "dark": (
        "dark",
        "gradients=s={size}:r=24:speed=0.02:nb_colors=5",
        "eq=brightness=-0.32:contrast=0.55,noise=alls=3:allf=t,format=yuv420p",
    ),
    "hdr": (
        "hdr",
        "mandelbrot=s={size}:r=24:end_scale=0.02",
        "zscale=tin=bt709:t=smpte2084:pin=bt709:p=bt2020:min=bt709:m=bt2020nc:npl=400,"
        "format=yuv420p10le",
    ),
}
HDR_X265 = "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:hdr10=1:repeat-headers=1"


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("out_dir")
    ap.add_argument("--secs", type=int, default=30)
    ap.add_argument("--ffmpeg", default="ffmpeg")
    args = ap.parse_args()
    os.makedirs(args.out_dir, exist_ok=True)
    lines = []
    for name, (klass, source, chain) in CLIPS.items():
        path = os.path.join(os.path.abspath(args.out_dir), f"{name}.mkv")
        lines.append(f"{path}\t{klass}")
        if os.path.exists(path):
            continue
        cmd = [
            args.ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin", "-y",
            "-f", "lavfi", "-i", source.format(size=SIZE),
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
            "-t", str(args.secs), "-vf", chain,
            "-c:v", "libx265", "-preset", "fast", "-crf", "14", "-g", "48",
            "-c:a", "aac", "-b:a", "128k", "-ac", "2",
        ]
        params = "log-level=error"
        if name == "hdr":
            params += ":" + HDR_X265
            cmd += ["-color_primaries", "bt2020", "-color_trc", "smpte2084",
                    "-colorspace", "bt2020nc"]
        cmd += ["-x265-params", params, path]
        subprocess.run(cmd, check=True)  # noqa: S603
        print(f"wrote {path}")
    titles = os.path.join(args.out_dir, "titles.tsv")
    with open(titles, "w", encoding="utf-8") as fh:
        fh.write("# path<TAB>class\n" + "\n".join(lines) + "\n")
    print(f"wrote {titles}")


if __name__ == "__main__":
    main()
