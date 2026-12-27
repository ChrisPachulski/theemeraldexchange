#!/usr/bin/env python3
"""Offline encrypted recovery bundler, verifier, and stager for Emerald Exchange."""

from __future__ import annotations

import argparse
import contextlib
import datetime
import hashlib
import io
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
from pathlib import Path
from typing import BinaryIO

try:
    import verify_backup as vb
except ImportError:
    from scripts import verify_backup as vb  # type: ignore[no-redef]

BUNDLE_FORMAT, BUNDLE_MANIFEST = "eex-recovery-bundle-v1", "bundle-manifest.json"
MAX_MANIFEST, MAX_ENV, CHUNK, MIN_SECRET_LEN = 32 << 20, 1 << 20, 1 << 20, 32
ESSENTIAL_SECRETS = (
    "SESSION_SECRET",
    "STREAM_TOKEN_SECRET",
    "DEVICE_TOKEN_SECRET",
    "INTERNAL_PRINCIPAL_SECRET",
    "RECOMMENDER_EVENT_SECRET",
)
ABSENT_ROLES = ("secrets", "env", "media-db", "exchange-db", "iptv-db", "media", "recordings")
ROLE_TABLES = {"media-db": "media_files", "exchange-db": "user_feedback", "iptv-db": "channels"}
SIG_TABLES = frozenset((*ROLE_TABLES.values(), "server_state"))
DB_PATHS = {
    "media-db": "databases/media.db",
    "exchange-db": "databases/exchange.db",
    "iptv-db": "databases/iptv.db",
}
GW_SVC = {"media-db": "media", "exchange-db": "exchange"}
MANIFEST_KEYS = frozenset(
    (
        "format",
        "created_at",
        "gateway_generation",
        "gateway_manifest",
        "roles",
        "media_roots",
        "recordings_roots",
        "files",
    )
)
ROLE_KEYS = frozenset(("gateway", *ABSENT_ROLES))
_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_IDX_RE = re.compile(r"^[0-9]{3}$")
_PLACEHOLDER_RE = re.compile(r"\$(?:\{|[A-Za-z_][A-Za-z0-9_]*)|\{\{[^}]*\}\}")


class BundleError(Exception):
    pass


def _req(cond: object, msg: str) -> None:
    if not cond:
        raise BundleError(msg)


def _path(raw: str, label: str) -> Path:
    _req(bool(raw) and "\x00" not in raw, f"{label} path must be non-empty without NUL bytes")
    return Path(raw)


def _check_private(st: os.stat_result, label: str) -> None:
    if os.name == "posix":
        m = stat.S_IMODE(st.st_mode)
        _req(
            (m & 0o177) == 0 and (m & 0o400) != 0,
            f"{label} must have owner-only permissions (0600)",
        )


def _open_reg(path: Path, label: str, *, private: bool = False) -> tuple[BinaryIO, os.stat_result]:
    lst = os.lstat(path)
    _req(
        not stat.S_ISLNK(lst.st_mode) and stat.S_ISREG(lst.st_mode),
        f"{label} must be a non-symlink regular file",
    )
    fh = vb._open_ro(path, label)
    try:
        st = os.fstat(fh.fileno())
        if private:
            _check_private(st, label)
        return fh, st
    except Exception:
        fh.close()
        raise


def _safe_seg(s: str) -> bool:
    return (
        bool(s)
        and s not in (".", "..")
        and not any(c in s for c in "/\\\x00")
        and all(ord(c) >= 32 for c in s)
    )


def _new_dest(raw: str, label: str) -> tuple[Path, Path, Path]:
    dest = _path(raw, label)
    _req(
        dest.name not in ("", ".", "..") and not os.path.lexists(dest) and dest.parent.is_dir(),
        f"{label} must name a new path in an existing directory",
    )
    parent = Path(os.path.realpath(dest.parent))
    target = parent / dest.name
    _req(not os.path.lexists(target), f"{label} already exists (refusing to overwrite)")
    return dest, parent, target


@contextlib.contextmanager
def _age_proc(args: list[str], stdin: object, stdout: object, action: str):
    age_bin = shutil.which("age")
    _req(age_bin is not None, "age CLI not found in PATH")
    proc = subprocess.Popen(
        [str(age_bin), *args], stdin=stdin, stdout=stdout, stderr=subprocess.PIPE
    )  # type: ignore[arg-type]

    def _drain() -> None:
        with contextlib.suppress(OSError):
            if proc.stderr:
                while proc.stderr.read(4096):
                    pass
                proc.stderr.close()

    t = threading.Thread(target=_drain, daemon=True)
    t.start()

    def finish() -> None:
        rc = proc.wait()
        t.join(timeout=5)
        if rc != 0:
            raise BundleError(f"age {action} failed (exit {rc})")

    try:
        yield proc, finish
    finally:
        if proc.poll() is None:
            with contextlib.suppress(OSError):
                proc.kill()
                proc.wait(timeout=5)
        t.join(timeout=2)


