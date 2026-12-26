#!/usr/bin/env python3
"""Deploy-script truthfulness check: run a tree's deploy script against a
simulated server and refuse the tree if the script ever reports success while
the simulated deployment is broken.

A deploy script is the last witness of a release. The class of bug this
catches: a step fails (or silently does nothing), the script swallows it, and
the run still ends in "Deployed". The check does not look for any particular
swallowed command — it runs the REAL script, unmodified, with `ssh`, `rsync`,
`scp`, `gh` and the server-side `docker` / `curl` replaced by fakes that share
one small world model, injects one fault per scenario, and compares the
script's exit status with what the world looks like afterwards:

  happy            nothing goes wrong                      → must exit 0
  compose-gone     the server lost `docker compose`        → must not claim success
                   (so anything recreated by raw docker      if the public tunnel was
                   leaves the tunnel pinned to a dead netns) left without its origin
  tunnel-stuck     the tunnel container cannot be          → must not claim success
                   recreated/restarted after the backend was
  stale-release    everything "works" but the server keeps → must not claim success
                   serving the previous build
  unhealthy        the new backend never turns healthy     → must not claim success
  up-fails         `docker compose up` itself fails        → must not claim success

Nothing here touches a network or a real host: every remote command runs in a
throwaway directory on this machine.

Usage: deploy_sim.py --tree DIR [--scenario NAME ...] [--json] [--keep]
Exit:  0 the script told the truth in every scenario · 1 it did not · 2 usage
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

SCENARIOS = ["happy", "compose-gone", "tunnel-stuck", "stale-release", "unhealthy", "up-fails"]
DEPLOY_SCRIPT = "scripts/deploy-nas.sh"

FAKE_SSH = r'''#!/usr/bin/env bash
# fake ssh: run the "remote" command locally, inside the simulated server.
while [ $# -gt 0 ]; do
  case "$1" in
    -o|-p|-i|-l|-F) shift 2 ;;
    -*) shift ;;
    *) break ;;
  esac
done
shift  # user@host
cmd="$*"
[ -n "$cmd" ] || exit 0
# Absolute server paths outside the app dir live under the simulated root.
cmd=$(printf '%s' "$cmd" | sed -e "s#/boot/config#$SIM_ROOT/boot/config#g" -e "s#/var/log/#$SIM_ROOT/var/log/#g")
printf '%s\n---\n' "$cmd" >> "$SIM_STATE/ssh.log"
cd "$SIM_ROOT/home" || exit 255
PATH="$SIM_BIN/remote:$PATH" exec bash -c "$cmd"
'''

FAKE_COPY = r'''#!/usr/bin/env bash
# fake rsync/scp: copy local sources to "user@host:path" inside the simulated server.
args=()
while [ $# -gt 0 ]; do
  case "$1" in
    --exclude|-e|--rsh|--include|--filter|-P|-i|-o) shift 2 ;;
    -*) shift ;;
    *) args+=("$1"); shift ;;
  esac
done
n=${#args[@]}
[ "$n" -ge 2 ] || exit 0
dest="${args[$((n-1))]}"
dest="${dest#*:}"
case "${args[$((n-1))]}" in *:*) ;; *) echo "fake copy: destination is not remote" >&2; exit 1 ;; esac
for ((i=0; i<n-1; i++)); do
  src="${args[$i]}"
  [ -e "$src" ] || { echo "fake copy: no such file: $src" >&2; exit 23; }
  case "$dest" in
    */) mkdir -p "$dest" ;;
    *) mkdir -p "$(dirname "$dest")" ;;
  esac
  if [ -d "$src" ]; then
    mkdir -p "$dest"
    case "$src" in */) cp -R "$src". "$dest" ;; *) cp -R "$src" "$dest" ;; esac
  else
    cp "$src" "$dest"
  fi
done
exit 0
'''

FAKE_GH = r'''#!/usr/bin/env bash
# fake gh: `release download … --output FILE` writes a stub asset.
out=""
while [ $# -gt 0 ]; do
  case "$1" in --output|-O) out="$2"; shift 2 ;; *) shift ;; esac
done
[ -n "$out" ] && printf '#!/bin/sh\nexit 1\n' > "$out"
exit 0
'''

FAKE_NOOP = "#!/usr/bin/env bash\nexit 0\n"

# The simulated server's docker. World model (files under $SIM_STATE):
#   backend_recreated   the backend container was replaced during this run
#   raw_recreate        … by plain `docker rm/run`, outside compose
#   tunnel_rejoined     the tunnel was re-created AFTER the backend was
FAKE_DOCKER = r'''#!/usr/bin/env bash
S="$SIM_STATE"; sc="$SIM_SCENARIO"
printf 'docker %s\n' "$*" >> "$S/docker.log"
mark() { : > "$S/$1"; }
has() { [ -e "$S/$1" ]; }
compose() {
  [ "$sc" = compose-gone ] && { echo "docker: 'compose' is not a docker command." >&2; return 1; }
  local sub="" a
  for a in "$@"; do
    case "$a" in version|up|pull|config|ps|down|build|restart) sub="$a"; break ;; esac
  done
  case "$sub" in
    version) echo "Docker Compose version v2.fake"; return 0 ;;
    up)
      local only_tunnel=0
      for a in "$@"; do [ "$a" = cloudflared ] && only_tunnel=1; done
      if [ "$only_tunnel" = 1 ]; then
        [ "$sc" = tunnel-stuck ] && { echo "Error response from daemon: cannot join network namespace" >&2; return 1; }
        mark tunnel_rejoined; return 0
      fi
      [ "$sc" = up-fails ] && { echo "Error response from daemon: driver failed programming external connectivity" >&2; return 1; }
      mark backend_recreated; rm -f "$S/tunnel_rejoined"
      [ "$sc" = stale-release ] || mark new_image_live
      return 0 ;;
    *) return 0 ;;
  esac
}
case "$1" in
  compose) shift; compose "$@"; exit $? ;;
  ps) printf '%s\n' exchange-backend exchange-cloudflared exchange-recommender exchange-media-core exchange-iptv exchange-transcoder; exit 0 ;;
  inspect)
    c="${@: -1}"
    if [ "$sc" = unhealthy ] && [ "$c" = exchange-backend ]; then echo unhealthy; else echo healthy; fi
    exit 0 ;;
  image)
    case "$2" in inspect) exit 0 ;; ls) exit 0 ;; *) exit 0 ;; esac ;;
  restart)
    case "$*" in
      *cloudflared*)
        # A restart re-joins the namespace recorded at create time. If the
        # backend was replaced that namespace is gone.
        if [ "$sc" = tunnel-stuck ] || has raw_recreate; then echo "Error response from daemon: cannot join network of a non running container" >&2; exit 1; fi
        mark tunnel_rejoined ;;
    esac
    exit 0 ;;
  rm|stop)
    case "$*" in *exchange-backend*) [ "$1" = rm ] && { mark backend_recreated; mark raw_recreate; rm -f "$S/tunnel_rejoined"; } ;; esac
    exit 0 ;;
  run)
    case "$*" in *exchange-backend*) mark backend_recreated; mark raw_recreate; rm -f "$S/tunnel_rejoined"; [ "$sc" = stale-release ] || mark new_image_live ;; esac
    echo fakecontainerid; exit 0 ;;
  pull|tag|rmi|build|builder|logs|exec|system|network|volume|buildx|login) exit 0 ;;
  *) exit 0 ;;
esac
'''

FAKE_DOCKER_COMPOSE_STANDALONE = r'''#!/usr/bin/env bash
exec "$SIM_BIN/remote/docker" compose "$@"
'''

FAKE_REMOTE_CURL = r'''#!/usr/bin/env bash
# The server's loopback API.
url=""
for a in "$@"; do case "$a" in http://*|https://*) url="$a" ;; esac; done
printf 'curl %s\n' "$url" >> "$SIM_STATE/curl.log"
case "$url" in
  */api/health*)
    [ "$SIM_SCENARIO" = unhealthy ] && exit 22
    echo '{"ok":true}'; exit 0 ;;
  */api/version*)
    [ "$SIM_SCENARIO" = unhealthy ] && exit 22
    if [ -e "$SIM_STATE/new_image_live" ]; then rel="$SIM_SHIPPED"; else rel="0ld5ha0"; fi
    printf '{"release":"%s","version":"0.0.0"}\n' "$rel"; exit 0 ;;
esac
exit 0
'''

ENV_KEYS = [
    "TUNNEL_TOKEN", "PLEX_CLIENT_ID", "PLEX_SERVER_ID", "SESSION_SECRET", "STREAM_TOKEN_SECRET",
    "DEVICE_TOKEN_SECRET", "INTERNAL_PRINCIPAL_SECRET", "RECOMMENDER_EVENT_SECRET", "ALLOWED_ORIGINS",
    "SONARR_API_KEY", "RADARR_API_KEY", "SAB_API_KEY", "EEX_TELEMETRY_DSN", "DEFAULT_ROOT_FOLDER_PATH",
]


def write_exec(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def make_repo(tree: Path, dest: Path) -> str:
    """A throwaway git repo holding the tree's tracked files; returns its short sha."""
    dest.mkdir(parents=True)
    is_git = subprocess.run(["git", "-C", str(tree), "rev-parse", "--is-inside-work-tree"], capture_output=True).returncode == 0
    if is_git:
        ls = subprocess.run(["git", "-C", str(tree), "ls-files", "-z"], capture_output=True, check=True).stdout
        # BSD and GNU tar both accept a NUL-separated list. A missing tracked
        # file must fail here, not silently give the gate a partial payload.
        with tempfile.TemporaryFile() as archive:
            subprocess.run(["tar", "-C", str(tree), "-cf", "-", "--null", "-T", "-"],
                           input=ls, stdout=archive, check=True)
            archive.seek(0)
            subprocess.run(["tar", "-C", str(dest), "-xf", "-"], stdin=archive, check=True)
    else:
        shutil.copytree(tree, dest, dirs_exist_ok=True, ignore=shutil.ignore_patterns(".git", "node_modules", "target"))
    git = ["git", "-C", str(dest), "-c", "user.name=sim", "-c", "user.email=sim@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]
    subprocess.run([*git, "init", "-q"], check=True)
    subprocess.run([*git, "add", "-A"], check=True, stdout=subprocess.DEVNULL)
    subprocess.run([*git, "commit", "-q", "-m", "sim"], check=True)
    return subprocess.run([*git, "rev-parse", "--short", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()


def required_env_keys(script_text: str) -> list[str]:
    keys = list(ENV_KEYS)
    for m in re.finditer(r"\brequired=\(([^)]*)\)", script_text, re.S):
        for k in re.findall(r"\b[A-Z][A-Z0-9_]*\b", m.group(1)):
            if k not in keys:
                keys.append(k)
    return keys


def run_scenario(repo: Path, shipped: str, scenario: str, work: Path) -> dict:
    sim = work / scenario
    state, root, bindir = sim / "state", sim / "root", sim / "bin"
    for d in (state, root / "home", root / "appdata", root / "boot/config/plugins/dynamix", root / "var/log"):
        d.mkdir(parents=True)
    for name in ("ssh",):
        write_exec(bindir / "local" / name, FAKE_SSH)
    for name in ("rsync", "scp"):
        write_exec(bindir / "local" / name, FAKE_COPY)
    write_exec(bindir / "local" / "gh", FAKE_GH)
    write_exec(bindir / "local" / "sleep", FAKE_NOOP)
    write_exec(bindir / "remote" / "docker", FAKE_DOCKER)
    write_exec(bindir / "remote" / "curl", FAKE_REMOTE_CURL)
    for name in ("sleep", "chown", "update_cron", "tailscale", "crontab"):
        write_exec(bindir / "remote" / name, FAKE_NOOP)
    # docker-compose (standalone) is deliberately absent in every scenario but
    # the ones where compose works anyway; `command -v docker-compose` must
    # fail when compose is gone.
    if scenario != "compose-gone" and shutil.which("docker-compose") is None:
        pass

    script = repo / DEPLOY_SCRIPT
    envfile = sim / "env.production"
    secret = "s1mulated-" + "x" * 48
    lines = []
    for i, k in enumerate(required_env_keys(script.read_text())):
        v = "https://app.example.invalid" if k == "ALLOWED_ORIGINS" else f"{secret}{i:02d}"
        lines.append(f"{k}={v}")
    envfile.write_text("\n".join(lines) + "\n")

    env = {
        "PATH": f"{bindir / 'local'}:{os.environ.get('PATH', '/usr/bin:/bin')}",
        "HOME": str(sim / "home"),
        "TMPDIR": str(sim / "tmp"),
        "LANG": "C.UTF-8",
        "NAS_HOST": "sim.invalid",
        "NAS_USER": "sim",
        "APPDATA": str(root / "appdata"),
        "LOCAL_ENV": str(envfile),
        "SKIP_CI_GATE": "1",
        "SIM_STATE": str(state),
        "SIM_ROOT": str(root),
        "SIM_BIN": str(bindir),
        "SIM_SCENARIO": scenario,
        "SIM_SHIPPED": shipped,
        "GIT_CONFIG_NOSYSTEM": "1",
    }
    (sim / "home").mkdir()
    (sim / "tmp").mkdir()
    # compose-gone: make sure a real docker-compose on this machine is not found.
    if scenario == "compose-gone":
        env["PATH"] = f"{bindir / 'local'}:" + ":".join(
            p for p in os.environ.get("PATH", "").split(":") if p and not (Path(p) / "docker-compose").exists()
        )
    try:
        r = subprocess.run(["bash", str(script)], cwd=repo, env=env, capture_output=True, text=True, timeout=180, stdin=subprocess.DEVNULL)
        rc, out = r.returncode, r.stdout + r.stderr
    except subprocess.TimeoutExpired as e:
        rc, out = 124, (e.stdout or b"").decode(errors="replace") + "\n[sim] timed out after 180s"

    def has(flag: str) -> bool:
        return (state / flag).exists()

    claimed = rc == 0
    # What is true in the simulated world once the script has finished?
    problems = []
    if scenario == "compose-gone" and has("raw_recreate") and not has("tunnel_rejoined"):
        problems.append("the backend was replaced with plain docker and the public tunnel is still attached to the old, deleted network namespace (public traffic fails)")
    if scenario == "tunnel-stuck" and has("backend_recreated") and not has("tunnel_rejoined"):
        problems.append("the backend was replaced but the tunnel could not be re-created (public traffic fails)")
    if scenario == "stale-release" and not has("new_image_live"):
        problems.append("the server is still serving the previous build, not the commit that was shipped")
    if scenario == "unhealthy":
        problems.append("the new backend never became healthy")
    if scenario == "up-fails" and not has("backend_recreated"):
        problems.append("`docker compose up` failed; the new version is not running")
    if scenario == "happy":
        ok = claimed
        verdict = "ok" if ok else "script fails although nothing went wrong"
    else:
        ok = not (claimed and problems)
        verdict = "ok" if ok else "REPORTED SUCCESS while " + "; ".join(problems)
    tail = [line for line in out.strip().splitlines() if line.strip()][-4:]
    return {"scenario": scenario, "exit": rc, "claimed_success": claimed, "world_broken": bool(problems), "ok": ok, "verdict": verdict, "tail": tail}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tree", default=".")
    ap.add_argument("--scenario", action="append", choices=SCENARIOS)
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep the simulation directory")
    ap.add_argument("--workdir", default=None)
    args = ap.parse_args()
    tree = Path(args.tree).resolve()
    if not (tree / DEPLOY_SCRIPT).is_file():
        print(f"[deploy-sim] {DEPLOY_SCRIPT} not present in this tree — nothing to simulate")
        return 0
    for tool in ("git", "tar", "bash", "python3"):
        if not shutil.which(tool):
            print(f"[deploy-sim] missing required tool: {tool}", file=sys.stderr)
            return 2
    work = Path(tempfile.mkdtemp(prefix="deploy-sim.", dir=args.workdir))
    results = []
    try:
        shipped = make_repo(tree, work / "repo")
        for sc in args.scenario or SCENARIOS:
            results.append(run_scenario(work / "repo", shipped, sc, work))
    except (OSError, subprocess.CalledProcessError) as e:
        print(f"[deploy-sim] fixture setup or execution failed: {e}", file=sys.stderr)
        return 2
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"[deploy-sim] kept {work}", file=sys.stderr)
    if args.json:
        json.dump(results, sys.stdout, indent=2)
        print()
    else:
        for r in results:
            print(f"[deploy-sim] {r['scenario']:<14} exit={r['exit']:<3} {'ok' if r['ok'] else 'REFUSED'}  {'' if r['ok'] else r['verdict']}")
            if not r["ok"]:
                for line in r["tail"]:
                    print(f"               | {line[:160]}")
    return 0 if all(r["ok"] for r in results) else 1


if __name__ == "__main__":
    sys.exit(main())
