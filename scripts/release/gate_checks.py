#!/usr/bin/env python3
"""Static pre-flight checks for a source tree, run by scripts/release/preflight.sh.

Each check is a CLASS of mistake that has taken a deploy down before, phrased
so it applies to any compose file / Dockerfile / installer in the tree — not a
search for one particular bug:

  compose-config   every compose file validates, for every profile, once the
                   variables it marks as required are set
  healthcheck      a healthcheck's probe program must exist in the image it
                   runs in (else the service is "unhealthy" forever and
                   everything gated on service_healthy never starts)
  capabilities     a container started with cap_drop: ALL must be given back
                   the capabilities its own entrypoint needs to drop privileges
                   (else it crash-loops)
  ingress          a tunnel / ingress sidecar must be able to reach its origin
                   from the network namespace it is put in, and no container
                   shares the host's namespace
  docker-socket    in the self-host bundle, whatever holds the Docker socket has
                   no network, no port and no privileges to spare
  images           every image reference is immutable (no `latest`, no bare
                   name) — a floating tag changes under a running install
  depends          `condition: service_healthy` needs a healthcheck to wait on
  env              every variable a compose file requires is supplied by the
                   thing that installs it, and every variable a service refuses
                   to boot without is passed to that service
  bundle-images    every first-party image the self-host bundle names is built
                   AND tagged by the publish workflow

Usage: gate_checks.py --tree DIR [--check NAME ...] [--json]
Exit:  0 all selected checks pass · 1 at least one finding · 2 usage/tool error

Stdlib only. Requires Compose v2 (plugin or standalone) with config --format json.
"""
from __future__ import annotations

import argparse
import functools
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path

FIRST_PARTY_RE = re.compile(r"(?:^|/)theemeraldexchange-([a-z0-9-]+?)(?::|@|$)")
PUBLISH_WORKFLOWS = (".github/workflows/release.yml", ".github/workflows/publish-images.yml")


class Findings:
    def __init__(self) -> None:
        self.items: list[dict] = []

    def fail(self, check: str, where: str, msg: str) -> None:
        self.items.append({"level": "fail", "check": check, "where": where, "msg": msg})

    def note(self, check: str, where: str, msg: str) -> None:
        self.items.append({"level": "note", "check": check, "where": where, "msg": msg})

    def failed(self, check: str | None = None) -> list[dict]:
        return [i for i in self.items if i["level"] == "fail" and (check is None or i["check"] == check)]


# ── compose loading ──────────────────────────────────────────────────────────

def compose_files(tree: Path) -> list[Path]:
    out = []
    for rel in ("docker-compose.yml", "selfhost/docker-compose.yml", "selfhost/docker-compose.one.yml", "selfhost/docker-compose.updater.yml"):
        p = tree / rel
        if p.is_file():
            out.append(p)
    return out


@functools.lru_cache(maxsize=1)
def compose_command() -> list[str]:
    for cmd in (["docker", "compose"], ["docker-compose"]):
        try:
            version = subprocess.run([*cmd, "version", "--short"], capture_output=True, text=True)
        except FileNotFoundError:
            continue
        if version.returncode == 0 and re.match(r"^v?(?:[2-9]|[1-9][0-9]+)\.", version.stdout):
            return cmd
    raise RuntimeError("Compose v2 or newer is required (docker compose or docker-compose)")


def docker_compose(path: Path, args: list[str]) -> subprocess.CompletedProcess:
    # Compose 2.37 parses the colon inside ${VAR:-...} as a mount separator
    # with --no-interpolate. Render real defaults and synthetic required values,
    # never the operator's .env or exported variables. Use this same environment
    # for the full model and every individual profile validation.
    text = path.read_text()
    env = {k: os.environ[k] for k in ("PATH", "HOME", "DOCKER_CONFIG") if k in os.environ}
    with tempfile.NamedTemporaryFile("w", suffix=".env") as tf:
        for v in sorted(required_vars(text)):
            tf.write(f"{v}=/tmp/gate-{v.lower()}\n")
        tf.flush()
        cmd = [*compose_command(), "--env-file", tf.name, "-f", str(path), *args]
        return subprocess.run(cmd, cwd=path.parent, env=env, capture_output=True, text=True)


def load_compose(path: Path) -> dict:
    """Render the complete project with every profile enabled."""
    r = docker_compose(path, ["--profile", "*", "config", "--format", "json"])
    if r.returncode != 0:
        raise RuntimeError(r.stderr.strip() or "docker compose config failed")
    return json.loads(r.stdout)


INTERP_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?:(:?[-?+])([^}]*))?\}|\$([A-Za-z_][A-Za-z0-9_]*)")