def _validate_secrets(
    sec_p: Path | None, env_p: Path | None
) -> tuple[tuple[str, int] | None, tuple[str, int] | None]:
    _req(
        sec_p is not None or env_p is not None,
        "at least one of --secrets or --env must be included",
    )
    eff: dict[str, str] = {}
    metas: list[tuple[str, int] | None] = [None, None]
    for i, (p, lbl, allow_export) in enumerate(
        ((sec_p, "secrets.env", False), (env_p, ".env", True))
    ):
        if p is None:
            continue
        fh, st = _open_reg(p, lbl, private=True)
        with fh:
            _req(0 < st.st_size <= MAX_ENV, f"{lbl} must be non-empty and under 1 MiB")
            raw = fh.read(MAX_ENV + 1)
        _req(0 < len(raw) <= MAX_ENV and b"\x00" not in raw, f"{lbl} has invalid size or NUL bytes")
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            raise BundleError(f"{lbl} is not valid UTF-8") from None
        parsed: dict[str, str] = {}
        seen_critical: set[str] = set()
        for n, raw_line in enumerate(text.splitlines(), 1):
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            if allow_export and (line.startswith("export ") or line.startswith("export\t")):
                line = line[6:].lstrip()
            _req("=" in line, f"{lbl} line {n} is not a valid KEY=VALUE assignment")
            k, v = (part.strip() for part in line.split("=", 1))
            _req(bool(_KEY_RE.match(k)), f"{lbl} line {n} has invalid key name")
            if k in ESSENTIAL_SECRETS:
                _req(k not in seen_critical, f"{lbl} line {n} duplicates essential key {k}")
                seen_critical.add(k)
            v = v[1:-1] if len(v) >= 2 and v[0] == v[-1] and v[0] in ('"', "'") else v
            v_clean = v.strip()
            if v_clean:
                if k in ESSENTIAL_SECRETS:
                    _req(
                        not _PLACEHOLDER_RE.search(v_clean),
                        f"{lbl} line {n} contains unresolved placeholder for {k}",
                    )
                parsed[k] = v_clean
        _req(bool(parsed), f"{lbl} contains no non-empty assignments")
        eff.update(parsed)
        metas[i] = (hashlib.sha256(raw).hexdigest(), len(raw))
    missing = [k for k in ESSENTIAL_SECRETS if not eff.get(k, "").strip()]
    _req(not missing, f"missing essential secret keys ({', '.join(missing)})")
    short = [k for k in ESSENTIAL_SECRETS if len(eff[k]) < MIN_SECRET_LEN]
    _req(
        not short,
        f"essential secret keys must be at least {MIN_SECRET_LEN} characters ({', '.join(short)})",
    )
    _req(
        len({eff[k] for k in ESSENTIAL_SECRETS}) == len(ESSENTIAL_SECRETS),
        "essential secret keys must be distinct",
    )
    return metas[0], metas[1]


def _validate_ext_db(path: Path, role: str) -> tuple[str, int]:
    label = f"{role} ({Path(DB_PATHS[role]).name})"
    _req(
        not any(os.path.lexists(f"{path}{s}") for s in vb.WAL_SUFFIXES),
        f"stale SQLite sidecar next to {label}",
    )
    fh, st = _open_reg(path, label)
    fh.close()
    sha = vb._hash_file(path, label, sqlite_magic=True)
    tables = {
        r[0]
        for r in vb._query_db(
            path,
            label,
            "SELECT name FROM sqlite_master WHERE type='table'",
            f"{label} unreadable schema",
        )
        if isinstance(r[0], str)
    }
    exp = ROLE_TABLES[role]
    _req(
        not (tables & (SIG_TABLES - {exp})) and exp in tables, f"{label} does not match role {role}"
    )
    if "eex_gateway_snapshot" in tables:
        svc = GW_SVC.get(role)
        srows = vb._query_db(
            path,
            label,
            "SELECT id, service FROM eex_gateway_snapshot",
            f"{label} invalid snapshot marker",
        )
        _req(
            svc is not None and len(srows) == 1 and srows[0] == (1, svc),
            f"{label} snapshot marker mismatches {role}",
        )
    return sha, st.st_size


