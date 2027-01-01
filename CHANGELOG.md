# Changelog

All notable changes to The Emerald Exchange are documented in this file. The
format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The
project has shipped continuously from a single working branch since its first
commit on 2026-05-08, so this history is organized by month rather than by
per-feature release. The current package version is 0.11.3.

## [Unreleased]

### Added

- An AI page on the website, opened from the account menu. Members choose the
  service, model, key and spending limit for their suggestions, test them and
  forget them. Administrators set the same for the household, decide whether
  members may bring their own, and list the home addresses that may be used.
  The page states what is sent before the first save. It replaces the "Your AI
  key" card in the menu, and can also remove only the saved Claude key or an
  old key left in the browser.

### Changed

- A Claude key an older version saved in the browser is no longer copied to the
  server by itself. The AI page offers the copy, after the same agreement as a
  save, and can remove the key from the browser instead.

## [0.11.3]

### Fixed

- Let native Dolby Vision Profile 8 playback start while picture subtitles
  are prepared. Completed picture and text tracks remain available.
- Serve native trick-play playlists only when the video rendition is available,
  including for pre-encoded titles.

### Changed

- Verify anonymous public installations for both Docker layouts on amd64
  and arm64.

## [0.11.1]

### Fixed

- Prepare matching forced picture subtitles during cold playback. Web and
  native HLS players receive timed PGS, DVD and DVB captions as they become
  available, with the completed track continuing in the same playback item.
  Cold resumes read a bounded window near the saved position.
- Keep native HLS subtitles aligned with the title timeline when resuming
  and backfilling video segments.

## [0.11.0]

### Added

- Offline encrypted recovery bundle workflow in `scripts/recovery_bundle.py` and
  `scripts/RECOVERY.md` using the optional `age` CLI, alongside the existing
  `scripts/verify_backup.py` generation-only restore check.
- Live admin-only subtitle preparation schedule routes
  (`GET` and `PUT /api/media/subtitles/schedule`) wired into account menu →
  Playback → Subtitle preparation (`GET` reads, `PUT` persists in `media.db`,
  and changes apply within 60 s when idle so an active file can finish, while
  worker count, cache cap, and `TZ` stay manual startup config).
- Explicit on-demand picture subtitle preparation (`POST
  /api/media/subtitles/:kind/:id/prepare-picture`) and a **Prepare picture
  subtitles** action in the player subtitle menu for an authorized member's
  actively playing `movie`, `episode`, or `video`. It prepares
  primary eligible picture tracks for the requested title only, honors
  `TRANSCODER_PLAY_OCR_MBPS=off` and load limits, can take several minutes, and
  leaves `TRANSCODER_PLAY_OCR_MBPS` defaulting to `quick` (no full-length scan
  on ordinary playback).
- Per-account **Wait for picture subtitles** opt-in under account menu →
  Playback (default off, stored separately per signed-in user on this device).
  When enabled, opening an eligible movie, episode, or video with missing
  picture subtitles holds mounting playback on that initial start while reusing
  subtitle polling and on-demand preparation, with an immediate **Play now**
  option and no hold on in-place episode swaps.

### Changed

- External suggestion ranking (`ALLOW_EXTERNAL_RANKING=1` with local ranking
  off) now filters the household library, rejections, likes, dislikes, and
  recent titles locally and sends Anthropic only public candidates with release
  years and approximate genre preferences. Configured TMDB and other external
  lookups remain separate.
- First-play picture-subtitle OCR (`TRANSCODER_PLAY_OCR_MBPS`) now defaults to
  `quick` for low-priority OCR on small files (`<=32 MiB`, one worker, 20 MB/s
  target, 60 s cap, yielding to load), with `off` to disable and a positive
  integer MB/s for full-file opt-in after a 20 s quiet period.
- Copied-video HLS decode recovery now triggers one automatic re-encode attempt
  during active, visible playback and stays manual when paused, hidden,
  reviewing, or after a stop timeout.

### Fixed

- The installer creates a private `.updater` directory and retries transient
  download failures when using `curl`. The setup commands now stop if folder
  creation or the download fails.

## [0.10.0]

### Added

- Offline `scripts/verify_backup.py` backup check and staging tool for operators
  verifying backups ahead of a restore.
- Admin-only Subtitle preparation section under account menu → Playback showing
  current library subtitle readiness and generating a preview of three `.env`
  lines (`MEDIA_SUBTITLE_WINDOW`, `TRANSCODER_OCR_THREADS` and
  `TRANSCODER_SUBCACHE_MAX_MB`). Operators set `TZ` separately, live first-play
  OCR is unchanged, and applying the draft requires editing `.env` and rerunning
  the installer or recreating services so existing installs stay unchanged on
  upgrade.