def interpolations(text: str) -> dict[str, set[str]]:
    """var -> set of forms used: 'bare' (${X}/$X), 'default' (:- / -), 'required' (:? / ?)."""
    out: dict[str, set[str]] = {}
    for line in text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        line = line.replace("$$", "")
        for m in INTERP_RE.finditer(line):
            name = m.group(1) or m.group(4)
            op = m.group(2) or ""
            form = "bare" if not op else ("required" if "?" in op else "default")
            out.setdefault(name, set()).add(form)
    return out


def required_vars(text: str) -> set[str]:
    """Variables with no default anywhere in the file."""
    return {v for v, forms in interpolations(text).items() if "default" not in forms}


# ── check: compose-config ────────────────────────────────────────────────────

def check_compose_config(tree: Path, f: Findings) -> None:
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        try:
            model = load_compose(path)
        except RuntimeError as e:
            f.fail("compose-config", rel, f"does not parse: {e}")
            continue
        profiles = sorted({p for s in model.get("services", {}).values() for p in (s.get("profiles") or [])})
        combos: list[tuple[str, list[str]]] = [("no profile", [])]
        combos += [(f"profile {p}", ["--profile", p]) for p in profiles]
        if len(profiles) > 1:
            combos.append(("all profiles", ["--profile", "*"]))
        for label, pargs in combos:
            r = docker_compose(path, [*pargs, "config", "-q"])
            if r.returncode != 0:
                f.fail("compose-config", rel, f"invalid with {label}: {r.stderr.strip().splitlines()[-1] if r.stderr.strip() else 'error'}")


# ── Dockerfile model ─────────────────────────────────────────────────────────

# Programs a base image brings, by image family. Deliberately conservative:
# a tool is only assumed present where the family is known to ship it.
POSIX_TOOLS = {"sh", "test", "[", "cat", "echo", "ls", "grep", "sed", "true", "false", "sleep", "env", "printf", "head", "tail", "kill", "id", "chown", "chmod", "mkdir", "rm"}
BASE_TOOLS = [
    (re.compile(r"(^|/)node(:|@|$)"), {"node", "npm", "npx", "bash"}),
    (re.compile(r"(^|/)python(:|@|$)"), {"python", "python3", "pip", "bash"}),
    (re.compile(r"(^|/)rust(:|@|$)"), {"cargo", "rustc", "bash"}),
    (re.compile(r"(^|/)(debian|ubuntu)(:|@|$)"), {"bash"}),
    (re.compile(r"(^|/)alpine(:|@|$)"), {"wget", "nc", "busybox"}),
    (re.compile(r"(^|/)postgres(:|@|$)"), {"pg_isready", "psql", "postgres", "gosu", "bash"}),
    (re.compile(r"(^|/)(redis|valkey)(:|@|$)"), {"redis-cli", "redis-server", "valkey-cli"}),
    (re.compile(r"(^|/)(mysql|mariadb)(:|@|$)"), {"mysqladmin", "mysql", "mariadb-admin", "healthcheck.sh", "bash"}),
    (re.compile(r"(^|/)glitchtip/glitchtip(:|@|$)"), {"python", "python3", "bash"}),
    (re.compile(r"(^|/)cloudflare/cloudflared(:|@|$)"), {"cloudflared"}),
    (re.compile(r"(^|/)tailscale/tailscale(:|@|$)"), {"tailscale", "tailscaled", "wget", "nc"}),
]
NO_SHELL_BASES = re.compile(r"(^|/)(scratch$|distroless|cloudflare/cloudflared)")
# Package -> programs, where the package name is not the program name.
PKG_BINS = {
    "ffmpeg": {"ffmpeg", "ffprobe"},
    "nodejs": {"node", "npm", "npx"},
    "python3": {"python3"},
    "python3-pip": {"pip", "pip3"},
    "postgresql-client": {"psql", "pg_isready"},
    "redis-tools": {"redis-cli"},
    "netcat-openbsd": {"nc"},
    "netcat": {"nc"},
    "busybox": {"busybox", "wget", "nc"},
    "util-linux": {"setpriv"},
    "ca-certificates": set(),
}


def base_tools(image: str) -> tuple[set[str], bool]:
    """(programs, family_known)."""
    for rx, tools in BASE_TOOLS:
        if rx.search(image):
            extra = set() if NO_SHELL_BASES.search(image) else POSIX_TOOLS
            return set(tools) | extra, True
    if NO_SHELL_BASES.search(image):
        return set(), True
    return set(POSIX_TOOLS), False


class Stage:
    def __init__(self, base: str, name: str | None) -> None:
        self.base = base
        self.name = name
        self.tools: set[str] = set()
        self.user: str | None = None
        self.entrypoint: list[str] = []
        self.cmd: list[str] = []
        self.healthcheck: str | None = None
        self.copied: dict[str, str] = {}  # dest basename -> source path (repo-relative when local)


