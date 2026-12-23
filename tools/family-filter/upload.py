#!/usr/bin/env python3
"""Send a marks document to the server: PUT {server}/api/media/content-marks.

    FAMILY_FILTER_SERVER=https://<your server>  FAMILY_FILTER_TOKEN=<device token>  \\
        upload.py marks.json

The call needs an administrator's credential, read from the environment only
(never from the command line, so it stays out of shell history and `ps`):

  FAMILY_FILTER_TOKEN    a device bearer token, sent as `Authorization: Bearer`.
                         A bearer-only request needs no Origin header.
  FAMILY_FILTER_SESSION  or: the value of the browser session cookie
                         (`eex.session`). The gateway only accepts
                         cookie-authenticated writes that carry a trusted
                         Origin, so the server's own origin is sent with it.

There is no default server. The upload replaces every *detected* mark of that
title; marks added by hand on the server are kept.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

import spans

ENV_SERVER = "FAMILY_FILTER_SERVER"
ENV_TOKEN = "FAMILY_FILTER_TOKEN"
ENV_SESSION = "FAMILY_FILTER_SESSION"
SESSION_COOKIE = "eex.session"
PATH = "/api/media/content-marks"
LOCAL_HOSTS = {"localhost", "127.0.0.1", "::1"}


class UploadError(RuntimeError):
    pass


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    # A redirect could carry the credential to another host: treat it as an error.
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def build_request(server: str, doc: dict, token: str | None, session: str | None,
                  allow_http: bool = False) -> urllib.request.Request:
    if not server:
        raise UploadError(f"no server: set {ENV_SERVER} or pass --server")
    u = urllib.parse.urlsplit(server.rstrip("/"))
    if u.scheme not in ("http", "https") or not u.hostname:
        raise UploadError("server must be an http(s) URL")
    if u.scheme == "http" and u.hostname not in LOCAL_HOSTS and not allow_http:
        raise UploadError("refusing to send a credential over plain http (use https, or --allow-http)")
    if bool(token) == bool(session):
        raise UploadError(f"set exactly one of {ENV_TOKEN} or {ENV_SESSION}")
    problems = spans.validate_document(doc)
    if problems:
        raise UploadError("not a valid marks document: " + "; ".join(problems[:5]))
    origin = f"{u.scheme}://{u.netloc}"
    headers = {"Content-Type": "application/json", "Accept": "application/json",
               "User-Agent": "family-filter-upload"}
    if token:
        headers["Authorization"] = f"Bearer {token.strip()}"
    else:
        value = session.strip()
        headers["Cookie"] = value if "=" in value.split(";")[0] else f"{SESSION_COOKIE}={value}"
        headers["Origin"] = origin
    body = json.dumps(doc, separators=(",", ":")).encode("utf-8")
    return urllib.request.Request(origin + u.path.rstrip("/") + PATH, data=body, headers=headers, method="PUT")


def upload(server: str, doc: dict, token: str | None = None, session: str | None = None,
           allow_http: bool = False, timeout: float = 60.0) -> dict:
    req = build_request(server, doc, token, session, allow_http)
    opener = urllib.request.build_opener(_NoRedirect)
    try:
        with opener.open(req, timeout=timeout) as resp:
            raw = resp.read()
    except urllib.error.HTTPError as e:
        detail = e.read(500).decode("utf-8", errors="replace").strip()
        hint = {401: " (credential missing, expired or revoked)",
                403: " (not an administrator, or the Origin was refused)",
                404: " (server has no content-marks route: is it up to date?)"}.get(e.code, "")
        raise UploadError(f"server answered {e.code}{hint}: {detail}") from None
    except urllib.error.URLError as e:
        raise UploadError(f"could not reach the server: {e.reason}") from None
    try:
        out = json.loads(raw)
    except ValueError:
        raise UploadError("server answered with something that is not JSON") from None
    if not isinstance(out, dict) or out.get("ok") is not True:
        raise UploadError(f"server did not confirm the upload: {out!r}")
    return out


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="PUT a marks document to the server's content-marks route.")
    ap.add_argument("marks", help="marks.json written by analyze.py")
    ap.add_argument("--server", default=os.environ.get(ENV_SERVER, ""),
                    help=f"server base URL (default: ${ENV_SERVER}; there is no built-in default)")
    ap.add_argument("--allow-http", action="store_true", help="permit plain http to a non-local host")
    ap.add_argument("--dry-run", action="store_true", help="check everything and show the request, send nothing")
    args = ap.parse_args(argv)
    try:
        with open(args.marks, encoding="utf-8") as f:
            doc = json.load(f)
        token, session = os.environ.get(ENV_TOKEN), os.environ.get(ENV_SESSION)
        if args.dry_run:
            req = build_request(args.server, doc, token, session, args.allow_http)
            print(f"would PUT {req.full_url}: {doc['media_kind']} {doc['media_id']}, "
                  f"{len(doc['marks'])} marks, auth by {'bearer token' if token else 'session cookie'}")
            return 0
        out = upload(args.server, doc, token, session, args.allow_http)
    except (UploadError, OSError, ValueError) as e:
        print(f"upload: {e}", file=sys.stderr)
        return 1
    print(f"uploaded {len(doc['marks'])} marks for {doc['media_kind']} {doc['media_id']}; "
          f"replaced {out.get('replaced', '?')} earlier detected marks")
    return 0


if __name__ == "__main__":
    sys.exit(main())
