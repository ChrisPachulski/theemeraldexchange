<div align="center">

<img src="public/brand/kraken-mark-192.png" alt="The Emerald Exchange" width="88" />

# The Emerald Exchange

*The polish of a streaming service. The ownership of a homelab. Your household gets both.*

[![CI](https://github.com/ChrisPachulski/theemeraldexchange/actions/workflows/ci.yml/badge.svg)](https://github.com/ChrisPachulski/theemeraldexchange/actions/workflows/ci.yml)
&nbsp;![Web](https://img.shields.io/badge/web-React_19_+_Vite-61dafb?style=flat-square)
&nbsp;![API](https://img.shields.io/badge/api-Rust_(axum)-dea584?style=flat-square)
&nbsp;![Core](https://img.shields.io/badge/media--core-Rust-dea584?style=flat-square)
&nbsp;![Recs](https://img.shields.io/badge/recommender-Rust-dea584?style=flat-square)
&nbsp;![License](https://img.shields.io/badge/license-Proprietary-111111?style=flat-square)

</div>

Home media makes you choose. The hosted apps are slick, but the account and the rules belong to
someone else. The \*arr stack is yours, but it hands your family an operator's dashboard and a
download queue.

**The Emerald Exchange is an invite-only, self-hosted streaming platform your household owns end
to end**: a Plex-style experience for live and on-demand media, built to ship as native
iOS/tvOS apps.

Members sign in, browse the library, watch live and on-demand, and request new titles; the
owner curates and administers. The plumbing underneath — the \*arr stack, SAB, IPTV providers,
the transcoder — is implementation detail: members never see a tool's name; only the owner's
admin panels use them.

<!-- screenshot: add a hero screenshot of the web client here once captured —
     ![The Emerald Exchange](public/screenshot.png) -->

## Features

- **You own the box** — self-hosted on your NAS, with an on-box recommendation option.
- **Live + on-demand** — an IPTV core with smoothed live cable, alongside a scanned,
  metadata-rich media library.
- **One membership list** — the server can offer Plex, Sign in with Apple,
  Google and WorkOS AuthKit. An existing member can approve a TV from their phone.
- **Hardware transcoding** — HEVC→H.264 via Intel VAAPI on the NAS iGPU, software fallback off-box.
- **Local-first recommendations** — a Rust + sqlite-vec scoring sidecar ranks on the box. A
  nightly tuner replays the household's own history there and recommends better settings; the
  owner decides.
- **Native Apple clients** — EmeraldMobile and EmeraldTV share the server with
  the web app. The Apple clients and their SDK live in a separate repository.

## Quick start: run your own Emerald server

Use a POSIX shell with `curl` and Docker 19.03 or newer. The installer uses the
[latest signed release](https://github.com/ChrisPachulski/theemeraldexchange/releases/latest)
and pins its container images by digest. For an existing server, keep using its
original installation directory and updater.

For a fresh installation, choose one layout. Run the whole block from the
parent directory, replacing `/path/to/media` with your films and shows folder.

**One container (default)**

```bash
mkdir emerald && cd emerald &&
curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh -o install.sh &&
sh ./install.sh "/path/to/media"
```

**Five containers** for trailers, Whisper, the recommender’s text model and
Intel hardware conversion.

```bash
mkdir emerald-services && cd emerald-services &&
curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh -o install.sh &&
EMERALD_BUNDLE=services sh ./install.sh "/path/to/media"
```

Open the address printed by the installer, normally [localhost:3001](http://localhost:3001).
The installer also prints your one-time owner claim code.

**Claim your server.** Enter the one-time code printed by the server, choose a name
and password, and invite your household from the avatar menu. No sign-in provider
is needed. Until it is claimed the server answers nothing but health, its version, the
claim screen and the claim itself. (Listing a provider sub (`workos:user_…`, `plex:<id>`,
`apple:<subject>` or `google:<subject>`) in `ADMIN_SUBS` still works and turns the claim off.)

<details>
<summary>Docker settings, remote viewing, automatic updates and five containers</summary>

Use [the self-host settings](selfhost/.env.example) in the installed `.env` file.
Both layouts can prepare picture subtitles, including forced translations, during
`MEDIA_SUBTITLE_WINDOW`. Set `TZ` separately for local hours (unset defaults to
UTC in containers, while standalone follows the host clock). In published v0.10.0,
first-play OCR (`TRANSCODER_PLAY_OCR_MBPS`) defaults to `off` and the admin-only
**Subtitle preparation** panel under account menu → Playback only previews `.env`
lines. In unreleased source builds, `TRANSCODER_PLAY_OCR_MBPS` defaults to `quick`
for low-priority first-play OCR on small files (`<=32 MiB`, one worker, 20 MB/s
target, 60 s cap, yielding to load), while `off` disables it and a positive
integer MB/s opts into full files after a 20 s quiet period. Full OCR is heavy on
disk and CPU, so larger titles still need scheduled prep or explicit opt-in.
In unreleased source builds, authorized members can click **Prepare picture
subtitles** in the subtitle menu during active playback. That reads only the
playing movie, episode, or video. It honors `off` and server load and can take
minutes. Signed-in media members can also opt in per account on this device to
**Wait for picture subtitles** under account menu → Playback. When enabled,
starting an unprepared movie, episode, or video holds playback on that opening
until picture subtitles are ready or the member clicks **Play now** (in-place
episode swaps start immediately). In
unreleased source builds, **Subtitle preparation** is live for admins to save a
window, disable with an override, or use the server default (persisted in
`media.db`, picked up within 60 s when idle so an active file can finish), while
worker count, cache cap, and `TZ` stay manual startup settings.

**Watch away from home.** From the Docker installation folder, run the installer
again with `EMERALD_REMOTE=1` on the shell executing it.

```bash
curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh -o install.sh && EMERALD_REMOTE=1 sh ./install.sh
```

It prints a link to sign in to [Tailscale](https://tailscale.com) (a free account is enough) and
then the private `https` address to open on a phone that has the Tailscale app. There is no port to
open and no domain to buy, and only your own devices can reach it. If your Tailscale network has
HTTPS certificates switched off, the installer says so and where to switch them on.
(On a new server add the media folder as above, using `... -o install.sh && EMERALD_REMOTE=1 sh ./install.sh "/path/to/media"`.)

**Automatic Docker updates.** On a new install with a local Docker daemon, a second
container installs signed releases and restores the previous version if startup fails.
Updates normally wait until nobody is watching or recording during quiet hours
(`EMERALD_UPDATE_HOURS=2-6` by default). After 3 days behind, any idle hour works.
**After 7 days behind, an update during quiet hours can interrupt playback or a recording.**
The avatar menu’s Server version panel shows what’s waiting and when that rule takes effect.
Set `EMERALD_UPDATES=off` in `.env` to disable updates. To opt in on an existing server,
run the installer again with `EMERALD_UPDATES=on` before `sh`.

**Changing layouts.** The five-container layout uses
[`selfhost/docker-compose.yml`](selfhost/docker-compose.yml). The installer
keeps the original layout unless you explicitly move from five containers to one. To move
the library, people, sign-ins and live TV, run the installer in the same folder with
`EMERALD_BUNDLE=one` before `sh`. It keeps the old volumes as a backup. This is also the upgrade path
from version 0.9.

`scripts/measure-install.sh` times a fresh install from start command to the first bytes of a film.
</details>

### Native Linux archives

For Linux hosts without Docker, the
[latest GitHub release](https://github.com/ChrisPachulski/theemeraldexchange/releases/latest)
publishes single-program archives with the embedded web app for x86_64
(`emerald-v<version>-x86_64-unknown-linux-gnu.tar.gz`) and ARM64
(`emerald-v<version>-aarch64-unknown-linux-gnu.tar.gz`), where `v<version>`
matches the published release tag (for example `v0.10.0`). Extract the `emerald`
binary and run it with `--media "/path/to/media"` on a host with FFmpeg 6 or
newer and `ffprobe`. Verify downloads against `SHA256SUMS` and the signed
`release-manifest.json` (`release-manifest.json.sig` with `release-signing.pub`)
attached to the release.

### Build from source

Install Git, Node.js 26 with npm, Rust 1.96 or newer with Cargo, a C/C++ build
toolchain, and FFmpeg 6 or newer with `ffprobe`. Replace `/path/to/media` with
the folder containing your films and shows.

```bash
git clone https://github.com/ChrisPachulski/theemeraldexchange.git
cd theemeraldexchange
export EMERALD_BUILD_RELEASE="source-$(git rev-parse --short HEAD)"
npm ci --ignore-scripts
npm run build
EMERALD_REQUIRE_WEB=1 cargo build --locked --release -p emerald
./target/release/emerald --media "/path/to/media"
```

This builds the web app first and embeds it in one program with all five services.
Leave the process running and open [localhost:3001](http://localhost:3001).
The server saves its configuration and databases in your per-user data folder.
On the next start, `./target/release/emerald` remembers the media folder.
From another terminal, check that the server responds with `{"ok":true}`.

```bash
curl -fsS http://localhost:3001/api/health
```


### Coming from Plex: bring your watch history and collections

One command, run on the machine that has both servers, while both are running. PATH is your
**Plex Media Server** folder (or the file `com.plexapp.plugins.library.db`, or a copy of it):

| You run Emerald as | Type |
|---|---|
| One container | `docker compose run --rm -v "PATH:/plex:ro" emerald emerald --import-plex /plex` |
| Five containers | `docker compose run --rm --user 10002 -v "PATH:/plex:ro" backend eex-gateway import-plex /plex` |
| One program | `emerald --import-plex "PATH"` |

Run the first two in the folder the installer made. Usual places for PATH:

| Plex runs on | PATH |
|---|---|
| Linux | `/var/lib/plexmediaserver/Library/Application Support/Plex Media Server` |
| macOS | `~/Library/Application Support/Plex Media Server` |
| Windows | `%LOCALAPPDATA%\Plex Media Server` |
| Synology | `/volume1/PlexMediaServer/AppData/Plex Media Server` |
| Docker, Unraid | the folder mounted as Plex's `/config` |

It lists who gets whose history and what would change, then asks before it changes anything
(`--dry-run` never asks, `--yes` does not wait). The Plex owner's history goes to this server's
owner. Nobody else's is imported until you say whose it is, with their Plex name and their name
here: `--plex-user "Kim=kim"` (once per person; they need an account here first).

- **What comes over:** watched titles and when, where you stopped in a title played in the last
  16 weeks (`--plex-old-positions` brings older ones), and movie and TV collections in Plex's
  order. Play counts, ratings, playlists and smart collections do not.
- **How titles are matched:** by TMDB, TheTVDB or IMDb id, else by the same file, else by exact
  title and year. Anything unclear is listed with the reason, never guessed; the full list is in
  `plex-import-report.txt` in the data folder.
- **What is safe:** Plex's files are only read. Whatever is newer here stays. The library is
  backed up first (the command prints where). Run it again whenever you like, for example once
  the first scan has finished: it adds only what is new, and a title you have marked unwatched
  or taken out of a collection here stays that way.
- **To undo it:** stop the server, copy the printed backup over `media.db`, delete `media.db-wal`
  and `media.db-shm` beside it, and start again. That also undoes everything since the import.

Everything else is opt-in, one row each:

| Capability | Turn it on with |
|---|---|
| Watching away from home (private, via [Tailscale](https://tailscale.com)) | `EMERALD_REMOTE=1` when running the installer, now or later; add `TS_AUTHKEY=…` to skip the sign-in link |
| Remote access (public, via Cloudflare Tunnel + your domain) | `COMPOSE_PROFILES=remote-cloudflare` + `TUNNEL_TOKEN` — **owner deployment only** (root `docker-compose.yml`); not in the self-host bundle |
| Richer metadata & discovery | `TMDB_READ_ACCESS_TOKEN` (free key) |
| IMDb / Rotten Tomatoes / Metacritic scores on cards | `OMDB_API_KEY` (free key) |
| Requests & downloads (existing Sonarr / Radarr / SAB) | `SONARR_URL` + `SONARR_API_KEY` / `RADARR_URL` + `RADARR_API_KEY` / `SAB_URL` + `SAB_API_KEY`, plus `DEFAULT_ROOT_FOLDER_PATH` (the gateway refuses to boot with a Sonarr or Radarr key and no root folder) |
| Live TV (your Xtream/IPTV provider) | `XTREAM_HOST` / `XTREAM_USERNAME` / `XTREAM_PASSWORD` |
| Sign in with Apple | `APPLE_CLIENT_ID` (`ENABLE_APPLE_SIGN_IN=1` is an optional fail-fast assertion) |
| Sign in with Google | `GOOGLE_CLIENT_ID` (`ENABLE_GOOGLE_SIGN_IN=1` is an optional fail-fast assertion) |
| WorkOS AuthKit (hosted login page) | `WORKOS_CLIENT_ID` + `WORKOS_API_KEY` + `WORKOS_REDIRECT_URI` (`ENABLE_WORKOS_SIGN_IN=1` optional assertion) |
| Error telemetry (self-hosted Glitchtip) | `COMPOSE_PROFILES=telemetry` + `EEX_TELEMETRY_DSN` (`TELEMETRY_ENABLED=1` is an optional fail-fast assertion), plus the `GLITCHTIP_*` secrets in [DEPLOY.md](DEPLOY.md) — **owner deployment only** (root `docker-compose.yml`); not in the self-host bundle |

With these options off, local sign-in still gives you library browsing and playback,
owner-controlled invites and local-first recommendations.

<details>
<summary><strong>Artwork</strong>: with media-core on, posters and thumbnails come from your own box</summary>

**Artwork.** media-core serves every poster, cover and photo thumbnail itself as a resized
WebP, from a store on its data volume capped at `MEDIA_IMAGE_CACHE_MB` (default 2048; covers
taken from your files sit outside the cap). The first scan downloads each library poster once
from TMDB, two at a time, so on a large library it runs for minutes; later scans fetch only
new titles.
</details>

<details>
<summary><strong>Second reading</strong>: file names the scanner could not place are listed before anything changes</summary>

**Second reading.** `MEDIA_SECOND_READING` is `off`, `dry-run` (the default) or `on`. media-core
reads a file name a second way to number episodes it had filed without a number and to search
TMDB once more for films and shows it could not match. With `dry-run` nothing changes and an
admin can read what would change at `GET /api/media/second-reading`; `on` applies it; `off`
skips it. A title an admin fixed by hand is never touched.
</details>

<details>
<summary><strong>Platforms</strong>: Linux, macOS and Windows, amd64 and arm64</summary>

**Platforms.** Images are multi-arch (linux/amd64 + linux/arm64) and boot-verified on both
after every publish (`verify-images`):

- **Linux** (Ubuntu, Debian, …) — amd64 and arm64 (Raspberry Pi 5 class), native.
- **macOS** — Docker Desktop (or OrbStack/colima); Apple Silicon runs the arm64 images at
  native speed, Intel Macs the amd64 ones. Claim at `http://localhost:3001` on the Mac itself.
- **Windows** — Docker Desktop with the WSL2 backend; run the installer **inside a WSL
  (Ubuntu) shell**, not PowerShell — it's a POSIX script. `MEDIA_PATH` can point at
  `/mnt/c/...`, though a path inside WSL's own filesystem scans faster.

arm64 boxes transcode on CPU (Intel VAAPI hardware encode is x86-only) and fall back to
yt-dlp for trailers — everything else is identical across platforms.
</details>

<details>
<summary><strong>Apple <code>container</code> and Microsoft WSL Containers</strong>: single images yes, the full stack not yet</summary>

**Apple `container` and Microsoft WSL Containers (`wslc`).** Both new first-party runtimes
run our images — they're standard OCI, and the backend is verified live on Apple `container`
1.0 (macOS 26, Apple Silicon): `container run` of the GHCR image boots healthy with the SPA
and sign-in working. What neither runtime has yet is **Compose**, which the multi-service
bundle needs (inter-service DNS, health-ordered startup): Apple `container` resolves
container names only after a sudo `container system dns` setup, and `wslc` (public preview,
GA fall 2026) doesn't list Compose at all. Until they do, use a Compose-capable runtime for
the full stack; single-image runs on either are fully supported.
</details>

## Try antenna TV without an antenna

`scripts/try-antenna.sh` starts the app on your own computer with a software
tuner and made-up channels, already signed in: live TV, a guide, recording and
series recording. It needs Docker, or Rust, Node and ffmpeg. See
[scripts/try-antenna.md](scripts/try-antenna.md) for what to try, how to stop it
and what it cannot show.

## Quick start (development)

```bash
npm install
npm run dev        # SPA on :5173 + backend together; Vite proxies /api/* in dev
```

The gateway needs FFmpeg 6 or newer installed: it checks at boot and exits without it.

Copy `.env.example` to `.env.local` (gitignored) and fill it in — never commit API keys,
tokens, or DSNs. The media sidecars are opt-in: with their flags off, `npm run dev` alone gives
you the SPA + backend (auth, search, \*arr bridges). For the full local stack, see
**[Full-stack development](#full-stack-development)**.

## Architecture

One Rust gateway is the only door. Every client talks to it over `/api`, and it reaches the
sidecars over the compose network, where none of them publishes a port in the self-host bundle.

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  web["Web app: React SPA"]
  apple["EmeraldMobile and EmeraldTV"]
  tunnel["Tailscale tunnel, Cloudflare for the owner"]
  gw["eex-gateway on port 3001"]
  authdb[("server.db: members, invites, devices")]
  mc["media-core on port 8002"]
  tc{{"transcoder on port 8003"}}
  iptv["iptv on port 8004"]
  rec["recommender on port 8000"]
  lib[/"your media folder, read-only"/]
  mediadb[("media.db")]
  iptvdb[("iptv.db")]
  recdb[("exchange.db with sqlite-vec")]
  arr[/"Sonarr, Radarr, SAB, TMDB"/]
  prov[/"your IPTV provider"/]

  web -->|"/api"| gw
  apple -->|"/api"| gw
  tunnel -.->|"optional remote access"| gw
  gw --> authdb
  gw -->|"library, artwork, direct play"| mc
  gw -->|"HLS for files that need it"| tc
  gw -->|"live TV and guide"| iptv
  gw -->|"rankings, feedback"| rec
  gw -.->|"requests, metadata"| arr
  mc --> lib
  mc --> mediadb
  tc --> lib
  iptv --> iptvdb
  iptv --> prov
  rec --> recdb

  classDef client fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef edge fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef core fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#c0c0c0
  classDef store fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef external fill:#2a1a1a,stroke:#ff4444,color:#c0c0c0
  class web,apple client
  class tunnel edge
  class gw core
  class mc,tc,iptv,rec service
  class authdb,mediadb,iptvdb,recdb store
  class lib,arr,prov external
```

The web and Apple clients share the services described in [ARCHITECTURE.md](ARCHITECTURE.md).

- **Web client** (`src/`) — React 19 + Vite + TypeScript SPA. Entry `src/main.tsx`, shell in
  `src/App.tsx`. Static bundle (Netlify in prod) talking to the backend over `/api/*`.
- **Backend** (`crates/gateway`, binary `eex-gateway`) — Rust (axum + tokio + sqlx). Entry
  `crates/gateway/src/main.rs`, assembled in `crates/gateway/src/app.rs`. Owns the public
  `/api`, the \*arr/SAB bridges, recommender, media-core, transcoder and IPTV proxies, telemetry
  distribution and the JSON stores; links `crates/auth` (sessions, sign-in, authorization,
  server.db) in-process.
- **Rust workspace** (`crates/`) — `gateway` and `auth` (above), `emerald-contracts`
  (cross-language token crypto), `media-core` (library scan / metadata / serve, and every
  poster, cover and thumbnail as a resized WebP with a blurhash placeholder), `iptv` (live
  TV, guide, DVR), `transcoder` (ffmpeg-HLS sessions) and `recommender`.
- **Recommender** (`crates/recommender`, binary `eex-recommender`) — sqlite-vec retrieval, a
  per-household learned ranker and MiniLM embeddings (candle), with its TMDB ingest, featurize
  and nightly tuner jobs scheduled in process. Use `USE_LOCAL_RECOMMENDER=1` to rank on the NAS.
  Local ranking takes precedence even when `ALLOW_EXTERNAL_RANKING=1` is also set. With local
  ranking off, suggestion requests default to filtered Trending and do not load or use a saved
  paid key unless the operator explicitly sets `ALLOW_EXTERNAL_RANKING=1` (members can still view
  masked status or clear a saved key). Upgrading an existing install with local
  ranking off falls back to Trending until the operator enables local ranking or sets
  `ALLOW_EXTERNAL_RANKING=1`. In unreleased source builds, when external ranking is explicitly
  enabled and used with a member's paid key, the server filters the household library,
  rejections, likes, dislikes, and recent titles locally and sends Anthropic only public
  candidates with release years and approximate genre preferences. In published v0.10.0, when
  external ranking is opted in and used, it can send library and rejection lists, likes, and
  recent titles (not all dislikes) to Anthropic. Configured TMDB and other external lookups stay
  separate.

## Authentication

The server advertises configured providers at `/api/auth/methods`.

- **Sign in with Apple** and **Google** verify provider identity tokens.
- **WorkOS AuthKit** supports browser, email and native sign-in.
- **Plex** supports PIN pairing where configured.

A phone link returns the member's own provider and subject to the linked
device. The server issues device credentials. The Apple client stores
the paired account using its server and member identity.

Normal login requires an active member/admin identity or invite redemption. Fresh-install state
never grants normal login; ownership begins with the operator's own sub in `ADMIN_SUBS`, or with
the one-time claim code only the server's operator can read.
Sessions are encrypted cookies (JWE); invite redemption is atomic and race-safe, and provider
success is confirmed against the browser's `/api/me` session before the dashboard trusts it.

## Backend surface (`/api`)

Everything the SPA needs hangs off `/api`, mounted in `crates/gateway/src/app.rs` (the
authoritative route list, with `crates/auth`'s router merged in): auth (`auth`, `auth/workos`, `auth/device`) and identity (`me`, `devices`, `admin/*`),
the \*arr / SAB / IPTV / DVR bridges, TMDB and recommender proxies, telemetry, and — when
`USE_MEDIA_CORE=1` — `media` + `transcode` (the HLS playback proxy for non-direct-play files).
CORS is an explicit allowlist (`ALLOWED_ORIGINS`); state-changing requests are Origin-gated
(`auth::csrf`).

## Full-stack development

The sidecars are opt-in. With their flags off, `npm run dev` gives you the SPA + backend
(`cargo run -p gateway`) with the \*arr bridges pointed at whatever `.env.local` says; the gateway
reads its environment, so export the file first (`set -a; . ./.env.local; set +a`). To run the
full stack locally:

<details>
<summary><strong>Recommender</strong> — Rust, port 8000</summary>

```bash
# DB defaults to ./data/exchange.db and migrates on first open.
TMDB_API_KEY=... cargo run --release -p recommender -- ingest --mode bootstrap   # one-time
RECOMMENDER_MODEL_DIR=/path/to/all-MiniLM-L6-v2 cargo run --release -p recommender -- featurize
RECOMMENDER_EVENT_SECRET=local-dev-secret cargo run --release -p recommender     # serves :8000
```

`RECOMMENDER_MODEL_DIR` holds `config.json`, `tokenizer.json` and `model.safetensors` of
all-MiniLM-L6-v2 at revision `c9745ed` (the image bakes them in at `/srv/minilm`).
Plain-language search (`RECOMMENDER_SEARCH_ENABLED=1`) also reads `RECOMMENDER_SEARCH_MODEL_DIR`,
the same three files of `thenlper/gte-small` at revision `17e1f34` (`/srv/gte-small` in the image).

Wire the backend via `.env.local`: `USE_LOCAL_RECOMMENDER=1`,
`RECOMMENDER_URL=http://localhost:8000`, and the same `RECOMMENDER_EVENT_SECRET` (required
whenever the flag is on).
</details>

<details>
<summary><strong>media-core</strong> — Rust, port 8002</summary>

```bash
MEDIA_CORE_PORT=8002 MEDIA_DB_PATH=./data/media.db \
  MEDIA_LIBRARY_PATHS=/path/to/your/media \
  cargo run -p media-core
```

Backend wiring: `USE_MEDIA_CORE=1`, `MEDIA_CORE_URL=http://localhost:8002`. With
`MEDIA_INTERNAL_PRINCIPAL_MODE` unset the principal gate defaults to `off`, so no shared secret
is needed in dev (prod runs `enforce` with `INTERNAL_PRINCIPAL_SECRET`).
</details>

<details>
<summary><strong>media-core mock</strong> — no Rust, fixtures only (fastest path for SPA/UI work)</summary>

```bash
npm run dev:media-mock        # localhost:8095, run alongside npm run dev
```

A fixture-backed stub that speaks media-core's HTTP surface (12 movies, 3 shows, a seeded watch
store; direct-play only; every artwork route answers a flat placeholder tile). Backend wiring: `USE_MEDIA_CORE=1`,
`MEDIA_CORE_URL=http://127.0.0.1:8095`, and any 32+ char `INTERNAL_PRINCIPAL_SECRET`
placeholder — the gateway's media proxy fails closed (502 `principal_mint_failed`) without
one; the mock ignores its value. Builds the library UI without the Rust binary
or a real `/media` library.
</details>

<details>
<summary><strong>Transcoder</strong> — Rust, port 8003 (needs <code>ffmpeg</code> on PATH)</summary>

```bash
TRANSCODER_PORT=8003 cargo run -p transcoder
```

Point media-core at it with `MEDIA_TRANSCODER_URL=http://localhost:8003` (unset, media-core
answers transcode-required files with 503). Set `TRANSCODER_FFMPEG_BIN` if `ffmpeg` isn't on PATH.
</details>

What honestly needs the NAS: hardware VAAPI encode (an Intel iGPU at `/dev/dri`, which the NAS has — on a dev
laptop the boot probe demotes to software x264, correct but slow), the real Sonarr/Radarr/SAB/IPTV
upstreams, the Glitchtip stack, and the Cloudflare tunnel. The compose file
(`docker-compose.yml`) shows the environment each service runs with in the owner deployment.

## Build & test

```bash
npm run build      # tsc -b && vite build
npm test           # vitest run (SPA + repo contracts)

cargo test --locked --workspace --all-targets
```

For a first-frame playback check on Linux or macOS with Python 3, FFmpeg and
FFprobe, run the same commands as the integration workflow. The tests use a
generated movie and temporary accounts and databases on loopback.

```bash
cargo build --locked -p gateway -p media-core -p transcoder --bins
python3 -B tests/playback_probe_test.py -v
cargo test --locked -p gateway --lib playback_probe_decodes -- --ignored
```

To time a live channel start (first playlist request to a complete first
segment, cold and warm, plus stalls in a player model), run the start
benchmark. It drives the real live-TV routes and FFmpeg against a paced
synthetic source on loopback and takes about 25 minutes. The definitions and
every setting are in `crates/iptv/src/livestart_bench.rs`.

```bash
LIVESTART_BENCH=1 LIVESTART_OUT=/tmp/livestart.json \
  cargo test -p iptv --lib livestart_bench::bench -- --ignored --exact --nocapture
```

`python3 scripts/live_timeline.py --remux-runs export.csv` scores an export of
the production launch summaries (`remux_runs`) the same way off the NAS.
`python3 scripts/early_start_worth.py export.csv` answers from the same export
whether `IPTV_EARLY_START=1` is worth it for the household.

See [Playback check](DEPLOY.md#playback-check) for the NAS watchdog.

Run `npm run test:e2e:playback` with the gateway built to check H.264 and
AAC playback through the browser. The test uses installed Google Chrome.
For a separate Google Chrome for Testing installation, set `EEX_CHROME_PATH`
to its executable. This setting only changes the playback browser.

## Node runtime policy

One Node line at a time, currently **Node 26**, declared in six places that must agree. A
Dependabot base-image bump updates only one of them.

<details>
<summary>The six declarations and the upgrade rule</summary>

The project targets **one** Node line at a time — currently **Node 26**. `engines.node` is a hard
floor equal to the line we ship, not a wider compatibility promise: it says `>=26` because nothing
below 26 is tested.

These declarations must always agree:

| Where | What |
| --- | --- |
| [`.nvmrc`](./.nvmrc) | local dev, and the version `actions/setup-node` reads |
| [`package.json`](./package.json) → `engines.node` | the supported floor |
| [`package.json`](./package.json) → `@types/node` | typings major |
| [`Dockerfile`](./Dockerfile) | the `FROM node:<n>-slim@sha256:…` SPA build stage (`spa-on`) |
| [`.github/workflows/ci.yml`](./.github/workflows/ci.yml) | the `node-version:` inputs |
| [`.github/workflows/e2e-integration.yml`](./.github/workflows/e2e-integration.yml) | one `node-version:` input |

**A Dependabot base-image bump is half an upgrade.** The `docker` ecosystem rewrites only the
`FROM` tags — `.nvmrc`, `engines` and both workflows are left behind. Node only builds the SPA
now (the backend image has no Node runtime), but the declarations still have to agree.

Check the [Node release schedule](https://nodejs.org/en/about/previous-releases)
before planning an upgrade and update the files in the table together.
</details>

## Deploy

The [self-host bundle](selfhost/docker-compose.yml) runs the gateway,
media-core, transcoder, IPTV and recommender services, with optional Tailscale
access. The [owner deployment](DEPLOY.md) also supports Cloudflare Tunnel,
Netlify and the optional GlitchTip stack.

## Documentation

- [Shared Swift and Rust contracts](crates/emerald-contracts/README.md) cover identity and playback formats.
- **[ARCHITECTURE.md](./ARCHITECTURE.md)**: services, trust boundaries, data stores, and the
  request flow across the backend and its sidecars.
- **[CHANGELOG.md](./CHANGELOG.md)**: release history, grouped by month and area.
- **[CONTRIBUTING.md](./CONTRIBUTING.md)**: contribution policy, bug/security reporting, local
  test commands.
- **[SECURITY.md](./SECURITY.md)**: vulnerability reporting scope and process.
- **[DEPLOY.md](./DEPLOY.md)**: NAS setup and ongoing deploys.
- **[scripts/RECOVERY.md](./scripts/RECOVERY.md)** — unreleased offline encrypted recovery bundle
  workflow using the optional `age` CLI, alongside the generation-only restore drill in
  [DEPLOY.md](./DEPLOY.md#restore-drill).
- **[DESIGN.md](./DESIGN.md)**: the design contract (palette, type, motion).
- **[PRODUCT.md](./PRODUCT.md)**: audience, principles, scope.
- **[THIRD-PARTY-LICENSES.md](./THIRD-PARTY-LICENSES.md)**: third-party components distributed
  with the server images and the licenses under which they're conveyed.
- **[docs/API.md](./docs/API.md)**: backend route reference: method, path, auth guard, purpose.
- **[docs/operations/login-auth-runbook.md](./docs/operations/login-auth-runbook.md)**: the
  operator contract for browser login, native pairing, session truth, and the members allowlist.
- **[docs/trickplay-iframe-spec.md](./docs/trickplay-iframe-spec.md)**: HLS trick-play (I-frame
  scrubbing thumbnails) design record and on-device verification guide.

## Status

The Rust gateway serves browser and native clients. The separate
`theemeraldexchange-apple` project owns the shipping Swift package, Apple
builds and distribution. This repository provides device pairing, media
and live playback, the account APIs, and the canonical [test vectors](tests/vectors).

## License

Proprietary. The repository is **public** — the self-host installer above fetches `selfhost/install.sh`
straight from it — but publication is not a license: third-party redistribution and derivative works
are not granted. See **[LICENSE](./LICENSE)**.