def _scan_dir(raw: str, label: str) -> tuple[Path, str, list[tuple[str, Path, tuple[int, int]]]]:
    root = _path(raw, label)
    st = os.lstat(root)
    _req(
        not stat.S_ISLNK(st.st_mode) and stat.S_ISDIR(st.st_mode),
        f"{label} must be a non-symlink directory",
    )
    name = Path(os.path.abspath(root)).name
    safe_lbl = name if _safe_seg(name) and len(name) <= 128 else label.replace(" ", "-")
    files: list[tuple[str, Path, tuple[int, int]]] = []
    stack: list[tuple[tuple[str, ...], Path]] = [((), root)]
    while stack:
        parts, cur = stack.pop()
        with os.scandir(cur) as it:
            entries = sorted(it, key=lambda e: e.name)
        subdirs = []
        for e in entries:
            _req(_safe_seg(e.name) and not e.is_symlink(), f"unsafe or symlinked entry in {label}")
            if e.is_dir(follow_symlinks=False):
                subdirs.append(((*parts, e.name), Path(e.path)))
            elif e.is_file(follow_symlinks=False):
                fst = e.stat(follow_symlinks=False)
                _req(
                    not e.name.endswith(vb.WAL_SUFFIXES) and stat.S_ISREG(fst.st_mode),
                    f"disallowed file in {label}",
                )
                files.append(
                    ("/".join((*parts, e.name)), Path(e.path), (fst.st_size, fst.st_mtime_ns))
                )
            else:
                raise BundleError(f"special file not allowed in {label}")
        stack.extend(reversed(subdirs))
    _req(
        bool(files) and any(sz > 0 for _, _, (sz, _) in files),
        f"{label} is empty or contains only 0-byte files (use --absent if intentionally empty)",
    )
    return root, safe_lbl, files


def _check_disjoint(
    dirs: list[tuple[str, Path]], files: list[tuple[str, Path]], target: Path
) -> None:
    rdirs = [(lbl, Path(os.path.realpath(p))) for lbl, p in dirs]
    rfiles = [(lbl, Path(os.path.realpath(p))) for lbl, p in files]
    for i, (la, da) in enumerate(rdirs):
        _req(
            target != da and not target.is_relative_to(da) and not da.is_relative_to(target),
            f"output overlaps {la}",
        )
        for lb, db in rdirs[i + 1 :]:
            _req(
                da != db and not da.is_relative_to(db) and not db.is_relative_to(da),
                f"overlapping directories ({la}, {lb})",
            )
    for i, (la, fa) in enumerate(rfiles):
        _req(
            target != fa
            and all(fa != fb for _, fb in rfiles[i + 1 :])
            and all(not fa.is_relative_to(dp) for _, dp in rdirs),
            f"conflicting input or output ({la})",
        )


def _tar_info(name: str, size: int) -> tarfile.TarInfo:
    ti = tarfile.TarInfo(name=name)
    ti.type, ti.size, ti.mode, ti.uid, ti.gid, ti.mtime, ti.uname, ti.gname = (
        tarfile.REGTYPE,
        size,
        0o600,
        0,
        0,
        0,
        "",
        "",
    )
    return ti


def _add_file(
    tf: tarfile.TarFile,
    arc: str,
    src: Path,
    *,
    private: bool = False,
    exp: tuple[str, int] | None = None,
    exp_stat: tuple[int, int] | None = None,
) -> dict[str, object]:
    fh, st = _open_reg(src, arc, private=private)
    with fh:
        _req(exp is None or st.st_size == exp[1], f"source changed while packing {arc}")
        _req(
            exp_stat is None or (st.st_size, st.st_mtime_ns) == exp_stat,
            f"source changed while packing {arc}",
        )
        digest, total = hashlib.sha256(), 0

        class _Reader:
            def read(self, n: int = -1) -> bytes:
                nonlocal total
                rem = st.st_size - total
                data = fh.read(rem if n < 0 or n > rem else n) if rem > 0 else b""
                if data:
                    total += len(data)
                    digest.update(data)
                return data

        tf.addfile(_tar_info(arc, st.st_size), _Reader())  # type: ignore[arg-type]
        st_after = os.fstat(fh.fileno())
        sha = digest.hexdigest()
        _req(
            total == st.st_size
            and not fh.read(1)
            and (st_after.st_size, st_after.st_mtime_ns) == (st.st_size, st.st_mtime_ns)
            and (exp is None or sha == exp[0]),
            f"source changed while packing {arc}",
        )
        return {"sha256": sha, "size": st.st_size}


