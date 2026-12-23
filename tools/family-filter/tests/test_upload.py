"""upload.py against a loopback stand-in. Nothing here talks to a real server."""
import contextlib
import io
import json
import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest import mock

import helpers  # noqa: F401
import upload

DOC = {"media_kind": "movie", "media_id": 12, "analyzer_version": "0.1.0", "duration_ms": 60000,
       "analysis_secs": 1.5, "checked": ["language"], "marks": [{"category": "language", "level": 2, "start_ms": 1000, "end_ms": 2000,
                                        "action": "mute", "confidence": 0.9, "detector": "subs-lexicon"}]}


class Handler(BaseHTTPRequestHandler):
    def do_PUT(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.seen.append((self.path, dict(self.headers), body))
        status, payload = self.server.reply
        data = json.dumps(payload).encode()
        self.send_response(status)
        if status in (301, 302, 307):
            self.send_header("Location", "http://127.0.0.1:1/elsewhere")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


class UploadTest(unittest.TestCase):
    def setUp(self):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.seen = []
        self.server.reply = (200, {"ok": True, "replaced": 4})
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()

    def test_bearer_put_has_no_cookie_and_no_origin(self):
        out = upload.upload(self.base, DOC, token="tok-fixture")
        self.assertEqual(out, {"ok": True, "replaced": 4})
        path, headers, body = self.server.seen[0]
        self.assertEqual(path, "/api/media/content-marks")
        self.assertEqual(headers["Authorization"], "Bearer tok-fixture")
        self.assertNotIn("Cookie", headers)
        self.assertNotIn("Origin", headers)
        self.assertEqual(headers["Content-Type"], "application/json")
        self.assertEqual(json.loads(body), DOC)

    def test_cookie_put_sends_same_host_origin(self):
        upload.upload(self.base + "/", DOC, session="sess-fixture")
        _, headers, _ = self.server.seen[0]
        self.assertEqual(headers["Cookie"], "eex.session=sess-fixture")
        self.assertEqual(headers["Origin"], self.base)
        self.assertNotIn("Authorization", headers)

    def test_errors_are_explained_and_redirects_not_followed(self):
        for status, needle in ((401, "401"), (403, "administrator"), (404, "404"), (302, "302")):
            self.server.reply = (status, {"error": "x"})
            with self.assertRaises(upload.UploadError) as cm:
                upload.upload(self.base, DOC, token="t")
            self.assertIn(needle, str(cm.exception))
        self.server.reply = (200, {"ok": False})
        with self.assertRaises(upload.UploadError):
            upload.upload(self.base, DOC, token="t")

    def test_refusals_before_anything_is_sent(self):
        cases = [
            dict(server="", token="t"),                                   # no default server
            dict(server="http://media.example", token="t"),               # credential over plain http
            dict(server=self.base),                                       # no credential
            dict(server=self.base, token="t", session="s"),               # both
            dict(server="ftp://x", token="t"),
        ]
        for kw in cases:
            server = kw.pop("server")
            with self.assertRaises(upload.UploadError):
                upload.upload(server, DOC, **kw)
        bad = dict(DOC, marks=[dict(DOC["marks"][0], start_ms=5, end_ms=5)])
        with self.assertRaises(upload.UploadError):
            upload.upload(self.base, bad, token="t")
        self.assertEqual(self.server.seen, [])

    def test_cli_reads_credentials_from_environment_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = os.path.join(tmp, "marks.json")
            with open(p, "w", encoding="utf-8") as f:
                json.dump(DOC, f)
            out, err = io.StringIO(), io.StringIO()
            env = {"FAMILY_FILTER_SERVER": self.base, "FAMILY_FILTER_TOKEN": "tok-fixture"}
            with mock.patch.dict(os.environ, env, clear=False), \
                    contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                os.environ.pop("FAMILY_FILTER_SESSION", None)
                self.assertEqual(upload.main([p, "--dry-run"]), 0)
                self.assertEqual(self.server.seen, [])
                self.assertNotIn("tok-fixture", out.getvalue())
                self.assertEqual(upload.main([p]), 0)
            self.assertEqual(len(self.server.seen), 1)
            self.assertIn("replaced 4", out.getvalue())
            with mock.patch.dict(os.environ, {}, clear=False), contextlib.redirect_stderr(err):
                for k in ("FAMILY_FILTER_SERVER", "FAMILY_FILTER_TOKEN", "FAMILY_FILTER_SESSION"):
                    os.environ.pop(k, None)
                self.assertEqual(upload.main([p]), 1)


if __name__ == "__main__":
    unittest.main()