def _instructions(text: str) -> list[tuple[str, str]]:
    out, buf = [], ""
    for raw in text.splitlines():
        line = raw.rstrip()
        if not buf and (not line.strip() or line.lstrip().startswith("#")):
            continue
        if buf and line.lstrip().startswith("#"):
            continue
        if line.endswith("\\"):
            buf += line[:-1] + " "
            continue
        buf += line
        parts = buf.strip().split(None, 1)
        if parts:
            out.append((parts[0].upper(), parts[1] if len(parts) > 1 else ""))
        buf = ""
    return out


def _json_or_shell(arg: str) -> list[str]:
    arg = arg.strip()
    if arg.startswith("["):
        try:
            return [str(x) for x in json.loads(arg)]
        except ValueError:
            pass
    return ["/bin/sh", "-c", arg]


def parse_dockerfile(path: Path) -> list[Stage]:
    stages: list[Stage] = []
    for ins, arg in _instructions(path.read_text()):
        if ins == "FROM":
            toks = [t for t in arg.split() if not t.startswith("--")]
            base = toks[0]
            name = toks[2] if len(toks) >= 3 and toks[1].upper() == "AS" else None
            st = Stage(base, name)
            parent = next((s for s in reversed(stages) if s.name and s.name == base), None)
            if parent is not None:
                st.tools = set(parent.tools)
                st.user, st.entrypoint, st.cmd = parent.user, list(parent.entrypoint), list(parent.cmd)
                st.healthcheck, st.copied = parent.healthcheck, dict(parent.copied)
                st.base = parent.base
            stages.append(st)
            continue
        if not stages:
            continue
        st = stages[-1]
        if ins == "RUN":
            for m in re.finditer(r"(?:apt-get|apt)\s+install\s+([^&;|]+)|apk\s+add\s+([^&;|]+)", arg):
                for pkg in (m.group(1) or m.group(2)).split():
                    if pkg.startswith("-"):
                        continue
                    pkg = pkg.split("=")[0]
                    st.tools |= PKG_BINS.get(pkg, {pkg})
            for m in re.finditer(r"(?:^|[\s/])(?:pip3?|python3? -m pip)\s+install\s+([^&;|]+)", arg):
                for pkg in m.group(1).split():
                    if not pkg.startswith("-"):
                        st.tools.add(re.split(r"[=<>\[]", pkg)[0])
        elif ins in ("COPY", "ADD"):
            toks = [t for t in shlex.split(arg) if not t.startswith("--")]
            local = "--from" not in arg
            if len(toks) >= 2:
                dest, srcs = toks[-1], toks[:-1]
                if dest.endswith("/") or len(srcs) > 1:
                    for s in srcs:
                        st.tools.add(os.path.basename(s.rstrip("/")))
                        if local:
                            st.copied[os.path.basename(s.rstrip("/"))] = s
                else:
                    st.tools.add(os.path.basename(dest))
                    if local:
                        st.copied[os.path.basename(dest)] = srcs[0]
        elif ins == "USER":
            st.user = arg.split()[0] if arg.split() else None
        elif ins == "ENTRYPOINT":
            st.entrypoint = _json_or_shell(arg)
        elif ins == "CMD":
            st.cmd = _json_or_shell(arg)
        elif ins == "HEALTHCHECK":
            m = re.search(r"\bCMD\b(.*)$", arg)
            st.healthcheck = m.group(1).strip() if m else None
    return stages


def final_stage(path: Path, target: str | None = None) -> Stage | None:
    stages = parse_dockerfile(path)
    if not stages:
        return None
    if target:
        for s in stages:
            if s.name == target:
                return s
    return stages[-1]


def stage_tools(st: Stage) -> tuple[set[str], bool]:
    tools, known = base_tools(st.base)
    return tools | st.tools, known


# ── which Dockerfile builds a compose service ────────────────────────────────

def publish_matrix(tree: Path) -> dict[str, dict]:
    """{workflow_rel: {"build": {name: dockerfile}, "tag": set(names)}} from the publish workflow(s)."""
    out = {}
    # "target": {name: Dockerfile stage} for images that are not the last stage.
    for rel in PUBLISH_WORKFLOWS:
        p = tree / rel
        if not p.is_file():
            continue
        text = p.read_text()
        build = {}
        for m in re.finditer(r"-\s+name:\s*([a-z0-9-]+)\s*\n\s+dockerfile:\s*(\S+)", text):
            build[m.group(1)] = m.group(2).lstrip("./")
        target = dict(re.findall(r"-\s+name:\s*([a-z0-9-]+)\s*\n\s+dockerfile:\s*\S+\s*\n\s+target:\s*(\S+)", text))
        tag: set[str] = set()
        for m in re.finditer(r"service:\s*\[([^\]]+)\]", text):
            tag |= {x.strip() for x in m.group(1).split(",") if x.strip()}
        out[rel] = {"build": build, "tag": tag, "target": target}
    return out