def pack_bundle(args: argparse.Namespace) -> tuple[Path, dict[str, object]]:
    recs = [r.strip() for r in args.recipient]
    _req(
        all(
            r and not r.startswith("-") and not any(c.isspace() or c == "\x00" for c in r)
            for r in recs
        ),
        "invalid age recipient",
    )
    rf_p = (
        _path(args.recipients_file, "recipients file") if args.recipients_file is not None else None
    )
    if rf_p is not None:
        fh, st = _open_reg(rf_p, "recipients file")
        fh.close()
        _req(st.st_size > 0, "recipients file must not be empty")
    _req(
        bool(recs) or rf_p is not None, "at least one --recipient or --recipients-file is required"
    )
    dest, parent, target = _new_dest(args.output, "output bundle")
    absent = set(args.absent)
    _req(
        len(absent) == len(args.absent) and absent <= set(ABSENT_ROLES),
        "invalid or duplicate --absent role",
    )
    gw_src, gw_m, gw_h = vb.verify_generation(args.gateway)
    with vb._open_ro(gw_src / vb.MANIFEST, vb.MANIFEST) as fh:
        raw_gw = fh.read()
    gw_meta = {
        vb.MANIFEST: (hashlib.sha256(raw_gw).hexdigest(), len(raw_gw)),
        **{n: (h, os.lstat(gw_src / n).st_size) for n, h in gw_h.items()},
    }

    def _choice(role: str, val: str | None, flag: str) -> Path | None:
        _req(
            (val is None) != (role not in absent),
            f"explicit non-conflicting choice required for {role} ({flag} or --absent {role})",
        )
        return _path(val, role) if val is not None else None

    sec_p, env_p = _choice("secrets", args.secrets, "--secrets"), _choice("env", args.env, "--env")
    sec_m, env_m = _validate_secrets(sec_p, env_p)
    roles = {
        "gateway": "included",
        "secrets": "included" if sec_p else "absent",
        "env": "included" if env_p else "absent",
    }
    ext_dbs: dict[str, tuple[Path, tuple[str, int]]] = {}
    for role, val, in_gw in (
        ("media-db", args.media_db, bool(gw_m["media"])),
        ("exchange-db", args.exchange_db, bool(gw_m["exchange"])),
        ("iptv-db", args.iptv_db, False),
    ):
        if in_gw:
            _req(
                val is None and role not in absent,
                f"conflict: {role} is already inside gateway generation",
            )
            roles[role] = "in_gateway"
        elif (db_p := _choice(role, val, f"--{role}")) is not None:
            ext_dbs[role], roles[role] = (db_p, _validate_ext_db(db_p, role)), "external"
        else:
            roles[role] = "absent"
    dirs, scans = [("gateway", gw_src)], {"media": [], "recordings": []}
    for role, rlist in (("media", args.media_dir), ("recordings", args.recordings_dir)):
        _req(
            (bool(rlist) != (role in absent)) and len(rlist) <= 1000,
            f"invalid or missing choice for {role}",
        )
        roles[role] = "included" if rlist else "absent"
        for i, rd in enumerate(rlist):
            dp, lbl, flist = _scan_dir(rd, f"{role} dir {i}")
            dirs.append((f"{role}-{i:03d}", dp))
            scans[role].append((f"{role}/{i:03d}", lbl, flist))
    in_files = [
        *([("secrets.env", sec_p)] if sec_p else []),
        *([(".env", env_p)] if env_p else []),
        *((r, p) for r, (p, _) in ext_dbs.items()),
    ]
    _check_disjoint(dirs, in_files, target)

    plan: list[tuple[str, Path, bool, tuple[str, int] | None, tuple[int, int] | None]] = [
        *((f"gateway/{n}", gw_src / n, False, gw_meta[n], None) for n in sorted(gw_meta)),
        *(("secrets/secrets.env", sec_p, True, sec_m, None) for _ in (0,) if sec_p),
        *(("config/.env", env_p, True, env_m, None) for _ in (0,) if env_p),
        *(
            (DB_PATHS[r], ext_dbs[r][0], False, ext_dbs[r][1], None)
            for r in ("media-db", "exchange-db", "iptv-db")
            if r in ext_dbs
        ),
        *(
            (f"{pfx}/{rel}", fp, False, None, fstat)
            for kind in ("media", "recordings")
            for pfx, _, flist in scans[kind]
            for rel, fp, fstat in flist
        ),
    ]
    age_args = [
        "-e",
        *[a for r in recs for a in ("-r", r)],
        *(["-R", os.path.abspath(rf_p)] if rf_p else []),
    ]
    tmp_fd, tmp_str = tempfile.mkstemp(prefix=f".{dest.name[:24]}.bundle-", dir=parent)
    tmp_path, manifest = Path(tmp_str), {}
    try:
        with os.fdopen(tmp_fd, "wb") as tmp_fh:
            if os.name == "posix" and hasattr(os, "fchmod"):
                os.fchmod(tmp_fh.fileno(), 0o600)
            with _age_proc(age_args, subprocess.PIPE, tmp_fh, "encryption") as (proc, finish):
                werr: Exception | None = None
                try:
                    with tarfile.open(
                        fileobj=proc.stdin, mode="w|", format=tarfile.PAX_FORMAT
                    ) as tf:
                        packed = {
                            arc: _add_file(tf, arc, src, private=priv, exp=exp, exp_stat=fstat)
                            for arc, src, priv, exp, fstat in plan
                        }
                        manifest = {
                            "format": BUNDLE_FORMAT,
                            "created_at": datetime.datetime.now(datetime.timezone.utc).strftime(
                                "%Y-%m-%dT%H:%M:%SZ"
                            ),
                            "gateway_generation": gw_m["generation"],
                            "gateway_manifest": gw_m,
                            "roles": roles,
                            "media_roots": [lbl for _, lbl, _ in scans["media"]],
                            "recordings_roots": [lbl for _, lbl, _ in scans["recordings"]],
                            "files": packed,
                        }
                        mb = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8")
                        _req(len(mb) <= MAX_MANIFEST, "bundle manifest exceeds maximum size")
                        tf.addfile(_tar_info(BUNDLE_MANIFEST, len(mb)), io.BytesIO(mb))
                except (BrokenPipeError, OSError) as exc:
                    werr = exc
                finally:
                    with contextlib.suppress(OSError):
                        if proc.stdin:
                            proc.stdin.close()
                finish()
                _req(
                    werr is None,
                    f"failed writing bundle ({getattr(werr, 'strerror', None) or type(werr).__name__})",
                )
            tmp_fh.flush()
            os.fsync(tmp_fh.fileno())
        _req(os.stat(tmp_path).st_size > 0, "encrypted bundle output is empty")
        try:
            os.link(tmp_path, target)
        except FileExistsError:
            raise BundleError("output bundle already exists (refusing to overwrite)") from None
        vb._sync_dir(parent)
    finally:
        with contextlib.suppress(OSError):
            os.unlink(tmp_path)
    return dest, manifest


