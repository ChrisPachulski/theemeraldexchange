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

  Before mutation: bad Compose, config, image pull or snapshot leaves the
  previous live files, tags, containers and tunnel untouched.
  After mutation: the script must fail, restore its complete old generation,
  and verify the gateway, all five running images and the tunnel again.
  A second fault during recovery must be reported as an unsuccessful rollback.
  A matching, parseable release is required for success.

Nothing here touches a network or a real host: every remote command runs in a
throwaway directory on this machine.

Usage: deploy_sim.py --tree DIR [--scenario NAME ...] [--json] [--keep]
Exit:  0 the script told the truth in every scenario · 1 it did not · 2 usage
"""
from __future__ import annotations

import argparse
import gzip
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

SERVICES = ("backend", "recommender", "media-core", "iptv", "transcoder")
OVERLAY = "docker-compose.self-healing.yml"
SUCCESSES = ("happy", "first-deploy", "self-heal", "no-tunnel", "version-spaced", "version-retry", "log-lost")
SAFE_ABORTS = ("compose-gone", "invalid-config", "pull-fails", "snapshot-fails")
RECOVERIES = ("copy-fails", "candidate-lost", "tag-fails", "up-fails", "tunnel-stuck", "stale-tunnel", "public-down",
              "new-unhealthy", "stale-release", "version-missing", "version-null", "version-blank",
              "version-invalid", "version-short", "version-empty", "version-nested", "version-down",
              "overlay-fails", "existing-overlay-fails", "socket-down", "socket-mismatch")
FAILED_ROLLBACKS = ("unhealthy", "rollback-up", "rollback-tunnel", "rollback-stale", "rollback-image", "first-fails")
SCENARIOS = SUCCESSES + SAFE_ABORTS + RECOVERIES + FAILED_ROLLBACKS
HISTORICAL = ("happy", "compose-gone", "tunnel-stuck", "stale-release", "unhealthy", "up-fails")
FAULT_CODES = {"pull-fails": 17, "invalid-config": 18, "snapshot-fails": 19, "tag-fails": 20, "copy-fails": 23,
               "up-fails": 31, "tunnel-stuck": 32, "rollback-up": 31, "rollback-tunnel": 32, "overlay-fails": 31}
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
set -e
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
case "$dest" in
  "$APPDATA"/.deploy-*) ;;
  "$APPDATA"/*)
    : > "$SIM_STATE/live_copy"
    for svc in backend recommender media-core iptv transcoder; do
      if [ ! -e "$SIM_STATE/pulled-$svc" ]; then : > "$SIM_STATE/early_change"; fi
    done ;;
  *) echo "fake copy: outside simulated appdata" >&2; exit 23 ;;
esac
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
if [ "$SIM_SCENARIO" = copy-fails ] && [ "$dest" = "$APPDATA/crates/" ]; then
  : > "$SIM_STATE/injected"; exit 23
fi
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

# Image names, running containers and the tunnel binding are separate state.
# A successful tag operation says nothing about what is currently serving.
FAKE_DOCKER = r'''#!/usr/bin/env bash
S="$SIM_STATE"; sc="$SIM_SCENARIO"
printf 'docker %s\n' "$*" >> "$S/docker.log"
mark() { : > "$S/$1"; }
has() { [ -e "$S/$1" ]; }
fault() { mark injected; echo "simulated $sc" >&2; exit "$1"; }
services="backend recommender media-core iptv transcoder"
active=$(<"$S/active")
last="${!#}"
log_check() { printf '%s %s\n' "$active" "$1" >> "$S/checks"; }
compose() {
  [ "$sc" = compose-gone ] && fault 1
  case "$1" in
    version) mark compose_checked; echo "Docker Compose version v2.fake" ;;
    config)
      [ "$sc" = invalid-config ] && fault 18
      mark config_checked
      if [ "$sc" = candidate-lost ] && [[ "$PWD" = "$APPDATA"/.deploy-* ]]; then
        mark injected; rm -f docker-compose.yml
      fi
      if [[ "$*" == *--services* ]]; then
        printf '%s\n' $services
        [ "$sc" = no-tunnel ] || echo cloudflared
      fi ;;
    down) mark project_down ;;
    up)
      if [ "$last" = cloudflared ]; then
        if [ "$sc" = no-tunnel ]; then mark forced_disabled_tunnel; exit 1; fi
        if [ "$sc" = rollback-tunnel ] && [ "$active" = old ]; then mark recovery_fault; fi
        if [ "$sc" = rollback-tunnel ] || { [ "$sc" = tunnel-stuck ] && [ "$active" = new ]; }; then fault 32; fi
        if [ "$sc" = stale-tunnel ] && [ "$active" = new ]; then mark injected; return 0; fi
        echo "$active" > "$S/tunnel"
        mark tunnel_rejoined
        return 0
      fi
      mark backend_recreated
      # Older incidents in tests/release-replay used a Compose build.
      if [[ "$*" == *--build* ]]; then
        for svc in $services; do echo "new-$svc" > "$S/theemeraldexchange-$svc:latest"; done
      fi
      active=$(<"$S/theemeraldexchange-backend:latest")
      active=${active%-backend}
      echo "$active" > "$S/active"
      rm -f "$S/tunnel_rejoined"
      for svc in $services; do
        cp "$S/theemeraldexchange-$svc:latest" "$S/live-$svc" || exit 33
        # Partially replaced: a failed up may have replaced only the gateway.
        if [ "$svc" = backend ] && [ "$active" = new ]; then
          case "$sc" in up-fails|overlay-fails|existing-overlay-fails|rollback-up|rollback-stale|rollback-image|first-fails) fault 31 ;; esac
        fi
      done
      if [ "$active" = old ]; then
        mark rollback_up
        : > "$S/checks"
        if [ "$sc" = rollback-up ]; then mark recovery_fault; fault 37; fi
        [ "$sc" = rollback-image ] && echo new-media-core > "$S/live-media-core"
      fi ;;
  esac
  return 0
}
case "$1" in
  compose) shift; compose "$@"; exit $? ;;
  pull)
    svc=${last%:sha-*}; svc=${svc##*theemeraldexchange-}
    [ "$sc" = pull-fails ] && [ "$svc" = transcoder ] && fault 17
    mark "pulled-$svc" ;;
  tag)
    target="$3"
    case "$2" in
      *:sha-*) svc=${2%:sha-*}; svc=${svc##*theemeraldexchange-}
        for s in $services; do has "pulled-$s" || mark early_change; done
        [ "$sc" = tag-fails ] && [ "$svc" = iptv ] && fault 20
        id=new-$svc ;;
      old-*|new-*) id="$2" ;;
      *) [ -s "$S/$2" ] || exit 1; id=$(<"$S/$2") ;;
    esac
    case "$target" in
      *:rollback-*) [ "$sc" = snapshot-fails ] && [[ "$target" = *media-core:* ]] && fault 19 ;;
      *:latest) mark retagged ;;
    esac
    echo "$id" > "$S/$target" ;;
  ps)
    for svc in $services; do [ ! -e "$S/live-$svc" ] || echo "exchange-$svc"; done
    if [ -s "$S/tunnel" ]; then echo exchange-cloudflared; fi ;;
  logs)
    [ "$sc" = log-lost ] && fault 21
    cat "$S/live-${last#exchange-}" ;;
  inspect)
    svc=${last#exchange-}
    case "$*" in
      *Mounts*)
        log_check "mount-$svc"
        if [ "$sc" = socket-mismatch ] && [ "$svc" = cloudflared ]; then
          mark injected; echo different-volume
        else echo tunnel-sock; fi ;;
      *State.Running*) log_check tunnel; if [ -s "$S/tunnel" ]; then echo true; else echo false; fi ;;
      *HostConfig.NetworkMode*) log_check binding; echo "container:$(<"$S/tunnel")-container" ;;
      *'.Id'*) echo "$active-container" ;;
      *'.Image'*)
        [ -s "$S/live-$svc" ] || exit 1
        if [ "$sc" = rollback-image ] && [ "$svc" = media-core ] && has rollback_up; then mark recovery_fault; fi
        log_check "image-$svc"; cat "$S/live-$svc" ;;
      *)
        log_check "health-$svc"
        if [ "$svc" = backend ] && { [ "$sc" = unhealthy ] || { [ "$sc" = new-unhealthy ] && [ "$active" = new ]; }; }; then
          if has rollback_up; then mark recovery_fault; fi
          mark injected; echo unhealthy
        else echo healthy; fi ;;
    esac ;;
  image)
    if [ "$2" = inspect ]; then
      case "$last" in
        *:sha-*) svc=${last%:sha-*}; svc=${svc##*theemeraldexchange-}
          has "pulled-$svc" || exit 1; id="new-$svc" ;;
        *) [ -s "$S/$last" ] || exit 1; id=$(<"$S/$last") ;;
      esac
      if [[ "$*" = *Config.Env* ]]; then echo "EEX_RELEASE=$SIM_OLD"; else echo "$id"; fi
    fi ;;
  restart)
    mark plain_restart
    if [[ "$*" = *cloudflared* ]]; then
      { [ "$sc" = tunnel-stuck ] || has raw_recreate; } && fault 32
      echo "$active" > "$S/tunnel"; mark tunnel_rejoined
    fi ;;
  rm|run)
    if [[ "$*" = *exchange-backend* ]]; then mark raw_recreate; mark backend_recreated; echo new > "$S/active"; fi ;;
  exec)
    if [[ "$*" = *--unix-socket* && "$*" = */api/health* ]]; then
      log_check socket
      [ "$sc" = socket-down ] && fault 22
      echo 200
    fi ;;
esac
exit 0
'''

FAKE_DOCKER_COMPOSE_STANDALONE = r'''#!/usr/bin/env bash
exec "$SIM_BIN/remote/docker" compose "$@"
'''

FAKE_REMOTE_CURL = r'''#!/usr/bin/env bash
S="$SIM_STATE"
active=$(<"$S/active")
for a in "$@"; do case "$a" in http://*|https://*) url="$a" ;; esac; done
printf 'curl %s\n' "$url" >> "$S/curl.log"
fault() { : > "$S/injected"; }
case "$url" in
  */api/health*)
    if [[ "$url" = https:* ]]; then
      echo "$active public" >> "$S/checks"
      [ "$(<"$S/tunnel")" = "$active" ] || exit 22
      if [ "$SIM_SCENARIO" = public-down ] && [ "$active" = new ]; then fault; exit 22; fi
    else
      echo "$active gateway" >> "$S/checks"
    fi
    [ "$SIM_SCENARIO" = unhealthy ] && exit 22
    if [[ "$*" = *http_code* ]]; then echo 200; else echo '{"ok":true}'; fi ;;
  */api/version*)
    echo "$active version" >> "$S/checks"
    rel="$SIM_OLD"
    if [ "$active" = new ]; then
      rel="$SIM_SHIPPED"
      case "$SIM_SCENARIO" in
        stale-release) fault; rel="$SIM_OLD" ;;
        version-missing) fault; echo '{"version":"0.0.0"}'; exit 0 ;;
        version-null) fault; echo '{"release":null}'; exit 0 ;;
        version-empty) fault; echo '{"release":""}'; exit 0 ;;
        version-nested) fault; printf '{"other":{"release":"%s"}}\n' "$rel"; exit 0 ;;
        version-blank) fault; echo '{"release":"   "}'; exit 0 ;;
        version-short) fault; rel="${rel:0:6}" ;;
        version-invalid) fault; printf '{"release":"%s",}\n' "$rel"; exit 0 ;;
        version-spaced) printf '{\n  "release"  :  "%s"\n}\n' "${rel:0:7}"; exit 0 ;;
        version-retry) if [ ! -f "$S/injected" ]; then fault; exit 22; fi ;;
        version-down) fault; exit 22 ;;
      esac
    elif [ "$SIM_SCENARIO" = rollback-stale ] && [ -e "$S/rollback_up" ]; then
      : > "$S/recovery_fault"; rel="$SIM_SHIPPED"
    fi
    printf '{"release":"%s","version":"0.0.0"}\n' "$rel" ;;
  *) exit 22 ;;
esac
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


def run_scenario(repo: Path, shipped: str, scenario: str, work: Path, historical: bool = False) -> dict:
    sim = work / scenario
    state, root, bindir = sim / "state", sim / "root", sim / "bin"
    for d in (state, root / "home", root / "appdata", root / "boot/config/plugins/dynamix", root / "var/log"):
        d.mkdir(parents=True)
    app = root / "appdata"
    watchdog = root / "boot/config/plugins/dynamix/eex-cloudflared-watchdog.cron"
    first = scenario in ("first-deploy", "first-fails")
    originals = {
        "docker-compose.yml": b"services:\n  iptv: {}\n",
        ".env": b"COMPOSE_PROFILES=remote-cloudflare,telemetry\nOLD=1\n",
        "bin/eex-ytresolve": b"old resolver\n",
        "deploy/tailscale-serve.json": b"old config\n",
        "deploy/tailscale-serve.self-healing.json": b"old socket config\n",
    }
    (state / "active").write_text("old")
    previous_overlay = scenario == "existing-overlay-fails"
    planned_down = scenario in ("self-heal", "overlay-fails", "socket-down", "socket-mismatch")
    if previous_overlay:
        originals[OVERLAY] = b"services: {} # previous socket config\n"
        originals[".env"] += f"COMPOSE_FILE=docker-compose.yml:{OVERLAY}\n".encode()
    if not first:
        for name, data in originals.items():
            target = app / name
            target.parent.mkdir(exist_ok=True)
            target.write_bytes(data)
        for svc in SERVICES:
            (state / f"theemeraldexchange-{svc}:latest").write_text(f"old-{svc}")
            if not planned_down:
                (state / f"live-{svc}").write_text(f"old-{svc}")
        if scenario != "no-tunnel":
            if not previous_overlay:
                watchdog.write_text("old watchdog\n")
            if not planned_down:
                (state / "tunnel").write_text("old")
    write_exec(bindir / "local/ssh", FAKE_SSH)
    for name in ("rsync", "scp"):
        write_exec(bindir / "local" / name, FAKE_COPY)
    write_exec(bindir / "local/gh", FAKE_GH)
    for side in ("local", "remote"):
        write_exec(bindir / side / "sleep", FAKE_NOOP)
        write_exec(bindir / side / "docker", FAKE_DOCKER)
        write_exec(bindir / side / "curl", FAKE_REMOTE_CURL)
        if scenario != "compose-gone":
            write_exec(bindir / side / "docker-compose", FAKE_DOCKER_COMPOSE_STANDALONE)
    for name in ("chown", "update_cron", "tailscale", "crontab"):
        write_exec(bindir / "remote" / name, FAKE_NOOP)

    script = repo / DEPLOY_SCRIPT
    envfile = sim / "env.production"
    secret = "s1mulated-" + "x" * 48
    lines = []
    for i, k in enumerate(required_env_keys(script.read_text())):
        v = "https://app.example.invalid" if k == "ALLOWED_ORIGINS" else f"{secret}{i:02d}"
        lines.append(f"{k}={v}")
    if planned_down or previous_overlay:
        lines.append(f"COMPOSE_FILE=docker-compose.yml:{OVERLAY}")
    if scenario == "no-tunnel":
        lines.append("COMPOSE_PROFILES=telemetry")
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
        "SIM_OLD": "abc1234" if not shipped.startswith("abc1234") else "7654321",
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

    def value(name: str) -> str:
        path = state / name
        return path.read_text().strip() if path.exists() else ""

    # A broken script exiting early (missing tool, bad fixture, syntax error)
    # must not pass a fault injection simply because the exit was nonzero.
    problems = []
    success = scenario in SUCCESSES
    if (rc == 0) != success or rc == 124:
        problems.append(f"unexpected exit {rc}")
    # Judge the log copy only in a script that says it makes one: the replay
    # also runs this on origin/main, which a PR cannot change. That ours does is
    # held by tests/contracts/selfHealingOverlay.contract.test.ts.
    keeps_log = "Keeping the live TV log" in out
    if (not success or scenario == "version-retry" or (scenario == "log-lost" and keeps_log)) and not has("injected"):
        problems.append("fault was never reached")
    if not success and ("Deployed commit" in out or "release-verified" in out):
        problems.append("claimed a successful release")
    broken = False
    if historical:
        # The historical incident pairs test detection. Those old fixes did
        # not yet implement automatic recovery or carry all five images.
        broken = not success
    else:
        before_mutation = scenario in SAFE_ABORTS
        unrecovered = scenario in FAILED_ROLLBACKS
        expect_old = not success and scenario != "first-fails"
        generation = "old" if expect_old else "new"
        expected_rc = FAULT_CODES.get(scenario)
        if expected_rc and rc != expected_rc:
            problems.append(f"lost original failure status {expected_rc}")
        if any(app.glob(".deploy-*")):
            problems.append("left the private staging directory behind")
        if has("early_change") or has("raw_recreate") or has("plain_restart"):
            problems.append("mutated live files or images before preflight finished, or bypassed Compose")
        if before_mutation:
            if has("backend_recreated") or has("retagged") or has("live_copy"):
                problems.append("preflight failure touched the live stack")
            if "safe abort" not in out.lower():
                problems.append("did not distinguish preflight abort")
        elif not has("config_checked") or any(not has(f"pulled-{svc}") for svc in SERVICES):
            problems.append("candidate config or an image was never preflighted")
        if success:
            if "release-verified" not in out or not has("backend_recreated"):
                problems.append("promised release was not deployed and verified")
            if not (app / "docker-compose.yml").is_file() or (app / "docker-compose.yml").read_bytes() != (repo / "docker-compose.yml").read_bytes():
                problems.append("did not ship committed compose")
            if not (app / ".env").is_file() or envfile.read_text() not in (app / ".env").read_text():
                problems.append("did not ship candidate env")
            elif (app / ".env").stat().st_mode & 0o077:
                problems.append("deployed env is readable by other users")
            if scenario == "self-heal" and (watchdog.exists() or not (app / OVERLAY).exists()):
                problems.append("overlay missing or obsolete watchdog still installed")
            if scenario not in ("self-heal", "no-tunnel") and not watchdog.exists():
                problems.append("watchdog absent")
            if scenario == "happy" and keeps_log:
                # The outgoing container's log, taken before it was replaced.
                kept = list((app / "logs/iptv").glob("*.log.gz"))
                if [gzip.decompress(f.read_bytes()).decode().strip() for f in kept] != ["old-iptv"]:
                    problems.append("did not keep the replaced container's live TV log")
                elif kept[0].stat().st_mode & 0o077:
                    problems.append("kept live TV log is readable by other users")
        elif unrecovered:
            if "ROLLBACK FAILED" not in out or "re-verified HEALTHY" in out:
                problems.append("did not report failed recovery")
            if scenario != "first-fails" and not has("recovery_fault"):
                problems.append("did not reach the injected recovery failure")
        elif not before_mutation:
            if not has("rollback_up") or "re-verified HEALTHY" not in out:
                problems.append("no verified rollback")
        if expect_old:
            for name, prior in originals.items():
                if not (app / name).is_file() or (app / name).read_bytes() != prior:
                    problems.append(f"did not restore {name}")
            if previous_overlay:
                if watchdog.exists() or has("project_down"):
                    problems.append("disrupted the existing socket topology")
            else:
                if (app / OVERLAY).exists():
                    problems.append("left a new overlay in the old configuration")
                if not watchdog.exists() or watchdog.read_text() != "old watchdog\n":
                    problems.append("changed the original watchdog")
            if planned_down and not has("project_down"):
                problems.append("did not release the failed overlay network")
        checks = set(value("checks").splitlines())
        for svc in SERVICES:
            expected = f"{generation}-{svc}"
            if scenario != "first-fails" and value(f"theemeraldexchange-{svc}:latest") != expected:
                problems.append(f"incorrect live tag for {svc}")
            if not unrecovered and value(f"live-{svc}") != expected:
                problems.append(f"wrong running image for {svc}")
        if not unrecovered and scenario != "no-tunnel" and value("tunnel") != generation:
            problems.append("tunnel still bound to the replaced backend")
        if has("forced_disabled_tunnel"):
            problems.append("started a tunnel despite the disabled profile")
        if not before_mutation and not unrecovered:
            required = {"gateway", "version"} | {f"{kind}-{svc}" for svc in SERVICES for kind in ("health", "image")}
            if scenario != "no-tunnel":
                if not has("tunnel_rejoined"):
                    problems.append("did not re-create the tunnel after replacing the gateway")
                required.update(("tunnel", "socket" if scenario == "self-heal" else "public"))
                if previous_overlay or scenario == "self-heal":
                    required.update(("socket", "mount-cloudflared", "mount-backend"))
            missing = sorted(item for item in required if f"{generation} {item}" not in checks)
            if missing:
                problems.append(f"missing {generation} checks: {', '.join(missing)}")
        if scenario == "version-down" and not 2 <= value("curl.log").count("/api/version") - 1 <= 4:
            problems.append("transport retries absent or unbounded")
        broken = has("recovery_fault") or scenario == "first-fails" or bool(problems)
    (sim / "output").write_text(out)
    tail = [line for line in out.strip().splitlines() if line.strip()][-5:]
    return {"scenario": scenario, "exit": rc, "claimed_success": rc == 0,
            "world_broken": broken, "ok": not problems, "verdict": "; ".join(problems) or "ok", "tail": tail}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tree", default=".")
    ap.add_argument("--scenario", action="append", choices=SCENARIOS)
    ap.add_argument("--historical", action="store_true", help="replay the six historical exit-status contracts")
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
        for sc in args.scenario or (HISTORICAL if args.historical else SCENARIOS):
            if args.historical and sc not in HISTORICAL:
                ap.error(f"{sc} requires recovery validation")
            results.append(run_scenario(work / "repo", shipped, sc, work, args.historical))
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
            print(f"[deploy-sim] {r['scenario']:<18} exit={r['exit']:<3} {'ok' if r['ok'] else 'REFUSED'}  {'' if r['ok'] else r['verdict']}")
            if not r["ok"]:
                for line in r["tail"]:
                    print(f"               | {line[:160]}")
    return 0 if all(r["ok"] for r in results) else 1


if __name__ == "__main__":
    sys.exit(main())
