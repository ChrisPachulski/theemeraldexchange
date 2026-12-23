#!/usr/bin/env python3
"""Derive the rig's compose file from a real compose file of this repository.

Everything that decides how the deployment behaves under a fault is copied
unchanged: which services exist, restart policies, network_mode, networks and
their addresses, extra_hosts, depends_on, healthcheck commands, published
ports, named volumes, the resolv.conf mount, profiles, container names, users,
hardening flags and the gateway's sibling URLs. What is replaced is what the faults do not touch:
images (a stand-in binary), secrets and feature settings, host bind mounts and
resource limits. Healthcheck timings are divided by --health-scale so a run
fits in CI; the scale is printed with the results.

usage: derive_compose.py REAL_COMPOSE OUT [--edge-url URL] [--health-scale N]
                         [--real-gateway IMAGE]
"""
import argparse
import re
import sys

import yaml

SERVICES = ["backend", "recommender", "media-core", "iptv", "transcoder", "cloudflared"]
# Service keys that shape fault behaviour; copied verbatim.
TOPOLOGY_KEYS = [
    "container_name", "restart", "network_mode", "networks", "extra_hosts",
    "depends_on", "ports", "profiles", "stop_grace_period", "read_only", "user",
    "tmpfs", "cap_drop", "cap_add", "security_opt", "hostname", "dns", "command",
]
GATEWAY_ENV = [
    "PORT", "IPTV_SERVICE_URL", "MEDIA_CORE_URL", "MEDIA_TRANSCODER_URL",
    "RECOMMENDER_URL", "TRUST_CLIENT_IP_HEADERS", "TUNNEL_SOCKET_PATH",
    "USE_MEDIA_CORE", "USE_LOCAL_RECOMMENDER",
]
STANDIN = "eex-standin:rig"
RIG_SUB = "local:0123456789ABCDEFGHJKMNPQRS"
RIG_STREAM_SECRET = "rig-stream-secret-0123456789abcdef0123456789"


def scale(value, by):
    m = re.fullmatch(r"(\d+)(ms|s|m)", str(value))
    if not m:
        return value
    ms = int(m.group(1)) * {"ms": 1, "s": 1000, "m": 60000}[m.group(2)]
    return f"{max(ms // by, 500)}ms"


def kept_volumes(service, top_volumes):
    """Named volumes, and the one host bind that is topology: resolv.conf."""
    keep = []
    for v in service.get("volumes", []):
        if not isinstance(v, str):
            sys.exit(f"long-form volume entries are not handled: {v!r}")
        source = v.split(":", 1)[0]
        if source in top_volumes or ":/etc/resolv.conf" in v:
            keep.append(v)
    return keep


def health_port(service):
    test = " ".join(service.get("healthcheck", {}).get("test", []))
    m = re.search(r"127\.0\.0\.1:(\d+)", test)
    return m.group(1) if m else None


def stream_token():
    """A stream token the real gateway accepts (crates/emerald-contracts stream_token)."""
    import base64, hashlib, hmac, time
    now = int(time.time())
    canonical = ('{"exp":%d,"iat":%d,"jti":"rig","k":"live","nbf":%d,"rid":"1","sub":"%s","v":1}'
                 % (now + 86400, now, now, RIG_SUB)).encode()
    b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
    return b64(canonical) + "." + b64(hmac.new(RIG_STREAM_SECRET.encode(), canonical, hashlib.sha256).digest())


def main():
    if sys.argv[1:] == ["--stream-token"]:
        print(stream_token())
        return
    ap = argparse.ArgumentParser()
    ap.add_argument("real")
    ap.add_argument("out")
    ap.add_argument("--edge-url", default="http://172.17.0.1:18080")
    ap.add_argument("--health-scale", type=int, default=10)
    ap.add_argument("--real-gateway", default="")
    ap.add_argument("--external-url", default="http://provider.rig.test:18080/upstream")
    a = ap.parse_args()

    real = yaml.safe_load(open(a.real))
    top_volumes = set((real.get("volumes") or {}).keys())
    out = {"services": {}}
    for name in SERVICES:
        src = real["services"].get(name)
        if src is None:
            sys.exit(f"{a.real}: no service {name!r}; the rig no longer matches the deployment")
        svc = {k: src[k] for k in TOPOLOGY_KEYS if k in src}
        svc["image"] = STANDIN
        if "healthcheck" in src:
            hc = dict(src["healthcheck"])
            for k in ("interval", "timeout", "start_period", "start_interval"):
                if k in hc:
                    hc[k] = scale(hc[k], a.health_scale)
            svc["healthcheck"] = hc
        vols = kept_volumes(src, top_volumes)
        if vols:
            svc["volumes"] = vols
        env = src.get("environment") or {}
        if name == "backend":
            # The gateway image's USER (Dockerfile: useradd --uid 10001). It
            # matters here: with cap_drop ALL not even root may write into a
            # directory it does not own, such as the tunnel socket's volume.
            svc.setdefault("user", "10001:10001")
            svc["environment"] = {k: env[k] for k in GATEWAY_ENV if k in env}
            # A name outside the stack (the provider, TMDB): the stand-in
            # gateway looks it up and fetches it on every request.
            svc["environment"]["RIG_EXTERNAL_URL"] = a.external_url
            if a.real_gateway:
                svc["image"] = a.real_gateway
                svc["environment"].update({
                    # Dev posture: the faults are about reachability, not auth.
                    "SESSION_SECRET": "rig-session-secret-0123456789abcdef0123456789",
                    "STREAM_TOKEN_SECRET": RIG_STREAM_SECRET,
                    "DEVICE_TOKEN_SECRET": "rig-device-secret-0123456789abcdef0123456789",
                    "INTERNAL_PRINCIPAL_SECRET": "rig-internal-secret-0123456789abcdef01234",
                    "SERVE_SPA": "0",
                    "SERVER_DB_PATH": "/tmp/server.db",
                    # The probe's identity: a stream token for this sub is
                    # accepted, so a request reaches the iptv sibling.
                    "ADMIN_SUBS": RIG_SUB,
                })
        elif name == "cloudflared":
            # cloudflared's origin lives in the tunnel's dashboard config. It is
            # localhost while the sidecar shares the gateway's namespace, and
            # the gateway's tunnel socket once it does not.
            sock = (real["services"]["backend"].get("environment") or {}).get("TUNNEL_SOCKET_PATH")
            if str(src.get("network_mode", "")).startswith("service:"):
                origin = "http://localhost:3001"
            elif sock:
                origin = f"unix:{sock}"
            else:
                sys.exit("cloudflared shares no namespace and the gateway has no TUNNEL_SOCKET_PATH")
            svc["environment"] = {"EDGE_URL": a.edge_url, "TUNNEL_ORIGIN": origin}
        else:
            port = health_port(src)
            if port is None:
                sys.exit(f"{name}: no healthcheck port to derive the stand-in's port from")
            svc["environment"] = {"STANDIN_NAME": name, "STANDIN_PORT": port}
            svc["command"] = ["sibling"]
        out["services"][name] = svc

    used = {v.split(":", 1)[0] for s in out["services"].values() for v in s.get("volumes", [])} & top_volumes
    if used:
        out["volumes"] = {k: v for k, v in real["volumes"].items() if k in used}
    if "networks" in real:
        out["networks"] = real["networks"]
    with open(a.out, "w") as f:
        f.write(f"# Generated by derive_compose.py from {a.real}; do not edit.\n")
        yaml.safe_dump(out, f, sort_keys=False)


if __name__ == "__main__":
    main()