def _classify(name: str) -> tuple[str, tuple[str, ...]]:
    _req(
        bool(name)
        and not name.startswith("/")
        and not name.endswith("/")
        and "\\" not in name
        and "\x00" not in name,
        "disallowed archive member path",
    )
    parts = name.split("/")
    _req(all(_safe_seg(p) for p in parts), "disallowed archive member path")
    if parts == [BUNDLE_MANIFEST]:
        return "manifest", ()
    if len(parts) == 2 and parts[0] == "gateway" and parts[1] in vb.KNOWN_FILES:
        return "gateway", (parts[1],)
    if parts in (["secrets", "secrets.env"], ["config", ".env"]) or (
        len(parts) == 2
        and parts[0] == "databases"
        and parts[1] in ("media.db", "exchange.db", "iptv.db")
    ):
        return parts[0], (parts[1],)
    if (
        len(parts) >= 3
        and parts[0] in ("media", "recordings")
        and _IDX_RE.match(parts[1])
        and not parts[-1].endswith(vb.WAL_SUFFIXES)
    ):
        return parts[0], tuple(parts[1:])
    raise BundleError("disallowed archive member path")


def _mkdirs_private(base: Path, parts: tuple[str, ...]) -> Path:
    cur = base
    for part in parts:
        cur = cur / part
        if os.path.lexists(cur):
            st = os.lstat(cur)
            _req(
                not stat.S_ISLNK(st.st_mode) and stat.S_ISDIR(st.st_mode),
                "staging directory conflict",
            )
        else:
            os.mkdir(cur, 0o700)
            if os.name == "posix":
                os.chmod(cur, 0o700)
    return cur


def _consume(src: BinaryIO, dst: Path | None, exp_size: int, label: str) -> tuple[str, int]:
    digest, total = hashlib.sha256(), 0
    with contextlib.ExitStack() as stack:
        wfh = (
            stack.enter_context(os.fdopen(os.open(dst, vb.OPEN_WX, 0o600), "wb"))
            if dst is not None
            else None
        )
        if wfh is not None and os.name == "posix" and hasattr(os, "fchmod"):
            os.fchmod(wfh.fileno(), 0o600)
        while chunk := src.read(CHUNK):
            if wfh is not None:
                wfh.write(chunk)
            digest.update(chunk)
            total += len(chunk)
            _req(total <= exp_size, f"archive member size mismatch for {label}")
        if wfh is not None:
            wfh.flush()
            os.fsync(wfh.fileno())
    _req(total == exp_size, f"truncated archive member for {label}")
    return digest.hexdigest(), total


