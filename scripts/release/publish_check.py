#!/usr/bin/env python3
"""Pre-publication validator for a built and signed release directory."""
from __future__ import annotations

import argparse
import base64
import binascii
import json
import re
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

try:
    from .bundle import sha256
except ImportError:
    from bundle import sha256  # type: ignore[no-redef]

VERSION_RE = re.compile(r"^v\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
GIT_SHA_RE = re.compile(r"^[0-9a-f]{40}$")
PINNED_REF_RE = re.compile(r"@sha256:[0-9a-f]{64}$")
SAFE_NAME_RE = re.compile(r"^(?!\.{1,2}$)(?!-)[^\s/\\\x00]+$")
SUM_LINE_RE = re.compile(r"^([0-9a-f]{64})  ([^\s/\\]+)$")
PEM_RE = re.compile(r"-----BEGIN PUBLIC KEY-----\r?\n[A-Za-z0-9+/=\r\n]+-----END PUBLIC KEY-----")
RESERVED_META = frozenset({
    "release-manifest.json", "release-manifest.json.sig", "SHA256SUMS", "RELEASE_NOTES.md",
})


class ValidationError(Exception):
    pass


class ToolError(RuntimeError):
    pass


def _req(cond: bool, msg: str) -> None:
    if not cond:
        raise ValidationError(msg)


def _regular_file(path: Path, label: str) -> Path:
    ok = not path.is_symlink() and path.is_file() and path.stat().st_size > 0
    _req(ok, f"{label} is missing, empty, or not a regular file")
    return path


def _read_text(path: Path, label: str) -> str:
    _regular_file(path, label)
    try:
        return path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise ValidationError(f"cannot read {label}: {exc}") from exc


def _load_json_dict(path: Path, label: str) -> dict:
    try:
        data = json.loads(_read_text(path, label))
    except json.JSONDecodeError as exc:
        raise ValidationError(f"{label} is not valid JSON: {exc}") from exc
    _req(isinstance(data, dict), f"{label} must be a JSON object")
    return data


def _parse_pems(path: Path, label: str) -> list[str]:
    text = _read_text(path, label)
    blocks = [m.group(0).replace("\r\n", "\n").strip() + "\n" for m in PEM_RE.finditer(text)]
    _req(bool(blocks) and not PEM_RE.sub("", text).strip(), f"{label} must contain only PEM PUBLIC KEY blocks")
    return blocks


def _verify_signature(manifest_path: Path, sig_path: Path, keys: list[str], label: str) -> None:
    try:
        raw_sig = base64.b64decode("".join(_read_text(sig_path, "release-manifest.json.sig").split()), validate=True)
    except (binascii.Error, ValueError) as exc:
        raise ValidationError(f"release-manifest.json.sig is invalid base64: {exc}") from exc
    _req(bool(raw_sig), "release-manifest.json.sig is empty")
    verified = False
    with tempfile.TemporaryDirectory() as tmp:
        sig_bin = Path(tmp) / "sig.bin"
        sig_bin.write_bytes(raw_sig)
        for i, pem in enumerate(keys):
            key_file = Path(tmp) / f"k{i}.pem"
            key_file.write_text(pem, encoding="utf-8")
            try:
                info = subprocess.run(
                    ["openssl", "pkey", "-pubin", "-in", str(key_file), "-noout", "-text"],
                    capture_output=True, text=True,
                )
                _req(info.returncode == 0 and "ed25519" in info.stdout.lower(), f"{label} is not a valid Ed25519 key")
                check = subprocess.run(
                    [
                        "openssl", "pkeyutl", "-verify", "-pubin", "-inkey", str(key_file),
                        "-rawin", "-in", str(manifest_path), "-sigfile", str(sig_bin),
                    ],
                    capture_output=True, text=True,
                )
            except FileNotFoundError as exc:
                raise ToolError("openssl is required to verify release signatures") from exc
            verified = verified or (check.returncode == 0)
    _req(verified, f"release-manifest.json.sig does not verify against {label}")


def _check_tarball(tarball: Path, version: str, compose_names: set[str]) -> None:
    prefix = f"emerald-selfhost-{version}"
    needed = {
        f"{prefix}/{n}"
        for n in compose_names | {"install.sh", ".env.example", "tailscale-serve.json", "release-signing.pub", "VERSION"}
    }
    try:
        with tarfile.open(tarball, "r:gz") as tar:
            members = {(m.name[2:] if m.name.startswith("./") else m.name): m for m in tar.getmembers() if m.isfile()}
            missing = sorted(n for n in needed if n not in members or members[n].size <= 0)
            _req(not missing, f"{tarball.name} missing or empty members: {', '.join(missing)}")
            f = tar.extractfile(members[f"{prefix}/VERSION"])
            actual = f.read().decode("utf-8", errors="replace").strip() if f else ""
            _req(actual == version, f"{tarball.name} VERSION is {actual!r}, expected {version!r}")
    except (tarfile.TarError, OSError, EOFError) as exc:
        raise ValidationError(f"{tarball.name} is not a valid gzip tar archive: {exc}") from exc


def validate_release(
    out_dir: Path, version: str, commit: str, pubkey_path: Path, *,
    tree: Path | None = None, images_path: Path | None = None, allow_dry_run_signature: bool = False,
) -> tuple[list[str], bool]:
    """Validate out_dir and return (verified_upload_filenames, used_dry_run_key)."""
    if not VERSION_RE.fullmatch(version):
        raise ValueError(f"bad version {version!r}")
    expected_sha = commit.strip().lower()
    if not GIT_SHA_RE.fullmatch(expected_sha):
        raise ValueError(f"bad commit SHA {commit!r}")
    _req(out_dir.is_dir(), f"release output directory does not exist: {out_dir}")
    _req(bool(_read_text(out_dir / "RELEASE_NOTES.md", "RELEASE_NOTES.md").strip()), "RELEASE_NOTES.md is blank")

    manifest_path = out_dir / "release-manifest.json"
    manifest = _load_json_dict(manifest_path, "release-manifest.json")
    _req(manifest.get("schema") == 1 and manifest.get("product") == "emerald", "unexpected manifest schema/product")
    _req(manifest.get("version") == version.lstrip("v"), f"manifest version mismatch: {manifest.get('version')!r}")
    actual_sha = manifest.get("git_sha")
    _req(isinstance(actual_sha, str) and actual_sha.strip().lower() == expected_sha, f"manifest git_sha mismatch: {actual_sha!r}")
    released_at, expires_at = manifest.get("released_at"), manifest.get("expires_at")
    _req(type(released_at) is int and type(expires_at) is int and expires_at > released_at, "invalid manifest timestamps")
    _req(expires_at > int(time.time()), f"release-manifest.json is expired (expires_at={expires_at})")

    raw_images = manifest.get("images")
    _req(isinstance(raw_images, list) and bool(raw_images), "manifest has no images")
    manifest_images: dict[str, str] = {}
    for item in raw_images:
        _req(isinstance(item, dict), "manifest image entry must be an object")
        name, ref = item.get("name"), item.get("ref")
        _req(isinstance(name, str) and bool(name) and name not in manifest_images, f"bad/duplicate image {name!r}")
        _req(isinstance(ref, str) and bool(PINNED_REF_RE.search(ref)), f"image {name!r} is not digest-pinned")
        manifest_images[name] = ref
    if images_path is not None:
        raw_imgs = _load_json_dict(images_path, images_path.name)
        parsed = {k: (v.get("ref") if isinstance(v, dict) else v) for k, v in raw_imgs.items()}
        _req(parsed == manifest_images, f"{images_path.name} does not match manifest images")

    raw_artifacts = manifest.get("artifacts")
    _req(isinstance(raw_artifacts, list) and bool(raw_artifacts), "manifest has no artifacts")
    artifacts: dict[str, tuple[str, int]] = {}
    for item in raw_artifacts:
        _req(isinstance(item, dict), "manifest artifact entry must be an object")
        name, digest, size, kind = item.get("name"), item.get("sha256"), item.get("size"), item.get("kind")
        ok_name = isinstance(name, str) and bool(SAFE_NAME_RE.fullmatch(name))
        _req(ok_name and name not in RESERVED_META and name not in artifacts, f"bad/reserved/duplicate artifact {name!r}")
        ok_meta = (
            isinstance(kind, str) and bool(kind)
            and isinstance(digest, str) and bool(SHA256_RE.fullmatch(digest))
            and type(size) is int and size > 0
        )
        _req(ok_meta, f"invalid metadata for artifact {name}")
        artifacts[name] = (digest, size)

    compose_names = {"docker-compose.one.yml", "docker-compose.yml", "docker-compose.updater.yml"}
    if tree is not None and (tree / "selfhost").is_dir():
        compose_names.update(p.name for p in (tree / "selfhost").glob("docker-compose*.yml") if p.is_file())
    required = compose_names | {
        f"emerald-selfhost-{version}.tar.gz", "install.sh", "env.example", "tailscale-serve.json", "release-signing.pub",
    }
    missing_req = sorted(required - set(artifacts))
    _req(not missing_req, f"missing required release artifacts: {', '.join(missing_req)}")

    sums: dict[str, str] = {}
    for lineno, line in enumerate(_read_text(out_dir / "SHA256SUMS", "SHA256SUMS").splitlines(), start=1):
        m = SUM_LINE_RE.fullmatch(line)
        _req(m is not None and bool(SAFE_NAME_RE.fullmatch(m.group(2))) and m.group(2) not in sums, f"bad SHA256SUMS line {lineno}")
        sums[m.group(2)] = m.group(1)
    _req(set(sums) == set(artifacts) | {"release-manifest.json"}, "SHA256SUMS inventory does not match manifest")
    _req(sha256(manifest_path) == sums["release-manifest.json"], "SHA256SUMS mismatch for release-manifest.json")
    for name, (expected_digest, expected_size) in sorted(artifacts.items()):
        _req(sums[name] == expected_digest, f"SHA256SUMS disagrees with manifest for {name}")
        path = _regular_file(out_dir / name, name)
        _req(path.stat().st_size == expected_size and sha256(path) == expected_digest, f"artifact {name} size/sha256 mismatch")

    _check_tarball(out_dir / f"emerald-selfhost-{version}.tar.gz", version, compose_names)
    trusted_keys = _parse_pems(pubkey_path, pubkey_path.name)
    _req((out_dir / "release-signing.pub").read_bytes() == pubkey_path.read_bytes(), "release-signing.pub differs from trusted key")

    marker = out_dir / "DRY-RUN-SIGNATURE"
    used_dry = marker.exists() or marker.is_symlink()
    if used_dry:
        _req(allow_dry_run_signature, "DRY-RUN-SIGNATURE marker forbids publication")
        verify_keys, label = _parse_pems(out_dir / "signed-with.pub", "signed-with.pub"), "signed-with.pub (dry-run key)"
    else:
        verify_keys, label = trusted_keys, pubkey_path.name
    _verify_signature(manifest_path, out_dir / "release-manifest.json.sig", verify_keys, label)
    return sorted(set(artifacts) | {"release-manifest.json", "release-manifest.json.sig", "SHA256SUMS"}), used_dry


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    for flag in ("--out", "--version", "--commit", "--pubkey"):
        ap.add_argument(flag, required=True)
    ap.add_argument("--tree")
    ap.add_argument("--images")
    ap.add_argument("--allow-dry-run-signature", action="store_true")
    ap.add_argument("--print-assets", action="store_true")
    args = ap.parse_args(argv)
    try:
        assets, used_dry = validate_release(
            Path(args.out).resolve(), args.version, args.commit, Path(args.pubkey).resolve(),
            tree=Path(args.tree).resolve() if args.tree else None,
            images_path=Path(args.images).resolve() if args.images else None,
            allow_dry_run_signature=args.allow_dry_run_signature,
        )
    except ValidationError as exc:
        print(f"[publish-check] FAILED: {exc}", file=sys.stderr)
        return 1
    except (ValueError, ToolError) as exc:
        print(f"publish-check: {exc}", file=sys.stderr)
        return 2
    if used_dry:
        print("[publish-check] verified with throwaway dry-run key (signed-with.pub); not releasable", file=sys.stderr)
    if args.print_assets:
        print("\n".join(assets))
    return 0


if __name__ == "__main__":
    sys.exit(main())
