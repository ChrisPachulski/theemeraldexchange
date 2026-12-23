"""The phone's side of tests/remote-lab/run.sh (standard library only).

  client.py claim BASE CODE            claim the server, sign out, sign in
                                       again; prints the session cookie
  client.py film  BASE COOKIE N        print N times "seconds from asking for
                                       the film to holding its first second"
  client.py scan  HOST                 print every open TCP port of HOST

BASE is a URL. LAB_CONNECT=<ip> connects there while keeping BASE's name in
the Host header and the TLS handshake, as a phone's MagicDNS would;
LAB_CA=<file> is the lab's certificate authority. LAB_FIRST_SECOND is how many
bytes of the film hold its first second.
"""
import asyncio
import http.client
import json
import os
import socket
import ssl
import sys
import time
from urllib.parse import urlsplit


class Site:
    def __init__(self, base):
        u = urlsplit(base)
        self.base, self.host, self.tls = base, u.hostname, u.scheme == "https"
        self.port = u.port or (443 if self.tls else 80)
        self.netloc = u.netloc
        self.connect_to = os.environ.get("LAB_CONNECT") or self.host

    def open(self):
        conn = http.client.HTTPConnection(self.host, self.port, timeout=30)
        sock = socket.create_connection((self.connect_to, self.port), timeout=30)
        if self.tls:
            ctx = ssl.create_default_context(cafile=os.environ.get("LAB_CA"))
            sock = ctx.wrap_socket(sock, server_hostname=self.host)
        conn.sock = sock
        return conn

    def call(self, method, path, body=None, cookie=None, origin=None):
        conn = self.open()
        headers = {"Host": self.netloc}
        if body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body)
        if cookie:
            headers["Cookie"] = cookie
        if origin:
            headers["Origin"] = origin
        conn.request(method, path, body=body, headers=headers)
        res = conn.getresponse()
        data = res.read()
        set_cookie = res.getheader("Set-Cookie") or ""
        conn.close()
        return res.status, set_cookie, data


def check(ok, what):
    print(f"  {'ok  ' if ok else 'FAIL'}  {what}", file=sys.stderr)
    if not ok:
        sys.exit(1)


def claim(site, code):
    who = {"username": "lab", "password": "a throwaway passphrase"}
    status, _, _ = site.call("POST", "/api/setup/claim", {"code": code, **who}, origin="https://elsewhere.example")
    check(status == 403, f"claim POST from another site's page is refused ({status})")
    status, cookie, _ = site.call("POST", "/api/setup/claim", {"code": code, **who}, origin=site.base)
    check(status in (200, 201), f"claim POST from {site.base} passes the origin check ({status})")
    check("HttpOnly" in cookie, "it sets the session cookie: " + "; ".join(cookie.split("; ")[1:]))
    cookie = cookie.split(";")[0]
    status, _, _ = site.call("GET", "/api/media/movies", cookie=cookie)
    check(status == 200, f"that cookie opens the library ({status})")
    status, _, _ = site.call("POST", "/api/auth/logout", {}, cookie=cookie, origin=site.base)
    check(status in (200, 204), f"sign-out POST with the cookie ({status})")
    status, again, _ = site.call("POST", "/api/auth/local/login", who, origin=site.base)
    check(status == 200 and again, f"sign-in with name and password ({status})")
    status, _, _ = site.call("GET", "/api/media/movies")
    check(status == 401, f"no cookie, no library ({status})")
    print(again.split(";")[0])


def film(site, cookie, times):
    need = int(os.environ["LAB_FIRST_SECOND"])
    deadline = time.monotonic() + 60
    while True:
        try:
            status, _, data = site.call("GET", "/api/media/movies", cookie=cookie)
            items = json.loads(data).get("items") if status == 200 else None
        except OSError:
            items = None
        if items or time.monotonic() > deadline:
            break
        time.sleep(0.2)
    if not items:
        sys.exit("the film never appeared in the library")
    path = f"/api/media/stream/movie/{items[0]['id']}?containers=mp4,mov&video_codecs=h264"
    for _ in range(times):
        t0 = time.monotonic()
        conn = site.open()
        conn.request("GET", path, headers={"Host": site.netloc, "Cookie": cookie, "Range": "bytes=0-"})
        res = conn.getresponse()
        if not (res.getheader("Content-Type") or "").startswith("video/"):
            sys.exit(f"not the film itself: {res.status} {res.read(300)!r}")
        got, head = 0, b""
        while got < need:
            chunk = res.read(min(65536, need - got))
            if not chunk:
                sys.exit(f"stream ended after {got} bytes")
            head = head or chunk[:12]
            got += len(chunk)
        took = time.monotonic() - t0
        if b"ftyp" not in head:
            sys.exit("the stream does not start like an mp4")
        conn.close()
        print(f"{took:.2f}")


async def scan(host):
    gate, found = asyncio.Semaphore(800), []

    async def probe(port):
        async with gate:
            try:
                _, w = await asyncio.wait_for(asyncio.open_connection(host, port), 1.5)
            except (OSError, asyncio.TimeoutError):
                return
            found.append(port)
            w.close()

    await asyncio.gather(*(probe(p) for p in range(1, 65536)))
    print(" ".join(map(str, sorted(found))) or "none")


if __name__ == "__main__":
    what, args = sys.argv[1], sys.argv[2:]
    if what == "claim":
        claim(Site(args[0]), args[1])
    elif what == "film":
        film(Site(args[0]), args[1], int(args[2]))
    elif what == "scan":
        asyncio.run(scan(args[0]))
    else:
        sys.exit(__doc__)