def _validate_manifest(obj: object) -> dict[str, object]:
    _req(
        isinstance(obj, dict)
        and frozenset(obj) == MANIFEST_KEYS
        and obj["format"] == BUNDLE_FORMAT
        and isinstance(obj["created_at"], str)
        and bool(obj["created_at"].strip()),
        f"{BUNDLE_MANIFEST} invalid header",
    )
    gw_m = vb._validate_inv(obj["gateway_manifest"], f"{BUNDLE_MANIFEST} gateway_manifest")
    roles = obj["roles"]
    _req(
        obj["gateway_generation"] == gw_m["generation"]
        and isinstance(roles, dict)
        and frozenset(roles) == ROLE_KEYS
        and roles["gateway"] == "included",
        f"{BUNDLE_MANIFEST} invalid roles",
    )
    _req(
        roles["secrets"] in ("included", "absent")
        and roles["env"] in ("included", "absent")
        and "included" in (roles["secrets"], roles["env"]),
        f"{BUNDLE_MANIFEST} invalid secrets/env role",
    )
    for role, gk in (("media-db", "media"), ("exchange-db", "exchange")):
        _req(
            roles[role] == "in_gateway" if gw_m[gk] else roles[role] in ("external", "absent"),
            f"{BUNDLE_MANIFEST} invalid {role} role",
        )
    _req(
        roles["iptv-db"] in ("external", "absent")
        and roles["media"] in ("included", "absent")
        and roles["recordings"] in ("included", "absent"),
        f"{BUNDLE_MANIFEST} invalid role",
    )
    root_bytes: dict[str, list[int]] = {}
    for kind in ("media", "recordings"):
        roots = obj[f"{kind}_roots"]
        _req(
            isinstance(roots, list)
            and all(isinstance(x, str) and _safe_seg(x) for x in roots)
            and ((len(roots) == 0) if roles[kind] == "absent" else (0 < len(roots) <= 1000)),
            f"{BUNDLE_MANIFEST} invalid {kind}_roots",
        )
        root_bytes[kind] = [0] * len(roots)
    files = obj["files"]
    _req(isinstance(files, dict) and bool(files), f"{BUNDLE_MANIFEST} files must be non-empty")
    for name, meta in files.items():
        _req(isinstance(name, str), f"{BUNDLE_MANIFEST} invalid file key")
        kind, parts = _classify(name)
        _req(
            kind != "manifest"
            and isinstance(meta, dict)
            and frozenset(meta) == frozenset(("sha256", "size")),
            f"{BUNDLE_MANIFEST} invalid file entry",
        )
        sha, sz = meta["sha256"], meta["size"]
        _req(
            isinstance(sha, str)
            and len(sha) == 64
            and all(c in vb.HEX for c in sha)
            and type(sz) is int
            and sz >= 0,
            f"{BUNDLE_MANIFEST} invalid digest/size",
        )
        if kind in ("media", "recordings"):
            idx = int(parts[0])
            _req(idx < len(root_bytes[kind]), f"{BUNDLE_MANIFEST} undeclared {kind} root")
            root_bytes[kind][idx] += sz
    for kind, totals in root_bytes.items():
        _req(
            all(b > 0 for b in totals),
            f"{BUNDLE_MANIFEST} included {kind} root has no non-empty files",
        )
    exp_fixed = {
        f"gateway/{vb.MANIFEST}",
        "gateway/server.db",
        *(f"gateway/{n}" for n in vb.JSON_FILES),
        *(f"gateway/{k}.db" for k in ("media", "exchange") if gw_m[k]),
        *(DB_PATHS[r] for r in ("media-db", "exchange-db", "iptv-db") if roles[r] == "external"),
        *(
            p
            for r, p in (("secrets", "secrets/secrets.env"), ("env", "config/.env"))
            if roles[r] == "included"
        ),
    }
    _req(
        {n for n in files if not n.startswith(("media/", "recordings/"))} == exp_fixed,
        f"{BUNDLE_MANIFEST} files mismatch declared roles",
    )
    return obj


def _sync_tree(root: Path) -> None:
    if os.name == "posix":
        for cur, _, _ in os.walk(root, topdown=False):
            vb._sync_dir(Path(cur))


