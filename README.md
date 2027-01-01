<div align="center">

<img src="public/brand/kraken-mark-192.png" alt="The Emerald Exchange" width="88" />

# The Emerald Exchange

<em>You run the server. Everyone else gets a Play button.</em>

[![CI](https://github.com/ChrisPachulski/theemeraldexchange/actions/workflows/ci.yml/badge.svg)](https://github.com/ChrisPachulski/theemeraldexchange/actions/workflows/ci.yml)
&nbsp;![Web](https://img.shields.io/badge/web-React_19_+_Vite-61dafb?style=flat-square)
&nbsp;![API](https://img.shields.io/badge/api-Rust_(axum)-dea584?style=flat-square)
&nbsp;![Core](https://img.shields.io/badge/media--core-Rust-dea584?style=flat-square)
&nbsp;![Recs](https://img.shields.io/badge/recommender-Rust-dea584?style=flat-square)
&nbsp;![License](https://img.shields.io/badge/license-Proprietary-111111?style=flat-square)

</div>

You stopped halfway through a film. The match starts in ten minutes. Someone
else wants the next episode recorded. All three belong on the same screen.

**The Emerald Exchange is a self-hosted media server for your household.**
You choose who gets in. Members browse, watch and request titles while you
manage the library and the services behind it.

## Features

- **Keep your place.** Play a file directly or let the server convert it for
  the player. Each member has their own watch history.
- **Watch and record live TV.** Connect a network tuner or an IPTV provider.
  Preview recording conflicts before saving a series.
- **Invite your household.** Use local accounts or configure Plex, Apple,
  Google or WorkOS. A signed-in member can pair a TV from their phone.
- **Keep recommendations local.** Rank titles on your server. The nightly
  tuner can suggest changes using household history. You decide what to apply.
- **Choose a screen.** Use the web app or see the [device guides](clients/README.md)
  for Android, Roku, Samsung, LG and Cast. The native Apple clients live in a
  separate project.

## Quick start: run your own Emerald server

Start Docker on the machine that holds your films and shows. Use a POSIX shell
with `curl` and Docker 19.03 or newer. On Windows, run these commands inside
WSL. For an existing server, return to its original installation directory.

**One container (default)** runs all five services in one program. Replace
`/path/to/media` with the absolute path to your library. Run the whole block
from the directory where you want to keep the installation.

```bash
mkdir emerald && cd emerald &&
curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh -o install.sh &&
sh ./install.sh "/path/to/media"
```

<details>
<summary><strong>Five containers</strong> for trailers, Whisper subtitles, plain-language search and Intel hardware encoding</summary>

Choose this layout at installation if you want the larger service images.
The transcoder starts in CPU mode. Intel VAAPI also needs access to the
render device and `TRANSCODER_HW_ENCODER=vaapi`. See the [device mapping
in the split bundle](selfhost/docker-compose.yml#L258-L270).

```bash
mkdir emerald-services && cd emerald-services &&
curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh -o install.sh &&
EMERALD_BUNDLE=services sh ./install.sh "/path/to/media"
```

</details>

1. **Open the printed address**, usually [localhost:3001](http://localhost:3001).
   On another device, use the server's LAN address and the printed port.
2. **Claim the server.** Enter the one-time code from the installer and
   choose a name and password. No external sign-in provider is required.
3. **Play a title.** Once the scan finds your files, open Movies or TV Shows.
   Invite your household from the account menu.

![The live TV guide showing Harbor Lights on channel 5.1, with the current time crossing seven sample channels](.github/assets/live-guide.png)

*The web client with fictional listings. [Try the tuner demo](#try-antenna-tv-without-an-antenna)
without connecting a provider.*

**Check the installation.** Use the address printed by the installer if
your port differs. A healthy gateway returns `{"ok":true}`. Check playback
separately, since health only tests the gateway's database.

```sh
curl -fsS http://localhost:3001/api/health
```

The installer downloads the selected Compose files from the
[latest signed release](https://github.com/ChrisPachulski/theemeraldexchange/releases/latest).
The files pin the images by digest. The updater runs as a separate container
on eligible installations. See [how releases are built and checked](docs/RELEASING.md).

<details>
<summary>Docker settings, remote viewing, automatic updates and five containers</summary>

Use [the self-host settings](selfhost/.env.example) in the installed `.env` file.
The installer records the layout there. If it supplied `compose.sh`, use
`sh compose.sh` in place of `docker compose` in this directory. A fresh install
gets its secrets from the program's data volume (one container) or the
installer's private `.env` (five containers). Keep the matching files with
your backups. See [recovery](scripts/RECOVERY.md).

**Picture subtitles.**
Both layouts can prepare picture subtitles, including forced translations, during
`MEDIA_SUBTITLE_WINDOW`. Set `TZ` separately for local hours (unset defaults to
UTC in containers, while standalone follows the host clock). In v0.10.0,
first-play OCR (`TRANSCODER_PLAY_OCR_MBPS`) defaults to `off` and the admin-only
**Subtitle preparation** panel under account menu → Playback only previews `.env`
lines. In v0.11.0, `TRANSCODER_PLAY_OCR_MBPS` defaults to `quick`
for low-priority first-play OCR on small files (`<=32 MiB`, one worker, 20 MB/s
target, 60 s cap, yielding to load), while `off` disables it and a positive
integer MB/s opts into full files after a 20 s quiet period. Full OCR is heavy on
disk and CPU, so larger titles still need scheduled prep or explicit opt-in.
In v0.11.0, authorized members can click **Prepare picture
subtitles** in the subtitle menu during active playback. That reads only the
playing movie, episode, or video. It honors `off` and server load and can take
minutes. Signed-in media members can also opt in per account on this device to
**Wait for picture subtitles** under account menu → Playback. When enabled,
starting an unprepared movie, episode, or video holds playback on that opening
until picture subtitles are ready or the member clicks **Play now** (in-place
episode swaps start immediately). In v0.11.0, **Subtitle preparation** is live
for admins to save a window, disable with an override, or use the server default
(persisted in `media.db`, picked up within 60 s when idle so an active file can
finish), while worker count, cache cap, and `TZ` stay manual startup settings.

**Watch away from home.** From the Docker installation folder, run the installer
again with `EMERALD_REMOTE=1` on the shell executing it.

```bash
curl -fsSL https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh -o install.sh && EMERALD_REMOTE=1 sh ./install.sh
```

Follow the [Tailscale](https://tailscale.com) sign-in link it prints, then open
the private HTTPS address on a device with access to your Tailscale network.
This requires no new public port or domain. The existing LAN port remains
available unless you restrict the host binding. If your Tailscale network has
HTTPS certificates switched off, the installer says so and where to switch them on.
(On a new server add the media folder as above, using `... -o install.sh && EMERALD_REMOTE=1 sh ./install.sh "/path/to/media"`.)

**Automatic Docker updates.** On a new install with a local Docker daemon, a separate
updater container installs signed releases and restores the previous version if startup fails.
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

<details>
<summary>Run a prebuilt Linux binary without Docker</summary>

For Linux hosts without Docker, the
[latest GitHub release](https://github.com/ChrisPachulski/theemeraldexchange/releases/latest)
publishes single-program archives with the embedded web app for x86_64
(`emerald-v<version>-x86_64-unknown-linux-gnu.tar.gz`) and ARM64
(`emerald-v<version>-aarch64-unknown-linux-gnu.tar.gz`), where `v<version>`
matches the published release tag. [Verify your download](docs/RELEASING.md#what-a-release-contains)
against `SHA256SUMS` and the signed `release-manifest.json` before extracting it.
Install FFmpeg 6 or newer with `ffprobe`, then run the extracted program.

```sh
./emerald --media "/path/to/media"
```

Use `--data` to select the folder for settings, databases and secrets.
Use `--bind 127.0.0.1` to restrict access to this computer. By default the
server listens on all interfaces.

</details>

### Build from source

<details>
<summary>Compile the server with the web app embedded</summary>

Install Git, Node.js 26 with npm, Rust 1.96 or newer with Cargo, a C/C++ build
toolchain, and FFmpeg 6 or newer with `ffprobe`. Replace `/path/to/media` with
the folder containing your films and shows.

```bash
git clone https://github.com/ChrisPachulski/theemeraldexchange.git &&
cd theemeraldexchange &&
export EMERALD_BUILD_RELEASE="source-$(git rev-parse --short HEAD)" &&
npm ci --ignore-scripts &&
npm run build &&
EMERALD_REQUIRE_WEB=1 cargo build --locked --release -p emerald &&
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

</details>

### Coming from Plex: bring your watch history and collections

<details>
<summary>Preview the import, match people and titles, and keep a way back</summary>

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
  order. On a local-library install, find imported collections under Movies and TV Shows.
  Play counts, ratings, playlists and smart collections do not come over.
- **How titles are matched:** by TMDB, TheTVDB or IMDb id, else by the same file, else by exact
  title and year. Anything unclear is listed with the reason, never guessed; the full list is in
  `plex-import-report.txt` in the data folder.
- **What is safe:** Plex's files are only read. Whatever is newer here stays. The library is
  backed up first (the command prints where). Run it again whenever you like, for example once
  the first scan has finished: it adds only what is new, and a title you have marked unwatched
  or taken out of a collection here stays that way.
- **To undo it:** stop the server, copy the printed backup over `media.db`, delete `media.db-wal`
  and `media.db-shm` beside it, and start again. That also undoes everything since the import.

</details>

### Optional services

<details>
<summary>Choose sign-in providers, metadata, downloads, live TV and remote access</summary>

Set only what you need in the installed `.env`. Recreate the affected services
after changing their startup settings. The owner deployment uses a separate
[configuration template](.env.production.example).

| Capability | Turn it on with |
|---|---|
| Watching away from home (private, via [Tailscale](https://tailscale.com)) | `EMERALD_REMOTE=1` when running the installer, now or later; add `TS_AUTHKEY=…` to skip the sign-in link |
| Remote access (public, via Cloudflare Tunnel + your domain) | `COMPOSE_PROFILES=remote-cloudflare` + `TUNNEL_TOKEN` — **owner deployment only** (root `docker-compose.yml`); not in the self-host bundle |
| Richer metadata & discovery | `TMDB_READ_ACCESS_TOKEN` (free key) |
| IMDb / Rotten Tomatoes / Metacritic scores on cards | `OMDB_API_KEY` (free key) |
| Requests & downloads (existing Sonarr / Radarr / SAB) | `SONARR_URL` + `SONARR_API_KEY` / `RADARR_URL` + `RADARR_API_KEY` / `SAB_URL` + `SAB_API_KEY`, plus `DEFAULT_ROOT_FOLDER_PATH` (the gateway refuses to boot with a Sonarr or Radarr key and no root folder) |
| Network tuner (HDHomeRun) | `HDHOMERUN_HOSTS` with comma-separated hostnames or `host:port` entries. Name the tuner explicitly on a Docker bridge. |
| Recording from the guide | `DVR_ENABLED=1` with a tuner or IPTV source |
| Search by a line of dialogue | `MOMENTS_ENABLED=1` with indexed text subtitles |
| Plex sign-in | `PLEX_CLIENT_ID` and `PLEX_SERVER_ID` |
| Live TV (your Xtream/IPTV provider) | `XTREAM_HOST` / `XTREAM_USERNAME` / `XTREAM_PASSWORD` |
| Sign in with Apple | `APPLE_CLIENT_ID` (`ENABLE_APPLE_SIGN_IN=1` is an optional fail-fast assertion) |
| Sign in with Google | `GOOGLE_CLIENT_ID` (`ENABLE_GOOGLE_SIGN_IN=1` is an optional fail-fast assertion) |
| WorkOS AuthKit (hosted login page) | `WORKOS_CLIENT_ID` + `WORKOS_API_KEY` + `WORKOS_REDIRECT_URI` (`ENABLE_WORKOS_SIGN_IN=1` optional assertion) |
| Error telemetry (self-hosted Glitchtip) | `COMPOSE_PROFILES=telemetry` + `EEX_TELEMETRY_DSN` (`TELEMETRY_ENABLED=1` is an optional fail-fast assertion), plus the `GLITCHTIP_*` secrets in [DEPLOY.md](DEPLOY.md) — **owner deployment only** (root `docker-compose.yml`); not in the self-host bundle |

With these options off, local sign-in still gives you library browsing and playback,
owner-controlled invites and local-first recommendations.

</details>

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

**Platforms.** The release workflow tests both layouts and native archives on
Linux amd64 and arm64 before publishing. After publication, it checks both
public install commands on amd64. [Verify images](.github/workflows/verify-images.yml)
also boots the five separate service images on both architectures.

- **Linux** (Ubuntu, Debian, …) — amd64 and arm64 (Raspberry Pi 5 class), native.
- **macOS** — Docker Desktop (or OrbStack/colima); Apple Silicon runs the arm64 images at
  native speed, Intel Macs the amd64 ones. Claim at `http://localhost:3001` on the Mac itself.
- **Windows** — Docker Desktop with the WSL2 backend; run the installer **inside a WSL
  (Ubuntu) shell**, not PowerShell — it's a POSIX script. `MEDIA_PATH` can point at
  `/mnt/c/...`, though a path inside WSL's own filesystem scans faster.

Use CPU encoding on arm64. The split gateway can fall back to yt-dlp for
trailers when the native resolver is unavailable.

</details>

<details>
<summary>Apple <code>container</code> and Microsoft WSL Containers</summary>

The images use the OCI format. An earlier check of the standalone gateway
image on Apple `container` 1.0 (macOS 26, Apple Silicon) reached the web app
and sign-in. That test covered one image. The installer also needs a Docker
daemon and Compose features such as service discovery and health-ordered
startup. Running one image on Apple `container` or Microsoft `wslc` does not
exercise that path. Use a Docker environment for the commands above.

</details>

## Try antenna TV without an antenna

`scripts/try-antenna.sh` starts the app on your own computer with a software
tuner and made-up channels, already signed in: live TV, a guide, recording and
series recording. It needs Docker, or Rust, Node and ffmpeg. See
[scripts/try-antenna.md](scripts/try-antenna.md) for what to try, how to stop it
and what it cannot show.

## Quick start (development)

Use Node.js 26, npm, the [pinned Rust toolchain](rust-toolchain.toml), a
C/C++ build toolchain, FFmpeg 6 or newer and `ffprobe`. From a fresh checkout
in a POSIX shell, start the web app and gateway together.

```sh
npm ci --ignore-scripts &&
export EMERALD_SECRETS_DIR="$PWD/data" &&
GATEWAY_HOST=127.0.0.1 IPTV_DISABLED=1 ALLOWED_ORIGINS=http://localhost:5173 npm run dev
```

Open [localhost:5173](http://localhost:5173) after Cargo finishes compiling.
Vite proxies `/api` to port 3001. The gateway generates missing development
secrets in the ignored `data/secrets.env` and prints the one-time code on
an unclaimed install. Keep the code and the file private.

This starts the browser and gateway without live TV or a library service.
For playback, use [the embedded build](#build-from-source) or
[add the local services](#full-stack-development).

## Architecture

Every client calls the Rust gateway at `/api`. In the default installation,
one process runs the gateway and four internal services on loopback. The
diagram follows a Play request in the **five-container layout**. Only
the gateway publishes a host port. See [architecture and trust boundaries](ARCHITECTURE.md)
for the owner deployment and storage paths.

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  viewer["Web, phone or TV player"] -->|"Play"| gw["Rust gateway · 3001"]
  gw -->|"Check access"| source{"What are you watching?"}
  source -->|"Library title"| mc["media-core · 8002"]
  source -->|"Live channel"| live["IPTV · 8004"]
  mc --> delivery{"Which delivery is granted?"}
  delivery -->|"Progressive"| direct["Direct play"]
  delivery -->|"HLS"| tc{{"Transcoder · 8003"}}
  live -->|"Tune"| feed["Network tuner or IPTV provider"]
  direct --> stream["Play through the gateway"]
  tc --> stream
  feed --> stream
  classDef client fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef choice fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef core fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class viewer,stream client
  class source,delivery choice
  class gw core
  class mc,tc,live,direct,feed service
```

<details>
<summary>Web stack, service ports, data stores and ranking privacy</summary>

| Service | Container port | What it handles |
|---|---|---|
| `eex-gateway` | 3001 | `/api` for all clients. Members, invites and devices in `server.db`. Optional private access through Tailscale Serve. |
| `media-core` | 8002 | Library, artwork and direct play. `media.db` and read-only access to the media folder. |
| `transcoder` | 8003 | HLS sessions for files that need them. Reads the same media folder. |
| `iptv` | 8004 | Live TV and guide data, recordings and `iptv.db`. |
| `eex-recommender` | 8000 | Rankings and feedback in `exchange.db` with sqlite-vec. |

The gateway also connects to Sonarr, Radarr, SABnzbd and TMDB when configured.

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
  `ALLOW_EXTERNAL_RANKING=1`. When external ranking is explicitly enabled and used, requests go
  to the provider the member chose, or else the household's: Anthropic, or any OpenAI-compatible
  address, a model on the local network included. The server filters the household library,
  rejections, likes, dislikes, and recent titles locally and sends that provider only public
  candidates with release years and approximate genre preferences. In v0.10.0, when
  external ranking is opted in and used, it can send library and rejection lists, likes, and
  recent titles (not all dislikes) to Anthropic. Configured TMDB and other external lookups stay
  separate.

</details>

## Authentication

A new installation can be claimed once. Before that, the gateway serves the
web shell, `/api/health`, `/api/setup/status`, `POST /api/setup/claim` and a
release-only `GET /api/version`. Other API calls return `503 server_unclaimed`.
An existing installation or configured `ADMIN_SUBS` keeps setup closed.
See [login and owner recovery](docs/operations/login-auth-runbook.md).

<details>
<summary>Local accounts, external providers, invitations and pairing</summary>

Read `/api/setup/status` for local sign-in availability and `/api/auth/methods`
for configured external providers after setup.

- **Local accounts** use a name and password. A member needs an invitation
  to create one after the owner claim.
- **Sign in with Apple** and **Google** verify provider identity tokens.
- **WorkOS AuthKit** supports browser, email and native sign-in.
- **Plex** supports PIN pairing where configured.

A phone link returns the member's own provider and subject to the linked
device. The server issues device credentials. The Apple client stores
the paired account using its server and member identity.

Access comes from an active membership, an identity listed in `ADMIN_SUBS`,
an invite or a verified share on the configured Plex server. Provider subjects
include the namespace, for example `plex:<id>` or `workos:user_<id>`.
The browser uses an encrypted session cookie and checks `/api/me` before
showing the dashboard. Invite redemption is atomic.

</details>

## Backend surface (`/api`)

The [API reference](docs/API.md) covers methods, paths and access checks.
The [gateway router](crates/gateway/src/app.rs) combines authentication,
accounts, requests, downloads, live TV, recording, metadata, recommendations
and telemetry. `USE_MEDIA_CORE=1` enables the library and transcoding proxies.
[Origin checks](crates/auth/src/csrf.rs) distinguish browser credentials,
device pairing and playback URLs.

## Build a client or a server that speaks Emerald

The part of the API that other programs can rely on is a versioned contract.

- **[spec/CONTRACT.md](spec/CONTRACT.md)** has the rules: versions, capabilities, and
  what the levels Core, Live, Agent and Layout mean. Core is stable. Live has no
  checks yet, and Agent and Layout are provisional.
- **[spec/openapi.yaml](spec/openapi.yaml)** describes every Core request and
  answer. Generate a client from it, or validate against it.
- **[crates/conformance](crates/conformance)** checks any server over HTTP and
  prints pass or fail per check, with the section it proves.

```bash
cargo run -p emerald-conformance -- --base http://localhost:3001 --token "$TOKEN"
```

`TOKEN` is a [device token](spec/CONTRACT.md#53-signing-in). This repository's own
gateway has to pass the same checks in `cargo test -p emerald-conformance`.

## Full-stack development

Start each service from the repository root in its own terminal. Set
`export EMERALD_SECRETS_DIR="$PWD/data"` in **each** shell, including the
gateway's. All five Rust services can read the same generated secrets.
Keep this directory private and separate from a real installation.

The gateway reads its process environment. For optional integrations, copy
only the settings you need from [the development template](.env.example)
into an ignored `.env.local`. If you wrote it as a shell file with quoted
values, export it before starting the gateway.

```sh
set -a
. ./.env.local
set +a
```

Use the [development command](#quick-start-development) with the flags in
the sections below. For example, to enable the library on the default service
ports, run this in the gateway terminal after starting media-core.

```sh
export EMERALD_SECRETS_DIR="$PWD/data"
GATEWAY_HOST=127.0.0.1 USE_MEDIA_CORE=1 IPTV_DISABLED=1 npm run dev
```

<details>
<summary><strong>Recommender</strong> — Rust, port 8000</summary>

```bash
# DB defaults to ./data/exchange.db and migrates on first open.
# For initial ingest, supply TMDB_API_KEY or TMDB_READ_ACCESS_TOKEN privately.
cargo run --release -p recommender -- ingest --mode bootstrap
RECOMMENDER_MODEL_DIR=/path/to/all-MiniLM-L6-v2 cargo run --release -p recommender -- featurize
cargo run --release -p recommender     # serves :8000
```

`RECOMMENDER_MODEL_DIR` holds `config.json`, `tokenizer.json` and `model.safetensors` of
all-MiniLM-L6-v2 at revision `c9745ed` (the image bakes them in at `/srv/minilm`).
Plain-language search (`RECOMMENDER_SEARCH_ENABLED=1`) also reads `RECOMMENDER_SEARCH_MODEL_DIR`,
the same three files of `thenlper/gte-small` at revision `17e1f34` (`/srv/gte-small` in the image).

Set `USE_LOCAL_RECOMMENDER=1` and `RECOMMENDER_URL=http://localhost:8000`
on the gateway. Both processes must use the same `RECOMMENDER_EVENT_SECRET`,
supplied by the shared secrets directory above. For plain-language search
also set `PLAIN_SEARCH_ENABLED=1` on the gateway. The standalone recommender
binds port 8000 on all interfaces, so keep it on a trusted development network.

</details>

<details>
<summary><strong>media-core</strong> — Rust, port 8002</summary>

```bash
MEDIA_CORE_PORT=8002 MEDIA_DB_PATH=./data/media.db \
  MEDIA_LIBRARY_PATHS="/path/to/your/media" \
  MEDIA_TRANSCODER_URL=http://127.0.0.1:8003 \
  cargo run -p media-core --bin media-core
```

The gateway defaults to `MEDIA_CORE_URL=http://127.0.0.1:8002` in development.
Omit `MEDIA_TRANSCODER_URL` on media-core for direct play only. Requests
that need conversion will return 503. The receiver's
`MEDIA_INTERNAL_PRINCIPAL_MODE` defaults to `off` for development.
Production Compose uses `enforce` with the same `INTERNAL_PRINCIPAL_SECRET`
on both sides.

</details>

<details>
<summary><strong>Mock library</strong> for web development, port 8095</summary>

The mock replaces media-core. The Rust gateway still runs. The fixtures
include 12 movies, three shows, saved watch progress and placeholder artwork.
They support direct play only.

```bash
npm run dev:media-mock
```

In a second terminal, point the gateway at the mock.

```bash
export EMERALD_SECRETS_DIR="$PWD/data"
GATEWAY_HOST=127.0.0.1 USE_MEDIA_CORE=1 IPTV_DISABLED=1 \
  MEDIA_CORE_URL=http://127.0.0.1:8095 npm run dev
```

The mock ignores the internal identity header. In development the gateway
can omit it when no secret is set. A `502 principal_mint_failed` means the
gateway attempted to create that header and failed.

</details>

<details>
<summary><strong>Transcoder</strong> — Rust, port 8003 (needs <code>ffmpeg</code> on PATH)</summary>

```bash
TRANSCODER_PORT=8003 TRANSCODER_MEDIA_ROOT="/path/to/your/media" \
  cargo run -p transcoder --bin transcoder
```

Use the same absolute library path as media-core. Set `TRANSCODER_FFMPEG_BIN`
to override the executable. The gateway defaults to the same loopback
transcoder address as the media-core example. Hardware conversion needs a
supported device. The software H.264 encoder works without an Intel GPU.

</details>

<details>
<summary><strong>Live TV and recordings</strong> on port 8004</summary>

```bash
cargo run -p iptv --bin iptv
```

Remove `IPTV_DISABLED=1` from the gateway command. Its development default
for `IPTV_SERVICE_URL` is `http://127.0.0.1:8004`. Configure the tuner or
provider on the IPTV service. For recording, set `DVR_ENABLED=1` on both
the gateway and IPTV. For a local test with made-up channels, use
[the antenna demo](scripts/try-antenna.md) instead.

</details>

See [the owner Compose file](docker-compose.yml) for the NAS hardware,
Sonarr, Radarr, SAB, telemetry and tunnel settings.

## Build & test

```bash
npm run build      # tsc -b && vite build
npm test           # vitest run (SPA + repo contracts)

cargo test --locked --workspace --all-targets
```

See [the maintainer checks](CONTRIBUTING.md#how-the-maintainer-runs-the-suites-locally)
for lint, coverage and browser tests.

<details>
<summary>Verify a first frame, measure live TV and exercise browser playback</summary>

On Linux or macOS with Python 3, FFmpeg and FFprobe, these commands run
the first-frame checks from the [integration workflow](.github/workflows/e2e-integration.yml)
with a generated movie, temporary accounts and databases on loopback.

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

</details>

## Node runtime policy

Use **Node 26** for web development and builds. A base-image upgrade alone
leaves the other declarations unchanged.

<details>
<summary>Where Node is pinned and what to change together</summary>

The project targets **one** Node line at a time — currently **Node 26**. `engines.node` is a hard
floor equal to the line we ship, not a wider compatibility promise: it says `>=26` because nothing
below 26 is tested.

These declarations must always agree:

| Where | What |
| --- | --- |
| [`.nvmrc`](./.nvmrc) | local development runtime |
| [`package.json`](./package.json) → `engines.node` | the supported floor |
| [`package.json`](./package.json) → `@types/node` | typings major |
| [`Dockerfile`](./Dockerfile) | the `FROM node:<n>-slim@sha256:…` SPA build stage (`spa-on`) |
| [`.github/workflows/ci.yml`](./.github/workflows/ci.yml) | the `node-version:` inputs |
| [Integration](.github/workflows/e2e-integration.yml) and [advisories](.github/workflows/advisories.yml) | Each workflow sets its own `node-version`. |
| [Release workflow](.github/workflows/publish-images.yml) | Build the embedded web app and test native archives. |
| [Antenna demo](scripts/try-antenna/Dockerfile) | Both its web build and its runtime use Node. |

The gateway image runs Rust. The antenna demo also uses Node to serve the
local demonstration. Check both Dockerfiles and all workflow inputs when
updating a runtime.

Check the [Node release schedule](https://nodejs.org/en/about/previous-releases)
before planning an upgrade and update the files in the table together.

</details>

## Deploy

The [default bundle](selfhost/docker-compose.one.yml) runs the `emerald`
program. The [split bundle](selfhost/docker-compose.yml) runs the gateway,
media-core, transcoder, IPTV and recommender separately. Both can add
Tailscale. The [owner deployment](DEPLOY.md) uses a separate Compose
configuration for the NAS, Cloudflare Tunnel, Netlify and optional GlitchTip.

## Documentation

- **[Device builds and pairing](clients/README.md)** and the [on-device checklist](clients/DEVICE-DAY.md).
- **[Releasing](docs/RELEASING.md)** covers the release gate, signed downloads and automatic rollback.
- **[Playback rig](rig/README.md)** and **[fault simulator](sim/README.md)** exercise playback and recovery.
- [Shared Swift and Rust contracts](crates/emerald-contracts/README.md) cover identity and playback formats.
- **[ARCHITECTURE.md](./ARCHITECTURE.md)**: services, trust boundaries, data stores, and the
  request flow across the backend and its sidecars.
- **[CHANGELOG.md](./CHANGELOG.md)** records release history.
- **[CONTRIBUTING.md](./CONTRIBUTING.md)**: contribution policy, bug/security reporting, local
  test commands.
- **[SECURITY.md](./SECURITY.md)**: vulnerability reporting scope and process.
- **[DEPLOY.md](./DEPLOY.md)**: NAS setup and ongoing deploys.
- **[scripts/RECOVERY.md](./scripts/RECOVERY.md)** — offline encrypted recovery bundle
  workflow introduced in v0.11.0 using the optional `age` CLI,
  alongside the existing generation-only restore drill in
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

The Rust gateway serves browser and native clients. EmeraldMobile and
EmeraldTV share the same account and playback contracts. The separate
`theemeraldexchange-apple` project owns the shipping Swift package, Apple
builds and distribution. This repository provides device pairing, media
and live playback, the account APIs, and the canonical [test vectors](tests/vectors).

## License

Proprietary. The repository is **public** — the self-host installer above fetches `selfhost/install.sh`
straight from it — but publication is not a license: third-party redistribution and derivative works
are not granted. See **[LICENSE](./LICENSE)**.

One exception: the published contract in [`spec/`](./spec) is under the **[MIT License](./spec/LICENSE)**,
so anyone may build a server or a client from it.
