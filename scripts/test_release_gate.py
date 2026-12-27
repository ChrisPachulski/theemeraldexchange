"""Offline regression tests for the deploy simulator and Compose release gate."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

from release import deploy_sim, gate_checks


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
