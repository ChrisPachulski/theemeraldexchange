"""One bounded check, run inside the gateway container by nas-docker-watchdog.sh.

Use fresh connections to exercise service DNS. With --frame [config-file],
also exercise a private test clip through the ordinary member playback API.
Print only fixed stage names. URLs, session IDs, response bodies and exceptions
can contain identity or credentials.
"""
from contextlib import contextmanager
from http.client import HTTPConnection, HTTPSConnection
import json
import os
import re
import signal
import stat
import subprocess
import sys
from urllib.parse import parse_qs, urljoin, urlsplit


class Failed(Exception):
    """The only error whose (constant) message is safe to report."""


@contextmanager
def stage(name):
    try:
        yield
    except Failed:
        raise
    except Exception:
        raise Failed(name) from None


def require(ok):
    if not ok:
        raise ValueError()


def fetch(url, *, body=None, token=None, timeout=3, limit=1024 * 1024):
    parts = urlsplit(url)
    require(parts.hostname and parts.username is None and not parts.fragment)
    connection = {"http": HTTPConnection, "https": HTTPSConnection}[parts.scheme]
    client = connection(parts.hostname, parts.port, timeout=timeout)
    headers = {"Accept-Encoding": "identity"}
    if token is not None:
        headers["Authorization"] = "Bearer " + token
    if body is not None:
        headers["Content-Type"] = "application/json"
    try:
        path = parts.path + ("?" + parts.query if parts.query else "")
        client.request("GET" if body is None else "POST", path, body, headers)
        response = client.getresponse()
        require(response.status == 200)
        length = response.length
        require(length is None or length <= limit)
        data = response.read(limit + 1)
        require(0 < len(data) <= limit and (length is None or length == len(data)))
        return data
    finally:
        client.close()


def dependencies(gateway):
    with stage("gateway"):
        require(json.loads(fetch(gateway + "/api/health"))["ok"] is True)
    with stage("limits"):
        flags = json.loads(fetch(gateway + "/api/limits"))
        for key in ("mediaEnabled", "iptvEnabled", "useLocalRecommender"):
            require(type(flags[key]) is bool)

    def service(key, default):
        return (os.environ.get(key) or default).rstrip("/")

    if flags["mediaEnabled"]:
        for name, key, default in [
            ("media-core", "MEDIA_CORE_URL", "http://media-core:8002"),
            ("transcoder", "MEDIA_TRANSCODER_URL", "http://transcoder:8003"),
        ]:
            with stage(name):
                health = json.loads(fetch(service(key, default) + "/health"))
                require(health["ok"] is True and health["service"] == name)
    if flags["iptvEnabled"]:
        with stage("iptv"):
            require(fetch(service("IPTV_SERVICE_URL", "http://iptv:8004") + "/healthz").strip() == b"ok")
    if flags["useLocalRecommender"]:
        with stage("recommender"):
            url = service("RECOMMENDER_URL", "http://recommender:8000")
            require(json.loads(fetch(url + "/health"))["ok"] is True)
    return flags["mediaEnabled"]


def session_url(base, name, prefix):
    # Bind even nested playlist references to this grant. No redirects,
    # other origins, sibling sessions, or unsigned child links.
    url = urljoin(base, name)
    parts = urlsplit(url)
    require((parts.scheme, parts.netloc) == ("http", urlsplit(base).netloc))
    require(parts.path.startswith(prefix))
    require(re.fullmatch(r"[A-Za-z0-9_-]+\.[A-Za-z0-9]+|stop", parts.path[len(prefix):]))
    require(parse_qs(parts.query).get("t"))
    return url


def first_frame(url, prefix):
    with stage("manifest"):
        # Follow a master and the first video variant, at most one hop.
        for _ in range(2):
            lines = fetch(url, timeout=6).decode("utf-8-sig").splitlines()
            require(lines[0] == "#EXTM3U")
            item = next(s.strip() for s in lines if s.strip() and not s.lstrip().startswith("#"))
            child = session_url(url, item, prefix)
            if not urlsplit(child).path.endswith(".m3u8"):
                break
            url = child
        else:
            raise Failed("manifest")
        require(any(s.startswith("#EXTINF:") for s in lines))
        fragmented = urlsplit(child).path.endswith(".m4s")
        require(fragmented or urlsplit(child).path.endswith(".ts"))
        init = b""
        if fragmented:
            tag = next(s for s in lines if s.startswith("#EXT-X-MAP:"))
            match = re.search(r'URI="([^"]+)"', tag)
            require(match)
            init = fetch(session_url(url, match[1], prefix))
    with stage("segment"):
        segment = fetch(child, timeout=8, limit=16 * 1024 * 1024)
    with stage("decode"):
        # Decode one frame offline. No playlist, path or credential reaches FFmpeg.
        output = subprocess.run([
            "ffmpeg", "-nostdin", "-loglevel", "error", "-protocol_whitelist", "pipe",
            "-threads", "1", "-f", "mov" if fragmented else "mpegts", "-i", "pipe:0",
            "-map", "0:v:0", "-frames:v", "1", "-vf", "scale=1:1", "-pix_fmt", "gray",
            "-f", "rawvideo", "pipe:1",
        ], input=init + segment, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
           timeout=6, check=True, env={"PATH": os.environ["PATH"]})
        require(len(output.stdout) == 1)


def playback(gateway, filename, media_enabled):
    with stage("config"):
        require(media_enabled)
        with open(filename, "rb") as f:
            info = os.fstat(f.fileno())
            require(stat.S_ISREG(info.st_mode) and not info.st_mode & 0o077 and info.st_size <= 16384)
            config = json.load(f)
        movie, token = config["movie_id"], config["device_token"]
        require(type(movie) is int and movie > 0)
        require(isinstance(token, str) and token and token.isascii() and token.isprintable())
    with stage("grant"):
        url = f"{gateway}/api/media/playback/movie/{movie}"
        grant = json.loads(fetch(url, body=b'{"force_hls":true}', token=token, timeout=25))
        sid = grant["sessionId"]
        require(re.fullmatch(r"[A-Za-z0-9_:.-]+", sid) and sid not in (".", ".."))
        prefix = "/api/transcode/session/" + sid + "/"
        stop = session_url(gateway, grant["stopUrl"], prefix)
        require(urlsplit(stop).path == prefix + "stop")
    try:
        with stage("manifest"):
            require(grant["delivery"] == "hls")
            playlist = session_url(gateway, grant["url"], prefix)
            require(urlsplit(playlist).path.endswith(".m3u8"))
        first_frame(playlist, prefix)
    finally:
        # Reserve a separate cleanup budget even when the main deadline fired.
        signal.alarm(5)
        with stage("stop"):
            require(json.loads(fetch(stop, body=b"{}"))["ok"] is True)


def deadline(*_):
    raise TimeoutError()


def main():
    signal.signal(signal.SIGALRM, deadline)
    signal.alarm(45)
    try:
        gateway = "http://127.0.0.1:" + str(int(os.environ.get("PORT", "3001")))
        media_enabled = dependencies(gateway)
        if sys.argv[1:]:
            with stage("config"):
                require(sys.argv[1] == "--frame" and len(sys.argv) <= 3)
                filename = sys.argv[2] if len(sys.argv) == 3 else "/app/data/playback-probe.json"
            playback(gateway, filename, media_enabled)
            print("ok: frame")
        else:
            print("ok: dependencies")
        return 0
    except Failed as error:
        print("failed:", error)
        return 1
    except Exception:
        print("failed: probe")
        return 1
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    sys.exit(main())
