# API contract baseline (Step 1)

Measured before any contract existed, from the real routers. Numbers live in
[`baseline.json`](baseline.json); the inputs are in [`baseline/`](baseline/).

## How it was measured

- **Registered routes**: each service crate has a test that builds its real
  axum `Router` and walks it (`api_contract::walk` reads the router's `Debug`
  output: every route id, which methods hold a handler, whether a method
  fallback is set). The gateway is walked under two configurations (media-core
  + IPTV + DVR on; all off) and the union is taken. Not grep.
- **Documented rows**: the `| Method | Path | Auth | Purpose |` tables of
  `docs/API.md`.
- **Web client calls**: `tests/contracts/clientApiSurface.test.ts` calls every
  function exported by `src/lib/api/*` against a recording `fetch` and reads
  the remaining `fetch(apiUrl('/api/...'))` call sites from source.

```
CONTRACT_BASELINE=1 cargo test -p auth -p gateway -p iptv -p media-core -p recommender -p transcoder --lib contract_part
UPDATE_CONTRACT=1 npx vitest run tests/contracts/clientApiSurface.test.ts
node contract/tools/baseline.mjs
```

## Numbers

| | count |
|---|---|
| `.route(` call sites under `crates/` (grep, includes tests) | 281 |
| method+path registered on the gateway router (auth router merged in) | 139 |
| of which explicit method+path | 129 |
| of which wildcard / method-fallback proxy registrations | 10 |
| sidecar method+paths reachable through those proxies (media-core 64, iptv 31, transcoder 7) | 102 |
| **method+path served to clients** (129 explicit + 102 proxied) | **231** |
| sidecar method+paths not reachable from outside (health, `/internal/*`, transcoder grant/warm, recommender) | 28 |
| rows documented in `docs/API.md` | 164 (161 concrete + 3 catch-all) |
| served but not documented as a row | 74 |
| - of those, only covered by a documented catch-all (`/api/media/*`, `/api/transcode/*`) | 72 |
| - with no documentation at all | 2 (`GET /api/tmdb/art`, `GET /api/tmdb/reviews`) |
| documented but not served | 3 |
| web client method+path call sites | 133 |
| - calling a route that does not exist | 0 |
| - calling with a method the route does not serve | 0 |

Per router (paths / method+paths): gateway 119 / 139 (includes auth's 28 /
30), media-core 52 / 66, iptv 38 / 42, transcoder 11 / 11, recommender 9 / 18
(each recommender route also carries a method fallback).

## Drift

**Documented but not served** (the three rows name routes no router
registers):

- `GET /api/iptv/export/recommender`
- `POST /api/iptv/admin/sync`
- `GET /api/iptv/admin/sync/:id`

**Served but undocumented**: the whole media-core library surface (movies,
shows, episodes, watch state, playlists, collections, subtitles, markers,
chapters, music, photos, audiobooks, podcasts, YouTube, scan, match,
duplicates: 64 method+paths) and the transcoder session surface (7) are
behind one `ALL /api/media/*` / `ALL /api/transcode/*` row each. These are
exactly the routes a TV/phone client needs (the 72nd catch-all-only entry is
the gateway's own `GET /api/media/images/tmdb/{name}` redirect, registered
only without media-core). `GET /api/tmdb/art` and
`GET /api/tmdb/reviews` have no row at all. The full list is
`drift.served_but_undocumented_list` in `baseline.json`.

**Auth-class mismatches** need the served auth class of every route, which
did not exist as data at this point; they are computed from the contract's
probe-derived classes and reported in [`drift.json`](drift.json).

**Web client**: no call to a missing route and no wrong method. The client
uses 133 of the 231 served method+paths' call shapes; it never calls the
device-link `start`/`poll` pair (a TV client's half of pairing), most of the
media-core surface beyond browse/playback/watch, or the DVR detail route.