- Home's Tonight row: titles already in the library that the people watching
  have not finished, best pick first, each with its reason; a click plays it.
  Only admins can add other members to "Who's watching?" unless
  `TONIGHT_SHARED_PICKER=1`. Members' finished titles, imported Plex plays
  included, are kept for this row alone (migration 0012, `watch_history`) and
  do not change the suggestion strip.
- Automatic updates on a new install with a local Docker daemon run in a second
  small container that installs signed releases and restores the previous
  version, databases included, if startup fails. Updates normally wait for
  quiet hours (`EMERALD_UPDATE_HOURS=2-6` by default) while nobody is watching
  or recording, move to any idle hour after 3 days behind, and after 7 days
  behind can interrupt playback or a recording during quiet hours. Set
  `EMERALD_UPDATES=off` in `.env` to turn them off, or rerun the installer with
  `EMERALD_UPDATES=on` to opt in on an existing server. The administrator sees
  the running version, any waiting update and how the last update ended in the
  account menu.
- `EMERALD_BUNDLE=one sh install.sh` in the folder of a five-container server
  (version 0.9 included) moves it into one container: databases, secrets,
  files and recordings are copied, everybody stays signed in, the old volumes
  stay as a backup, and a move that fails starts the old server again. People
  who used a passkey get a password (`emerald --passkey-passwords`).
- The installer works without a Compose plugin or with an old one, on Docker
  from 19.03, with `sudo`, with a media folder only another user may read, with
  port 3001 taken, and with any character in the folder name. What it cannot
  work around it says in one sentence.
- Movies and TV Shows, and search, show the media folder on a server without
  Radarr and Sonarr. Both tabs were hidden there, so the default install had
  no way to open a film.
- First-run owner claim: a server with no `ADMIN_SUBS` and no admin member
  prints a one-time claim code at startup (also written 0600 to `claim-code`
  beside `server.db`). Entering it in the browser with a name and password
  creates the owner as a local account, so a new install needs no sign-in
  provider and no `.env` edit. Until claimed, the server answers only
  `/api/health`, its release, the SPA shell and `/api/setup/*`. Five wrong codes replace
  the code and lock claiming for ten minutes. `ADMIN_SUBS` is unchanged and
  turns the claim off.
- Local accounts (name and argon2id password, `local:<ulid>` subs): sign-in at
  `POST /api/auth/local/login`, and `POST /api/auth/local/signup` redeems an
  invite into one, so invites work with no provider configured. Both are 404
  on an install that has a provider and no local account.
- `POST /api/media/playback/{kind}/{id}` takes `original_file: true` from a
  client that opens the original file itself. It is granted the file as it is,
  whatever the container, sound or Dolby Vision, within its `max_bitrate`.
  Browsers do not send it and keep the same decisions.
- `ORIGINAL_DECODERS=dts,truehd,dolbyVision7` lets the Apple apps decode those
  formats on the device (`originalDecoders` on `/api/limits`). Unset, the server
  converts them as before.
- Casting to a Chromecast from the web client, off until `VITE_CAST_APP_ID` is
  set (`clients/chromecast/README.md`): a Cast button in the film, episode and
  live players, a "now casting" panel and bar with seeking, tracks, volume and
  episodes, and playback handed back where it stopped. The build then publishes
  the receiver page at `/cast/`.
- "Find a moment": type a remembered line of dialogue in Search and playback
  starts at that second (`POST /api/search/moments`). media-core indexes the
  library's text subtitles, embedded and beside the files, into `moments.db`.
  Off unless `MOMENTS_ENABLED=1`.
- One command from nothing to a running server: `install.sh /path/to/media`
  pulls, starts, waits until healthy and prints the address and the owner's
  one-time claim code. It runs the whole server in one container
  (`docker-compose.one.yml`); `EMERALD_BUNDLE=services` installs the five
  containers instead, which alone have trailers, Whisper subtitles, the
  recommender's text model and Intel hardware conversion. An install keeps the
  bundle it was made with, and asking for five containers beside one is refused.
  `emerald --media <folder>` runs it as
  one program with no Docker. Secrets are generated on the first start.
- Watching away from home is one step: `EMERALD_REMOTE=1` (or `TS_AUTHKEY=…`)
  with `install.sh`, on a new server or one you already have. It starts the
  Tailscale profile, now in the one-container bundle too, and prints the
  private https address, the link to sign in with, or the one Tailscale setting
  to switch on. Trouble with it never fails the install.
  `tests/remote-lab/run.sh` measures it with real Tailscale clients.
