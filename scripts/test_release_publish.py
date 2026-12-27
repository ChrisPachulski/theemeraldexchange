"""Offline deterministic tests for pre-publication release verification."""
from __future__ import annotations

import base64
from collections.abc import Callable
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from release import bundle, notes, publish_check  # noqa: E402

VERSION = "v0.10.0"
FIXED_SHA = "a" * 40
FIRST_PARTY_IMAGES = ("backend", "emerald", "iptv", "media-core", "recommender", "transcoder", "updater")
EXPECTED_ASSETS = sorted([
    "SHA256SUMS", "docker-compose.one.yml", "docker-compose.updater.yml", "docker-compose.yml",
    f"emerald-selfhost-{VERSION}.tar.gz", "env.example", "install.sh",
    "release-manifest.json", "release-manifest.json.sig", "release-signing.pub", "tailscale-serve.json",
])
FIXTURE: dict = {}
_TD: tempfile.TemporaryDirectory | None = None


def _bash5() -> str:
    for cand in ("/opt/homebrew/bin/bash", "/usr/local/bin/bash", shutil.which("bash") or ""):
        if cand and os.path.isfile(cand):
            if subprocess.run([cand, "-c", "declare -A m=([k]=1)"], capture_output=True).returncode == 0:
                return cand
    raise AssertionError("bash 4+ is required for release.sh integration tests")


def _gen_keypair(directory: Path, name: str) -> tuple[Path, Path]:
    priv, pub = directory / f"{name}.key", directory / f"{name}.pub"
    subprocess.run(["openssl", "genpkey", "-algorithm", "ed25519", "-out", str(priv)], check=True, capture_output=True)
    subprocess.run(["openssl", "pkey", "-in", str(priv), "-pubout", "-out", str(pub)], check=True, capture_output=True)
    return priv, pub


def _sign(manifest: Path, priv: Path, sig_out: Path) -> None:
    with tempfile.TemporaryDirectory() as tmp:
        sig_bin = Path(tmp) / "sig.bin"
        subprocess.run(
            ["openssl", "pkeyutl", "-sign", "-inkey", str(priv), "-rawin", "-in", str(manifest), "-out", str(sig_bin)],
            check=True, capture_output=True,
        )
        sig_out.write_text(base64.b64encode(sig_bin.read_bytes()).decode("ascii") + "\n", encoding="utf-8")


