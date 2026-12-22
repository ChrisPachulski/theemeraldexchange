#!/usr/bin/env python3
"""Write release notes for vX.Y.Z from CHANGELOG.md and the commits since the
previous release tag.

  notes.py --version vX.Y.Z --out FILE [--tree DIR] [--manifest release-manifest.json]

Body, in order: the CHANGELOG section for this version (or `[Unreleased]` when
the version has no section yet), a count + list of commits since the previous
tag grouped by conventional-commit type, and the image digests of the release.
"""
from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

GROUPS = [("feat", "Features"), ("fix", "Fixes"), ("perf", "Performance"), ("security", "Security")]


def git(tree: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(tree), *args], capture_output=True, text=True).stdout


def changelog_section(text: str, version: str) -> tuple[str, str]:
    plain = version.lstrip("v")
    for heading in (plain, "Unreleased"):
        m = re.search(rf"^## \[{re.escape(heading)}\][^\n]*\n(.*?)(?=^## \[|\Z)", text, re.S | re.M)
        if m and m.group(1).strip():
            return heading, m.group(1).strip()
    return "", ""


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--version", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--tree", default=str(Path(__file__).resolve().parents[2]))
    ap.add_argument("--manifest")
    args = ap.parse_args()
    tree = Path(args.tree).resolve()
    version = args.version

    tags = [t for t in git(tree, "tag", "--list", "v[0-9]*", "--sort=v:refname", "--merged", "HEAD").split() if t != version]
    prev = tags[-1] if tags else ""
    rng = f"{prev}..HEAD" if prev else "HEAD"
    subjects = [l for l in git(tree, "log", "--no-merges", "--format=%s", rng).splitlines() if l.strip()]

    lines = [f"# The Emerald Exchange {version}", ""]
    lines += [
        "## Install or upgrade",
        "",
        "```sh",
        "mkdir emerald && cd emerald",
        f"curl -fsSL https://github.com/ChrisPachulski/theemeraldexchange/releases/download/{version}/install.sh | sh",
        "docker compose up -d",
        "```",
        "",
        f"This bundle is pinned: `docker-compose.yml` names every image of {version} by digest, so the install does not change until you install another release. "
        "Check a download with `sha256sum -c SHA256SUMS`; `release-manifest.json` is signed (`release-manifest.json.sig`, Ed25519, public key `selfhost/release-signing.pub`).",
        "",
    ]
    cl = tree / "CHANGELOG.md"
    if cl.is_file():
        heading, body = changelog_section(cl.read_text(), version)
        if body:
            lines += [f"## Changes" + ("" if heading != "Unreleased" else " (from the changelog's Unreleased section)"), "", re.sub(r"^### ", "### ", body, flags=re.M), ""]
    if subjects:
        deps = [s for s in subjects if re.match(r"^(build|chore)\(deps", s)]
        rest = [s for s in subjects if s not in deps]
        lines += [f"## Commits since {prev or 'the beginning'}", "", f"{len(subjects)} commits ({len(deps)} dependency updates)." , ""]
        seen = set()
        for key, title in GROUPS:
            group = [s for s in rest if re.match(rf"^{key}(\(|:|!)", s)]
            if not group:
                continue
            lines += [f"### {title} ({len(group)})", ""]
            lines += [f"- {s}" for s in group[:200]]
            lines.append("")
            seen.update(group)
        other = [s for s in rest if s not in seen]
        if other:
            lines += [f"### Other ({len(other)})", ""]
            lines += [f"- {s}" for s in other[:100]]
            if len(other) > 100:
                lines.append(f"- … and {len(other) - 100} more")
            lines.append("")
    if args.manifest and Path(args.manifest).is_file():
        m = json.loads(Path(args.manifest).read_text())
        if m.get("images"):
            lines += ["## Images", "", "| image | digest | platforms |", "|---|---|---|"]
            for i in m["images"]:
                repo, digest = i["ref"].split("@", 1)
                lines.append(f"| `{repo}` | `{digest}` | {', '.join(i.get('platforms', []))} |")
            lines.append("")
        lines += ["## Artifacts", "", "| file | sha256 |", "|---|---|"]
        lines += [f"| `{a['name']}` | `{a['sha256']}` |" for a in m.get("artifacts", [])]
        lines.append("")
    Path(args.out).write_text("\n".join(lines))
    print(f"[notes] {args.out}: {len(subjects)} commits since {prev or 'the beginning'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