- `eex-gateway reset-password [NAME]` and `emerald --reset-password [NAME]`
  replace a forgotten local password from the server machine.
- Coming from Plex: `emerald --import-plex [PATH]` (`eex-gateway import-plex` in the
  five-container bundle) imports a household's own Plex watch state, resume positions and
  collections. It reads a copy of Plex's database, matches by TMDB, TheTVDB or IMDb id, then by
  file, then by title and year, lists what it could not match and why, shows the counts and
  asks, backs `media.db` up, and writes each member's history and the collections in one
  transaction each. Only the Plex owner is mapped by itself; other accounts need
  `--plex-user "PLEX NAME=MEMBER"`. A second run changes nothing (what was carried over is
  remembered). The owner's `scripts/import-plex-*.sh` are unchanged.
- Releases are one command: `scripts/release.sh vX.Y.Z` (and the `v*` tag
  workflow, which runs the same stages) gates the tree, builds every image
  the self-host bundle references for amd64 and arm64, generates the bundle
  pinned to those image digests with `SHA256SUMS` and an Ed25519-signed
  `release-manifest.json`, installs and boots that bundle (health, served
  version, a scanned sample title, its stream bytes), verifies every image is
  pullable without credentials on both architectures, and only then moves
  `latest` and creates the release. `--dry-run` publishes nothing. See
  `docs/RELEASING.md`.
- `selfhost/install.sh` installs a release bundle (`EMERALD_VERSION=vX.Y.Z`,
  default the latest release) instead of the compose template on `main`.
- `crates/updater`: signed self-update with automatic go-back for the compose
  bundles (it stays on the one installed) and for a single binary, plus the `emerald-updater` command
  (`check`, `apply`, `rollback`, `status`, `run`).
- Web app-wide Search (`#/search`, a Search entry in the nav and on Home, and
  the `/` key from anywhere): one query reaches the library's movies and TV
  shows, episodes by title, live channels and guide programmes, and titles
  not in the library yet (Sonarr/Radarr lookup, opening the detail with Add),
  in the Apple Search tab's order. Titles open in their own tab's detail,
  channels tune in Live, upcoming programmes open their channel's guide
  (`#/live/guide:<streamId>:<startUnixSecs>`), episodes play in place.
- Self-service account deletion for the Apple clients: `DELETE /api/account/self`
  revokes the caller's membership, invites, device tokens, and per-member state
  (IPTV favorites and history, API key, passkeys, policy, feedback, watchlist,
  media-core watch state), refuses the last remaining administrator with
  `409 last_admin`, and is advertised through `accountDeletionEnabled` on
  `/api/limits` (App Store Guideline 5.1.1(v)).
- media-core `DELETE /api/media/watch` erases the acting user's watch rows.
- Own artwork pipeline: media-core serves `GET /api/media/images/{kind}/{id}?w=`
  (`kind` = `tmdb`, `album`, `audiobook` or `photo`) as a resized lossy WebP
  (EXIF-oriented, widths 92 to 1920) from a disk-capped LRU store under
  `/data/images` (`MEDIA_IMAGE_CACHE_MB`, default 2048). TMDB originals are
  fetched once (library posters after each scan, the rest on first view), and
  catalog rows carry blurhash placeholders (`poster_blurhash` on movies and
  shows, `art_blurhash` on albums and audiobooks, `blurhash` on photos). Album and audiobook covers come from folder
  images or the tag picture via lofty instead of an ffmpeg extraction.
  Migration 0016 adds the `images` table and `audiobooks.art_path`.
- Owner invites: `POST /api/admin/invites` accepts `role: 'admin'`, and the
  member who redeems that invite (or is re-granted by it) becomes an admin.
  Migration 0012 adds `invites.role`.
- The hosted privacy policy (`/privacy`) is republished from the app's canonical
  `docs/PRIVACY.md`, dated September 1, 2026: account deletion, the diagnostics
  upload switch, hosted email/Google sign-in, and YouTube's embedded player.

### Security

- Every outbound request goes through one fetcher that connects to the address
  it checked, which closes the DNS-rebind gap accepted earlier. A configured
  service that redirects to another host or port is now refused.
- Sign-in limits count per method and client address (an IPv6 client is its
  /64), so one noisy client cannot lock out the household. Tunable with
  `AUTH_RATE_LIMIT_{PIN,OAUTH,CHECK}_PER_MINUTE`.
- The web app ships a script content security policy, report-only for now.
- Native Sign in with Apple now binds each device-pair sign-in to a
  server-issued, single-use nonce (`GET /api/auth/apple/nonce`); the server
  compares SHA-256 of the raw value with the token's claim and burns it, so a
  captured identity token cannot be replayed to mint a second device token.
  Browser sign-ins are unchanged.
