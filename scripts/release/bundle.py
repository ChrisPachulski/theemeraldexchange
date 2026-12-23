#!/usr/bin/env python3
"""Build the self-host bundle for one release from the checked-in template.

The template (selfhost/) names first-party images by a floating tag; a release
must not. This rewrites every first-party `image:` to the exact digest that
was built for this version, refuses to produce a bundle in which ANY image is
not digest-pinned, and writes the release's checksum manifest and the
(unsigned) release manifest the updater consumes.

  bundle.py --version vX.Y.Z --images images.json --out DIR
            [--tree DIR] [--binary TARGET=PATH ...] [--released-at EPOCH]
  bundle.py --renew release-manifest.json --out DIR [--released-at EPOCH]

images.json: {"backend": "ghcr.io/…/theemeraldexchange-backend@sha256:…", …}
             (optionally {"backend": {"ref": "...", "platforms": [...]}})

Written to DIR:
  emerald-selfhost-vX.Y.Z/         the bundle, as installed
  emerald-selfhost-vX.Y.Z.tar.gz   the same, one file (reproducible)
  docker-compose.yml  env.example  tailscale-serve.json  install.sh
                                   loose copies install.sh fetches
  emerald-vX.Y.Z-<target>.tar.gz   per-target archive of the single binary
  emerald-<target>                 the bare binary (what the updater swaps in)
  release-manifest.json            versions, digests, sizes, sha256 of all of
                                   the above — signed by scripts/release.sh
  SHA256SUMS                       `sha256sum -c` format
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import re
import shutil
import subprocess
import sys
import tarfile
import time
from pathlib import Path

# How long an install believes a release manifest (updater: freeze protection).
# The scheduled workflow renews it every two weeks, so this leaves six for
# someone to notice that the renewal broke.
VALID_FOR = 60 * 24 * 3600

FIRST_PARTY = re.compile(r"^(\s*image:\s*)([\"']?)(\S*?/theemeraldexchange-([a-z0-9-]+))(?::[^\s\"'@]+)?(?:@sha256:[0-9a-f]{64})?\2\s*(#.*)?$")
IMAGE_LINE = re.compile(r"^\s*image:\s*[\"']?([^\s\"'#]+)")
PINNED = re.compile(r"@sha256:[0-9a-f]{64}$")


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def pin_compose(text: str, images: dict[str, str], version: str) -> tuple[str, list[str], list[str]]:
    """-> (pinned text, first-party names used, problems)"""
    out, used, problems = [], [], []
    for line in text.splitlines():
        m = FIRST_PARTY.match(line)
        if m:
            name = m.group(4)
            ref = images.get(name)
            if not ref:
                problems.append(f"the bundle uses theemeraldexchange-{name}, but no image was built for it in this release")
                out.append(line)
                continue
            if not PINNED.search(ref):
                problems.append(f"{name}: {ref} is not a digest reference")
            used.append(name)
            out.append(f"{m.group(1)}{ref}  # {name} {version}")
            continue
        out.append(line)
    pinned = "\n".join(out) + "\n"
    for line in pinned.splitlines():
        if line.lstrip().startswith("#"):
            continue
        m = IMAGE_LINE.match(line)
        if m and not PINNED.search(m.group(1)):
            problems.append(f"image {m.group(1)} is not pinned by digest")
    return pinned, used, problems


def reproducible_tar(src_dir: Path, dest: Path, mtime: int) -> None:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for p in sorted(src_dir.rglob("*")):
            ti = tar.gettarinfo(str(p), arcname=str(Path(src_dir.name) / p.relative_to(src_dir)))
            ti.uid = ti.gid = 0
            ti.uname = ti.gname = ""
            ti.mtime = mtime
            ti.mode = 0o755 if (p.is_dir() or ti.mode & 0o100) else 0o644
            if p.is_file():
                with open(p, "rb") as f:
                    tar.addfile(ti, f)
            else:
                tar.addfile(ti)
    with open(dest, "wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=mtime) as gz:
        gz.write(buf.getvalue())


def renew(manifest: Path, out: Path, released_at: int) -> int:
    """The same release, valid for longer: only the two dates change."""
    m = json.loads(manifest.read_text())
    if released_at <= m["released_at"]:
        print("bundle.py: a renewed manifest must be dated later than the one it renews", file=sys.stderr)
        return 1
    m["released_at"], m["expires_at"] = released_at, released_at + VALID_FOR
    out.mkdir(parents=True, exist_ok=True)
    (out / "release-manifest.json").write_text(json.dumps(m, indent=2) + "\n")
    print(f"[bundle] {m['version']}: manifest valid until {time.strftime('%Y-%m-%d', time.gmtime(m['expires_at']))}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--version")
    ap.add_argument("--images")
    ap.add_argument("--renew", metavar="MANIFEST")
    ap.add_argument("--out", required=True)
    ap.add_argument("--tree", default=str(Path(__file__).resolve().parents[2]))
    ap.add_argument("--binary", action="append", default=[], metavar="TARGET=PATH")
    ap.add_argument("--released-at", type=int, default=None)
    args = ap.parse_args()

    if args.renew:
        return renew(Path(args.renew), Path(args.out), args.released_at or int(time.time()))
    if not args.version or not args.images:
        ap.error("--version and --images are required")
    version = args.version
    if not re.fullmatch(r"v\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?", version):
        print(f"bundle.py: bad version {version!r}", file=sys.stderr)
        return 2
    tree, out = Path(args.tree).resolve(), Path(args.out).resolve()
    template = tree / "selfhost"
    released_at = args.released_at or int(time.time())
    raw_images = json.loads(Path(args.images).read_text())
    images = {k: (v["ref"] if isinstance(v, dict) else v) for k, v in raw_images.items()}
    platforms = {k: (v.get("platforms", []) if isinstance(v, dict) else []) for k, v in raw_images.items()}

    # Every compose file install.sh can pick. The updater tells them apart by name.
    pinned: dict[str, str] = {}
    used, problems = [], []
    for path in sorted(template.glob("docker-compose*.yml")):
        text, u, p = pin_compose(path.read_text(), images, version)
        pinned[path.name] = text
        used += u
        problems += [f"{path.name}: {x}" for x in p]
    if problems:
        for p in problems:
            print(f"bundle.py: FAILED: {p}", file=sys.stderr)
        print("bundle.py: refusing to write a bundle that is not fully pinned", file=sys.stderr)
        return 1

    name = f"emerald-selfhost-{version}"
    bdir = out / name
    if bdir.exists():
        shutil.rmtree(bdir)
    bdir.mkdir(parents=True)
    for fname, text in pinned.items():
        (bdir / fname).write_text(text)
    shutil.copy(template / "tailscale-serve.json", bdir / "tailscale-serve.json")
    shutil.copy(template / ".env.example", bdir / ".env.example")
    # The installer inside a bundle installs THAT version, whatever "latest" is later.
    inst = (template / "install.sh").read_text()
    inst2 = re.sub(r'^VERSION="\$\{EMERALD_VERSION:-[^}]*\}"', f'VERSION="${{EMERALD_VERSION:-{version}}}"', inst, count=1, flags=re.M)
    (bdir / "install.sh").write_text(inst2)
    (bdir / "install.sh").chmod(0o755)
    (bdir / "VERSION").write_text(version + "\n")
    pub = template / "release-signing.pub"
    if pub.is_file():
        shutil.copy(pub, bdir / "release-signing.pub")

    artifacts: list[dict] = []

    def add(path: Path, kind: str, **extra) -> None:
        artifacts.append({"name": path.name, "kind": kind, "sha256": sha256(path), "size": path.stat().st_size, **extra})

    tarball = out / f"{name}.tar.gz"
    reproducible_tar(bdir, tarball, released_at)
    add(tarball, "bundle")
    # Loose copies: what install.sh downloads, and what the compose driver of
    # the updater swaps in.
    for fname in pinned:
        shutil.copy(bdir / fname, out / fname)
        add(out / fname, "compose")
    shutil.copy(bdir / "tailscale-serve.json", out / "tailscale-serve.json")
    add(out / "tailscale-serve.json", "config")
    shutil.copy(bdir / ".env.example", out / "env.example")  # release assets cannot start with a dot
    add(out / "env.example", "config")
    # Its presence is what tells install.sh that this release can update itself.
    if pub.is_file():
        shutil.copy(pub, out / "release-signing.pub")
        add(out / "release-signing.pub", "config")
    shutil.copy(bdir / "install.sh", out / "install.sh")
    add(out / "install.sh", "installer")

    for spec in args.binary:
        target, _, src = spec.partition("=")
        srcp = Path(src)
        if not srcp.is_file():
            print(f"bundle.py: binary for {target} not found at {src}", file=sys.stderr)
            return 1
        bare = out / f"emerald-{target}"
        shutil.copy(srcp, bare)
        bare.chmod(0o755)
        add(bare, "binary", target=target)
        stage = out / f".stage-{target}" / f"emerald-{version}-{target}"
        stage.mkdir(parents=True)
        shutil.copy(bare, stage / "emerald")
        (stage / "emerald").chmod(0o755)
        for extra in ("LICENSE", "THIRD-PARTY-LICENSES.md"):
            if (tree / extra).is_file():
                shutil.copy(tree / extra, stage / extra)
        archive = out / f"emerald-{version}-{target}.tar.gz"
        reproducible_tar(stage, archive, released_at)
        shutil.rmtree(stage.parent)
        add(archive, "binary-archive", target=target)

    git_sha = subprocess.run(["git", "-C", str(tree), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip() or None
    manifest = {
        "schema": 1,
        "product": "emerald",
        "version": version.lstrip("v"),
        "released_at": released_at,
        "expires_at": released_at + VALID_FOR,
        "git_sha": git_sha,
        "artifacts": artifacts,
        "images": [{"name": n, "ref": images[n], "platforms": platforms.get(n) or ["linux/amd64", "linux/arm64"]} for n in sorted(set(used))],
    }
    (out / "release-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    with open(out / "SHA256SUMS", "w") as f:
        for a in sorted(artifacts, key=lambda a: a["name"]):
            f.write(f"{a['sha256']}  {a['name']}\n")
        f.write(f"{sha256(out / 'release-manifest.json')}  release-manifest.json\n")
    print(f"[bundle] {name}: {len(set(used))} first-party images pinned by digest, {len(artifacts)} artifacts")
    for a in artifacts:
        print(f"[bundle]   {a['sha256'][:16]}…  {a['size']:>10}  {a['name']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