def _write_exec(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


def _mutate_manifest(out: Path, fn: Callable[[dict], None], priv: Path | None = None) -> None:
    mpath = out / "release-manifest.json"
    manifest = json.loads(mpath.read_text(encoding="utf-8"))
    fn(manifest)
    mpath.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    lines = [f"{a['sha256']}  {a['name']}\n" for a in sorted(manifest["artifacts"], key=lambda a: a["name"])]
    lines.append(f"{bundle.sha256(mpath)}  release-manifest.json\n")
    (out / "SHA256SUMS").write_text("".join(lines), encoding="utf-8")
    _sign(mpath, priv or FIXTURE["priv"], out / "release-manifest.json.sig")


def _refresh_artifact(out: Path, name: str) -> None:
    p = out / name
    digest, size = bundle.sha256(p), p.stat().st_size

    def _update(manifest: dict) -> None:
        for a in manifest["artifacts"]:
            if a["name"] == name:
                a["sha256"], a["size"] = digest, size

    _mutate_manifest(out, _update)


def _controlled_env(bin_dir: Path, home_dir: Path, stub_log: Path) -> dict[str, str]:
    dirs = [str(bin_dir), str(Path(sys.executable).parent)]
    for d in os.environ.get("PATH", "").split(os.pathsep) + ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"]:
        if d and d not in dirs and os.path.isdir(d):
            dirs.append(d)
    return {
        "PATH": os.pathsep.join(dirs), "HOME": str(home_dir), "LANG": "C", "LC_ALL": "C", "NO_PROXY": "*",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0", "PYTHONDONTWRITEBYTECODE": "1",
        "STUB_LOG": str(stub_log),
    }


def _build_candidate(tree: Path, out: Path, priv: Path, env: dict[str, str], binaries: list[str] | None = None) -> None:
    out.mkdir(parents=True, exist_ok=True)
    images = {
        n: {
            "ref": f"ghcr.io/example/theemeraldexchange-{n}@sha256:{hashlib.sha256(n.encode()).hexdigest()}",
            "platforms": ["linux/amd64", "linux/arm64"],
        }
        for n in FIRST_PARTY_IMAGES
    }
    images_file = out / "images.json"
    images_file.write_text(json.dumps(images, indent=2) + "\n", encoding="utf-8")
    cmd = [
        sys.executable, "-B", bundle.__file__, "--version", VERSION,
        "--tree", str(tree), "--images", str(images_file), "--out", str(out), "--released-at", str(int(time.time())),
    ]
    for spec in binaries or []:
        cmd += ["--binary", spec]
    res = subprocess.run(cmd, capture_output=True, text=True, env=env)
    if res.returncode != 0:
        raise AssertionError(f"bundle.py failed: {res.stdout}\n{res.stderr}")
    _sign(out / "release-manifest.json", priv, out / "release-manifest.json.sig")
    (out / "RELEASE_NOTES.md").write_text(f"# The Emerald Exchange {VERSION}\n\nNotes.\n", encoding="utf-8")


def _rewrite_tar(tarball: Path, *, drop: str = "", bad_ver: bool = False) -> None:
    buf = io.BytesIO()
    with tarfile.open(tarball, "r:gz") as src, tarfile.open(fileobj=buf, mode="w:gz") as dst:
        for mem in src.getmembers():
            if drop and mem.name.endswith(drop):
                continue
            data = src.extractfile(mem).read() if mem.isfile() else None
            if bad_ver and mem.name.endswith("/VERSION"):
                data = b"v0.9.0\n"
                mem.size = len(data)
            dst.addfile(mem, io.BytesIO(data) if data is not None else None)
    tarball.write_bytes(buf.getvalue())


def setUpModule() -> None:
    global _TD
    _TD = tempfile.TemporaryDirectory()
    root = Path(_TD.name).resolve()
    keys, bin_dir, home_dir = root / "keys", root / "bin", root / "home"
    for d in (keys, bin_dir, home_dir):
        d.mkdir()
    priv, pub = _gen_keypair(keys, "primary")
    rot_priv, rot_pub = _gen_keypair(keys, "rotated")
    rogue_priv, _ = _gen_keypair(keys, "rogue")
    dry_priv, dry_pub = _gen_keypair(keys, "dry")

    tree = root / "tree"
    shutil.copytree(REPO_ROOT / "selfhost", tree / "selfhost")
    (tree / "selfhost" / "release-signing.pub").write_text(
        pub.read_text(encoding="utf-8") + rot_pub.read_text(encoding="utf-8"), encoding="utf-8"
    )
    (tree / "scripts" / "release").mkdir(parents=True)
    for rel in ("scripts/release.sh", "scripts/release/bundle.py", "scripts/release/publish_check.py"):
        shutil.copy2(REPO_ROOT / rel, tree / rel)
    (tree / "scripts" / "release.sh").chmod(0o755)

    _write_exec(bin_dir / "git", f"""#!/bin/sh
while [ "${{1:-}}" = "-C" ]; do shift 2; done
case "$1" in
  rev-parse)
    case "${{2:-}}" in
      --short) echo "{FIXED_SHA[:7]}"; exit 0 ;;
      -q) exit 1 ;;
      HEAD) echo "{FIXED_SHA}"; exit 0 ;;
    esac ;;
  ls-remote) exit 0 ;;
  tag|push)
    printf 'git' >> "$STUB_LOG"
    for a in "$@"; do printf '\\t%s' "$a" >> "$STUB_LOG"; done
    printf '\\n' >> "$STUB_LOG"
    exit 0 ;;
esac
exit 1
""")
    for tool in ("docker", "gh"):
        _write_exec(bin_dir / tool, f"""#!/bin/sh
printf '{tool}' >> "$STUB_LOG"
for a in "$@"; do printf '\\t%s' "$a" >> "$STUB_LOG"; done
printf '\\n' >> "$STUB_LOG"
exit 0
""")

    stub_log = root / "stub.log"
    stub_log.write_text("", encoding="utf-8")
    env = _controlled_env(bin_dir, home_dir, stub_log)
    out = root / "base-out"
    _build_candidate(tree, out, priv, env)
    FIXTURE.update(
        root=root, tree=tree, out=out, priv=priv, pub=tree / "selfhost" / "release-signing.pub",
        rot_priv=rot_priv, rogue_priv=rogue_priv, dry_priv=dry_priv, dry_pub=dry_pub,
        bin=bin_dir, home=home_dir, stub_log=stub_log, bash=_bash5(),
    )


def tearDownModule() -> None:
    if _TD is not None:
        _TD.cleanup()


def _clone(tc: unittest.TestCase, proven: bool = False) -> Path:
    td = tempfile.TemporaryDirectory()
    tc.addCleanup(td.cleanup)
    dst = Path(td.name).resolve() / "out"
    shutil.copytree(FIXTURE["out"], dst)
    if proven:
        tar_sum = bundle.sha256(dst / f"emerald-selfhost-{VERSION}.tar.gz")
        (dst / ".smoke-x86_64").write_text(f"real {tar_sum}\n", encoding="utf-8")
        (dst / ".verified").write_text(f"{FIXED_SHA}\n", encoding="utf-8")
    return dst


class PublishCheckTests(unittest.TestCase):
    def _check(self, out: Path, *, commit: str = FIXED_SHA, allow_dry: bool = False) -> tuple[list[str], bool]:
        return publish_check.validate_release(
            out, VERSION, commit, FIXTURE["pub"],
            tree=FIXTURE["tree"], images_path=out / "images.json", allow_dry_run_signature=allow_dry,
        )

    def test_complete_cli_and_optional_binary(self) -> None:
        self.assertEqual(self._check(FIXTURE["out"]), (EXPECTED_ASSETS, False))
        cli = subprocess.run(
            [
                sys.executable, "-B", publish_check.__file__, "--out", str(FIXTURE["out"]),
                "--version", VERSION, "--commit", FIXED_SHA, "--pubkey", str(FIXTURE["pub"]),
                "--tree", str(FIXTURE["tree"]), "--images", str(FIXTURE["out"] / "images.json"), "--print-assets",
            ],
            capture_output=True, text=True,
        )
        self.assertEqual((cli.returncode, cli.stdout.splitlines()), (0, EXPECTED_ASSETS), cli.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            troot = Path(tmp).resolve()
            fake_bin = troot / "emerald-bin"
            _write_exec(fake_bin, "#!/bin/sh\necho emerald\n")
            bout = troot / "out"
            env = _controlled_env(FIXTURE["bin"], FIXTURE["home"], FIXTURE["stub_log"])
            _build_candidate(FIXTURE["tree"], bout, FIXTURE["priv"], env, [f"x86_64-unknown-linux-gnu={fake_bin}"])
            bassets, _ = self._check(bout)
            self.assertIn("emerald-x86_64-unknown-linux-gnu", bassets)
            self.assertIn(f"emerald-{VERSION}-x86_64-unknown-linux-gnu.tar.gz", bassets)
            (bout / f"emerald-{VERSION}-x86_64-unknown-linux-gnu.tar.gz").unlink()
            with self.assertRaises(publish_check.ValidationError):
                self._check(bout)

    def test_missing_altered_and_resigned_omission_fail(self) -> None:
        for fname in (*EXPECTED_ASSETS, "RELEASE_NOTES.md"):
            with self.subTest(missing=fname):
                out = _clone(self)
                (out / fname).unlink()
                with self.assertRaises(publish_check.ValidationError):
                    self._check(out)

        tar_name = f"emerald-selfhost-{VERSION}.tar.gz"
        for case in (
            "empty-asset", "blank-notes", "resigned-omission", "expired-manifest", "tampered-asset",
            "extra-sum", "wrong-pubkey", "bad-images", "tar-drop-updater", "tar-wrong-version",
        ):
            with self.subTest(case=case):
                out = _clone(self)
                if case == "empty-asset":
                    (out / "install.sh").write_bytes(b"")
                elif case == "blank-notes":
                    (out / "RELEASE_NOTES.md").write_text(" \n\t\n", encoding="utf-8")
                elif case == "resigned-omission":
                    (out / "docker-compose.updater.yml").unlink()
                    _mutate_manifest(out, lambda m: m.__setitem__(
                        "artifacts", [a for a in m["artifacts"] if a["name"] != "docker-compose.updater.yml"]
                    ))
                elif case == "expired-manifest":
                    now = int(time.time())
                    _mutate_manifest(out, lambda m, n=now: m.update(released_at=n - 7200, expires_at=n - 60))
                elif case == "tampered-asset":
                    (out / "docker-compose.one.yml").write_text("# tampered\n", encoding="utf-8")
                elif case == "extra-sum":
                    extra = out / "extra.txt"
                    extra.write_text("x\n", encoding="utf-8")
                    sums = out / "SHA256SUMS"
                    sums.write_text(sums.read_text(encoding="utf-8") + f"{bundle.sha256(extra)}  extra.txt\n", encoding="utf-8")
                elif case == "wrong-pubkey":
                    shutil.copy2(FIXTURE["dry_pub"], out / "release-signing.pub")
                    _refresh_artifact(out, "release-signing.pub")
                elif case == "bad-images":
                    imgs = json.loads((out / "images.json").read_text(encoding="utf-8"))
                    imgs["backend"] = f"ghcr.io/example/theemeraldexchange-backend@sha256:{'b' * 64}"
                    (out / "images.json").write_text(json.dumps(imgs) + "\n", encoding="utf-8")
                elif case == "tar-drop-updater":
                    _rewrite_tar(out / tar_name, drop="/docker-compose.updater.yml")
                    _refresh_artifact(out, tar_name)
                elif case == "tar-wrong-version":
                    _rewrite_tar(out / tar_name, bad_ver=True)
                    _refresh_artifact(out, tar_name)
                with self.assertRaises(publish_check.ValidationError):
                    self._check(out)

    def test_version_commit_signatures_and_dry_run_policy(self) -> None:
        with self.assertRaises(publish_check.ValidationError):
            self._check(FIXTURE["out"], commit="b" * 40)
        for field, val in (("version", "0.9.0"), ("git_sha", None)):
            with self.subTest(field=field):
                out = _clone(self)
                _mutate_manifest(out, lambda m, f=field, v=val: m.__setitem__(f, v))
                with self.assertRaises(publish_check.ValidationError):
                    self._check(out)

        out = _clone(self)
        _sign(out / "release-manifest.json", FIXTURE["rot_priv"], out / "release-manifest.json.sig")
        self.assertEqual(self._check(out)[0], EXPECTED_ASSETS)
        _sign(out / "release-manifest.json", FIXTURE["rogue_priv"], out / "release-manifest.json.sig")
        with self.assertRaises(publish_check.ValidationError):
            self._check(out)
        (out / "release-manifest.json.sig").write_text("not!!base64\n", encoding="utf-8")
        with self.assertRaises(publish_check.ValidationError):
            self._check(out)

        out2 = _clone(self)
        mpath = out2 / "release-manifest.json"
        mpath.write_text(mpath.read_text(encoding="utf-8") + "\n", encoding="utf-8")
        lines = [
            line for line in (out2 / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
            if not line.endswith("  release-manifest.json")
        ]
        (out2 / "SHA256SUMS").write_text("\n".join(lines + [f"{bundle.sha256(mpath)}  release-manifest.json"]) + "\n", encoding="utf-8")
        with self.assertRaises(publish_check.ValidationError):
            self._check(out2)

        dry = _clone(self)
        _sign(dry / "release-manifest.json", FIXTURE["dry_priv"], dry / "release-manifest.json.sig")
        (dry / "DRY-RUN-SIGNATURE").write_text("throwaway\n", encoding="utf-8")
        shutil.copy2(FIXTURE["dry_pub"], dry / "signed-with.pub")
        with self.assertRaises(publish_check.ValidationError):
            self._check(dry, allow_dry=False)
        self.assertEqual(self._check(dry, allow_dry=True), (EXPECTED_ASSETS, True))
        (dry / "release-manifest.json.sig").write_text(base64.b64encode(b"\x00" * 64).decode() + "\n", encoding="utf-8")
        with self.assertRaises(publish_check.ValidationError):
            self._check(dry, allow_dry=True)

    def test_changelog_section_stops_at_any_h2_heading(self) -> None:
        sample = (
            "# Changelog\n\n"
            "## [Unreleased]\n\n"
            "### Added\n\n- New item.\n\n"
            "### Fixed\n\n- Current fix.\n\n"
            "## 2026-09\n\n- Old September note.\n\n"
            "## 2026-08\n\n### Auth\n\n- Old August note.\n"
        )
        heading, body = notes.changelog_section(sample, "v0.10.0")
        self.assertEqual(heading, "Unreleased")
        self.assertIn("### Added", body)
        self.assertIn("### Fixed", body)
        self.assertNotIn("2026-09", body)
        self.assertNotIn("Old September note", body)
        self.assertNotIn("Old August note", body)

        with_version = (
            "# Changelog\n\n"
            "## [Unreleased]\n\n- Next item.\n\n"
            "## [0.10.0]\n\n### Fixed\n\n- Release fix.\n\n"
            "## 2026-09\n\n- Old September note.\n"
        )
        heading2, body2 = notes.changelog_section(with_version, "v0.10.0")
        self.assertEqual(heading2, "0.10.0")
        self.assertIn("### Fixed", body2)
        self.assertIn("Release fix.", body2)
        self.assertNotIn("Old September note", body2)


class ReleasePublishScriptTests(unittest.TestCase):
    def _run_publish(self, out: Path, *extra: str, stages: str = "publish") -> tuple[subprocess.CompletedProcess, list[list[str]]]:
        FIXTURE["stub_log"].write_text("", encoding="utf-8")
        env = _controlled_env(FIXTURE["bin"], FIXTURE["home"], FIXTURE["stub_log"])
        cmd = [FIXTURE["bash"], str(FIXTURE["tree"] / "scripts" / "release.sh"), VERSION, "--out", str(out), "--stages", stages, *extra]
        res = subprocess.run(cmd, capture_output=True, text=True, env=env)
        return res, [line.split("\t") for line in FIXTURE["stub_log"].read_text(encoding="utf-8").splitlines() if line]

    def test_publish_branch_uploads_exact_verified_assets(self) -> None:
        out = _clone(self, proven=True)
        res, calls = self._run_publish(out)
        self.assertEqual(res.returncode, 0, res.stdout + "\n" + res.stderr)
        self.assertEqual(len([c for c in calls if c[0] == "docker"]), len(FIRST_PARTY_IMAGES))
        self.assertIn(["git", "tag", "-a", VERSION, "-m", VERSION, FIXED_SHA], calls)
        self.assertIn(["git", "push", "origin", f"refs/tags/{VERSION}"], calls)
        expected_gh = [
            "gh", "release", "create", VERSION, "--title", VERSION,
            "--notes-file", str(out / "RELEASE_NOTES.md"), "--verify-tag", *(str(out / f) for f in EXPECTED_ASSETS),
        ]
        self.assertEqual([c for c in calls if c[0] == "gh"], [expected_gh])

    def test_publish_refuses_without_side_effects(self) -> None:
        faults = {
            "missing-updater": lambda o: (o / "docker-compose.updater.yml").unlink(),
            "missing-notes": lambda o: (o / "RELEASE_NOTES.md").unlink(),
            "tampered-installer": lambda o: (o / "install.sh").write_text("# tampered\n", encoding="utf-8"),
            "bad-sig": lambda o: (o / "release-manifest.json.sig").write_text(base64.b64encode(b"\x01" * 64).decode() + "\n", encoding="utf-8"),
            "wrong-commit": lambda o: _mutate_manifest(o, lambda m: m.__setitem__("git_sha", "f" * 40)),
            "dry-marker": lambda o: (o / "DRY-RUN-SIGNATURE").write_text("throwaway\n", encoding="utf-8"),
            "missing-smoke": lambda o: (o / ".smoke-x86_64").unlink(),
            "missing-verified": lambda o: (o / ".verified").unlink(),
        }
        for name, mutate in faults.items():
            with self.subTest(scenario=name):
                out = _clone(self, proven=True)
                mutate(out)
                res, calls = self._run_publish(out)
                self.assertEqual((res.returncode, calls), (1, []), res.stdout + "\n" + res.stderr)

    def test_dry_run_and_rehearsal_gate_without_side_effects(self) -> None:
        dry = _clone(self, proven=True)
        _sign(dry / "release-manifest.json", FIXTURE["dry_priv"], dry / "release-manifest.json.sig")
        (dry / "DRY-RUN-SIGNATURE").write_text("throwaway\n", encoding="utf-8")
        shutil.copy2(FIXTURE["dry_pub"], dry / "signed-with.pub")
        res, calls = self._run_publish(dry, "--dry-run")
        self.assertEqual((res.returncode, calls), (0, []), res.stdout + "\n" + res.stderr)
        self.assertIn("dry run clean.", res.stdout)
        (dry / "tailscale-serve.json").unlink()
        self.assertEqual(self._run_publish(dry, "--dry-run")[0].returncode, 1)

        reh = _clone(self, proven=True)
        res_ok, calls_ok = self._run_publish(reh, "--rehearsal")
        self.assertEqual((res_ok.returncode, calls_ok), (0, []), res_ok.stdout + "\n" + res_ok.stderr)
        (reh / "DRY-RUN-SIGNATURE").write_text("throwaway\n", encoding="utf-8")
        self.assertEqual(self._run_publish(reh, "--rehearsal")[0].returncode, 1)
        (reh / "DRY-RUN-SIGNATURE").unlink()
        (reh / "docker-compose.one.yml").unlink()
        self.assertEqual(self._run_publish(reh, "--rehearsal")[0].returncode, 1)

    def test_uncredentialed_dry_run_sign_and_publish_is_portable_and_dry_run_only(self) -> None:
        out = _clone(self, proven=True)
        (out / "release-manifest.json.sig").unlink()
        res, calls = self._run_publish(out, "--dry-run", stages="sign,publish")
        self.assertEqual((res.returncode, calls), (0, []), res.stdout + "\n" + res.stderr)
        self.assertIn("dry run clean.", res.stdout)
        self.assertTrue((out / "DRY-RUN-SIGNATURE").is_file())
        sig_text = (out / "release-manifest.json.sig").read_text(encoding="utf-8")
        self.assertTrue(sig_text.endswith("\n"))
        self.assertEqual(len(sig_text.splitlines()), 1)

        res_real, calls_real = self._run_publish(out)
        self.assertEqual((res_real.returncode, calls_real), (1, []), res_real.stdout + "\n" + res_real.stderr)
        res_reh, calls_reh = self._run_publish(out, "--rehearsal")
        self.assertEqual((res_reh.returncode, calls_reh), (1, []), res_reh.stdout + "\n" + res_reh.stderr)


if __name__ == "__main__":
    unittest.main()