- Closed an admin-name escalation: the `ADMINS` display-name match now applies
  only to `plex:` and bare-numeric subs, so a WorkOS member could no longer
  self-promote to admin by setting their first name to an allowlisted value
  (016d97e).
- Confined the transcoder to `TRANSCODER_MEDIA_ROOT=/media` in both the image
  and compose file; boot now refuses to start in `log` or `enforce` principal
  mode without that root set, path confinement runs before the Dolby Vision
  pre-probe and on `/warm`, and the ffmpeg input is restricted with
  `-protocol_whitelist file` (016d97e).
- Scoped the `?t=` CSRF exemption to `/api/transcode/session/` only, closing a
  gap where cookie-minting auth POSTs were incorrectly exempt from Origin
  checking (016d97e).
- IPTV stream tokens and the recommender's `/score` endpoint now re-check
  membership and the verified internal principal at serve time rather than
  only at mint time, closing a revocation gap (016d97e).
- Added SECURITY.md and untracked internal planning documents that had leaked
  into the public repository (016d97e).

### Changed

- External suggestion ranking now requires `ALLOW_EXTERNAL_RANKING=1`, and local
  ranking (`USE_LOCAL_RECOMMENDER=1`) takes precedence even when both flags are
  set. Upgrades with local ranking off fall back to filtered Trending until an
  operator enables local ranking or opts into `ALLOW_EXTERNAL_RANKING=1`.
  Stored member records and saved keys are not deleted on upgrade, and the web
  client no longer transfers a key automatically from the old unscoped browser
  storage slot. Members can still inspect masked status or clear a saved key
  after confirmation.
- The recommender keeps its suggestion log forever; it used to drop unanswered
  suggestions after 90 days. `RECOMMENDER_REC_LOG_RETENTION_DAYS` above 0 still prunes.
- The recommender's nightly optimizer no longer sends anything to Claude. A
  tuner replays the household's own history on the box and at most recommends a
  config (`eex-recommender tuner-report`); only the owner activates one.
  `ANTHROPIC_OPTIMIZER_KEY`, `RECOMMENDER_HOLDOUT_PATH` and
  `RECOMMENDER_OPTIMIZER_*` are gone. Migration 0011 adds `tuner_report` and
  `household_lists`.
- CI compiles the five service binaries side by side from a cache that rolls
  forward with main (`scripts/ci-build-binaries.sh`,
  `scripts/ci-cargo-mtimes.sh`), and the images copy them in
  (`BIN_SOURCE=prebuilt`, `docker-bake.hcl`) instead of each compiling cold.
  The binaries are byte-identical to the per-image builds. The iptv builder
  image moves from rust 1.98 to 1.99 to match the other four. The `rust` job
  uses the same rolling cache and no longer builds the workspace a second
  time before testing it.
- The deploy gate counts only checks started by the push of the commit (or a
  manual `ci.yml` run): scheduled checks that attach to main's head hours
  later no longer turn a green commit red.
- `scripts/flake-hunt.sh` reruns the whole Rust test suite under CPU load and
  tallies every test that ever fails.
- In the self-host bundles the Tailscale profile signs in once (`TS_AUTH_ONCE`)
  instead of presenting its auth key again at every container start. The sign-in
  link no longer dies after 60 seconds, and a used or expired key falls back to
  a link instead of a restart loop.
- Search matches by words, so punctuation never decides a hit: live channel
  and VOD/series names, the guide filter and programme search (iptv), the
  Discover search (gateway) and the web library filters find "Scooby-Doo!"
  from "scooby-doo", "scooby doo" or "scoobydoo", and "Law & Order" from "law
  and order". A run-together query needs 4+ characters, so "us" no longer
  hits "Music". Programme search lists title hits before description-only
  ones.
- Deploys are gated on CI: `scripts/ci-gate.sh` (called by `deploy-nas.sh`
  and `deploy-image.sh`) refuses an unpushed HEAD, waits for in-flight GitHub
  Actions checks, and aborts on a red or cancelled one; `--skip-ci-gate` /
  `SKIP_CI_GATE=1` overrides loudly. The `rust` CI job now surfaces the
  offending fmt/clippy/test lines as public annotations, and the `audit` job
  caches its `cargo-audit`/`cargo-deny` binaries instead of compiling them
  from source on every run.
- CI builds what ships: on main the `docker-build` job pushes the backend,
  media-core, transcoder, and recommender images to GHCR as `:main` and
  `:sha-<commit>`; `deploy-nas.sh` pulls the `:sha-` images for HEAD instead
  of compiling on the NAS (`--build-on-nas` keeps the old path). The owner
  deploy bind-mounts the private YouTube resolver binary over the image's stub.
