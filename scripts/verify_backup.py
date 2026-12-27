#!/usr/bin/env python3
"""Offline read-only verifier and safe stager for Emerald Exchange gateway v1 backups."""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import re
import shutil
import sqlite3
import stat
import sys
import tempfile
import uuid
from pathlib import Path
from typing import BinaryIO

MANIFEST = "gateway-v1.json"
JSON_FILES = (
    "user-policies.json",
    "user-watchlist.json",
    "user-feedback.json",
    "rejections.json",
)
DB_FILES = ("server.db", "media.db", "exchange.db")
KNOWN_FILES = frozenset((MANIFEST, *DB_FILES, *JSON_FILES))
INV_KEYS = frozenset(("media", "exchange", "generation", "json_sha256"))
HEX = frozenset("0123456789abcdef")
SQLITE_MAGIC = b"SQLite format 3\x00"
WAL_SUFFIXES = ("-wal", "-shm", "-journal")
KNOWN_WAL_FILES = frozenset(
    f"{db}{suffix}" for db in DB_FILES for suffix in WAL_SUFFIXES
)
MAX_JSON_DEPTH = 64
_JSON_SCAN_RE = re.compile(r'\\.|"|[{}\[\]]')
OPEN_RO = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
OPEN_WX = (
    os.O_WRONLY
    | os.O_CREAT
    | os.O_EXCL
    | getattr(os, "O_NOFOLLOW", 0)
    | getattr(os, "O_BINARY", 0)
)


class VerifyError(Exception):
    pass


class _DuplicateKeyError(ValueError):
    pass


class _NonFiniteConstantError(ValueError):
    pass


def _req(cond: object, msg: str) -> None:
    if not cond:
        raise VerifyError(msg)


def _known_detail(name: str, allowed: frozenset[str]) -> str:
    return f" ({name})" if name in allowed else ""


def _open_ro(path: Path, label: str) -> BinaryIO:
    try:
        fd = os.open(path, OPEN_RO)
    except OSError as exc:
        detail = exc.strerror or type(exc).__name__
        raise VerifyError(f"cannot open {label} ({detail})") from None
    try:
        _req(stat.S_ISREG(os.fstat(fd).st_mode), f"{label} is not a regular file")
        return os.fdopen(fd, "rb")
    except Exception:
        os.close(fd)
        raise


def _hash_file(path: Path, label: str, *, sqlite_magic: bool = False) -> str:
    digest = hashlib.sha256()
    head = bytearray()
    with _open_ro(path, label) as fh:
        while chunk := fh.read(1 << 20):
            if sqlite_magic and len(head) < 16:
                head.extend(chunk[: 16 - len(head)])
            digest.update(chunk)
    _req(
        not sqlite_magic or bytes(head) == SQLITE_MAGIC,
        f"{label} is not a valid SQLite 3 database",
    )
    return digest.hexdigest()