def service_dockerfile(tree: Path, compose_path: Path, svc: dict) -> tuple[Path | None, str | None]:
    build = svc.get("build")
    if build:
        if isinstance(build, str):
            build = {"context": build}
        ctx = Path(build.get("context", "."))
        if not ctx.is_absolute():
            ctx = compose_path.parent / ctx
        df = ctx / build.get("dockerfile", "Dockerfile")
        return (df if df.is_file() else None), build.get("target")
    m = FIRST_PARTY_RE.search(svc.get("image") or "")
    if m:
        name = m.group(1)
        for wf in publish_matrix(tree).values():
            if name in wf["build"]:
                df = tree / wf["build"][name]
                return (df if df.is_file() else None), wf["target"].get(name)
        for cand in (tree / "crates" / name / "Dockerfile", tree / "Dockerfile" if name == "backend" else None):
            if cand and cand.is_file():
                return cand, None
    return None, None


def service_tools(tree: Path, compose_path: Path, svc: dict) -> tuple[set[str] | None, str, Stage | None]:
    """(programs or None when nothing is known, description, stage)."""
    df, target = service_dockerfile(tree, compose_path, svc)
    if df is not None:
        st = final_stage(df, target)
        if st is not None:
            tools, _ = stage_tools(st)
            return tools, f"{df.relative_to(tree)} (final stage, base {st.base.split('@')[0]})", st
    image = svc.get("image") or ""
    tools, known = base_tools(image)
    if known:
        return tools, f"image {image.split('@')[0]}", None
    return None, f"image {image.split('@')[0]}", None


# ── check: healthcheck ───────────────────────────────────────────────────────

SHELL_WORDS = {"exit", "test", "[", "[[", "echo", "true", "false", "cd", "if", "then", "else", "fi", "!", "exec", "set", ":"}