- A tracked pre-push hook (`npm run hooks:install`) runs rustfmt/clippy and
  tsc/eslint on what the push touches.
- The SPA loads TMDB posters, cast and credit photos and album art through the
  media-core image route with `srcset` and blurhash placeholders; the
  hardcoded `image.tmdb.org` bases and the old album-art route are gone, and
  nothing falls back to TMDB's CDN (Sonarr's TVDB images and YouTube thumbnails
  still load from their sources). Without media-core, TMDB posters show the
  letter tiles.

### Fixed

- Missing subtitles can now be retried in place without restarting playback.
- A DVR recording whose ffmpeg dies inside its window (killed, crashed, dropped
  by the provider) resumes while the window is open and keeps what it already
  had, in one file. Redials wait 10 s, doubling to 5 minutes, and stop after
  eight short-lived tries in a row, which leaves what was recorded playable. A
  stream that ends more than 30 s early counts as an interruption instead of a
  finished recording.
- Playback on a full transcoder scratch disk is noticed. ffmpeg writes empty
  segments there without an error, and players were answered 200 with nothing
  to play. The session now keeps what was written, answers "not ready" when
  that is nothing, logs it, and goes on when there is room.
- A missing media drive no longer erases titles and watch history. The library
  recovers when the drive returns.
- A late playback save can no longer undo completion or rewind resume progress.
- Native single-binary archives package and serve the embedded web app on
  startup, verified in local builds ahead of publication.
- Pre-publication checks verify all required self-host files for both layouts,
  checksums, release notes, manifest expiry, and the Ed25519 signature before
  tagging images or creating a release, and fail dry-runs and rehearsals when
  files are missing.

## 2026-09

Two commits landed in September before this document was written. See 0.10.0
above for 016d97e.

## 2026-08

### Auth

- Shipped WorkOS AuthKit as a redirect-flow sign-in provider, with Google and
  Apple buttons deep-linking through it (a694d81, 984cac4).
- Removed passkeys and the setup-token claim flow; `ADMIN_SUBS` became the
  sole owner-bootstrap mechanism (0182a18).
- Added native WorkOS sign-in for the Apple app (PKCE plus device token) and
  web-claimed device pairing so any member, not just the owner, can sign the
  Apple app into their account (335f5b2, 9080ecd).
- Hid Plex-only affordances for sessions signed in through a non-Plex
  provider, and restricted the admin invites panel to active invites only
  (e5470e0, 65881b2).

### IPTV / live TV

- Enforced the parental rating cap consistently across every live surface:
  the stream grant, the M3U playlist export, and every subsequent
  `playlist.m3u` re-fetch, not just at mint time (c02b6e2, e99f7cb, f76b842).
- Scoped `GET /sessions` to the calling member (admins excepted) and redacted
  other members' sub, IP, and title on a concurrency-cap 429 (541afa0,
  8402015).
- Routed EPG ingestion and Xtream catalog-sync fetches through the SSRF
  redirect guard, closing a gap where only the initial request was checked
  (9b95e0c, 1533f03).
- Fixed several SyncPlay group-state races: resolving the group before
  reading the command body, host reassignment when the host leaves or idles
  out, and version bumps on idle-prune membership changes (a591dd3, 3186be2,
  22a3d23, af7174f).
- Replaced the raw `.ts` plus mpegts.js web-live path with the shared server
  remux (HLS), and required two clean EOFs before declaring a live feed dead
  to cut false failovers (5fbc8bf, 26b9a16).

### Media library

- Added a responsive multi-column library grid with IMDb, Rotten Tomatoes,
  and Metacritic ratings on cards and in the detail modal (2f589b9, c357e13,
  e1a2b69).
- SSRF-guarded podcast feed fetches, re-checking every redirect hop
  (53a9309).

### Playback / transcoder

- Fixed HDR tone-mapping crash-loops on HDR10 sources lacking mastering-
  display metadata by tone-mapping through libplacebo instead of
  `tonemap_vaapi` (6713b3e).
- Extended the libplacebo tone-map path to AV1/VP9 via CPU decode plus
  Vulkan, then made AV1/VP9 and 10-bit H.264 (Hi10P) CPU-decode outright,
  since full-hardware VAAPI decode fails on them (bdfde1f, cb9ebe2).
- DVR recordings now wait for ffmpeg's real process exit before being marked
  completed, and honor the concurrency-cap rejection instead of spawning
  ffmpeg over the limit (3e3949d, 6f4652b).

