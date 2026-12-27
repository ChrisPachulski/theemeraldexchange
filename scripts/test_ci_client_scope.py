"""Exercise the path filter using real changed, deleted and renamed paths."""
from pathlib import Path
import subprocess
import tempfile
import unittest

SCOPE = Path(__file__).with_name("ci-client-scope.sh").resolve()


class ClientChecks(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.git("init", "-q")
        self.commit("README.md")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True).strip()

    def commit(self, name):
        file = self.root / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text("fixture")
        self.git("add", "--", name)
        self.git("-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                 "commit", "-q", "-m", "fixture")
        return self.git("rev-parse", "HEAD")

    def checks(self, base):
        result = subprocess.check_output([SCOPE, base], cwd=self.root, text=True)
        return {line.split("=")[0] for line in result.splitlines() if line.endswith("=true")}

    def test_missing_base_or_changed_scope_runs_all(self):
        all_checks = {"roku", "android", "family", "tv", "repair"}
        self.assertEqual(self.checks("0" * 40), all_checks)
        base = self.git("rev-parse", "HEAD")
        self.commit("scripts/ci-client-scope.sh")
        self.assertEqual(self.checks(base), all_checks)

    def test_client_changes_and_removals(self):
        for name, expected in [
            ("docs/notes.md", set()),
            ("clients/roku/source/main.brs", {"roku"}),
            ("clients/android/core/Test.kt", {"android"}),
            ("crates/gateway/tests/security_matrix/policy.json", {"roku", "android"}),
            ("src/tv/remote.ts", {"tv"}),
            ("src/components/media/MediaPlayer.tsx", {"tv", "repair"}),
            ("tools/family-filter/analyze.py", {"family"}),
        ]:
            base = self.git("rev-parse", "HEAD")
            self.commit(name)
            self.assertEqual(self.checks(base), expected, name)
        base = self.git("rev-parse", "HEAD")
        self.git("mv", "tools/family-filter/analyze.py", "moved.py")
        self.commit("clients/shared/stage.mjs")
        self.assertEqual(self.checks(base), {"family", "tv"})
