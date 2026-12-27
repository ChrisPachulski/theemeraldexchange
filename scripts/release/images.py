#!/usr/bin/env python3
"""Registry facts about release images, asked the way a stranger's machine
would ask: anonymously, over the registry HTTP API. No docker daemon, no
credentials, nothing is downloaded but manifests.

  images.py resolve REF...            digest + platforms of each reference
  images.py verify --compose FILE     every image the compose file names
  images.py verify REF...             … or the given references

`verify` is the "can anyone actually install this?" gate. For each image it
requires, WITHOUT credentials:

  * the reference resolves (a tag that was never pushed is a 404 here, which
    is exactly how an image missing from a release shows up);
  * it is a multi-platform index containing every --platform (default
    linux/amd64 and linux/arm64);
  * each platform's manifest and its config blob are served to an anonymous
    client (a private package answers 401/403/404 here).

With --require-digest (the release uses it) a reference that is not pinned by
digest is itself a failure.

Exit: 0 all good · 1 at least one image failed · 2 usage error
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path

ACCEPT = ", ".join([
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
])
INDEX_TYPES = ("application/vnd.oci.image.index.v1+json", "application/vnd.docker.distribution.manifest.list.v2+json")
DEFAULT_PLATFORMS = ["linux/amd64", "linux/arm64"]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):  # blobs redirect to a CDN; the redirect is the answer
        return None


OPENER = urllib.request.build_opener(NoRedirect)
_tokens: dict[tuple[str, str], str] = {}


def parse_ref(ref: str) -> tuple[str, str, str]:
    """-> (registry host, repository, tag-or-digest)"""
    name, digest = (ref.split("@", 1) + [""])[:2]
    tag = ""
    last = name.rsplit("/", 1)[-1]
    if ":" in last:
        name, tag = name.rsplit(":", 1)
    first = name.split("/", 1)[0]
    if "/" in name and ("." in first or ":" in first or first == "localhost"):
        host, repo = name.split("/", 1)
    else:
        host, repo = "registry-1.docker.io", (name if "/" in name else f"library/{name}")
    if host == "docker.io":
        host = "registry-1.docker.io"
    return host, repo, digest or tag or "latest"


def _request(url: str, method: str, headers: dict) -> tuple[int, dict, bytes]:
    req = urllib.request.Request(url, method=method, headers=headers)
    try:
        with OPENER.open(req, timeout=30) as r:
            return r.status, dict(r.headers), (r.read() if method == "GET" else b"")
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers or {}), b""


def token(host: str, repo: str) -> str:
    """An ANONYMOUS pull token (what `docker pull` gets with no login)."""
    key = (host, repo)
    if key in _tokens:
        return _tokens[key]
    status, headers, _ = _request(f"https://{host}/v2/", "GET", {})
    tok = ""
    challenge = next((v for k, v in headers.items() if k.lower() == "www-authenticate"), "")
    if status == 401 and challenge.lower().startswith("bearer"):
        params = dict(re.findall(r'(\w+)="([^"]*)"', challenge))
        url = f"{params['realm']}?scope=repository:{repo}:pull"
        if params.get("service"):
            url += f"&service={params['service']}"
        st, _, body = _request(url, "GET", {})
        if st == 200:
            data = json.loads(body or b"{}")
            tok = data.get("token") or data.get("access_token") or ""
    _tokens[key] = tok
    return tok


def api(host: str, repo: str, path: str, method: str = "GET") -> tuple[int, dict, bytes]:
    headers = {"Accept": ACCEPT}
    tok = token(host, repo)
    if tok:
        headers["Authorization"] = f"Bearer {tok}"
    return _request(f"https://{host}/v2/{repo}/{path}", method, headers)


def inspect(ref: str) -> dict:
    host, repo, what = parse_ref(ref)
    status, headers, body = api(host, repo, f"manifests/{what}")
    out = {"ref": ref, "registry": host, "repository": repo, "status": status, "digest": "", "platforms": {}, "index": False}
    if status != 200:
        return out
    h = {k.lower(): v for k, v in headers.items()}
    out["digest"] = h.get("docker-content-digest", "")
    doc = json.loads(body)
    mtype = doc.get("mediaType") or h.get("content-type", "")
    if mtype in INDEX_TYPES or "manifests" in doc:
        out["index"] = True
        for m in doc.get("manifests", []):
            p = m.get("platform") or {}
            if p.get("os") in (None, "unknown"):
                continue  # attestation / provenance entries
            out["platforms"][f"{p.get('os')}/{p.get('architecture')}"] = m["digest"]
    else:
        st, _, cfg = api(host, repo, f"blobs/{doc.get('config', {}).get('digest', '')}")
        if st == 200 and cfg:
            c = json.loads(cfg)
            out["platforms"][f"{c.get('os')}/{c.get('architecture')}"] = out["digest"]
        else:
            out["platforms"]["unknown (single-platform image)"] = out["digest"]
    return out


def verify_ref(ref: str, platforms: list[str], require_digest: bool) -> list[str]:
    problems = []
    if require_digest and "@sha256:" not in ref:
        problems.append("not pinned by digest")
    info = inspect(ref)
    host, repo = info["registry"], info["repository"]
    if info["status"] != 200:
        reason = {401: "requires a login (private package?)", 403: "forbidden to anonymous clients (private package?)", 404: "does not exist (never pushed under this name/tag, or private)"}.get(info["status"], "registry error")
        problems.append(f"HTTP {info['status']} without credentials: {reason}")
        return problems
    if not info["index"]:
        have = ", ".join(p for p in info["platforms"] if not p.startswith("unknown"))
        problems.append(f"single-platform image{' (' + have + ')' if have else ''}, not a multi-arch index; need {', '.join(platforms)}")
    for p in platforms:
        d = info["platforms"].get(p)
        if not d:
            if info["index"]:
                problems.append(f"no {p} image in the index (has: {', '.join(sorted(info['platforms'])) or 'none'})")
            continue
        st, _, body = api(host, repo, f"manifests/{d}")
        if st != 200:
            problems.append(f"{p}: manifest {d[:19]}… not served anonymously (HTTP {st})")
            continue
        cfg = json.loads(body).get("config", {}).get("digest")
        if cfg:
            st, _, _ = api(host, repo, f"blobs/{cfg}", "HEAD")
            if st not in (200, 301, 302, 303, 307, 308):
                problems.append(f"{p}: image config blob not served anonymously (HTTP {st})")
    return problems


def _load_compose(path: Path) -> dict:
    if __package__:
        from . import gate_checks
    else:
        import gate_checks
    return gate_checks.load_compose(path)


def compose_images(path: Path) -> dict[str, str]:
    compose_path = Path(path)
    try:
        compose_path = compose_path.resolve()
        model = _load_compose(compose_path)
        services = model.get("services") or {}
        if not isinstance(services, dict):
            raise ValueError("compose services is not a mapping")
    except (AttributeError, ImportError, OSError, RuntimeError, ValueError) as e:
        raise SystemExit(f"images.py: cannot read {compose_path}: {e}")
    return {
        name: svc["image"]
        for name, svc in services.items()
        if isinstance(svc, dict) and svc.get("image")
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("resolve")
    r.add_argument("refs", nargs="+")
    v = sub.add_parser("verify")
    v.add_argument("refs", nargs="*")
    v.add_argument("--compose")
    v.add_argument("--platform", action="append")
    v.add_argument("--require-digest", action="store_true")
    v.add_argument("--json", action="store_true")
    args = ap.parse_args(argv)

    if args.cmd == "resolve":
        out = {}
        rc = 0
        for ref in args.refs:
            info = inspect(ref)
            if info["status"] != 200 or not info["digest"]:
                print(f"images.py: {ref}: HTTP {info['status']}", file=sys.stderr)
                rc = 1
                continue
            out[ref] = {"digest": info["digest"], "platforms": sorted(info["platforms"]), "pinned": f"{ref.split('@')[0].rsplit(':', 1)[0] if ':' in ref.split('@')[0].rsplit('/', 1)[-1] else ref.split('@')[0]}@{info['digest']}"}
        json.dump(out, sys.stdout, indent=2)
        print()
        return rc

    targets: dict[str, str] = {}
    if args.compose:
        targets.update(compose_images(Path(args.compose)))
    for ref in args.refs:
        targets[ref] = ref
    if not targets:
        print("images.py verify: nothing to verify", file=sys.stderr)
        return 2
    platforms = args.platform or DEFAULT_PLATFORMS
    results, failed = [], False
    for name, ref in sorted(targets.items()):
        try:
            problems = verify_ref(ref, platforms, args.require_digest)
        except (urllib.error.URLError, OSError, ValueError) as e:
            problems = [f"registry unreachable: {e}"]
        results.append({"service": name, "ref": ref, "ok": not problems, "problems": problems})
        failed |= bool(problems)
    if args.json:
        json.dump(results, sys.stdout, indent=2)
        print()
    else:
        for r_ in results:
            short = r_["ref"] if len(r_["ref"]) < 90 else r_["ref"][:87] + "…"
            print(f"[verify-images] {'ok     ' if r_['ok'] else 'REFUSED'} {r_['service']:<12} {short}")
            for p in r_["problems"]:
                print(f"                  FAILED: {p}")
        print(f"[verify-images] {'every image is publicly pullable for ' + ', '.join(platforms) if not failed else 'NOT releasable: the bundle names images a fresh machine cannot pull'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