### Ops / deploy

- Attached OCI provenance labels to published images and moved CI to Node 25
  to match the shipped image (0ea7d4c, 8b3d7a8).
- Gave `nas-safe-build` a fallback to bare `ssh` when GNU `timeout` is absent,
  fixing builds initiated from macOS (d7b3129).

## 2026-07

### Auth

- Shipped the first-owner claim flow: a setup token, an admin members row,
  and a closed fall-open so a fresh install cannot silently grant ownership
  (98a1475).
- Ran a large login-reliability hardening pass (2026-07-18) covering session
  truth, provider polling, revocation actors, and bootstrap origins: Plex
  polling was serialized and rate-limited per identity, browser session
  truth is now confirmed against `/api/me` rather than trusted from the
  provider response, member revocation actors are revalidated, invited
  passkey registration and ownership writes were made atomic, and session
  expiry classification was hardened end to end (4a0e867, 8177d15, ab23aed,
  f780389, 0fa8d96, ad33f65, b370c98).
- Stopped force-logging users out on a 403; only an actually expired session
  now clears client-side auth state (203fcbc).

### Playback / transcoder

- Shipped HLS trick-play (I-frame scrubbing thumbnails) behind
  `TRANSCODER_TRICKPLAY`, then defaulted it on along with Dolby Vision
  passthrough behind its own flag (02a5dee, 8443ef6, b7570d7).
- Added switchable in-band audio and `EXT-X-MEDIA:TYPE=AUDIO` alternate
  renditions for native (AVPlayer) clients (5bd401f, 342f9c5).
- Bounded trick-play thumbnail decode so it cannot brown out the NAS, and
  added a per-read input timeout to live remux ffmpeg so a half-open
  provider socket exits instead of wedging the session (8b60422, 66b3180).

### IPTV / live TV

- Added watch-together SyncPlay groups with shared transport state
  (6daef03).
- Built dead-feed failover across sibling channels with an explicit
  `channel_offline_upstream` state and a remux concurrency clamp
  (1732a62, 8812362, cf54478).
- Gated VOD, series, catchup, favorites, and history routes behind
  `requireSection('live')`, and enforced the parental rating cap and live
  upstream connection cap on scheduled DVR recordings (7f5d7a4, c896b77,
  a2e3134, ca43e81).

### Media library

- Added a minimal music library (scan, browse, direct-play audio), then
  photos, audiobooks, podcasts, per-user video playlists and collections,
  subtitle download via OpenSubtitles, and Whisper transcription
  (e0a76cf, d4fc1a0, a0f8c09, b4968bf).
- Added a per-user watchlist store with routes and tests (c5cc243).
- Stopped transient TMDB failures from poisoning negative caches and
  re-searching enriched shows on every scan, and negative-cached
  unmatchable movies and ffprobe failures the same way (9a07d12, 115f604,
  696f3a6).

### Ops / deploy

- Made every optional integration (Plex, the *arr/SAB stack, telemetry)
  boot-optional, and had the backend serve the SPA same-origin so a browser
  can reach the product without Netlify (949bc98, 9a3dfbc).
- Profile-gated optional compose services and added a Tailscale Serve
  private-remote profile (3ff9ad7).
- Verified published images boot on native amd64 and arm64 runners as part
  of CI, and documented the Apple `container` / Microsoft `wslc` runtime
  support gap (720d24f, be73105).
- Fixed GlitchTip delivery end to end (event ID plumbing, internal DSN, an
  auto-installed watchdog) and added a cloudflared stale-netns watchdog with
  a self-test (e5ff63a, e394845).

## 2026-06

### Auth

- Enforced `nbf`/`exp` JWE claims inside the device-token verify chokepoint,
  and moved to identity-keyed rate-limit buckets so a rotating IP could not
  evade the limiter (616ce9e, 5f791bb).
- Stopped leaking the host's IP by creating Plex PIN and device PINs
  client-side instead of server-side (03ed7f6, 56acb59).
- Added independent non-Plex login (Apple, Google, passkeys), and advertised
  the real set of supported `auth_mode`s from `/api/version` (a9863e0,
  f8f00e0).
