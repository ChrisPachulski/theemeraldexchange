"""Focused deterministic tests for scripts/recovery_bundle.py using real age CLIs."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import shutil
import sqlite3
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import recovery_bundle as rb
import verify_backup as vb

GEN = "550e8400-e29b-41d4-a716-446655440000"
SEC_CANARY = "SYNTHETIC_SECRET_TOKEN_VALUE_00000000"
HOME_CANARY = "SYNTHETIC_HOUSEHOLD_PROFILE"
KEY_CANARY = "AGE-SECRET-KEY-1SYNTHETICPRIVKEYCANARY00000000"


def _sql(path: Path, *stmts: tuple[str, tuple]) -> None:
    with contextlib.closing(sqlite3.connect(path)) as conn:
        conn.execute("PRAGMA journal_mode=DELETE")
        for sql, params in stmts:
            conn.execute(sql, params)
        conn.commit()


def _make_gw(root: Path, *, media: bool = True, exchange: bool = True) -> Path:
    d = root / "gateway-2026-12-27T03-30-00-000Z"
    d.mkdir(parents=True, mode=0o700)
    raw = {
        "user-policies.json": json.dumps({HOME_CANARY: {"kid": True}}).encode(),
        "user-watchlist.json": json.dumps({HOME_CANARY: {"movie": [{"id": 42}]}}).encode(),
        "user-feedback.json": b"{}\n",
        "rejections.json": b'{"movie":[]}\n',
    }
    inv = {
        "media": media,
        "exchange": exchange,
        "generation": GEN,
        "json_sha256": {k: hashlib.sha256(v).hexdigest() for k, v in raw.items()},
    }
    for k, v in raw.items():
        (d / k).write_bytes(v)
    (d / vb.MANIFEST).write_text(json.dumps(inv), encoding="utf-8")
    _sql(
        d / "server.db",
        (
            "CREATE TABLE server_state (key TEXT PRIMARY KEY, value TEXT NOT NULL, ts TEXT NOT NULL)",
            (),
        ),
        (
            "INSERT INTO server_state VALUES ('gateway_recovery_v1', ?, '2026-12-27T03:30:00Z')",
            (json.dumps(inv),),
        ),
    )
    for role, inc in (("media", media), ("exchange", exchange)):
        if inc:
            _sql(
                d / f"{role}.db",
                (
                    "CREATE TABLE eex_gateway_snapshot (id INTEGER PRIMARY KEY CHECK(id=1), service TEXT NOT NULL, generation TEXT NOT NULL)",
                    (),
                ),
                ("INSERT INTO eex_gateway_snapshot VALUES (1, ?, ?)", (role, GEN)),
            )
    return d


def _make_db(path: Path, role: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    t = rb.ROLE_TABLES[role]
    _sql(
        path,
        (f"CREATE TABLE {t} (id INTEGER PRIMARY KEY, label TEXT NOT NULL)", ()),
        (f"INSERT INTO {t} VALUES (1, ?)", (role,)),
    )
    return path


def _priv(path: Path, text: str, mode: int = 0o600) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    if os.name == "posix":
        os.chmod(path, mode)
    return path


def _make_sec(path: Path, keys: tuple[str, ...] = rb.ESSENTIAL_SECRETS, mode: int = 0o600) -> Path:
    return _priv(
        path,
        "\n".join(["# synthetic", *(f"{k}={SEC_CANARY}_{i:02d}" for i, k in enumerate(keys))])
        + "\n",
        mode,
    )


def _keygen(root: Path, name: str) -> tuple[Path, str]:
    idp = root / f"{name}.agekey"
    subprocess.run(["age-keygen", "-o", str(idp)], capture_output=True, text=True, check=True)
    if os.name == "posix":
        os.chmod(idp, 0o600)
    return idp, subprocess.run(
        ["age-keygen", "-y", str(idp)], capture_output=True, text=True, check=True
    ).stdout.strip()


def _forge(pub: str, members: list[tuple[tarfile.TarInfo, bytes]], out: Path) -> Path:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as tf:
        for ti, data in members:
            ti.size = len(data) if ti.isreg() else 0
            tf.addfile(ti, io.BytesIO(data) if ti.isreg() else None)
    with out.open("wb") as fh:
        subprocess.run(
            ["age", "-e", "-r", pub],
            input=buf.getvalue(),
            stdout=fh,
            stderr=subprocess.PIPE,
            check=True,
        )
    return out


def _run(*args: str) -> tuple[int, str, str]:
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        rc = rb.main(list(args))
    return rc, out.getvalue(), err.getvalue()


def _chmod_tree(root: Path, fmode: int, dmode: int) -> None:
    if root.exists() and os.name == "posix":
        for cur, _, files in os.walk(root, topdown=(dmode == 0o700)):
            if dmode == 0o700:
                os.chmod(cur, dmode)
            for n in files:
                os.chmod(Path(cur) / n, fmode)
            if dmode != 0o700:
                os.chmod(cur, dmode)


class RecoveryBundleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.assertTrue(shutil.which("age") and shutil.which("age-keygen"), "age CLIs required")
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.id_p, self.pub = _keygen(self.root, "primary")

    def _fail(self, *args: str) -> str:
        rc, out, err = _run(*args)
        self.assertEqual((rc, out), (1, ""), err)
        self.assertTrue(
            err.startswith("FAILED ")
            and all(b not in err for b in ("Traceback", SEC_CANARY, HOME_CANARY, KEY_CANARY)),
            err,
        )
        return err

    def _cpack(self, gw: Path, sec: Path, out: Path, *extra: str) -> list[str]:
        return [
            "pack",
            "--gateway",
            str(gw),
            "--secrets",
            str(sec),
            "--absent",
            "env",
            "--absent",
            "iptv-db",
            "--absent",
            "media",
            "--absent",
            "recordings",
            *extra,
            "-r",
            self.pub,
            "-o",
            str(out),
        ]

    def test_1_full_roundtrip_separate_dbs_env_media_and_recordings(self) -> None:
        s = self.root / "full"
        gw, sec = (
            _make_gw(s, media=False, exchange=False),
            _make_sec(s / "secrets.env", rb.ESSENTIAL_SECRETS[:3]),
        )
        env = _priv(
            s / ".env",
            f'SESSION_SECRET={SEC_CANARY}_OVR\nSTREAM_TOKEN_SECRET=\nexport INTERNAL_PRINCIPAL_SECRET={SEC_CANARY}_E1\nRECOMMENDER_EVENT_SECRET="{SEC_CANARY}_E2"\nPORT=8080\n',
        )
        mdb, edb, idb = (
            _make_db(s / "m.db", "media-db"),
            _make_db(s / "e.db", "exchange-db"),
            _make_db(s / "i.db", "iptv-db"),
        )
        ma, mb, rec, blob = (
            s / "movies",
            s / "shows",
            s / "rec",
            (b"EEXMEDIA01234567" * 65536) * 2 + b"TAIL",
        )
        for p, data in (
            (ma / "2026/feature.bin", blob),
            (mb / "ep01.txt", b"ep1\n"),
            (rec / "game.ts", b"dvr\n"),
        ):
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(data)
        for d in (gw, ma, mb, rec):
            _chmod_tree(d, 0o400, 0o500)
            self.addCleanup(_chmod_tree, d, 0o600, 0o700)
        b, r = self.root / "full.age", self.root / "restored-full"
        rc, out, err = _run(
            "pack",
            "--gateway",
            str(gw),
            "--secrets",
            str(sec),
            "--env",
            str(env),
            "--media-db",
            str(mdb),
            "--exchange-db",
            str(edb),
            "--iptv-db",
            str(idb),
            "--media-dir",
            str(ma),
            "--media-dir",
            str(mb),
            "--recordings-dir",
            str(rec),
            "-r",
            self.pub,
            "-o",
            str(b),
        )
        self.assertEqual(rc, 0, err)
        raw = b.read_bytes()
        self.assertTrue(
            SEC_CANARY not in out
            and SEC_CANARY.encode() not in raw
            and HOME_CANARY.encode() not in raw
        )
        rc, vout, verr = _run(
            "verify",
            str(b),
            "-i",
            str(self.id_p),
            "--require-media-db",
            "--require-exchange-db",
            "--require-iptv-db",
        )
        self.assertEqual((rc, "OK verified" in vout), (0, True), verr)
        rc, rout, rerr = _run("restore", str(b), "-i", str(self.id_p), "-o", str(r))
        self.assertEqual(rc, 0, rerr)
        self.assertTrue(
            SEC_CANARY not in rout
            and sorted(p.name for p in (r / "gateway").iterdir())
            == sorted(["server.db", *vb.JSON_FILES])
        )
        for got, exp in (
            (r / "secrets/secrets.env", sec.read_bytes()),
            (r / "config/.env", env.read_bytes()),
            (r / "databases/media.db", mdb.read_bytes()),
            (r / "databases/exchange.db", edb.read_bytes()),
            (r / "databases/iptv.db", idb.read_bytes()),
            (r / "media/000/2026/feature.bin", blob),
            (r / "media/001/ep01.txt", b"ep1\n"),
            (r / "recordings/000/game.ts", b"dvr\n"),
        ):
            self.assertEqual(got.read_bytes(), exp)
        if os.name == "posix":
            self.assertEqual(
                (
                    os.stat(b).st_mode & 0o777,
                    os.stat(r).st_mode & 0o777,
                    os.stat(r / "secrets/secrets.env").st_mode & 0o777,
                ),
                (0o600, 0o700, 0o600),
            )

    def test_2_included_absent_and_env_only_modes(self) -> None:
        s = self.root / "modes"
        gw, sec, env_only = _make_gw(s), _make_sec(s / "secrets.env"), _make_sec(s / ".env")
        b1, b2, r1, r2 = (
            self.root / "s.age",
            self.root / "e.age",
            self.root / "r1",
            self.root / "r2",
        )
        rc, out, err = _run(*self._cpack(gw, sec, b1))
        self.assertEqual((rc, "media-db (inside gateway generation)" in out), (0, True), err)
        self.assertEqual(
            _run(
                "verify",
                str(b1),
                "-i",
                str(self.id_p),
                "--require-media-db",
                "--require-exchange-db",
            )[0],
            0,
        )
        self._fail("verify", str(b1), "-i", str(self.id_p), "--require-iptv-db")
        self.assertEqual(_run("restore", str(b1), "-i", str(self.id_p), "-o", str(r1))[0], 0)
        self.assertTrue((r1 / "gateway/media.db").is_file() and not (r1 / "config").exists())
        self.assertEqual(
            _run(
                "pack",
                "--gateway",
                str(gw),
                "--env",
                str(env_only),
                "--absent",
                "secrets",
                "--absent",
                "iptv-db",
                "--absent",
                "media",
                "--absent",
                "recordings",
                "-r",
                self.pub,
                "-o",
                str(b2),
            )[0],
            0,
        )
        self.assertEqual(_run("restore", str(b2), "-i", str(self.id_p), "-o", str(r2))[0], 0)
        self.assertTrue(
            (r2 / "config/.env").read_bytes() == env_only.read_bytes()
            and not (r2 / "secrets").exists()
        )

    def test_3_missing_conflicts_and_no_overwrite(self) -> None:
        s = self.root / "conf"
        gwf, gwe = _make_gw(s / "f"), _make_gw(s / "e", media=False, exchange=False)
        sec, env, mdb, mdir = (
            _make_sec(s / "secrets.env"),
            _priv(s / ".env", "P=1\n"),
            _make_db(s / "m.db", "media-db"),
            s / "media",
        )
        (mdir / "sub").mkdir(parents=True)
        (mdir / "a.bin").write_bytes(b"a")
        (mdir / "sub" / "b.bin").write_bytes(b"b")
        for bad in (
            [
                "pack",
                "--gateway",
                str(gwf),
                "--secrets",
                str(sec),
                "-r",
                self.pub,
                "-o",
                str(self.root / "m1.age"),
            ],
            [
                "pack",
                "--gateway",
                str(gwf),
                "--absent",
                "secrets",
                "--absent",
                "env",
                "--absent",
                "iptv-db",
                "--absent",
                "media",
                "--absent",
                "recordings",
                "-r",
                self.pub,
                "-o",
                str(self.root / "m2.age"),
            ],
            self._cpack(gwe, sec, self.root / "m3.age", "--absent", "exchange-db"),
            self._cpack(gwf, sec, self.root / "c1.age", "--media-db", str(mdb)),
            self._cpack(gwf, sec, self.root / "c2.age", "--absent", "media-db"),
            self._cpack(gwf, sec, self.root / "c3.age", "--env", str(env)),
            [
                "pack",
                "--gateway",
                str(gwf),
                "--secrets",
                str(sec),
                "--absent",
                "env",
                "--absent",
                "iptv-db",
                "--media-dir",
                str(mdir),
                "--recordings-dir",
                str(mdir / "sub"),
                "-r",
                self.pub,
                "-o",
                str(self.root / "ov.age"),
            ],
        ):
            self._fail(*bad)
        ex, b, ex_dir, dang = (
            self.root / "ex.age",
            self.root / "ok.age",
            self.root / "exd",
            self.root / "dang",
        )
        ex.write_bytes(b"keep")
        self._fail(*self._cpack(gwf, sec, ex))
        self.assertEqual(ex.read_bytes(), b"keep")
        self.assertEqual(_run(*self._cpack(gwf, sec, b))[0], 0)
        ex_dir.mkdir()
        os.symlink(self.root / "missing", dang)
        self._fail("restore", str(b), "-i", str(self.id_p), "-o", str(ex_dir))
        self._fail("restore", str(b), "-i", str(self.id_p), "-o", str(dang))

    def test_4_secrets_and_permissions_refusals(self) -> None:
        s, gw = self.root / "sec", _make_gw(self.root / "sec")
        if os.name == "posix":
            for m in (0o644, 0o640, 0o700):
                self._fail(
                    *self._cpack(
                        gw, _make_sec(s / f"s{m:o}.env", mode=m), self.root / f"p{m:o}.age"
                    )
                )
            self._fail(
                "pack",
                "--gateway",
                str(gw),
                "--secrets",
                str(_make_sec(s / "g.env")),
                "--env",
                str(_priv(s / "bad.env", "P=1\n", 0o644)),
                "--absent",
                "iptv-db",
                "--absent",
                "media",
                "--absent",
                "recordings",
                "-r",
                self.pub,
                "-o",
                str(self.root / "pe.age"),
            )
        for lbl, txt in (
            ("empty", ""),
            ("blank", "# c\nSESSION_SECRET=\n"),
            ("bad", f"SESSION_SECRET={SEC_CANARY}\nNOEQ_{SEC_CANARY}\n"),
            ("short", "\n".join(f"{k}=x{i}" for i, k in enumerate(rb.ESSENTIAL_SECRETS)) + "\n"),
            ("same", "\n".join(f"{k}={SEC_CANARY}_SAME" for k in rb.ESSENTIAL_SECRETS) + "\n"),
            (
                "dup",
                "\n".join(f"{k}={SEC_CANARY}_{i:02d}" for i, k in enumerate(rb.ESSENTIAL_SECRETS))
                + f"\nSESSION_SECRET={SEC_CANARY}_99\n",
            ),
            (
                "var",
                "\n".join(
                    f"{k}={'${SESSION_SECRET_PLACEHOLDER_000000}' if i == 0 else f'{SEC_CANARY}_{i:02d}'}"
                    for i, k in enumerate(rb.ESSENTIAL_SECRETS)
                )
                + "\n",
            ),
            (
                "dollar",
                "\n".join(
                    f"{k}={'$SESSION_SECRET_UNRESOLVED_000000000' if i == 0 else f'{SEC_CANARY}_{i:02d}'}"
                    for i, k in enumerate(rb.ESSENTIAL_SECRETS)
                )
                + "\n",
            ),
            (
                "tmpl",
                "\n".join(
                    f"{k}={'{{SESSION_SECRET_TEMPLATE_00000000}}' if i == 0 else f'{SEC_CANARY}_{i:02d}'}"
                    for i, k in enumerate(rb.ESSENTIAL_SECRETS)
                )
                + "\n",
            ),
        ):
            self._fail(*self._cpack(gw, _priv(s / f"{lbl}.env", txt), self.root / f"{lbl}.age"))
        self.assertIn(
            "RECOMMENDER_EVENT_SECRET",
            self._fail(
                *self._cpack(
                    gw, _make_sec(s / "part.env", rb.ESSENTIAL_SECRETS[:-1]), self.root / "part.age"
                )
            ),
        )
        b = self.root / "idchk.age"
        self.assertEqual(_run(*self._cpack(gw, _make_sec(s / "ok.env"), b))[0], 0)
        bad_id = _priv(self.root / "bad.agekey", f"{KEY_CANARY}\n")
        self._fail("verify", str(b), "-i", str(bad_id))
        if os.name == "posix":
            self._fail(
                "verify",
                str(b),
                "-i",
                str(
                    _priv(self.root / "loose.agekey", self.id_p.read_text(encoding="utf-8"), 0o644)
                ),
            )

    def test_5_sqlite_wrong_role_corrupt_and_wal_refusals(self) -> None:
        s = self.root / "dbs"
        gw, sec = _make_gw(s, media=False, exchange=False), _make_sec(s / "secrets.env")
        mdb, edb, idb = (
            _make_db(s / "m.db", "media-db"),
            _make_db(s / "e.db", "exchange-db"),
            _make_db(s / "i.db", "iptv-db"),
        )
        base = [
            "pack",
            "--gateway",
            str(gw),
            "--secrets",
            str(sec),
            "--absent",
            "env",
            "--absent",
            "media",
            "--absent",
            "recordings",
            "-r",
            self.pub,
        ]
        self._fail(
            *base,
            "--media-db",
            str(idb),
            "--exchange-db",
            str(edb),
            "--absent",
            "iptv-db",
            "-o",
            str(self.root / "swap.age"),
        )
        bad, raw = s / "cor.db", bytearray(idb.read_bytes())
        raw[100:220] = b"\xff" * 120
        bad.write_bytes(raw)
        self._fail(
            *base,
            "--media-db",
            str(mdb),
            "--exchange-db",
            str(edb),
            "--iptv-db",
            str(bad),
            "-o",
            str(self.root / "cor.age"),
        )
        wal = Path(f"{idb}-wal")
        wal.write_bytes(b"wal")
        self._fail(
            *base,
            "--media-db",
            str(mdb),
            "--exchange-db",
            str(edb),
            "--iptv-db",
            str(idb),
            "-o",
            str(self.root / "wal.age"),
        )
        wal.unlink()

    def test_6_links_and_special_file_refusals(self) -> None:
        s, gw, sec = (
            self.root / "lnk",
            _make_gw(self.root / "lnk"),
            _make_sec(self.root / "lnk/real.env"),
        )
        os.symlink(sec, s / "link.env")
        self._fail(*self._cpack(gw, s / "link.env", self.root / "ls.age"))
        mdir, rdir = s / "mdir", s / "rdir"
        mdir.mkdir()
        os.symlink(sec, mdir / "x.bin")
        self._fail(
            "pack",
            "--gateway",
            str(gw),
            "--secrets",
            str(sec),
            "--absent",
            "env",
            "--absent",
            "iptv-db",
            "--media-dir",
            str(mdir),
            "--absent",
            "recordings",
            "-r",
            self.pub,
            "-o",
            str(self.root / "lm.age"),
        )
        if hasattr(os, "mkfifo"):
            rdir.mkdir()
            os.mkfifo(rdir / "pipe.ts")
            self._fail(
                "pack",
                "--gateway",
                str(gw),
                "--secrets",
                str(sec),
                "--absent",
                "env",
                "--absent",
                "iptv-db",
                "--absent",
                "media",
                "--recordings-dir",
                str(rdir),
                "-r",
                self.pub,
                "-o",
                str(self.root / "fifo.age"),
            )
        b, lb, lid = self.root / "real.age", self.root / "lb.age", self.root / "lid.agekey"
        self.assertEqual(_run(*self._cpack(gw, sec, b))[0], 0)
        os.symlink(b, lb)
        os.symlink(self.id_p, lid)
        self._fail("verify", str(lb), "-i", str(self.id_p))
        self._fail("verify", str(b), "-i", str(lid))

    def test_7_wrong_key_corrupt_truncated_and_trailing(self) -> None:
        s, b = self.root / "cry", self.root / "good.age"
        self.assertEqual(_run(*self._cpack(_make_gw(s), _make_sec(s / "secrets.env"), b))[0], 0)
        other_id, _ = _keygen(self.root, "wrong")
        raw, mut = b.read_bytes(), bytearray(b.read_bytes())
        mut[-20] ^= 0xFF
        for p, data in (
            (self.root / "c.age", mut),
            (self.root / "t.age", raw[:-32]),
            (self.root / "tr.age", raw + b"TRAILING"),
        ):
            p.write_bytes(data)
        for lbl, bp, idp in (
            ("wrong", b, other_id),
            ("corrupt", self.root / "c.age", self.id_p),
            ("trunc", self.root / "t.age", self.id_p),
            ("trail", self.root / "tr.age", self.id_p),
        ):
            dest = self.root / f"d-{lbl}"
            self._fail("restore", str(bp), "-i", str(idp), "-o", str(dest))
            self.assertFalse(os.path.lexists(dest), lbl)
        self.assertEqual([p.name for p in self.root.iterdir() if ".eex-" in p.name], [])

    def test_8_forged_paths_links_and_duplicates(self) -> None:
        sym, lnk = tarfile.TarInfo("secrets/secrets.env"), tarfile.TarInfo("secrets/secrets.env")
        sym.type, sym.linkname, lnk.type, lnk.linkname = (
            tarfile.SYMTYPE,
            "/etc/passwd",
            tarfile.LNKTYPE,
            "gateway/server.db",
        )
        cases = {
            "trav": [(tarfile.TarInfo("../x"), b"x")],
            "abs": [(tarfile.TarInfo("/etc/passwd"), b"x")],
            "sym": [(sym, b"")],
            "lnk": [(lnk, b"")],
            "dup": [
                (tarfile.TarInfo("secrets/secrets.env"), b"A=1\n"),
                (tarfile.TarInfo("secrets/secrets.env"), b"A=2\n"),
            ],
            "stray": [(tarfile.TarInfo("bad/x"), b"x")],
            "after": [
                (tarfile.TarInfo(rb.BUNDLE_MANIFEST), b"{}"),
                (tarfile.TarInfo("secrets/secrets.env"), b"A=1\n"),
            ],
            "noman": [(tarfile.TarInfo("secrets/secrets.env"), b"A=1\n")],
        }
        for name, members in cases.items():
            dest = self.root / f"o-{name}"
            self._fail(
                "restore",
                str(_forge(self.pub, members, self.root / f"f-{name}.age")),
                "-i",
                str(self.id_p),
                "-o",
                str(dest),
            )
            self.assertFalse(os.path.lexists(dest), name)

    def test_9_late_destination_collision_empty_roots_and_changed_media(self) -> None:
        s, b = self.root / "race", self.root / "race.age"
        gw, sec = _make_gw(s), _make_sec(s / "secrets.env")
        self.assertEqual(_run(*self._cpack(gw, sec, b))[0], 0)
        dest, orig, created = self.root / "raced", rb._sync_tree, []

        def inject(path: Path) -> None:
            orig(path)
            if not dest.exists():
                dest.mkdir(mode=0o700)
                created.append(os.stat(dest))

        with mock.patch.object(rb, "_sync_tree", side_effect=inject):
            self._fail("restore", str(b), "-i", str(self.id_p), "-o", str(dest))
        after = os.stat(dest)
        self.assertEqual(
            (len(created), after.st_dev, after.st_ino, list(dest.iterdir())),
            (1, created[0].st_dev, created[0].st_ino, []),
        )
        self.assertEqual([p.name for p in self.root.iterdir() if ".eex-" in p.name], [])

        # Empty, all-zero, and multi-root empty media/DVR rejections on pack.
        good_m, empty_m, zero_m = s / "m-good", s / "m-empty", s / "m-zero"
        good_m.mkdir()
        empty_m.mkdir()
        zero_m.mkdir()
        (good_m / "clip.bin").write_bytes(b"media")
        (zero_m / "empty.bin").write_bytes(b"")
        for idx, extra in enumerate(
            (
                ["--media-dir", str(empty_m), "--absent", "recordings"],
                ["--media-dir", str(zero_m), "--absent", "recordings"],
                ["--media-dir", str(good_m), "--media-dir", str(empty_m), "--absent", "recordings"],
                ["--absent", "media", "--recordings-dir", str(zero_m)],
            )
        ):
            self._fail(
                "pack",
                "--gateway",
                str(gw),
                "--secrets",
                str(sec),
                "--absent",
                "env",
                "--absent",
                "iptv-db",
                *extra,
                "-r",
                self.pub,
                "-o",
                str(self.root / f"em-{idx}.age"),
            )

        # Forged bundle with second declared media root missing non-empty files rejected on verify and restore.
        gw_inv = json.loads((gw / vb.MANIFEST).read_text(encoding="utf-8"))
        for tag, extra_m in (("missing", []), ("zero", [("media/001/z.bin", b"")])):
            members = [
                (tarfile.TarInfo(f"gateway/{p.name}"), p.read_bytes()) for p in sorted(gw.iterdir())
            ]
            members.extend(
                [
                    (tarfile.TarInfo("secrets/secrets.env"), sec.read_bytes()),
                    (tarfile.TarInfo("media/000/a.bin"), b"data"),
                    *((tarfile.TarInfo(n), d) for n, d in extra_m),
                ]
            )
            files_inv = {
                ti.name: {"sha256": hashlib.sha256(d).hexdigest(), "size": len(d)}
                for ti, d in members
            }
            man = {
                "format": rb.BUNDLE_FORMAT,
                "created_at": "2026-12-27T00:00:00Z",
                "gateway_generation": GEN,
                "gateway_manifest": gw_inv,
                "roles": {
                    "gateway": "included",
                    "secrets": "included",
                    "env": "absent",
                    "media-db": "in_gateway",
                    "exchange-db": "in_gateway",
                    "iptv-db": "absent",
                    "media": "included",
                    "recordings": "absent",
                },
                "media_roots": ["m0", "m1"],
                "recordings_roots": [],
                "files": files_inv,
            }
            members.append((tarfile.TarInfo(rb.BUNDLE_MANIFEST), json.dumps(man).encode()))
            fb, out_r = (
                _forge(self.pub, members, self.root / f"forged-root-{tag}.age"),
                self.root / f"out-root-{tag}",
            )
            self._fail("verify", str(fb), "-i", str(self.id_p))
            self._fail("restore", str(fb), "-i", str(self.id_p), "-o", str(out_r))
            self.assertFalse(os.path.lexists(out_r), tag)

        # Changed media file during pack (mtime_ns change detected via post-read fstat).
        orig_add = tarfile.TarFile.addfile

        def mutate_media(
            tf_self: tarfile.TarFile, tarinfo: tarfile.TarInfo, fileobj: object = None
        ) -> None:
            orig_add(tf_self, tarinfo, fileobj)  # type: ignore[arg-type]
            if tarinfo.name == "media/000/clip.bin":
                st_cur = os.stat(good_m / "clip.bin")
                os.utime(
                    good_m / "clip.bin", ns=(st_cur.st_atime_ns, st_cur.st_mtime_ns + 1_000_000_000)
                )

        mut_out = self.root / "mutated.age"
        with mock.patch.object(tarfile.TarFile, "addfile", mutate_media):
            self._fail(
                "pack",
                "--gateway",
                str(gw),
                "--secrets",
                str(sec),
                "--absent",
                "env",
                "--absent",
                "iptv-db",
                "--media-dir",
                str(good_m),
                "--absent",
                "recordings",
                "-r",
                self.pub,
                "-o",
                str(mut_out),
            )
        self.assertFalse(os.path.lexists(mut_out))


if __name__ == "__main__":
    unittest.main()