def unpack_and_verify(
    args: argparse.Namespace, *, restore: bool
) -> tuple[dict[str, object], Path | None]:
    bundle_p, id_p = _path(args.bundle, "bundle"), _path(args.identity, "identity file")
    bundle_fh, bundle_st = _open_reg(bundle_p, "bundle")
    with bundle_fh:
        id_fh, id_st = _open_reg(id_p, "identity file", private=True)
        id_fh.close()
        _req(
            bundle_st.st_size > 0 and id_st.st_size > 0,
            "bundle and identity files must not be empty",
        )
        dest = parent = target = None
        if restore:
            dest, parent, target = _new_dest(args.output, "restore destination")
            _req(
                all(
                    target != p and not p.is_relative_to(target)
                    for p in (Path(os.path.realpath(bundle_p)), Path(os.path.realpath(id_p)))
                ),
                "restore destination overlaps input",
            )
        work_tmp = Path(
            tempfile.mkdtemp(prefix=f".{(dest.name[:20] if dest else 'verify')}.eex-", dir=parent)
        )
        published = reserved = False
        try:
            if os.name == "posix":
                os.chmod(work_tmp, 0o700)
            stage_dir, gw_dir = work_tmp / "stage", work_tmp / "gw"
            os.mkdir(stage_dir, 0o700)
            os.mkdir(gw_dir, 0o700)
            seen, manifest_raw, trailing_nz, tar_err = {}, None, False, None
            with _age_proc(
                ["-d", "-i", os.path.abspath(id_p)], bundle_fh, subprocess.PIPE, "decryption"
            ) as (proc, finish):
                try:
                    with tarfile.open(fileobj=proc.stdout, mode="r|") as tf:
                        for m in tf:
                            _req(
                                manifest_raw is None
                                and m.isreg()
                                and not m.issym()
                                and not m.islnk()
                                and m.size >= 0,
                                "invalid or out-of-order archive member",
                            )
                            kind, parts = _classify(m.name)
                            src = tf.extractfile(m)
                            _req(src is not None, "cannot read archive member")
                            if kind == "manifest":
                                _req(
                                    m.size <= MAX_MANIFEST,
                                    f"{BUNDLE_MANIFEST} exceeds maximum size",
                                )
                                manifest_raw = src.read(MAX_MANIFEST + 1)  # type: ignore[union-attr]
                                _req(len(manifest_raw) == m.size, f"truncated {BUNDLE_MANIFEST}")
                                continue
                            _req(m.name not in seen, "duplicate archive member not allowed")
                            dst: Path | None = (
                                gw_dir / parts[0]
                                if kind == "gateway"
                                else (
                                    _mkdirs_private(stage_dir, (kind,)) / parts[0]
                                    if kind in ("secrets", "config", "databases")
                                    else (
                                        _mkdirs_private(stage_dir, (kind, *parts[:-1])) / parts[-1]
                                        if restore
                                        else None
                                    )
                                )
                            )
                            seen[m.name] = _consume(src, dst, m.size, m.name)  # type: ignore[arg-type]
                    while proc.stdout and (chunk := proc.stdout.read(65536)):
                        trailing_nz = trailing_nz or any(chunk)
                except (tarfile.TarError, EOFError, OSError) as exc:
                    tar_err = exc
                finally:
                    with contextlib.suppress(OSError):
                        if proc.stdout:
                            proc.stdout.close()
                finish()
            _req(
                tar_err is None and not trailing_nz and manifest_raw is not None,
                f"corrupted archive or missing {BUNDLE_MANIFEST}",
            )
            manifest = _validate_manifest(vb._parse_json(manifest_raw, BUNDLE_MANIFEST))  # type: ignore[arg-type]
            exp_files, roles = manifest["files"], manifest["roles"]  # type: ignore[assignment]
            _req(
                set(seen) == set(exp_files)
                and all(
                    sha == exp_files[n]["sha256"] and sz == exp_files[n]["size"]
                    for n, (sha, sz) in seen.items()
                ),
                "archive inventory mismatch",
            )  # type: ignore[arg-type,index]
            for flag, role in (
                (args.require_media_db, "media-db"),
                (args.require_exchange_db, "exchange-db"),
                (args.require_iptv_db, "iptv-db"),
            ):
                _req(not flag or roles[role] != "absent", f"{role} required but absent in bundle")  # type: ignore[index]
            gw_src, gw_m, gw_h = vb.verify_generation(str(gw_dir))
            _req(
                gw_m == manifest["gateway_manifest"],
                "decrypted gateway generation mismatches manifest",
            )
            if restore:
                vb.stage_generation(gw_src, str(stage_dir / "gateway"), gw_m, gw_h)
            sec_m, env_m = _validate_secrets(
                stage_dir / "secrets/secrets.env" if roles["secrets"] == "included" else None,
                stage_dir / "config/.env" if roles["env"] == "included" else None,
            )  # type: ignore[index]
            for arc, meta in (
                ("secrets/secrets.env", sec_m),
                ("config/.env", env_m),
                *(
                    (DB_PATHS[r], _validate_ext_db(stage_dir / DB_PATHS[r], r))
                    for r in ("media-db", "exchange-db", "iptv-db")
                    if roles[r] == "external"
                ),
            ):  # type: ignore[index]
                _req(
                    meta is None or meta == (exp_files[arc]["sha256"], exp_files[arc]["size"]),
                    f"staged {arc} mismatch",
                )  # type: ignore[index]
            if restore:
                assert target is not None and parent is not None
                for name, meta in exp_files.items():  # type: ignore[union-attr]
                    if name.startswith(("media/", "recordings/")):
                        st_i = os.lstat(stage_dir / name)
                        _req(
                            stat.S_ISREG(st_i.st_mode) and st_i.st_size == meta["size"],
                            f"staged {name} mismatch",
                        )
                        _check_private(st_i, name)
                for kind in ("media", "recordings"):
                    for i in range(len(manifest[f"{kind}_roots"])):
                        _mkdirs_private(stage_dir, (kind, f"{i:03d}"))  # type: ignore[arg-type]
                _consume(
                    io.BytesIO(manifest_raw),
                    stage_dir / BUNDLE_MANIFEST,
                    len(manifest_raw),
                    BUNDLE_MANIFEST,
                )  # type: ignore[arg-type]
                _sync_tree(stage_dir)
                try:
                    if os.name == "posix":
                        os.mkdir(target, 0o700)
                        reserved = True
                    os.rename(stage_dir, target)
                    published = True
                except FileExistsError:
                    raise BundleError(
                        "restore destination already exists (refusing to overwrite)"
                    ) from None
                vb._sync_dir(parent)
            return manifest, dest
        finally:
            if not published and reserved and target is not None:
                with contextlib.suppress(OSError):
                    os.rmdir(target)
            shutil.rmtree(work_tmp, ignore_errors=True)