def _no_duplicate_keys(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise _DuplicateKeyError()
        result[key] = value
    return result


def _reject_constant(_token: str) -> object:
    raise _NonFiniteConstantError()


def _check_json_depth(text: str, label: str) -> None:
    depth = 0
    in_string = False
    for match in _JSON_SCAN_RE.finditer(text):
        tok = match.group(0)
        if in_string:
            if tok == '"':
                in_string = False
        elif tok == '"':
            in_string = True
        elif tok in "{[":
            depth += 1
            if depth > MAX_JSON_DEPTH:
                raise VerifyError(f"{label} exceeds maximum JSON nesting depth")
        elif tok in "}]":
            depth -= 1
            if depth < 0:
                raise VerifyError(f"{label} is not valid UTF-8 JSON")


def _parse_json(raw: bytes | str, label: str) -> object:
    try:
        text = raw.decode("utf-8") if isinstance(raw, bytes) else raw
    except UnicodeDecodeError:
        raise VerifyError(f"{label} is not valid UTF-8 JSON") from None
    _check_json_depth(text, label)
    try:
        return json.loads(
            text,
            object_pairs_hook=_no_duplicate_keys,
            parse_constant=_reject_constant,
        )
    except _DuplicateKeyError:
        raise VerifyError(f"{label} contains duplicate JSON keys") from None
    except _NonFiniteConstantError:
        raise VerifyError(f"{label} contains non-finite JSON constants") from None
    except (ValueError, RecursionError):
        raise VerifyError(f"{label} is not valid UTF-8 JSON") from None


def _is_canonical_uuid(value: object) -> bool:
    if not isinstance(value, str) or len(value) != 36:
        return False
    try:
        parsed = uuid.UUID(value)
    except ValueError:
        return False
    return (
        str(parsed) == value
        and parsed.variant == uuid.RFC_4122
        and parsed.version == 4
    )


def _validate_inv(obj: object, label: str) -> dict[str, object]:
    if not isinstance(obj, dict):
        raise VerifyError(f"{label} must be a JSON object")
    keys = frozenset(obj)
    if keys != INV_KEYS:
        extra = keys - INV_KEYS
        missing = sorted(INV_KEYS - keys)
        if not extra and (
            "generation" not in obj or obj.get("json_sha256") is None
        ):
            raise VerifyError(
                f"{label} lacks v1 recovery metadata (live state, not a snapshot)"
            )
        if extra and missing:
            raise VerifyError(
                f"{label} invalid schema keys "
                f"(missing {', '.join(missing)}; unexpected extra keys)"
            )
        if extra:
            raise VerifyError(f"{label} contains unexpected schema keys")
        raise VerifyError(
            f"{label} missing required schema keys ({', '.join(missing)})"
        )
    _req(
        type(obj["media"]) is bool and type(obj["exchange"]) is bool,
        f"{label} media and exchange must be booleans",
    )
    gen = obj["generation"]
    hashes = obj["json_sha256"]
    _req(
        _is_canonical_uuid(gen),
        f"{label} must have a canonical UUIDv4 generation",
    )
    if not isinstance(hashes, dict) or frozenset(hashes) != frozenset(JSON_FILES):
        raise VerifyError(
            f"{label} json_sha256 must list the exact four JSON stores"
        )
    for name, val in hashes.items():
        _req(
            isinstance(val, str) and len(val) == 64 and all(c in HEX for c in val),
            f"{label} json_sha256 for {name} must be 64 lowercase hex chars",
        )
    return obj


def _query_db(path: Path, label: str, sql: str, missing_msg: str) -> list[tuple]:
    uri = f"{Path(os.path.abspath(path)).as_uri()}?mode=ro&immutable=1"
    try:
        conn = sqlite3.connect(uri, uri=True)
    except sqlite3.Error:
        raise VerifyError(f"{label} cannot be opened read-only immutable") from None
    with contextlib.closing(conn):
        try:
            rows = conn.execute("PRAGMA integrity_check").fetchall()
            _req(rows == [("ok",)], f"{label} failed PRAGMA integrity_check")
        except sqlite3.Error:
            raise VerifyError(f"{label} failed PRAGMA integrity_check") from None
        try:
            return conn.execute(sql).fetchall()
        except sqlite3.Error:
            raise VerifyError(missing_msg) from None


def _check_dbs(directory: Path, manifest: dict[str, object]) -> None:
    rows = _query_db(
        directory / "server.db",
        "server.db",
        "SELECT value FROM server_state WHERE key = 'gateway_recovery_v1'",
        "server.db missing server_state gateway_recovery_v1",
    )
    _req(
        len(rows) == 1 and isinstance(rows[0][0], str),
        "server.db missing single string gateway_recovery_v1 row",
    )
    db_inv = _validate_inv(
        _parse_json(rows[0][0], "server.db gateway_recovery_v1"),
        "server.db gateway_recovery_v1",
    )
    if db_inv != manifest:
        diffs = ", ".join(sorted(k for k in INV_KEYS if db_inv[k] != manifest[k]))
        raise VerifyError(
            f"server.db gateway_recovery_v1 mismatches {MANIFEST} ({diffs})"
        )
    for role in ("media", "exchange"):
        if manifest[role]:
            label = f"{role}.db"
            srows = _query_db(
                directory / label,
                label,
                "SELECT id, service, generation FROM eex_gateway_snapshot",
                f"{label} missing eex_gateway_snapshot marker",
            )
            _req(
                len(srows) == 1 and srows[0][0] == 1,
                f"{label} invalid eex_gateway_snapshot marker rows",
            )
            _req(
                srows[0][1] == role,
                f"{label} snapshot marker role does not match {role}",
            )
            _req(
                srows[0][2] == manifest["generation"],
                f"{label} snapshot marker generation mismatches server.db "
                "(mixed generation)",
            )


def verify_generation(
    raw_path: str,
    *,
    require_media: bool = False,
    require_exchange: bool = False,
) -> tuple[Path, dict[str, object], dict[str, str]]:
    _req(
        bool(raw_path) and "\x00" not in raw_path,
        "generation path must be non-empty without NUL bytes",
    )
    src = Path(raw_path)
    try:
        st = os.lstat(src)
    except OSError:
        raise VerifyError(
            "generation path does not exist or cannot be inspected"
        ) from None
    _req(
        not stat.S_ISLNK(st.st_mode) and stat.S_ISDIR(st.st_mode),
        "generation path must be a non-symlink directory",
    )
    src_name = Path(os.path.abspath(src)).name
    _req(
        not (src_name.startswith(".gateway-") and src_name.endswith(".tmp")),
        "refusing hidden temporary gateway staging directory",
    )
    entries: dict[str, Path] = {}
    try:
        with os.scandir(src) as it:
            for entry in it:
                if entry.is_symlink():
                    detail = _known_detail(entry.name, KNOWN_FILES)
                    raise VerifyError(f"symlink not allowed in generation{detail}")
                if entry.name.endswith(WAL_SUFFIXES):
                    detail = _known_detail(entry.name, KNOWN_WAL_FILES)
                    raise VerifyError(f"stale SQLite sidecar not allowed{detail}")
                if not entry.is_file(follow_symlinks=False):
                    detail = _known_detail(entry.name, KNOWN_FILES)
                    raise VerifyError(
                        f"non-regular entry not allowed in generation{detail}"
                    )
                entries[entry.name] = Path(entry.path)
    except OSError as exc:
        detail = exc.strerror or type(exc).__name__
        raise VerifyError(f"cannot read generation directory ({detail})") from None
    _req(MANIFEST in entries, f"missing {MANIFEST} in generation directory")
    with _open_ro(entries[MANIFEST], MANIFEST) as fh:
        manifest = _validate_inv(_parse_json(fh.read(), MANIFEST), MANIFEST)
    included_dbs = tuple(
        f"{role}.db" for role in ("media", "exchange") if manifest[role]
    )
    expected = {MANIFEST, "server.db", *JSON_FILES, *included_dbs}
    missing = sorted(expected - set(entries))
    _req(not missing, f"missing expected backup files ({', '.join(missing)})")
    extra = set(entries) - expected
    if extra:
        known_extra = sorted(extra & KNOWN_FILES)
        unknown_count = len(extra - KNOWN_FILES)
        if known_extra and unknown_count:
            raise VerifyError(
                f"unexpected extra files in generation "
                f"({', '.join(known_extra)} and {unknown_count} other)"
            )
        if known_extra:
            raise VerifyError(
                f"unexpected extra files in generation ({', '.join(known_extra)})"
            )
        raise VerifyError(
            f"unexpected stray files in generation ({unknown_count} unexpected)"
        )
    hashes: dict[str, str] = {}
    exp_json = manifest["json_sha256"]
    if not isinstance(exp_json, dict):
        raise VerifyError(f"{MANIFEST} json_sha256 must be a JSON object")
    for name in JSON_FILES:
        with _open_ro(entries[name], name) as fh:
            raw = fh.read()
        digest = hashlib.sha256(raw).hexdigest()
        _req(
            digest == exp_json[name],
            f"{name} SHA-256 digest does not match {MANIFEST}",
        )
        parsed = _parse_json(raw, name)
        _req(
            isinstance(parsed, dict)
            and (
                name != "user-policies.json"
                or all(isinstance(v, dict) for v in parsed.values())
            ),
            f"{name} does not match expected JSON store structure",
        )
        hashes[name] = digest
    for db in ("server.db", *included_dbs):
        hashes[db] = _hash_file(entries[db], db, sqlite_magic=True)
    _check_dbs(src, manifest)
    _req(
        not require_media or bool(manifest["media"]),
        "media.db required (--require-media) but external/absent in this generation",
    )
    _req(
        not require_exchange or bool(manifest["exchange"]),
        "exchange.db required (--require-exchange) "
        "but external/absent in this generation",
    )
    return src, manifest, hashes


def _sync_dir(path: Path) -> None:
    if os.name == "posix":
        with contextlib.suppress(OSError):
            fd = os.open(path, os.O_RDONLY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)


def _copy_private(src: Path, dst: Path, label: str) -> str:
    digest = hashlib.sha256()
    with _open_ro(src, label) as rfh:
        fd = os.open(dst, OPEN_WX, 0o600)
        try:
            if hasattr(os, "fchmod"):
                os.fchmod(fd, 0o600)
            with os.fdopen(fd, "wb") as wfh:
                fd = -1
                while chunk := rfh.read(1 << 20):
                    wfh.write(chunk)
                    digest.update(chunk)
                wfh.flush()
                os.fsync(wfh.fileno())
        finally:
            if fd >= 0:
                os.close(fd)
    return digest.hexdigest()


def stage_generation(
    src: Path,
    raw_dest: str,
    manifest: dict[str, object],
    hashes: dict[str, str],
) -> Path:
    _req(
        bool(raw_dest) and "\x00" not in raw_dest,
        "stage path must be non-empty without NUL bytes",
    )
    dest = Path(raw_dest)
    _req(
        dest.name not in ("", ".", ".."),
        "stage destination must name a new directory",
    )
    _req(
        not os.path.lexists(dest),
        "stage destination already exists (refusing to overwrite)",
    )
    parent = dest.parent
    _req(parent.is_dir(), "stage parent directory does not exist")
    src_real = Path(os.path.realpath(src))
    parent_real = Path(os.path.realpath(parent))
    _req(
        parent_real != src_real and not parent_real.is_relative_to(src_real),
        "stage destination must not be inside source generation",
    )
    target = parent_real / dest.name
    _req(
        target != src_real and not src_real.is_relative_to(target),
        "stage destination must not overlap source generation",
    )
    _req(
        not os.path.lexists(target),
        "stage destination already exists (refusing to overwrite)",
    )
    tmp = Path(
        tempfile.mkdtemp(prefix=f".{dest.name[:32]}.stage-", dir=parent_real)
    )
    published = False
    reserved = False
    try:
        if os.name == "posix":
            os.chmod(tmp, 0o700)
        for name, exp_sha in hashes.items():
            copied_sha = _copy_private(src_real / name, tmp / name, name)
            _req(copied_sha == exp_sha, f"source changed while staging {name}")
        with os.scandir(tmp) as it:
            staged_names = {entry.name for entry in it}
        _req(
            staged_names == set(hashes),
            "staged directory contents do not match verified files",
        )
        for name, exp_sha in hashes.items():
            actual_sha = _hash_file(
                tmp / name,
                f"staged {name}",
                sqlite_magic=name.endswith(".db"),
            )
            _req(
                actual_sha == exp_sha,
                f"staged byte re-verification failed for {name}",
            )
        _check_dbs(tmp, manifest)
        _sync_dir(tmp)
        if os.name == "posix":
            try:
                os.mkdir(target, 0o700)
                reserved = True
            except FileExistsError:
                raise VerifyError(
                    "stage destination already exists (refusing to overwrite)"
                ) from None
        try:
            os.rename(tmp, target)
            published = True
        except FileExistsError:
            raise VerifyError(
                "stage destination already exists (refusing to overwrite)"
            ) from None
        _sync_dir(parent_real)
    finally:
        if not published:
            if reserved:
                with contextlib.suppress(OSError):
                    os.rmdir(target)
            shutil.rmtree(tmp, ignore_errors=True)
    return dest


def format_report(manifest: dict[str, object], staged: Path | None) -> str:
    included = [
        "server.db",
        *JSON_FILES,
        *(f"{role}.db" for role in ("media", "exchange") if manifest[role]),
    ]
    omitted = [
        *(
            f"- {role}.db (external in this generation, restore from its own backup)"
            for role in ("media", "exchange")
            if not manifest[role]
        ),
        "- secrets.env and deployment environment/config "
        "(restore original keys before startup)",
        "- iptv.db (restore matching iptv-*.db snapshot)",
        "- DVR recordings and source media library files",
    ]
    lines = [
        f"OK verified gateway v1 generation {manifest['generation']}",
        "Included files",
        *(f"- {name}" for name in included),
        "Not included (restore separately before startup)",
        *omitted,
    ]
    if staged is not None:
        lines.append(
            f"Staged verified restore files to {staged} (mode 0700 dir, 0600 files)"
        )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description=(
            "Verify an Emerald Exchange gateway v1 backup generation offline "
            "and optionally stage an isolated restore."
        )
    )
    ap.add_argument(
        "path",
        help="Path to one gateway-<timestamp> generation directory",
    )
    ap.add_argument(
        "--stage",
        default=None,
        metavar="NEW_DIRECTORY",
        help="Copy verified restore files into a new private directory",
    )
    ap.add_argument(
        "--require-media",
        action="store_true",
        help="Fail if media.db is not included",
    )
    ap.add_argument(
        "--require-exchange",
        action="store_true",
        help="Fail if exchange.db is not included",
    )
    args = ap.parse_args(argv)
    try:
        src, manifest, hashes = verify_generation(
            args.path,
            require_media=args.require_media,
            require_exchange=args.require_exchange,
        )
        staged = (
            stage_generation(src, args.stage, manifest, hashes)
            if args.stage is not None
            else None
        )
    except VerifyError as exc:
        print(f"FAILED {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        detail = exc.strerror or type(exc).__name__
        print(f"FAILED {detail}", file=sys.stderr)
        return 1
    print(format_report(manifest, staged))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