def probe_programs(test) -> list[str]:
    if isinstance(test, str):
        test = ["CMD-SHELL", test]
    if not test or test[0] == "NONE":
        return []
    if test[0] == "CMD":
        return [os.path.basename(test[1])] if len(test) > 1 else []
    script = " ".join(test[1:]) if test[0] == "CMD-SHELL" else " ".join(test)
    progs = []
    for seg in re.split(r"&&|\|\||;|\||\n", script):
        try:
            words = shlex.split(seg)
        except ValueError:
            words = seg.split()
        words = [w for w in words if not re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", w)]
        if words and words[0] not in SHELL_WORDS:
            progs.append(os.path.basename(words[0]))
    return progs


def check_healthcheck(tree: Path, f: Findings) -> None:
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        try:
            model = load_compose(path)
        except RuntimeError:
            continue  # reported by compose-config
        for name, svc in sorted(model.get("services", {}).items()):
            tools, desc, st = service_tools(tree, path, svc)
            hc = svc.get("healthcheck") or {}
            test = hc.get("test")
            source = "healthcheck"
            if hc.get("disable"):
                continue
            if not test and st is not None and st.healthcheck:
                test, source = _json_or_shell(st.healthcheck), "Dockerfile HEALTHCHECK"
                if test[:2] == ["/bin/sh", "-c"]:
                    test = ["CMD-SHELL", test[2]]
                else:
                    test = ["CMD", *test]
            if not test:
                continue
            progs = probe_programs(test)
            if isinstance(test, list) and test and test[0] == "CMD-SHELL":
                progs = ["sh", *progs]
            if tools is None:
                f.note("healthcheck", f"{rel}:{name}", f"{source} runs {', '.join(progs) or '?'}; contents of {desc} unknown to the static check (the boot smoke covers it)")
                continue
            for prog in progs:
                if prog not in tools:
                    f.fail(
                        "healthcheck",
                        f"{rel}:{name}",
                        f"{source} runs `{prog}`, which {desc} does not contain — the probe can never pass, "
                        f"the service stays unhealthy and everything waiting on service_healthy never starts",
                    )


# ── check: capabilities ──────────────────────────────────────────────────────

# Images whose stock entrypoint starts as root, fixes ownership of its data
# dir, then drops to an unprivileged user. Under cap_drop: ALL that step-down
# needs SETUID+SETGID back (and CHOWN for the ownership fix).
STEP_DOWN_FAMILIES = re.compile(r"(^|/)(postgres|redis|valkey|mysql|mariadb|mongo|rabbitmq|nginx|httpd|influxdb|memcached|couchdb|eclipse-mosquitto)(:|@|$)")
STEP_DOWN_TOOLS = re.compile(r"\b(gosu|su-exec|setpriv|runuser|chroot --userspec|setuidgid|s6-setuidgid)\b|(?<![\w-])su\s+-?\w")


def _nonroot(user: str | None) -> bool:
    if not user:
        return False
    u = str(user).split(":")[0]
    return u not in ("root", "0")


def check_capabilities(tree: Path, f: Findings) -> None:
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        try:
            model = load_compose(path)
        except RuntimeError:
            continue
        for name, svc in sorted(model.get("services", {}).items()):
            dropped = {str(c).upper() for c in (svc.get("cap_drop") or [])}
            if "ALL" not in dropped:
                continue
            added = {str(c).upper().removeprefix("CAP_") for c in (svc.get("cap_add") or [])}
            if svc.get("privileged") or _nonroot(svc.get("user")):
                continue
            image = svc.get("image") or ""
            df, target = service_dockerfile(tree, path, svc)
            needs: set[str] = set()
            why = ""
            if df is not None:
                st = final_stage(df, target)
                if st is None or _nonroot(st.user):
                    continue
                # Starts as root: does its entrypoint step down?
                script_text = ""
                for word in st.entrypoint + st.cmd:
                    src = st.copied.get(os.path.basename(word))
                    if src:
                        for cand in (df.parent / src, tree / src):
                            if cand.is_file():
                                script_text += cand.read_text(errors="replace")
                                break
                script_text += " ".join(st.entrypoint + st.cmd)
                if STEP_DOWN_TOOLS.search(script_text):
                    needs = {"SETUID", "SETGID"}
                    if re.search(r"\bchown\b", script_text):
                        needs.add("CHOWN")
                    why = f"{df.relative_to(tree)} starts as root and its entrypoint drops to another user"
            elif STEP_DOWN_FAMILIES.search(image):
                needs = {"SETUID", "SETGID", "CHOWN"}
                why = f"the stock {image.split('@')[0].split(':')[0]} entrypoint starts as root, fixes its data dir and drops to its service user"
            else:
                f.note("capabilities", f"{rel}:{name}", f"cap_drop: ALL on {image.split('@')[0]}, whose entrypoint is unknown to the static check (the boot smoke covers it)")
                continue
            missing = sorted(needs - added)
            if missing:
                f.fail(
                    "capabilities",
                    f"{rel}:{name}",
                    f"cap_drop: ALL without cap_add {', '.join(missing)}: {why} — without those capabilities it exits at start and crash-loops "
                    f"(or set `user:` so it never needs to step down)",
                )


# ── check: docker-socket ─────────────────────────────────────────────────────

def check_docker_socket(tree: Path, f: Findings) -> None:
    """In what a household installs, whoever holds the Docker socket is root on
    the host. That may only be something nobody can talk to."""
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        if not rel.startswith("selfhost/"):
            continue
        try:
            model = load_compose(path)
        except RuntimeError:
            continue
        for name, svc in sorted(model.get("services", {}).items()):
            if not any("docker.sock" in json.dumps(v) for v in svc.get("volumes") or []):
                continue
            wrong = []
            if svc.get("network_mode") != "none":
                wrong.append("has a network (set network_mode: none)")
            if svc.get("ports"):
                wrong.append("publishes a port")
            if not svc.get("read_only"):
                wrong.append("has a writable root (set read_only: true)")
            if "ALL" not in {str(c).upper() for c in (svc.get("cap_drop") or [])}:
                wrong.append("keeps default capabilities (cap_drop: ALL)")
            if len(model["services"]) != 1:
                wrong.append("shares its file with other services")
            for w in wrong:
                f.fail("docker-socket", f"{rel}:{name}", f"holds the Docker socket and {w}: anyone who breaks it is root on the host")


# ── check: ingress ───────────────────────────────────────────────────────────

INGRESS_FAMILIES = re.compile(r"(^|/)(cloudflare/cloudflared|tailscale/tailscale|ngrok/ngrok)(:|@|$)")
LOOPBACK_URL = re.compile(r"https?://(?:127\.0\.0\.1|localhost|\[::1\]):(\d+)")


def _service_ports(svc: dict) -> set[str]:
    ports = set()
    for p in svc.get("ports") or []:
        if isinstance(p, dict):
            if p.get("target"):
                ports.add(str(p["target"]))
        else:
            ports.add(str(p).split(":")[-1].split("/")[0])
    for e in svc.get("expose") or []:
        ports.add(str(e).split("/")[0])
    env = svc.get("environment") or {}
    if isinstance(env, list):
        env = dict(x.split("=", 1) for x in env if "=" in x)
    for k, v in env.items():
        if k.endswith("PORT") and v and str(v).isdigit():
            ports.add(str(v))
    hc = (svc.get("healthcheck") or {}).get("test")
    if hc:
        for m in LOOPBACK_URL.finditer(" ".join(hc) if isinstance(hc, list) else str(hc)):
            ports.add(m.group(1))
    return ports


def check_ingress(tree: Path, f: Findings) -> None:
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        try:
            model = load_compose(path)
        except RuntimeError:
            continue
        services = model.get("services", {})
        for name, svc in sorted(services.items()):
            mode = str(svc.get("network_mode") or "")
            if mode == "host":
                f.fail("ingress", f"{rel}:{name}", "network_mode: host puts the container in the host's network namespace: it can reach every loopback-only port on the machine, and nothing in this file describes what it talks to")
            if svc.get("privileged"):
                f.fail("ingress", f"{rel}:{name}", "privileged: true")
            if mode.startswith("service:") and mode.split(":", 1)[1] not in services:
                f.fail("ingress", f"{rel}:{name}", f"{mode} names a service that does not exist")
            if not INGRESS_FAMILIES.search(svc.get("image") or ""):
                continue
            # What does this sidecar forward to?
            origins: set[str] = set()
            cmd = svc.get("command")
            cmd_text = " ".join(cmd) if isinstance(cmd, list) else str(cmd or "")
            origin_declared = bool(re.search(r"--url\s+\S+|https?://[a-z][a-z0-9-]*:\d+", cmd_text))
            for m in LOOPBACK_URL.finditer(cmd_text):
                origins.add(m.group(1))
            for vol in svc.get("volumes") or []:
                src = vol.get("source") if isinstance(vol, dict) else str(vol).split(":")[0]
                if not src:
                    continue
                cand = (path.parent / src) if not os.path.isabs(src) else Path(src)
                if cand.is_file() and cand.stat().st_size < 1_000_000:
                    for m in LOOPBACK_URL.finditer(cand.read_text(errors="replace")):
                        origins.add(m.group(1))
                        origin_declared = True
            if mode.startswith("service:"):
                target = services.get(mode.split(":", 1)[1])
                if target is not None:
                    listening = _service_ports(target)
                    for port in sorted(origins):
                        if listening and port not in listening:
                            f.fail("ingress", f"{rel}:{name}", f"forwards to loopback port {port}, but {mode.split(':', 1)[1]} (whose namespace it shares) listens on {', '.join(sorted(listening))}")
                continue
            if mode == "host":
                continue
            # On its own (bridge) namespace: "localhost" is the sidecar itself.
            if origins:
                f.fail("ingress", f"{rel}:{name}", f"forwards to loopback port {', '.join(sorted(origins))} but runs in its own network namespace, where nothing listens on it — every request through it fails; share the origin's namespace (network_mode: service:<origin>) or forward to the service by name")
            elif not origin_declared:
                f.fail("ingress", f"{rel}:{name}", "tunnel sidecar in its own network namespace with no origin declared in this file — an origin of localhost (the usual remote-managed default) cannot reach any other container from here; share the origin's namespace (network_mode: service:<origin>) or declare the origin by service name")


# ── check: images ────────────────────────────────────────────────────────────

def image_is_floating(ref: str) -> str | None:
    if "@sha256:" in ref:
        return None
    last = ref.rsplit("/", 1)[-1]
    if ":" not in last:
        return "no tag (resolves to latest)"
    tag = last.rsplit(":", 1)[1]
    if "$" in tag:
        return None  # resolved elsewhere (release pins it)
    if tag in ("latest", "edge", "nightly", "main", "master", "develop", "stable"):
        return f"floating tag `{tag}`"
    return None


def check_images(tree: Path, f: Findings, strict_digests: bool = False) -> None:
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        is_template = rel.startswith("selfhost/")
        try:
            model = load_compose(path)
        except RuntimeError:
            continue
        for name, svc in sorted(model.get("services", {}).items()):
            ref = svc.get("image") or ""
            if svc.get("build") or not ref:
                continue  # built locally; the tag is a local name
            if is_template and FIRST_PARTY_RE.search(ref) and not strict_digests:
                continue  # placeholder: the release rewrites it to a digest
            why = image_is_floating(ref)
            if why:
                f.fail("images", f"{rel}:{name}", f"image {ref}: {why} — it changes under a running install on the next pull and cannot be gone back to; pin a version (and digest)")
            elif strict_digests and "@sha256:" not in ref:
                f.fail("images", f"{rel}:{name}", f"image {ref} is not pinned by digest")


# ── check: depends ───────────────────────────────────────────────────────────

def check_depends(tree: Path, f: Findings) -> None:
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        try:
            model = load_compose(path)
        except RuntimeError:
            continue
        services = model.get("services", {})
        for name, svc in sorted(services.items()):
            deps = svc.get("depends_on") or {}
            if isinstance(deps, list):
                continue
            for dep, spec in deps.items():
                if (spec or {}).get("condition") != "service_healthy":
                    continue
                target = services.get(dep) or {}
                hc = target.get("healthcheck") or {}
                has_hc = bool(hc.get("test")) and not hc.get("disable")
                if not has_hc:
                    df, tgt = service_dockerfile(tree, path, target)
                    st = final_stage(df, tgt) if df else None
                    has_hc = bool(st and st.healthcheck)
                    if not has_hc and df is None and not target.get("build"):
                        continue  # third-party image may define its own
                if not has_hc:
                    f.fail("depends", f"{rel}:{name}", f"waits for {dep} to be healthy, but {dep} has no healthcheck — it would wait forever")


# ── check: env ───────────────────────────────────────────────────────────────

def _env_keys(path: Path) -> set[str]:
    keys = set()
    if path.is_file():
        for line in path.read_text().splitlines():
            m = re.match(r"^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)=", line)
            if m:
                keys.add(m.group(1))
    return keys


def _shell_supplied(path: Path) -> set[str]:
    """Variables an installer/deploy script guarantees: ensure_key X, env_set X, required=( … ), X= appended to .env."""
    if not path.is_file():
        return set()
    text = path.read_text()
    keys = set(re.findall(r"\b(?:ensure_key|env_set)\s+([A-Z][A-Z0-9_]*)", text))
    for m in re.finditer(r"\brequired=\(([^)]*)\)", text, re.S):
        keys |= set(re.findall(r"\b[A-Z][A-Z0-9_]*\b", m.group(1)))
    keys |= set(re.findall(r"printf\s+'([A-Z][A-Z0-9_]*)=%s", text))
    keys |= set(re.findall(r"echo\s+'([A-Z][A-Z0-9_]*)=", text))
    return keys


BOOT_REFUSAL = re.compile(r'Missing required env var(?P<cond>[^:"]*):\s*(?P<var>[A-Z][A-Z0-9_]+)')


def required_at_boot(crate: Path) -> dict[str, tuple[str, bool]]:
    """var -> (source file, unconditional?), from a service's own boot-refusal
    messages. "Missing required env var: X" is unconditional; "… when A=1: X"
    or "… in production: X" depends on configuration the check cannot see."""
    out: dict[str, tuple[str, bool]] = {}
    src = crate / "src"
    if not src.is_dir():
        return out
    for p in sorted(src.rglob("*.rs")):
        if p.name.endswith("_test.rs") or p.name in ("tests.rs", "testutil.rs"):
            continue
        text = re.sub(r'"\s*\\?\n\s*"?', "", p.read_text(errors="replace"))
        text = re.sub(r"\\\n\s*", "", text)
        for m in BOOT_REFUSAL.finditer(text):
            uncond = not m.group("cond").strip()
            prev = out.get(m.group("var"))
            out[m.group("var")] = (str(p), uncond or bool(prev and prev[1]))
    return out


def crates_of_dockerfile(tree: Path, df: Path) -> list[Path]:
    """Workspace crates whose binary the Dockerfile's final image runs."""
    text = df.read_text()
    crates = []
    if df.parent != tree and (df.parent / "Cargo.toml").is_file():
        crates.append(df.parent)
    for m in re.finditer(r"cargo\s+build[^\n]*?(?:-p|--package)\s+([a-z0-9_-]+)", text):
        for cand in (tree / "crates").glob("*/Cargo.toml") if (tree / "crates").is_dir() else []:
            if re.search(rf'^name\s*=\s*"{re.escape(m.group(1))}"', cand.read_text(), re.M) and cand.parent not in crates:
                crates.append(cand.parent)
    # One level of in-workspace path dependencies (shared config crates).
    for crate in list(crates):
        for m in re.finditer(r'path\s*=\s*"([^"]+)"', (crate / "Cargo.toml").read_text()):
            dep = (crate / m.group(1)).resolve()
            if (dep / "Cargo.toml").is_file() and dep not in crates:
                crates.append(dep)
    return crates


def target_of(tree: Path, compose_path: Path, svc: dict) -> str | None:
    return service_dockerfile(tree, compose_path, svc)[1]


def generated_secrets(tree: Path) -> set[str]:
    """The names crates/emerald-contracts/src/firstrun.rs generates on a first start."""
    p = tree / "crates/emerald-contracts/src/firstrun.rs"
    if not p.is_file():
        return set()
    m = re.search(r"SECRET_NAMES[^=]*=\s*\[([^\]]*)\]", p.read_text())
    return set(re.findall(r'"([A-Z0-9_]+)"', m.group(1))) if m else set()


def check_env(tree: Path, f: Findings) -> None:
    for path in compose_files(tree):
        rel = str(path.relative_to(tree))
        text = path.read_text()
        need = required_vars(text)
        if rel.startswith("selfhost/"):
            supplied = _env_keys(path.parent / ".env.example") | _shell_supplied(path.parent / "install.sh") | _shell_supplied(tree / "scripts/self-host-env.sh")
            supplier = "selfhost/install.sh + selfhost/.env.example"
            have_supplier = (path.parent / "install.sh").is_file()
        else:
            supplied = set()
            for cand in (".env.production.example", ".env.example"):
                supplied |= _env_keys(tree / cand)
            supplied |= _shell_supplied(tree / "scripts/deploy-nas.sh")
            supplier = "scripts/deploy-nas.sh required=() + .env*.example"
            have_supplier = bool(supplied)
        if have_supplier:
            for v in sorted(need - supplied):
                f.fail("env", rel, f"${{{v}}} has no default and {supplier} never sets or documents it — the installed stack would get an empty value")
        try:
            model = load_compose(path)
        except RuntimeError:
            continue
        for name, svc in sorted(model.get("services", {}).items()):
            df, _ = service_dockerfile(tree, path, svc)
            if df is None:
                continue
            env = svc.get("environment") or {}
            keys = set(env.keys()) if isinstance(env, dict) else {x.split("=", 1)[0] for x in env}
            if svc.get("env_file"):
                continue  # the whole .env is handed over
            if (tree / "crates/emerald") in crates_of_dockerfile(tree, df) and target_of(tree, path, svc) == "emerald":
                # The single program generates these into its data volume
                # before any service reads its configuration (firstrun.rs);
                # crates/emerald/tests/smoke.rs boots it with none of them set.
                keys |= generated_secrets(tree)
            for crate in crates_of_dockerfile(tree, df):
                for var, (where, uncond) in sorted(required_at_boot(crate).items()):
                    if var in keys:
                        continue
                    src = Path(where).relative_to(tree)
                    if uncond:
                        f.fail("env", f"{rel}:{name}", f"{crate.name} refuses to boot without {var} ({src}), but this service's environment never passes it")
                    else:
                        f.note("env", f"{rel}:{name}", f"{crate.name} requires {var} under some configurations ({src}); this service never passes it")


# ── check: bundle-images ─────────────────────────────────────────────────────

def bundle_first_party(tree: Path) -> dict[str, str]:
    """{image name suffix: "compose file:service"} for every self-host bundle."""
    out = {}
    for path in sorted((tree / "selfhost").glob("docker-compose*.yml")):
        for name, svc in load_compose(path).get("services", {}).items():
            m = FIRST_PARTY_RE.search(svc.get("image") or "")
            if m:
                out[m.group(1)] = f"selfhost/{path.name}:{name}"
    return out


def check_bundle_images(tree: Path, f: Findings) -> None:
    try:
        wanted = bundle_first_party(tree)
    except RuntimeError:
        return
    if not wanted:
        return
    matrices = publish_matrix(tree)
    if not matrices:
        f.fail("bundle-images", "selfhost/docker-compose.yml", "the bundle names first-party images but no publish workflow builds them")
        return
    for wf_rel, wf in matrices.items():
        for img, svc in sorted(wanted.items()):
            if img not in wf["build"]:
                f.fail("bundle-images", svc, f"image theemeraldexchange-{img} is not in the build matrix of {wf_rel} — a release would publish a bundle that cannot be pulled")
            elif not (tree / wf["build"][img]).is_file():
                f.fail("bundle-images", wf_rel, f"{img}: Dockerfile {wf['build'][img]} does not exist")
            if wf["tag"] and img not in wf["tag"]:
                f.fail("bundle-images", svc, f"image theemeraldexchange-{img} is built but never tagged by {wf_rel} (missing from its manifest/merge matrix)")
        for img in sorted(set(wf["build"]) - set(wanted)):
            f.note("bundle-images", wf_rel, f"{img} is published but the bundle does not use it")


CHECKS = {
    "compose-config": check_compose_config,
    "healthcheck": check_healthcheck,
    "capabilities": check_capabilities,
    "ingress": check_ingress,
    "docker-socket": check_docker_socket,
    "images": check_images,
    "depends": check_depends,
    "env": check_env,
    "bundle-images": check_bundle_images,
}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tree", default=".")
    ap.add_argument("--check", action="append", choices=sorted(CHECKS), help="run only these (default: all)")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--quiet-notes", action="store_true")
    ap.add_argument("--print-bundle-images", action="store_true", help="print {image name: Dockerfile} for the bundle's first-party images and exit")
    args = ap.parse_args()
    tree = Path(args.tree).resolve()
    try:
        compose_command()
    except RuntimeError as e:
        print(f"gate_checks: {e}", file=sys.stderr)
        return 2
    if args.print_bundle_images:
        out = {}
        matrices = publish_matrix(tree)
        for img in sorted(bundle_first_party(tree)):
            df = next((wf["build"][img] for wf in matrices.values() if img in wf["build"]), None)
            out[img] = df
        json.dump(out, sys.stdout, indent=2)
        print()
        return 0 if all(out.values()) else 1
    f = Findings()
    selected = args.check or list(CHECKS)
    for name in selected:
        CHECKS[name](tree, f)
    if args.json:
        json.dump({"checks": selected, "findings": f.items}, sys.stdout, indent=2)
        print()
    else:
        for name in selected:
            bad = f.failed(name)
            print(f"[gate] {name:<15} {'REFUSED' if bad else 'ok'}")
            for i in f.items:
                if i["check"] != name or (i["level"] == "note" and args.quiet_notes):
                    continue
                print(f"         {'FAILED:' if i['level'] == 'fail' else '·'} {i['where']}: {i['msg']}")
    return 1 if f.failed() else 0


if __name__ == "__main__":
    sys.exit(main())
