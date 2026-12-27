"""Focused deterministic tests for scripts/verify_backup.py."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import verify_backup as vb

SECRET = "PRIVATE_HOUSEHOLD_MEMBER_DO_NOT_LEAK"
CANARY_KEY = "CANARY_UNKNOWN_MANIFEST_KEY"
CANARY_GEN = "CANARY_NOT_A_UUID_VALUE"
CANARY_STRAY = "CANARY_STRAY_FILENAME"


def _sql(path: Path, *stmts: tuple[str, tuple]) -> None:
    with contextlib.closing(sqlite3.connect(path)) as conn:
        conn.execute("PRAGMA journal_mode=DELETE")
        for sql, params in stmts:
            conn.execute(sql, params)
        conn.commit()


def _make_gen(
    root: Path,
    *,
    media: bool = True,
    exchange: bool = True,
    gen: str = "550e8400-e29b-41d4-a716-446655440000",
    stores: dict[str, bytes] | None = None,
) -> Path:
    d = root / "gateway-2026-10-18T03-30-00-000Z"
    d.mkdir(parents=True, mode=0o700)
    raw = stores or {
        "user-policies.json": json.dumps({SECRET: {"kid": True}}).encode(),
        "user-watchlist.json": json.dumps({SECRET: {"movie": [{"id": 88}]}}).encode(),
        "user-feedback.json": b"{}\n",
        "rejections.json": b'{"movie":[]}\n',
    }
    digests: dict[str, str] = {}
    for name, content in raw.items():
        (d / name).write_bytes(content)
        digests[name] = hashlib.sha256(content).hexdigest()
    inv = {
        "media": media,
        "exchange": exchange,
        "generation": gen,
        "json_sha256": digests,
    }
    (d / vb.MANIFEST).write_text(json.dumps(inv, indent=2), encoding="utf-8")
    _sql(
        d / "server.db",
        (
            "CREATE TABLE server_state "
            "(key TEXT PRIMARY KEY, value TEXT NOT NULL, ts TEXT NOT NULL)",
            (),
        ),
        (
            "INSERT INTO server_state "
            "VALUES ('gateway_recovery_v1', ?, '2026-10-18T03:30:00Z')",
            (json.dumps(inv),),
        ),
    )
    for role, included in (("media", media), ("exchange", exchange)):
        if included:
            _sql(
                d / f"{role}.db",
                (
                    "CREATE TABLE eex_gateway_snapshot "
                    "(id INTEGER PRIMARY KEY CHECK(id=1), "
                    "service TEXT NOT NULL, generation TEXT NOT NULL)",
                    (),
                ),
                (
                    "INSERT INTO eex_gateway_snapshot VALUES (1, ?, ?)",
                    (role, gen),
                ),
            )
    return d


def _run(*args: str) -> tuple[int, str, str]:
    out = io.StringIO()
    err = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        rc = vb.main(list(args))
    return rc, out.getvalue(), err.getvalue()


def _restore_writable(directory: Path) -> None:
    os.chmod(directory, 0o700)
    for child in directory.iterdir():
        os.chmod(child, 0o600)


class VerifyBackupTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def test_good_readonly_and_staging(self) -> None:
        gen = _make_gen(self.root)
        if os.name == "posix":
            for path in gen.iterdir():
                os.chmod(path, 0o400)
            os.chmod(gen, 0o500)
            self.addCleanup(_restore_writable, gen)
        dest = self.root / "staged"
        rc, out, err = _run(
            str(gen), "--require-media", "--require-exchange", "--stage", str(dest)
        )
        self.assertEqual(rc, 0, err)
        self.assertIn("secrets.env", out)
        self.assertIn("iptv.db", out)
        expected_src = sorted(
            [vb.MANIFEST, "server.db", "media.db", "exchange.db", *vb.JSON_FILES]
        )
        expected_dest = sorted(
            ["server.db", "media.db", "exchange.db", *vb.JSON_FILES]
        )
        self.assertEqual(sorted(p.name for p in gen.iterdir()), expected_src)
        self.assertEqual(sorted(p.name for p in dest.iterdir()), expected_dest)
        for path in dest.iterdir():
            self.assertEqual(path.read_bytes(), (gen / path.name).read_bytes())
        if os.name == "posix":
            self.assertEqual(os.stat(dest).st_mode & 0o777, 0o700)
            for path in dest.iterdir():
                self.assertEqual(os.stat(path).st_mode & 0o777, 0o600)

    def test_external_sidecars_and_require_flags(self) -> None:
        gen = _make_gen(self.root, media=False, exchange=False)
        rc, out, err = _run(str(gen))
        self.assertEqual(rc, 0, err)
        self.assertIn("media.db (external", out)
        self.assertIn("exchange.db (external", out)
        self.assertEqual(_run(str(gen), "--require-media")[0], 1)
        self.assertEqual(_run(str(gen), "--require-exchange")[0], 1)

    def test_missing_stray_and_wal(self) -> None:
        muts = {
            "missing_json": lambda g: (g / "user-policies.json").unlink(),
            "missing_media": lambda g: (g / "media.db").unlink(),
            "stray_file": lambda g: (g / CANARY_STRAY).write_bytes(b"stray"),
            "wal": lambda g: (g / "server.db-wal").write_bytes(b"wal"),
            "stray_wal": lambda g: (g / f"{CANARY_STRAY}-wal").write_bytes(b"wal"),
        }
        for name, mutate in muts.items():
            gen = _make_gen(self.root / name)
            mutate(gen)
            rc, _, err = _run(str(gen))
            self.assertEqual(rc, 1, name)
            self.assertTrue(err.startswith("FAILED "), err)
            self.assertNotIn(CANARY_STRAY, err)

    def test_corrupted_json_db_schema_and_no_leak(self) -> None:
        gen = _make_gen(self.root / "digest")
        (gen / "user-policies.json").write_text(
            json.dumps({SECRET: {"kid": False}}), encoding="utf-8"
        )
        rc, _, err = _run(str(gen))
        self.assertEqual(rc, 1)
        self.assertNotIn(SECRET, err)

        bad_shape = _make_gen(
            self.root / "shape",
            stores={
                "user-policies.json": json.dumps([SECRET]).encode(),
                "user-watchlist.json": b"{}",
                "user-feedback.json": b"{}",
                "rejections.json": b"{}",
            },
        )
        rc, _, err = _run(str(bad_shape))
        self.assertEqual(rc, 1)
        self.assertNotIn(SECRET, err)

        bad_db = _make_gen(self.root / "corrupt_db")
        raw = bytearray((bad_db / "media.db").read_bytes())
        raw[100:200] = b"\xff" * 100
        (bad_db / "media.db").write_bytes(raw)
        self.assertEqual(_run(str(bad_db))[0], 1)

        bad_schema = _make_gen(self.root / "schema")
        data = json.loads((bad_schema / vb.MANIFEST).read_text(encoding="utf-8"))
        data["media"] = 1
        (bad_schema / vb.MANIFEST).write_text(json.dumps(data), encoding="utf-8")
        self.assertEqual(_run(str(bad_schema))[0], 1)

    def test_invalid_generation_version_and_pathological_json(self) -> None:
        bad_gens = [
            ("canary_text", CANARY_GEN),
            ("uppercase", "550E8400-E29B-41D4-A716-446655440000"),
            ("bad_uuid_ver", "550e8400-e29b-01d4-a716-446655440000"),
            ("nil_uuid", "00000000-0000-0000-0000-000000000000"),
        ]
        for label, bad_gen in bad_gens:
            gen = _make_gen(self.root / label, gen=bad_gen)
            rc, out, err = _run(str(gen))
            self.assertEqual(rc, 1, label)
            self.assertEqual(out, "")
            self.assertTrue(err.startswith("FAILED "), err)
            self.assertNotIn("Traceback", err)
            self.assertNotIn(CANARY_GEN, err)
            self.assertNotIn(CANARY_GEN, out)

        extra_key = _make_gen(self.root / "extra_key")
        data = json.loads((extra_key / vb.MANIFEST).read_text(encoding="utf-8"))
        data[CANARY_KEY] = SECRET
        data["version"] = 2
        (extra_key / vb.MANIFEST).write_text(json.dumps(data), encoding="utf-8")
        rc, _, err = _run(str(extra_key))
        self.assertEqual(rc, 1)
        self.assertNotIn(CANARY_KEY, err)
        self.assertNotIn(SECRET, err)
        self.assertNotIn("Traceback", err)

        dup_manifest = _make_gen(self.root / "dup_manifest")
        raw_manifest = (dup_manifest / vb.MANIFEST).read_text(encoding="utf-8")
        raw_dup = (
            raw_manifest.rstrip().removesuffix("}")
            + f', "media": false, "{CANARY_KEY}": 1, "{CANARY_KEY}": 2}}'
        )
        (dup_manifest / vb.MANIFEST).write_text(raw_dup, encoding="utf-8")
        rc, _, err = _run(str(dup_manifest))
        self.assertEqual(rc, 1)
        self.assertIn("duplicate", err)
        self.assertNotIn(CANARY_KEY, err)
        self.assertNotIn("Traceback", err)

        dup_store = (
            f'{{"{SECRET}": {{"kid": true}}, "{SECRET}": {{"kid": false}}}}'
        ).encode()
        dup_gen = _make_gen(
            self.root / "dup_store",
            stores={
                "user-policies.json": dup_store,
                "user-watchlist.json": b"{}",
                "user-feedback.json": b"{}",
                "rejections.json": b"{}",
            },
        )
        rc, _, err = _run(str(dup_gen))
        self.assertEqual(rc, 1)
        self.assertIn("duplicate", err)
        self.assertNotIn(SECRET, err)
        self.assertNotIn("Traceback", err)

        nan_store = f'{{"{SECRET}": NaN}}'.encode()
        nan_gen = _make_gen(
            self.root / "nan_store",
            stores={
                "user-policies.json": b"{}",
                "user-watchlist.json": nan_store,
                "user-feedback.json": b"{}",
                "rejections.json": b"{}",
            },
        )
        rc, _, err = _run(str(nan_gen))
        self.assertEqual(rc, 1)
        self.assertNotIn(SECRET, err)
        self.assertNotIn("Traceback", err)

        deep_manifest = _make_gen(self.root / "deep_manifest")
        deep_payload = '{"a":' * 2000 + "1" + "}" * 2000
        (deep_manifest / vb.MANIFEST).write_text(deep_payload, encoding="utf-8")
        rc, _, err = _run(str(deep_manifest))
        self.assertEqual(rc, 1)
        self.assertTrue(err.startswith("FAILED "), err)
        self.assertNotIn("Traceback", err)

        deep_store = ("{" + f'"{SECRET}": ' + "[" * 2000 + "]" * 2000 + "}").encode()
        deep_gen = _make_gen(
            self.root / "deep_store",
            stores={
                "user-policies.json": b"{}",
                "user-watchlist.json": b"{}",
                "user-feedback.json": deep_store,
                "rejections.json": b"{}",
            },
        )
        rc, _, err = _run(str(deep_gen))
        self.assertEqual(rc, 1)
        self.assertTrue(err.startswith("FAILED "), err)
        self.assertNotIn(SECRET, err)
        self.assertNotIn("Traceback", err)

    def test_mixed_swapped_and_live_db(self) -> None:
        a = _make_gen(self.root / "a", gen="11111111-1111-4111-8111-111111111111")
        b = _make_gen(self.root / "b", gen="22222222-2222-4222-8222-222222222222")
        (a / "media.db").write_bytes((b / "media.db").read_bytes())
        rc, _, err = _run(str(a))
        self.assertEqual(rc, 1)
        self.assertIn("mixed generation", err)

        swap = _make_gen(self.root / "swap")
        (swap / "media.db").write_bytes((swap / "exchange.db").read_bytes())
        rc, _, err = _run(str(swap))
        self.assertEqual(rc, 1)
        self.assertIn("role", err)

        live = _make_gen(self.root / "live")
        _sql(
            live / "server.db",
            (
                "UPDATE server_state SET value = "
                '\'{"media":true,"exchange":true,"json_sha256":null}\' '
                "WHERE key = 'gateway_recovery_v1'",
                (),
            ),
        )
        self.assertEqual(_run(str(live))[0], 1)

    def test_symlinks_rejected_and_symlinked_parent_allowed(self) -> None:
        parent_real = self.root / "real-parent"
        gen = _make_gen(parent_real)
        parent_link = self.root / "link-parent"
        os.symlink(parent_real, parent_link)
        staged = parent_link / "staged-via-parent-link"
        rc, _, err = _run(str(parent_link / gen.name), "--stage", str(staged))
        self.assertEqual(rc, 0, err)
        self.assertTrue((parent_real / "staged-via-parent-link").is_dir())

        link_dir = self.root / "link-gen"
        os.symlink(gen, link_dir)
        self.assertEqual(_run(f"{link_dir}{os.sep}")[0], 1)
        self.assertEqual(_run(str(link_dir))[0], 1)

        gf = _make_gen(self.root / "file-link")
        target = self.root / "outside.json"
        target.write_bytes((gf / "user-policies.json").read_bytes())
        (gf / "user-policies.json").unlink()
        os.symlink(target, gf / "user-policies.json")
        self.assertEqual(_run(str(gf))[0], 1)

        g_extra_link = _make_gen(self.root / "extra-link")
        os.symlink(target, g_extra_link / CANARY_STRAY)
        rc, _, err = _run(str(g_extra_link))
        self.assertEqual(rc, 1)
        self.assertNotIn(CANARY_STRAY, err)

    def test_staging_refusals_race_alias_and_cleanup(self) -> None:
        gen = _make_gen(self.root / "src")
        empty = self.root / "existing-empty"
        empty.mkdir()
        self.assertEqual(_run(str(gen), "--stage", str(empty))[0], 1)
        self.assertEqual(list(empty.iterdir()), [])

        dangling = self.root / "dangling"
        os.symlink(self.root / "nowhere", dangling)
        self.assertEqual(_run(str(gen), "--stage", str(dangling))[0], 1)
        self.assertTrue(os.path.islink(dangling))

        self.assertEqual(_run(str(gen), "--stage", str(gen / "nested"))[0], 1)

        alias_src = self.root / "alias-src"
        os.symlink(gen, alias_src)
        self.assertEqual(_run(str(gen), "--stage", str(alias_src / "nested"))[0], 1)
        self.assertEqual(_run(str(gen), "--stage", str(alias_src))[0], 1)
        self.assertTrue(os.path.islink(alias_src))

        race_dest = self.root / "raced-empty"
        created_stat: list[os.stat_result] = []
        orig_sync = vb._sync_dir

        def inject_concurrent_dir(path: Path) -> None:
            orig_sync(path)
            if ".stage-" in path.name and not race_dest.exists():
                race_dest.mkdir(mode=0o700)
                created_stat.append(os.stat(race_dest))

        with mock.patch.object(vb, "_sync_dir", side_effect=inject_concurrent_dir):
            rc, _, err = _run(str(gen), "--stage", str(race_dest))
        self.assertEqual(rc, 1)
        self.assertTrue(err.startswith("FAILED "), err)
        self.assertEqual(len(created_stat), 1)
        after_stat = os.stat(race_dest)
        self.assertEqual(
            (after_stat.st_dev, after_stat.st_ino),
            (created_stat[0].st_dev, created_stat[0].st_ino),
        )
        self.assertEqual(list(race_dest.iterdir()), [])
        self.assertEqual(
            [p.name for p in self.root.iterdir() if ".stage-" in p.name], []
        )

        (gen / "rejections.json").write_bytes(b"{")
        stage_dir = self.root / "never"
        self.assertEqual(_run(str(gen), "--stage", str(stage_dir))[0], 1)
        self.assertFalse(os.path.lexists(stage_dir))
        self.assertEqual(
            [p.name for p in self.root.iterdir() if ".stage-" in p.name], []
        )


if __name__ == "__main__":
    unittest.main()
