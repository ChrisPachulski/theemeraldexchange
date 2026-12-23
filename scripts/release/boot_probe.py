#!/usr/bin/env python3
"""Boot each compose service's image under the security context the compose
file declares, and try its healthcheck inside it.

The static checks in gate_checks.py reason about what an image contains. This
is the same two questions asked of a real container:

  * does it survive its own start with exactly these capabilities / user /
    read-only root?            (cap_drop: ALL without the cap_add the
                                entrypoint needs → exits at once, crash-loops)
  * can its healthcheck even run in this image?
                               (probe program missing → "unhealthy" forever)

Only the image and the security/health keys are taken from the compose file;
no ports are published, no host paths mounted, no network attached.

Images this machine cannot obtain are reported as "not exercised", never as
passed. For tests, `--standin PATTERN=IMAGE` substitutes a local stand-in for
every service whose image (or, for built services, `build:<service>`) matches
PATTERN; with a stand-in only "starts" and "probe can execute" are judged,
not whether the real application answers.

Usage: boot_probe.py --compose FILE [--service NAME ...] [--standin PAT=IMG ...]
                     [--wait SECS] [--pull] [--json]
Exit:  0 nothing failed · 1 a service failed · 2 usage/tool error
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gate_checks  # noqa: E402


def docker(*args: str, timeout: int = 120) -> subprocess.CompletedProcess:
    return subprocess.run(["docker", *args], capture_output=True, text=True, timeout=timeout)


def image_available(image: str, pull: bool) -> bool:
    if docker("image", "inspect", image).returncode == 0:
        return True
    return pull and docker("pull", "-q", image, timeout=600).returncode == 0


def dummy_env(svc: dict) -> list[str]:
    env = svc.get("environment") or {}
    if isinstance(env, list):
        env = dict(x.split("=", 1) if "=" in x else (x, "") for x in env)
    out = []
    for k, v in env.items():
        v = "" if v is None else str(v)
        # ${X:-default} → default; ${X} → a harmless placeholder.
        v = re.sub(r"\$\{[A-Za-z_][A-Za-z0-9_]*:?-([^}]*)\}", r"\1", v)
        v = re.sub(r"\$\{[A-Za-z_][A-Za-z0-9_]*[^}]*\}", "gate-probe-placeholder-0123456789abcdef0123456789abcdef", v)
        out += ["-e", f"{k}={v}"]
    return out


def probe(name: str, svc: dict, image: str, standin: bool, wait: float) -> dict:
    cname = f"gate-probe-{name}-{uuid.uuid4().hex[:8]}"
    args = ["run", "-d", "--name", cname, "--network", "none"]
    for c in svc.get("cap_drop") or []:
        args += ["--cap-drop", str(c)]
    for c in svc.get("cap_add") or []:
        args += ["--cap-add", str(c)]
    for o in svc.get("security_opt") or []:
        args += ["--security-opt", str(o)]
    if svc.get("user"):
        args += ["--user", str(svc["user"])]
    if svc.get("read_only"):
        args += ["--read-only"]
    for t in svc.get("tmpfs") or []:
        args += ["--tmpfs", str(t)]
    args += dummy_env(svc)
    ep = svc.get("entrypoint")
    cmd = svc.get("command")
    if ep and not standin:
        ep = ep if isinstance(ep, list) else ["/bin/sh", "-c", ep]
        args += ["--entrypoint", ep[0]]
        cmd = ep[1:] + (cmd if isinstance(cmd, list) else ([cmd] if cmd else []))
    args.append(image)
    if cmd and not standin:
        args += cmd if isinstance(cmd, list) else ["/bin/sh", "-c", cmd]
    res = {"service": name, "image": image, "standin": standin, "status": "ok", "detail": ""}
    r = docker(*args)
    if r.returncode != 0:
        res.update(status="fail", detail=f"could not start: {r.stderr.strip().splitlines()[-1] if r.stderr.strip() else 'docker run failed'}")
        docker("rm", "-f", cname)
        return res
    try:
        test = (svc.get("healthcheck") or {}).get("test")
        if isinstance(test, str):
            test = ["CMD-SHELL", test]
        deadline = time.time() + wait
        probe_ran = False
        while True:
            st = json.loads(docker("inspect", "--format", "{{json .State}}", cname).stdout or "{}")
            if st.get("Status") in ("exited", "dead") or st.get("Restarting"):
                if st.get("ExitCode", 0) != 0:
                    logs = docker("logs", "--tail", "5", cname)
                    tail = " | ".join((logs.stdout + logs.stderr).strip().splitlines()[-3:])
                    res.update(status="fail", detail=f"exited {st.get('ExitCode')} at start under the declared capabilities/user: {tail}")
                    return res
                break  # clean exit: nothing more to ask
            if test and test[0] in ("CMD", "CMD-SHELL"):
                argv = test[1:] if test[0] == "CMD" else ["/bin/sh", "-c", " ".join(test[1:])]
                h = docker("exec", cname, *argv, timeout=30)
                text = (h.stdout + h.stderr).lower()
                if h.returncode in (126, 127) or "executable file not found" in text or "no such file or directory" in text:
                    res.update(status="fail", detail=f"healthcheck cannot run in this image: {(h.stderr or h.stdout).strip().splitlines()[-1][:200]}")
                    return res
                probe_ran = True
                if h.returncode == 0 or standin:
                    break
            elif time.time() >= deadline - wait + min(wait, 5):
                break  # no healthcheck: surviving the first seconds is the test
            if time.time() >= deadline:
                if test and not standin:
                    res.update(status="fail", detail=f"healthcheck never passed within {wait:.0f}s")
                    return res
                break
            time.sleep(0.5)
        res["detail"] = "started" + ("; healthcheck executable" if probe_ran else "")
        return res
    finally:
        docker("rm", "-f", cname)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--compose", required=True)
    ap.add_argument("--service", action="append")
    ap.add_argument("--standin", action="append", default=[], metavar="PATTERN=IMAGE")
    ap.add_argument("--wait", type=float, default=20)
    ap.add_argument("--pull", action="store_true", help="try to pull images that are not local")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()
    path = Path(args.compose).resolve()
    try:
        model = gate_checks.load_compose(path)
    except RuntimeError as e:
        print(f"boot_probe: {e}", file=sys.stderr)
        return 2
    standins = [tuple(s.split("=", 1)) for s in args.standin]
    results = []
    for name, svc in sorted(model.get("services", {}).items()):
        if args.service and name not in args.service:
            continue
        key = f"build:{name}" if svc.get("build") else (svc.get("image") or "")
        image, standin = svc.get("image") or "", False
        for pat, img in standins:
            if re.search(pat, key):
                image, standin = img, True
                break
        if not image_available(image, args.pull):
            results.append({"service": name, "image": image, "standin": False, "status": "not-exercised", "detail": "image not available on this machine"})
            continue
        results.append(probe(name, svc, image, standin, args.wait))
    if args.json:
        json.dump(results, sys.stdout, indent=2)
        print()
    else:
        for r in results:
            mark = {"ok": "ok", "fail": "REFUSED", "not-exercised": "not exercised"}[r["status"]]
            print(f"[boot-probe] {r['service']:<18} {mark:<13} {r['image'].split('@')[0]}{' (stand-in)' if r['standin'] else ''}  {r['detail']}")
    return 1 if any(r["status"] == "fail" for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