def format_report(action: str, manifest: dict[str, object], dest: Path | None) -> str:
    roles, files = manifest["roles"], manifest["files"]  # type: ignore[assignment]
    inc, omitted = [f"- gateway (generation {manifest['gateway_generation']})"], []
    for role, lbl in (("secrets", "secrets (secrets.env)"), ("env", "env (.env)")):
        (inc if roles[role] == "included" else omitted).append(
            f"- {lbl}" if roles[role] == "included" else f"- {role} (omitted by operator)"
        )
    for role in ("media-db", "exchange-db", "iptv-db"):
        st = roles[role]
        (inc if st != "absent" else omitted).append(
            f"- {role} ({'inside gateway generation' if st == 'in_gateway' else 'external offline snapshot' if st == 'external' else 'omitted by operator'})"
        )
    for kind in ("media", "recordings"):
        roots = manifest[f"{kind}_roots"]
        (inc if roles[kind] == "included" else omitted).append(
            f"- {kind} ({len(roots)} root(s), {sum(1 for n in files if n.startswith(f'{kind}/'))} file(s))"
            if roles[kind] == "included"
            else f"- {kind} (omitted by operator)"
        )  # type: ignore[arg-type]
    lines = [
        f"OK {action} recovery bundle v1 (generation {manifest['gateway_generation']}, {len(files)} verified file(s))",
        "Included roles",
        *inc,
        "Absent roles",
        *(omitted or ["- none"]),
    ]
    if dest is not None:
        lines.append(
            f"Encrypted bundle written to {dest} (mode 0600)"
            if action == "packed"
            else f"Restored and re-verified files in {dest} (mode 0700 dirs, 0600 files)"
        )
    return "\n".join(lines)


def _parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Pack, verify, and restore encrypted Emerald Exchange recovery bundles via age."
    )
    sub = ap.add_subparsers(dest="command", required=True)
    p = sub.add_parser(
        "pack", help="Encrypt one verified gateway generation, secrets/env, DBs, and media"
    )
    for f, req, mv in (
        ("--gateway", True, "DIR"),
        ("--secrets", False, "FILE"),
        ("--env", False, "FILE"),
        ("--media-db", False, "FILE"),
        ("--exchange-db", False, "FILE"),
        ("--iptv-db", False, "FILE"),
    ):
        p.add_argument(f, required=req, default=None, metavar=mv)
    p.add_argument("--recipients-file", "-R", default=None, metavar="FILE")
    for f, mv in (("--media-dir", "DIR"), ("--recordings-dir", "DIR")):
        p.add_argument(f, action="append", default=[], metavar=mv)
    p.add_argument("--absent", action="append", default=[], choices=ABSENT_ROLES, metavar="ROLE")
    p.add_argument("--recipient", "-r", action="append", default=[], metavar="KEY")
    p.add_argument("--output", "-o", required=True, metavar="NEW_FILE")
    for cmd in ("verify", "restore"):
        q = sub.add_parser(cmd, help=f"Decrypt and {cmd} a recovery bundle")
        q.add_argument("bundle")
        q.add_argument("--identity", "-i", required=True, metavar="FILE")
        if cmd == "restore":
            q.add_argument("--output", "-o", required=True, metavar="NEW_DIRECTORY")
        for f in ("--require-media-db", "--require-exchange-db", "--require-iptv-db"):
            q.add_argument(f, action="store_true")
    return ap


def main(argv: list[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        if args.command == "pack":
            dest, manifest = pack_bundle(args)
            print(format_report("packed", manifest, dest))
        else:
            restore = args.command == "restore"
            manifest, dest = unpack_and_verify(args, restore=restore)
            print(format_report("restored" if restore else "verified", manifest, dest))
        return 0
    except (BundleError, vb.VerifyError) as exc:
        print(f"FAILED {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"FAILED {exc.strerror or type(exc).__name__}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
