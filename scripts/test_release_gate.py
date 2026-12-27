"""Offline regression tests for the deploy simulator and Compose release gate."""
import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

from release import deploy_sim, gate_checks, images


class DeployFixtureTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.tree = Path(temp.name) / "source"
        self.dest = Path(temp.name) / "repo"
        subprocess.run(["git", "init", "-q", str(self.tree)], check=True)
        self.script = self.tree / "commands with spaces"
        deploy_sim.write_exec(self.script, "#!/bin/sh\nexit 0\n")
        (self.tree / "link").symlink_to(self.script.name)
        subprocess.run(["git", "-C", str(self.tree), "add", "--", self.script.name, "link"], check=True)
        (self.tree / "untracked").write_text("private")

    def test_simulates_tracked_working_files_with_modes_and_symlinks(self):
        self.script.write_text("#!/bin/sh\nexit 42\n")
        deploy_sim.make_repo(self.tree, self.dest)
        self.assertTrue((self.dest / "link").is_symlink())
        self.assertEqual(subprocess.run([str(self.dest / "link")]).returncode, 42)
        self.assertFalse((self.dest / "untracked").exists())

    def test_unreadable_tracked_file_reports_the_archive_error_before_git_commit(self):
        deploy_sim.write_exec(self.tree / deploy_sim.DEPLOY_SCRIPT, "#!/bin/sh\nexit 1\n")
        subprocess.run(["git", "-C", str(self.tree), "add", "--", deploy_sim.DEPLOY_SCRIPT], check=True)
        self.script.unlink()
        result = subprocess.run(
            [sys.executable, "-B", deploy_sim.__file__, "--tree", str(self.tree), "--scenario", "happy"],
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 2, result)
        self.assertIn(self.script.name, result.stderr)
        self.assertNotIn("nothing to commit", result.stdout + result.stderr)


