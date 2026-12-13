"""Run the playback check as it runs inside the gateway, against loopback services."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "playback-probe.py"
SESSION = "/api/transcode/session/sample/"
QUERY = "?t=fixture-only"
STOP = SESSION + "stop" + QUERY
GRANT = "/api/media/playback/movie/7"


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.requests.append((self.command, self.path, self.headers.get("Authorization"), body))
        result = self.server.responses.get(self.path)
        if isinstance(result, int) or result is None:
            self.send_response(result or 404)
            self.end_headers()
            return
        data = result if isinstance(result, bytes) else json.dumps(result).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_POST = do_GET

    def log_message(self, *args):
        pass


class PlaybackProbeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        cls.addClassCleanup(cls.server.server_close)
        cls.addClassCleanup(cls.server.shutdown)
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.origin = f"http://127.0.0.1:{cls.server.server_port}"
        with tempfile.TemporaryDirectory() as tmp:
            # Real sample, synthetic content. Test both Apple fMP4 and ordinary TS.
            dest = Path(tmp)
            for fmt in ("mpegts", "fmp4"):
                subprocess.run([
                    "ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i",
                    "color=size=64x64:duration=1:rate=10", "-c:v", "libx264", "-threads", "1",
                    "-f", "hls", "-hls_segment_type", fmt, f"{fmt}.m3u8",
                ], cwd=tmp, check=True)
            cls.ts = (dest / "mpegts0.ts").read_bytes()
            cls.init = (dest / "init.mp4").read_bytes()
            cls.m4s = (dest / "fmp40.m4s").read_bytes()

    def setUp(self):
        self.server.requests = []
        self.routes = self.server.responses = {
            "/api/health": {"ok": True},
            "/api/limits": {"mediaEnabled": True, "iptvEnabled": True, "useLocalRecommender": True},
            "/media/health": {"service": "media-core", "ok": True, "schema": 5, "expected_schema": 5},
            "/tc/health": {"service": "transcoder", "ok": True, "active": 0, "max_total": 2},
            "/live/healthz": b"ok",
            "/rec/health": {"ok": True},
            GRANT: {"delivery": "hls", "sessionId": "sample",
                    "url": SESSION + "index.m3u8" + QUERY, "stopUrl": STOP},
            SESSION + "index.m3u8" + QUERY: b"#EXTM3U\n#EXTINF:1,\nseg_00000.ts?t=fixture-only\n",
            SESSION + "seg_00000.ts" + QUERY: self.ts,
            STOP: {"ok": True},
        }
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.config = Path(directory.name) / "probe.json"
        self.config.write_text(json.dumps({"movie_id": 7, "device_token": "offline-sentinel"}))
        self.config.chmod(0o600)

    def probe(self, *, deep=False, ok=True):
        self.server.requests.clear()
        env = {
            "PATH": os.environ["PATH"], "PORT": str(self.server.server_port),
            "MEDIA_CORE_URL": self.origin + "/media", "MEDIA_TRANSCODER_URL": self.origin + "/tc",
            "IPTV_SERVICE_URL": self.origin + "/live", "RECOMMENDER_URL": self.origin + "/rec",
        }
        args = ["--frame", str(self.config)] if deep else []
        result = subprocess.run([sys.executable, "-I", "-", *args], input=SCRIPT.read_bytes(),
                                capture_output=True, env=env, timeout=20)
        output = (result.stdout + result.stderr).decode()
        self.assertNotIn("offline-sentinel", output)
        self.assertNotIn("fixture-only", output)
        self.assertNotIn(self.origin, output)
        self.assertNotIn("Traceback", output)
        self.assertEqual(result.returncode, 0 if ok else 1, output)
        return output

    @property
    def paths(self):
        return [path for _, path, _, _ in self.server.requests]

    def test_default_only_checks_enabled_services(self):
        self.assertIn("dependencies", self.probe())
        self.assertEqual(set(self.paths), {"/api/health", "/api/limits", "/media/health",
                                          "/tc/health", "/live/healthz", "/rec/health"})
        self.routes["/api/limits"] = dict.fromkeys(self.routes["/api/limits"], False)
        self.probe()
        self.assertEqual(self.paths, ["/api/health", "/api/limits"])

    def test_liveness_alone_is_insufficient(self):
        for path, bad, stage in [
            ("/api/health", {"ok": False}, "gateway"),
            ("/api/limits", {}, "limits"),
            ("/live/healthz", 504, "iptv"),
            ("/live/healthz", b"<html>ok</html>", "iptv"),
            ("/rec/health", {"ok": False}, "recommender"),
            ("/tc/health", 302, "transcoder"),
            ("/media/health", {"ok": True, "service": "transcoder"}, "media-core"),
        ]:
            with self.subTest(path=path):
                old, self.routes[path] = self.routes[path], bad
                self.assertIn(stage, self.probe(ok=False))
                self.routes[path] = old

    def test_first_frame_and_cleanup(self):
        self.assertIn("frame", self.probe(deep=True))
        self.assertIn(SESSION + "seg_00000.ts" + QUERY, self.paths)
        self.assertEqual(self.paths[-1], STOP)
        for method, path, auth, body in self.server.requests:
            if path == GRANT:
                self.assertEqual(method, "POST")
                self.assertTrue(json.loads(body)["force_hls"])
                self.assertEqual(auth, "Bearer offline-sentinel")
            else:
                self.assertIsNone(auth)
            if path == STOP:
                self.assertEqual(method, "POST")

    def test_master_playlist_and_fragmented_mp4(self):
        self.routes[SESSION + "index.m3u8" + QUERY] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1500\nvideo.m3u8?t=fixture-only\n"
        self.routes[SESSION + "video.m3u8" + QUERY] = (
            b'#EXTM3U\n#EXT-X-MAP:URI="init.mp4?t=fixture-only"\n#EXTINF:1,\npart.m4s?t=fixture-only\n')
        self.routes[SESSION + "init.mp4" + QUERY] = self.init
        self.routes[SESSION + "part.m4s" + QUERY] = self.m4s
        self.assertIn("frame", self.probe(deep=True))
        self.assertEqual(self.paths[-1], STOP)

    def test_failure_always_stops_a_started_session(self):
        for path, bad in [
            ("index.m3u8", 503), ("seg_00000.ts", b"not a movie"), ("seg_00000.ts", 404),
            ("index.m3u8", b"#EXTM3U\n#EXTINF:1,\nhttp://other.invalid/seg.ts\n"),
            ("index.m3u8", b"#EXTM3U\n#EXTINF:1,\n../other/seg.ts\n"),
            ("index.m3u8", b"#EXTM3U\n#EXTINF:1,\nseg.ts\n"), ("stop", 500),
        ]:
            with self.subTest(path=path, kind=type(bad)):
                key = SESSION + path + QUERY
                old, self.routes[key] = self.routes[key], bad
                self.probe(deep=True, ok=False)
                self.assertEqual(self.paths[-1], STOP)
                self.assertEqual(self.paths.count(STOP), 1)
                self.assertNotIn("/api/transcode/session/other/seg.ts", self.paths)
                self.routes[key] = old

    def test_explicit_probe_never_silently_downgrades(self):
        self.routes[GRANT] = 401
        self.assertIn("grant", self.probe(deep=True, ok=False))
        self.config.chmod(0o644)
        self.assertIn("config", self.probe(deep=True, ok=False))
        self.assertNotIn(GRANT, self.paths)
        self.config.unlink()
        self.assertIn("config", self.probe(deep=True, ok=False))

if __name__ == "__main__":
    unittest.main()