- Closed a device-token allowlist bypass and a cross-provider admin
  escalation path (from May's audit) and closed remaining M1 session grace
  windows (22e768c).

### Playback / transcoder

- Landed the full hardware VAAPI pipeline (GPU decode, tone-map, scale) and
  Intel QSV hardware H.264 encode, replacing jellyfin-ffmpeg with Debian's
  stock ffmpeg plus VAAPI (76ce30c, 462d8f9, 5208315).
- Fixed playback actually starting end to end: warm-up wait plus HLS error
  recovery, correct realtime throttling, and treating a clean ffmpeg exit as
  session-done rather than an error (0d4b179, a1ff938).
- Made the transcoder supervisor the sole owner of the ffmpeg process so a
  kill signal reaches the real process, and had crash-respawn resume from the
  furthest-encoded position (3de01a1, 57a39e5).
- Fixed HLS resume and seeking across both re-encode and copy-remux paths:
  absolute position reporting, full-timeline VOD manifests, `EXT-X-ENDLIST`
  on finite VOD, and forward-seek re-granting instead of dying (6431572,
  0189b09, bb9dffa, ba5f4d3, 7d83b95).
- Played Dolby Vision via a libplacebo RPU re-encode, and downmixed
  transcoded audio to stereo plus re-encoded non-AAC audio for browser MSE
  compatibility (2aedc65, 3f023da, f08a027).

### IPTV / live TV

- Decomposed the 1,500-line IPTV route file into services with typed row
  mappers (4e88d20).
- Shipped DVR phase 1 and 2: scheduling, listing, and canceling recordings,
  plus the ffmpeg recorder engine, playback, and scheduler (75324b1,
  84bb0ae).
- Fixed live cable stability: normalized broken upstream timestamps, gave
  live grant tokens a 12-hour TTL instead of freezing at 5 minutes, and
  re-encoded non-H.264 live channels to H.264 so every channel plays
  (75b86a2, e870c63, b01587b).
- Validated the forwarded `Host` header against `ALLOWED_ORIGINS` before
  minting playlist URLs, and capped simultaneous upstream provider
  connections (227de0b, e550552).

### Media library

- Hardened the Rust scanner: moved blocking file I/O off the async runtime,
  opened `media.db` in WAL mode with a busy timeout, pruned deleted files and
  reaped orphan watch state after each scan, and stopped `INSERT OR REPLACE`
  from destroying watch state on rescan (f690a80, fa5511f, c635a72, cd94665).
- Gated TMDB matching on title confidence instead of blindly taking
  `results[0]`, and stopped TMDB matches from collapsing remakes into
  originals (c99466f, 53a06fc).
- Denied direct play of 10-bit H.264 (Hi10P) on profile, since it cannot be
  played back reliably in-browser (a8a9562).
- Added intro/credit markers ("Skip Intro") and denormalized show/movie
  metadata onto watch rows for faster reads (6daddaa, 73c1185).

### Recommender

- Shipped the production "fused" recipe combining content-based and
  cast/crew item-based re-ranking (ffdcb2c).
- Closed the implicit-feedback loop: watches now feed back in as a positive
  signal (477e1d1).
- Decomposed the suggestions god-file into typed services (TMDB client,
  library cache, prompt building, validation) as a dedicated refactor wave
  (09b11e4, 7418bfd, d6433f5, 36ec8c1, ba66fb2).
- Fixed a cold-boot crash-loop on a fresh `/data` volume, and clamped KNN `k`
  to sqlite-vec's 4096 cap after every `/score` call started 500ing past it
  (63df128, 8c98708).

### Apple app support

- Added a native Rust YouTube extractor (iOS-client resolution) as phase 1 of
  trailer support, and brought the desktop TV guide to parity with the Apple
  app's now/next detail pane (0e9b6e8, 851c9ec, 89f1c6c).

### Ops / deploy

- Made cargo fmt and a dependency vulnerability audit hard CI gates, and
  pinned every GitHub Action to a full commit SHA (3ac5ba6, 9557c3a,
  ceff2e0).
- Reworked the deploy script to ship a `git archive HEAD` payload, gate on a
  clean tree, and health-gate the full stack with an automatic rollback to
  the newest timestamped generation on failure (b91502a, 01da2d6).
- Hardened the NAS build path: a self-throttling, fork-free build watchdog
  with memory floors and incremental cache mounts (12bb552, 1d77c17).

### Security

- Rate-limited passkey and device auth, and stopped Plex-admin routes from
  leaking host IPs (c69538f).
- Closed remaining SSRF gaps in the egress guard, including special-purpose
  IPv4/IPv6 ranges, and documented the residual DNS-rebind TOCTOU risk
  explicitly rather than silently accepting it (cb8121a, 2edbe3a).
- Ran the server as non-root uid 10001, removing the last root container in
  the deployment (1a65199).

## 2026-05

The initial build-out month: the product went from a single-page dashboard
prototype to a multi-service stack with IPTV, a Rust media-core, hardware
transcoding, and encrypted sessions in about three weeks.

### Auth

- Landed Plex OAuth, a role-gated API backend, and the first login screen
  (3c23252).
- Encrypted session cookies (moved from a signed JWT to JWE A256GCM), and
  rejected legacy tokenless sessions once the Plex gate was configured
  (af76afe, ffb7f61).
- Added the members/invites data layer and wired parallel Sign-in-with-Apple
  plus Plex paths through shared invite and members authorization
  (d27bcfa, 2596cc9).
- Shipped WebAuthn (passkey) login and registration, and closed a
  cross-provider admin escalation plus a device-token allowlist bypass in
  the same week (1da9204, 8fbae3c).
- Added Apple device-flow PIN pairing with Bearer middleware for the future
  native app (ad66d57).

### Playback / transcoder

- Scaffolded the M4 capability-driven transcode service and handed off
  transcode-required streams from media-core to it (21e0e41, 180c334).
- Hardened the ffmpeg-HLS session lifecycle: SIGTERM trapping for graceful
  shutdown, a boot-time real-ffmpeg verification gate, and non-root
  container execution (b2a17f3, 7485e84).
- Confined the transcoder's `source_path` grant to `TRANSCODER_MEDIA_ROOT`,
  the first version of the path-confinement guard later hardened again in
  the 2026-09-01 security fix (55c1399).

### IPTV / live TV

- Built the entire IPTV core in a single week (2026-05-25 to 2026-05-31):
  SQLite schema, Xtream client, catalog and EPG parsers, HMAC stream tokens,
  concurrency tracking, live/VOD/series grant routes, and the player
  component (1fb7ad5, 24641d6, 234ac2b, 9bdeb72).
- Added a signed `playlist.m3u` export with per-channel signed URLs, then
  closed an SSRF hole in the segment proxy by enforcing public-HTTPS-only
  egress (1def2e2, 1bf56ae).
- Lifted EPG guide coverage roughly 15-fold (about 806 to 12,500 channels)
  by adding name/alias matching and a third-party supplemental EPG source
  (d1334f6, c3828de).
- Hardened M3U export against injection and made the export secret
  comparison constant-time (fb10fe8).

### Media library

- Scaffolded the M3 Rust media-core: library server, Hono proxy, TMDB
  enrichment, background scanning, and an episodes route (0420192,
  4543353, 1864253).
- Closed a watch-state IDOR and enforced the stream contract as part of an
  auth-posture hardening pass, and gated the `/scan` trigger behind the
  admin role (260e854, 67063f1).
- Deduped movies on `tmdb_id` to avoid unique-constraint collisions, and
  backfilled episode/show metadata with rate-limit hardening (0126e4f,
  8a2ccda).

### Recommender

- Replaced per-request Claude calls with a local recommender sidecar plus a
  nightly Claude optimizer (efa0274).
- Shipped a real holdout example and JSONL generator so the optimizer's
  auto-promotion eval gate actually wires up (503e1eb).
- Ran a 21-iteration automated hardening loop (`codex-loop`) over the
  recommender and suggestions code, covering explicit transaction handling,
  feedback attribution clearing stale data, and TMDB query-parameter auth
  (f6ff0e4, f6a5253, 81f6bd8).
- Added an internal-principal bridge (`mintInternalPrincipal`) so the
  backend's calls into the recommender carry verified caller identity across
  13 call sites (3cc86d9, c97cd61).

### Ops / deploy

- Added GitHub Actions CI (tsc, vitest, build on push and PR) on day one,
  then Playwright E2E in CI two weeks later (4d29ec8, 8778926).
- Deployed the split architecture: Hono backend on the NAS behind a
  Cloudflare Tunnel, SPA on Netlify (f156aab).
- Made the backend healthcheck use `node` instead of `curl` (the base image
  has no `curl`), and joined cloudflared to the backend's network namespace
  instead of the host's, closing exposure of loopback-only admin ports
  (d0e03ce, c5e3313).
- Added per-service memory/CPU limits and healthcheck-gated `depends_on`
  ordering to the compose stack (31664a7, b7edc13).

### Security

- Added an Origin-header CSRF gate and split app wiring from the listener so
  the gate could be tested in isolation (d020409).
- Sanitized feedback and rejection titles on both read and write as a
  prompt-injection guard (2bd43e9, 6ef9a0f).
- Ran a large end-of-month audit remediation wave across the server, the
  transcoder, media-core, and compose: SSRF fixes, migration and concurrency
  hardening, stream-token TTL bounds, and *arr/SAB/IPTV integration
  hardening (165c279, 25e1c7f, d6bfc70, d0d645e).
- Scrubbed a hardcoded notify email and internal LAN/Tailscale IPs from the
  repository (453c421).