class ComposePrerequisiteTests(unittest.TestCase):
    def test_missing_compose_is_reported_as_a_tool_error(self):
        with tempfile.TemporaryDirectory() as empty:
            result = subprocess.run([sys.executable, "-B", gate_checks.__file__, "--tree", empty],
                                    capture_output=True, text=True, env={"PATH": empty})
        self.assertEqual(result.returncode, 2, result)
        self.assertIn("Compose", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_images_reports_missing_compose_and_absent_file_without_traceback(self):
        with tempfile.TemporaryDirectory() as empty:
            root = Path(empty).resolve()
            compose_file = root / "docker-compose.yml"
            compose_file.write_text("services:\n  app:\n    image: redis:7\n")
            missing = root / "missing-compose.yml"
            no_compose = subprocess.run(
                [sys.executable, "-B", images.__file__, "verify", "--compose", str(compose_file)],
                capture_output=True, text=True, env={"PATH": empty},
            )
            absent = subprocess.run(
                [sys.executable, "-B", images.__file__, "verify", "--compose", str(missing)],
                capture_output=True, text=True,
            )
        self.assertEqual(no_compose.returncode, 1, no_compose)
        self.assertIn(str(compose_file), no_compose.stderr)
        self.assertIn("Compose", no_compose.stderr)
        self.assertNotIn("Traceback", no_compose.stderr)
        self.assertEqual(absent.returncode, 1, absent)
        self.assertIn(str(missing), absent.stderr)
        self.assertNotIn("Traceback", absent.stderr)

    def test_standalone_verify_reports_missing_targets_without_gate_checks(self):
        with tempfile.TemporaryDirectory() as temp:
            standalone = Path(temp) / "images.py"
            shutil.copy2(images.__file__, standalone)
            result = subprocess.run(
                [sys.executable, "-B", str(standalone), "verify"],
                capture_output=True, text=True,
            )
        self.assertEqual(result.returncode, 2, result)
        self.assertIn("nothing to verify", result.stderr)
        self.assertNotIn("Traceback", result.stderr)


@unittest.skipUnless(shutil.which("docker-compose") or shutil.which("docker"), "requires Compose v2")
class ComposeGateTests(unittest.TestCase):
    def check_tree(self, text, *args):
        with tempfile.TemporaryDirectory() as temp:
            tree = Path(temp)
            (tree / "docker-compose.yml").write_text(text)
            (tree / ".env").write_text("IMAGE=redis:7\n")
            return subprocess.run(
                [sys.executable, "-B", gate_checks.__file__, "--tree", temp, *args],
                capture_output=True, text=True, env={**os.environ, "IMAGE": "redis:7"},
            )

    def test_variable_mounts_parse_and_floating_default_image_is_still_rejected(self):
        result = self.check_tree("""
services:
  cache:
    image: "${IMAGE:-redis:latest}"
    profiles: [optional]
    volumes:
      - "${DATA_DIR:?path required}:/db:ro"
""", "--check", "compose-config", "--check", "images")
        self.assertEqual(result.returncode, 1, result)
        self.assertIn("floating tag", result.stdout)
        self.assertNotIn("does not parse", result.stdout)

    def test_invalid_volume_still_fails(self):
        result = self.check_tree("""
services:
  cache:
    image: redis:7
    volumes:
      - "${DATA_DIR:-/cache}:/db:ro:extra"
""", "--check", "compose-config")
        self.assertEqual(result.returncode, 1, result)
        self.assertIn("REFUSED", result.stdout)


@unittest.skipUnless(shutil.which("docker-compose") or shutil.which("docker"), "requires Compose v2")
class ImageVerifierTests(unittest.TestCase):
    DIGEST = "sha256:" + "a" * 64
    AMD64 = "sha256:" + "b" * 64
    ARM64 = "sha256:" + "c" * 64
    CFG = "sha256:" + "d" * 64
    DEFAULT_IMAGE = f"ghcr.io/example/worker:1.2.3@{DIGEST}"

    def fake_api(self, host, repo, path, method="GET"):
        if (host, repo) != ("ghcr.io", "example/worker"):
            return 404, {}, b""
        if path == f"manifests/{self.DIGEST}":
            index = {
                "mediaType": images.INDEX_TYPES[0],
                "manifests": [
                    {"platform": {"os": "linux", "architecture": "amd64"}, "digest": self.AMD64},
                    {"platform": {"os": "linux", "architecture": "arm64"}, "digest": self.ARM64},
                ],
            }
            headers = {"docker-content-digest": self.DIGEST, "content-type": images.INDEX_TYPES[0]}
            return 200, headers, json.dumps(index).encode()
        if path in (f"manifests/{self.AMD64}", f"manifests/{self.ARM64}"):
            return 200, {}, json.dumps({"config": {"digest": self.CFG}}).encode()
        if path == f"blobs/{self.CFG}" and method == "HEAD":
            return 307, {}, b""
        return 404, {}, b""

    def test_verify_compose_renders_optional_profile_required_volume_and_default_digest(self):
        with tempfile.TemporaryDirectory() as temp:
            tree = Path(temp).resolve()
            compose_file = tree / "docker-compose.yml"
            compose_file.write_text(f"""
services:
  worker:
    image: "${{APP_IMAGE:-{self.DEFAULT_IMAGE}}}"
    profiles: [optional]
    volumes:
      - "${{MEDIA_PATH:?set MEDIA_PATH in .env to your media folder}}:/media:ro"
""")
            (tree / ".env").write_text("APP_IMAGE=ghcr.io/poisoned/dotenv:latest\nMEDIA_PATH=/poisoned/dotenv\n")
            buf = io.StringIO()
            with mock.patch.dict(os.environ, {"APP_IMAGE": "ghcr.io/poisoned/env:latest", "MEDIA_PATH": "/poisoned/env"}):
                with mock.patch.object(images, "api", side_effect=self.fake_api) as mocked_api:
                    with contextlib.redirect_stdout(buf):
                        rc = images.main(["verify", "--compose", str(compose_file), "--require-digest", "--json"])
        self.assertEqual(rc, 0, buf.getvalue())
        self.assertEqual(
            json.loads(buf.getvalue()),
            [{"service": "worker", "ref": self.DEFAULT_IMAGE, "ok": True, "problems": []}],
        )
        self.assertTrue(mocked_api.called)
        self.assertTrue(all(call.args[:2] == ("ghcr.io", "example/worker") for call in mocked_api.call_args_list))

    def test_malformed_compose_and_broken_ref_fail_offline(self):
        with tempfile.TemporaryDirectory() as temp:
            tree = Path(temp).resolve()
            bad_compose = tree / "docker-compose.yml"
            bad_compose.write_text("""
services:
  worker:
    image: ghcr.io/example/worker:1.2.3
    volumes:
      - "${MEDIA_PATH:-/media}:/media:ro:extra"
""")
            with mock.patch.object(images, "_request", side_effect=AssertionError("unexpected registry call")):
                with self.assertRaises(SystemExit) as cm:
                    images.main(["verify", "--compose", str(bad_compose)])
            self.assertIn(str(bad_compose), str(cm.exception))
            cli = subprocess.run(
                [sys.executable, "-B", images.__file__, "verify", "--compose", bad_compose.name],
                cwd=tree, capture_output=True, text=True,
            )
        self.assertEqual(cli.returncode, 1, cli)
        self.assertIn(str(bad_compose), cli.stderr)
        self.assertNotIn("Traceback", cli.stderr)

        buf = io.StringIO()
        with mock.patch.object(images, "api", side_effect=self.fake_api):
            with contextlib.redirect_stdout(buf):
                rc = images.main(["verify", "ghcr.io/example/missing:latest", "--require-digest", "--json"])
        self.assertEqual(rc, 1, buf.getvalue())
        report = json.loads(buf.getvalue())
        self.assertEqual(len(report), 1)
        self.assertFalse(report[0]["ok"])
        self.assertIn("not pinned by digest", report[0]["problems"])
        self.assertTrue(any("HTTP 404" in p for p in report[0]["problems"]))
