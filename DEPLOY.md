# Deploying The Emerald Exchange (V2)

Two tracks (plan 006):

- **Self-host (LAN, easy)** — anyone standing up their own Emerald server. Pull-based
  multi-arch images, no accounts/domain/build. Lives in
  [`selfhost/`](./selfhost/) — the quickstart is at the top of the README. Nothing below
  applies to you.
- **Owner full deployment** — this document: the original operator setup with every profile
  on (Cloudflare Tunnel, Netlify SPA, IPTV, Glitchtip telemetry). It is ONE
  configuration of the same product; the self-host track gives up none of the member
  experience.

V2 splits the dashboard across two hosts. The SPA lives on Netlify; the backend (the Rust gateway, `crates/gateway`) lives on the NAS behind a Cloudflare Tunnel.

```
theemeraldexchange.com           ──▶ Netlify (SPA)              ◀── git push triggers redeploy
api.theemeraldexchange.com       ──▶ Cloudflare Tunnel
                                  ──▶ cloudflared on NAS (shares backend netns)
                                  ──▶ 127.0.0.1:3001
                                  ──▶ exchange-backend (eex-gateway, Rust)
                                       ├─▶ Sonarr / Radarr / SAB on the LAN
                                       ├─▶ exchange-recommender   (Rust, internal net; loopback :8001)
                                       │    └─ SQLite at /mnt/user/appdata/exchange-backend/recommender-db/exchange.db
                                       ├─▶ exchange-media-core    (Rust, library scan/serve; loopback :8002)
                                       │    └─▶ exchange-transcoder (Rust + ffmpeg/VAAPI HLS; loopback :8003)
                                       ├─▶ exchange-iptv          (Rust, live TV and DVR, loopback :8004)
                                       └─▶ glitchtip (+ -db, -redis, -worker) — telemetry; loopback :8100
```

`docker-compose.yml` defines **11 services** including `backend`, `recommender`,
`media-core`, `transcoder`, `iptv`, plus the profile-gated `cloudflared`
(`remote-cloudflare`), `tailscale` (`remote`), and the Glitchtip four
(`telemetry`). The owner deployment sets
`COMPOSE_PROFILES=remote-cloudflare,telemetry` in `.env.production`
(deploy-nas.sh appends it if missing). One deploy script
(`scripts/deploy-nas.sh`) ships and health-gates the whole stack.

---

## One-time setup

You need four things in place before the first deploy: a Cloudflare Tunnel, a `.env.production` on this laptop, Netlify connected to the GitHub repo, and Glitchtip secrets generated (§4).

### 1. Cloudflare Tunnel

Create the tunnel in the Zero Trust dashboard. Steps:

1. https://one.dash.cloudflare.com/ → Networks → Connectors → Cloudflare Tunnels → **Create a tunnel**
2. Connector type: **Cloudflared** → Tunnel name: `theemeraldexchange`
3. On the **Install and run a connector** screen, switch the OS picker to **Docker**. The displayed `docker run …` command contains a long `--token eyJhI…` string. **Copy the token.** Don't run the command — `scripts/deploy-nas.sh` will run cloudflared on the NAS for you.
4. **Public Hostnames**: Subdomain `api`, Domain `theemeraldexchange.com`, Service Type `HTTP`, URL `localhost:3001`.
5. Save tunnel.

The tunnel will show **"Inactive"** until the first NAS deploy registers a connector.

### 2. `.env.production` on the laptop

```bash
cp .env.production.example .env.production
```

Open it and fill the required rows plus whichever optional integrations you use:

| Var | Where it comes from |
|---|---|
| `TUNNEL_TOKEN` | The `eyJhI…` you copied above. |
| `SESSION_SECRET` | Generate fresh: `openssl rand -base64 48`. Must be ≥32 bytes and not a placeholder — the deploy script hard-fails otherwise. **Different from dev** so the two environments can't share sessions. |
| `STREAM_TOKEN_SECRET` | `openssl rand -base64 48`. Signs IPTV/media stream tokens (HMAC-SHA256). |
| `DEVICE_TOKEN_SECRET` | `openssl rand -base64 48`. IKM for the device-token JWE (Apple device pairing). Must be distinct from every other secret. |
| `INTERNAL_PRINCIPAL_SECRET` | `openssl rand -base64 48`. IKM for the internal-principal JWE the backend mints toward recommender/media-core/transcoder. Distinct from every other secret. |
| `RECOMMENDER_EVENT_SECRET` | `openssl rand -base64 48`. Shared secret signing backend → recommender calls. |
| `ADMIN_SUBS` | Your own provider sub (`plex:…`, `workos:user_…`, `apple:…`, `google:…`): the owner bootstrap, admin with no invite. |
| `PLEX_CLIENT_ID` *(optional)* | Enables Plex sign-in. Any stable UUID (`uuidgen`). Leave unset for a server without Plex: the Plex routes then answer 503 `plex_not_configured`. |
| `PLEX_SERVER_ID` *(conditional)* | Your home Plex server's machineIdentifier; scopes Plex sign-ins to your household. Required in production when `PLEX_CLIENT_ID` is set, unless `ALLOW_UNSCOPED_PLEX_LOGIN=1` permits an emergency boot (it bypasses no membership gate). |
| `PLEX_SERVER_URL` *(optional)* | Your Plex Media Server's URL, for Play in Plex links, the Users tab and the remote-access check. Default `http://theemeraldexchange.local:32400`. |
| `WORKOS_CLIENT_ID`, `WORKOS_API_KEY`, `WORKOS_REDIRECT_URI` *(optional)* | WorkOS dashboard → API keys. Redirect URI is `https://api.theemeraldexchange.com/api/auth/workos/callback`, registered verbatim in the dashboard. Turn "Sign up" off there; add your `workos:user_…` id to `ADMIN_SUBS` for owner access. |
| `ALLOWED_ORIGINS` | `https://theemeraldexchange.com` |
| `SONARR_URL`, `SONARR_API_KEY` | Existing Sonarr install. |
| `RADARR_URL`, `RADARR_API_KEY` | Existing Radarr install. |
| `SAB_URL`, `SAB_API_KEY` | Existing SAB install. |
| `MIN_FREE_GB` | Default 100. |
| `GLITCHTIP_SECRET_KEY`, `GLITCHTIP_DB_PASSWORD`, `GLITCHTIP_DOMAIN` | **Set BEFORE the first `compose up`** (`openssl rand -base64 48` for the secret key, `openssl rand -hex 24` for the DB password). The DB password must be hex (base64 characters break the `DATABASE_URL`); the domain needs an `http(s)://` scheme. |
| `EEX_TELEMETRY_DSN` | Optional GlitchTip browser/client ingestion DSN. Leave unset to run telemetry-off; configure later without blocking a healthy app deploy. |

Set each service URL to the address the service really answers on. A redirect to
another host or port is refused, and the gateway log names the address to use
instead; only a service's own upgrade from `http` to `https` on the same host is
followed. The plain `http://<nas-host>:<port>`
form above does not redirect.

`.env.production.example` carries an annotated list of the common keys, but it is
**not** complete — the backend reads a number of keys that never appear in it,
including `USE_MEDIA_CORE`, `USE_LOCAL_RECOMMENDER` and `MEDIA_LIBRARY_HOST_PATH`,
all three of which the procedures below tell you to set. `crates/auth/src/config.rs` and `crates/gateway/src/config.rs` are the
authoritative list. The deploy script validates all required keys (and the
`SESSION_SECRET` strength gate) before anything ships.

This file is gitignored. If you ever lose it, regenerate the secrets and redeploy — every active session resets, which is fine.

### 3. Netlify

1. https://app.netlify.com/start → **Import from Git** → connect GitHub → pick the `theemeraldexchange` repo.
2. Netlify auto-detects `netlify.toml`; build command and publish dir come from there.
3. **Site settings → Environment variables** → add:
   - `VITE_API_BASE_URL` = `https://api.theemeraldexchange.com`
   - Optional, for Chromecast: `VITE_CAST_APP_ID` ([how to get one](clients/chromecast/README.md#owner-steps))
4. **Domain management** → **Add a domain you already own** → `theemeraldexchange.com`.
5. Netlify gives you DNS records to add. Back at https://dash.cloudflare.com/ → DNS → add the records Netlify shows you. Cloudflare's "proxied" toggle should be **OFF (DNS only)** for these records — Netlify handles its own SSL. (Cloudflare proxy in front of Netlify is fine but more moving parts; skip until needed.)
6. Wait ~1 min for DNS propagation, then trigger the first Netlify deploy.

Site loads at https://theemeraldexchange.com but the API isn't there yet — onto the NAS deploy.

### 4. Glitchtip secrets (BEFORE the first compose up)

Telemetry is mandatory and self-hosted; the Glitchtip sidecar stack
(`glitchtip` + `glitchtip-db` + `glitchtip-redis` + `glitchtip-worker`) comes
up with everything else. **Generate the three values
first** (see the `GLITCHTIP_*` rows in the table above) — that step sets `GLITCHTIP_SECRET_KEY` / `GLITCHTIP_DB_PASSWORD` /
`GLITCHTIP_DOMAIN`, which must exist in `.env.production` before the first
`docker compose up`, and walks the admin-account + DSN minting steps.

### 5. First NAS deploy

```bash
cd ~/Documents/theemeraldexchange
./scripts/deploy-nas.sh
```

The deploying workstation needs Python 3, Git, SSH, rsync and an authenticated
`gh` for the resolver download. The NAS needs Docker Compose v2 and curl.
Run `scripts/live-timeline.sh 5m` first so an active stream or recording is visible.

1. The script checks tracked edits, the commit's CI result and the required
   keys in `.env.production`. It stages `git archive HEAD` and the resolver
   binary. Even with `--allow-dirty`, only committed files ship.
2. It checks Compose and the current topology, pulls the five CI images by
   commit from GHCR and renders the incoming Compose configuration in a private
   staging directory. A failed pull or invalid configuration leaves the live
   environment and image tags alone. An old `data/iptv.db` needs the move in
   section 8 first.
3. It snapshots the running image IDs, Compose files, environment and mounted
   runtime files under one UTC timestamp. It promotes the configuration,
   syncs the build context and sets up the volume owners. Normal deployments
   retag the complete image set. Only `--build-on-nas` uses the sequential
   guarded fallback in `nas-safe-build.sh`.
4. It runs `docker compose up -d --no-build`, recreates the configured tunnel
   and checks service health, image IDs, gateway connectivity and the release
   returned by `/api/version`. Missing or invalid release IDs fail the deploy.
   The first socket cutover verifies the shared volume and Unix listener.
   Check public health after changing the tunnel origin in section 10.
5. After verification, the script refreshes the scheduled jobs below and
   retains the last two numbered rollback generations.

**On failure during promotion or verification**, the script restores the
previous configuration, mounted runtime files and service images, recreates
the stack and checks it again. A recovered deployment still exits with the
original error. A failed recovery requires manual intervention. A first
installation has no previous stack to restart. Keep database backups
separately. Image rollback cannot undo data migrations.

#### Scheduled jobs after verification

The Docker watchdog runs every two minutes. It reports a stopped daemon
through Unraid and starts containers left stopped after a daemon restart.
It rebinds children in `NETNS_REBIND_CHILDREN` once the parent is healthy.
With the shared network namespace enabled, the cloudflared watchdog also
runs every two minutes. The socket layout removes that watchdog.

The Plex watch sync runs every five minutes when `plex-sync/members`
lists account mappings. It imports those members' plays, sends the last
day of plays back for account 1 and syncs unwatched status both ways for
that account. Other jobs copy themes nightly and intro and credit markers
hourly. For a one-time transfer, use `--import-plex` in the
[installation guide](README.md).

GlitchTip is optional and reported separately from the core health gate. An
unset DSN never excuses an unhealthy backend or sidecar; every failed core
release is rolled back.

The deploy itself is a pull + recreate; the wait is CI before `ci-gate.sh`
lets it proceed. CI compiles the five service binaries side by side from a
cache that rolls forward with main, so the wait follows what the commit
touched: nothing to compile when it touched no Rust, one service when it
touched one.

### 6. Verify gateway connectivity and release

```bash
curl -s https://api.theemeraldexchange.com/api/health
# {"ok":true}

# The deployed release must match what you shipped (the script prints this
# exact check with the sha filled in on success):
curl -s https://api.theemeraldexchange.com/api/version
# {... "release":"<short sha of the deployed HEAD>" ...}
```

Then in the browser: https://theemeraldexchange.com → sign-in should work cross-origin.

If `/api/health` 502s, the tunnel is up but the backend isn't reachable: `ssh root@theemeraldexchange.local 'docker logs exchange-backend --tail=30'`.
If it never resolves, the tunnel didn't register: `ssh root@theemeraldexchange.local 'docker logs exchange-cloudflared --tail=30'`.

### 7. Media library + GPU (media-core / transcoder)

`media-core` and `transcoder` both mount the media library read-only at
`/media` from `MEDIA_LIBRARY_HOST_PATH` (compose default is a test dir —
point it at the real share, e.g. `/mnt/user/media`). Two gotchas that have
each caused a real "library invisible / nothing plays" incident:

- **Library permissions.** The services run as dedicated uids (media-core
  10002, transcoder 10003). Every library directory must be world-traversable
  and files world-readable (`chmod -R a+rX` → dirs `0755`); a `0700` share is
  silently unservable even though the mount succeeds.
- **Backend flag.** The backend only proxies `/api/media` + `/api/transcode`
  when `USE_MEDIA_CORE=1` is set in `.env.production`. Until then media-core
  runs idle and the SPA shows no local library.
- **Artwork store.** Every poster, cover and photo thumbnail is served by
  media-core (`GET /api/media/images/{tmdb|album|audiobook|photo}/{id}?w=`)
  as a resized lossy WebP; the SPA never names `image.tmdb.org` itself. On a
  host without `USE_MEDIA_CORE=1` the backend answers the `tmdb` kind with a
  redirect to the TMDB CDN, so discovery and watchlist posters still load. The
  store lives on the media-core `/data` volume: `/data/images` holds the
  resized variants and the TMDB originals (each fetched once), kept under
  `MEDIA_IMAGE_CACHE_MB` (default 2048) by LRU eviction and rebuilt on demand;
  `/data/artwork` holds the album and audiobook covers taken from tags or
  folder images, outside the cap.
- **First scan after rollout.** The scan that follows a deploy fetches the
  original poster of every library movie and show it has no `images` row for,
  through 2 origin fetch slots, and computes its blurhash in a 2-permit CPU
  pool (album, audiobook and photo blurhashes are backfilled the same way).
  On a large library that pass runs for minutes, and it holds the scan guard:
  `POST /api/media/scan` answers 409 until it ends.
  Trending, suggestions, credits and watchlist posters are fetched on first
  view. The `images` table and `/data/images` are additive, so rolling back
  to the previous image tag needs no cleanup.

Hardware transcode: the compose maps `/dev/dri/renderD128` into the
transcoder with `group_add: "18"` (the NAS `video` group) and defaults
`TRANSCODER_HW_ENCODER=vaapi`. The boot smoke-test demotes to software
libx264 automatically if the GPU is absent — playback still works, just on
CPU. Verify after first boot:

```bash
ssh root@theemeraldexchange.local 'docker logs exchange-transcoder 2>&1 | grep -i -m1 encoder'
```

#### Pre-encoded titles (optional, off by default)

The transcoder can keep finished HLS encodes of titles a member is likely to
play next, and serve them at Play as plain files: no ffmpeg start-up, no
transcode slot, every seek a file read. It is off unless
`TRANSCODER_PREENCODE_DIR` is set; unset, nothing about playback changes.

| Variable | Default | Meaning |
| --- | --- | --- |
| `TRANSCODER_PREENCODE_DIR` | unset (off) | Store directory inside the container. `/scratch/preencode` uses the existing scratch mount; the boot sweep leaves it alone. |
| `TRANSCODER_PREENCODE_MAX_GB` | `50` | Disk budget. The store refuses or evicts (lowest queue priority first, then least recently served) to stay under it, and never evicts a title that is playing. An encode in progress counts. The larger of 10 GB and a tenth of the disk is always left free, whatever the budget. |
| `TRANSCODER_PREENCODE_WINDOW` | unset (worker off) | `HH:MM-HH:MM` in the container's local time, e.g. `01:00-06:00`. The overnight worker only encodes inside it and kills its encode at the end. |
| `TRANSCODER_PREENCODE_MAX_LOAD` | `2.0` | The worker does not start, and pauses or aborts, while the 1-minute load average (less its own encode) is above this. |
| `TRANSCODER_PREENCODE_MAX_TITLES` | `6` | Encode attempts per night. |
| `TRANSCODER_TZ` | `UTC` | IANA zone the window is read in (compose passes it as `TZ`). The worker logs its local time when it starts; check it once. |

Disk rule of thumb at the current bitrate ladder (`crates/transcoder/src/args.rs`):
a 1080p re-encode is about **4.6 GB per hour** of video (10 Mbps video plus
audio), 720p about 1.9 GB/h, 480p about 1 GB/h, and never more than the source
file; a copy-remux (most local titles) is the size of the source. The default
50 GB is roughly ten hours of 1080p re-encodes.

Rollout in two steps, so there is a baseline to compare against:

1. Set only `TRANSCODER_PREENCODE_DIR=/scratch/preencode` and redeploy. Nothing
   is encoded yet; `/health` gains a `preencode` object whose `plays` counters
   give the share of plays served pre-encoded, the time from the grant to the
   first segment for live and pre-encoded plays, and the `transcoder_busy`
   count. The transcoder also starts appending one line per started session to
   `plays.jsonl` in the store directory (file, client profile, time; no member
   identifier), which the predictor reads.
2. Set `TRANSCODER_PREENCODE_WINDOW` (and `TRANSCODER_TZ`). The worker then
   encodes what the predictor lists in `queue.json` in the store directory,
   one title at a time, at `nice 19` and idle I/O priority. It holds no
   transcode slot and gets out of the way of any playback session: a software
   encode is paused, a GPU encode is aborted and retried later. Direct play,
   live TV and Plex have no session here: they are noticed only through the load
   average, and the encode reads its source at no more than 50 MB/s for their
   sake. **Plex using the Intel encoder without loading the CPU is not noticed**;
   pick a window when nobody watches Plex.

`queue.json` is rewritten every night at 00:40 by a cron line the deploy
installs while `TRANSCODER_PREENCODE_DIR` is set (`scripts/preencode-refresh.sh`): the host exports the watch history
read-only and pipes it to `preencode-plan` inside the transcoder container,
which replaces the queue atomically. Set the window to open after 00:40. It
queues only for client caps recorded in `plays.jsonl`, so the queue stays empty
until step 1 has seen a play; `/var/log/exchange-preencode.log` says what each
run queued and why. Details and the offline replay:
`scripts/preencode-predictor.md`.

To turn it off, unset `TRANSCODER_PREENCODE_DIR` and redeploy; the directory can
then be deleted. Deleting `entries/` at any time is safe too: a missing title is
just a normal live transcode.

### HEVC / AV1 re-encode (off by default)

`TRANSCODER_REENCODE_CODECS` lists the codecs a video **re-encode** may
target, in preference order: `h264` (default, today's behavior), `hevc`,
`hevc,av1`, `av1,hevc`. When a codec is enabled, a client that advertises it
can decode that codec in fMP4 HLS (`hls_fmp4_hevc` / `hls_fmp4_av1`, probed by
the web client; the Apple apps already send `hls_fmp4_hevc`) receives it in
fMP4 segments at a fraction of the H.264 bitrate. Clients without the
capability, stream copies, direct play and the Dolby Vision route are
unchanged, and with the flag unset the ffmpeg argv is byte-identical to
before.

At boot each requested codec is smoke-tested on the resolved encoder with the
real session options. A codec that fails is dropped with one warning and its
sessions stay H.264. AV1 is only ever used on a hardware encoder and is
expected to be dropped on the Alder Lake iGPU (it decodes AV1 but does not
encode it). Check what survived:

```bash
ssh root@theemeraldexchange.local 'docker logs exchange-transcoder 2>&1 | grep -i "re-encode codec"'
```

Do not enable it in production until both of these are done:

1. The hardware encoder is confirmed on the real chip. Only the CPU argv
   (libx265) has been run for real; `hevc_vaapi` is snapshot-tested.
2. Playback is verified on real clients: web Chrome and Safari, iOS and tvOS.
   Check a fresh start, a resume, a seek, the audio menu and scrubbing
   thumbnails.

`TRANSCODER_HEVC_BITRATE_RATIO` (default `0.70`) and
`TRANSCODER_AV1_BITRATE_RATIO` (default `0.60`) scale the H.264 bitrate
ladder for those codecs. Both are unmeasured estimates, to be replaced by a
quality sweep on the NAS.

### 8. Moving iptv.db to the iptv service (one time)

Live TV, the guide and DVR now run in their own container (`exchange-iptv`,
`crates/iptv`), which is the only reader and writer of `iptv.db` and the only
process that dials the IPTV provider. The backend keeps the auth, membership,
live-section and rating gates and forwards `/api/iptv/*` and `/api/dvr/*` to it
(`IPTV_SERVICE_URL`, default `http://iptv:8004`). The DB moves from the
backend's `data/` to the iptv volume, `/mnt/user/appdata/exchange-backend/iptv`
(mounted at `/data`; recordings go to `/data/recordings`, nightly snapshots to
`/data/backups`). `deploy-nas.sh` refuses to run until the move is done, so an
iptv container never starts on an empty volume (it would bootstrap-sync against
the provider while the real DB sits stranded). The schema is unchanged.

1. Merge the PR and let main CI go green: it pushes
   `theemeraldexchange-iptv:sha-<commit>` with the other four images.
2. Check the migration ledger. The Rust migrator stops the boot on a checksum
   mismatch, where the Node one only warned. The command reads it through the
   running Node backend, so do this before the step 9 cutover replaces it:

   ```bash
   ssh theemeraldexchange "docker exec exchange-backend node -e \"const D=require('better-sqlite3');const d=new D('/app/data/iptv.db',{readonly:true});for(const r of d.prepare('SELECT version,checksum FROM schema_migrations ORDER BY version').all())console.log(r.version,r.checksum)\""
   shasum -a 256 crates/iptv/migrations/*.sql
   ```

   All 10 versions should be present with the same hashes. If one differs (or
   reads `(file-not-found)`), add `ALLOW_MIGRATION_CHECKSUM_MISMATCH=1` to
   `.env.production` for this deploy and remove it afterwards.
3. Stop the backend (the API stays down until the step 4 deploy; cloudflared shares its
   netns) and move the DB with its WAL files:

   ```bash
   ssh theemeraldexchange 'docker stop exchange-backend && cd /mnt/user/appdata/exchange-backend \
     && mkdir -p iptv && for f in iptv.db iptv.db-wal iptv.db-shm; do [ -f data/$f ] && mv data/$f iptv/; done \
     && chown -R 10004:10004 iptv && ls -la iptv'
   ```

   DVR is off in prod, so there are no recordings to move. If `DVR_ENABLED` was
   ever on, also move `data/recordings` to `iptv/recordings` and rewrite
   `dvr_recordings.file_path` from `/app/data/recordings/` to
   `/data/recordings/`.
4. `./scripts/deploy-nas.sh`. It pulls the five images, starts `exchange-iptv`
   and the backend, and health-gates both.
5. Verify: `curl -s https://api.theemeraldexchange.com/api/health`, the
   `/api/version` release sha, then tune one live channel in a client.
   `ssh theemeraldexchange 'docker logs exchange-iptv --tail=30'` shows
   `iptv listening` and no bootstrap sync (`last_sync` in the moved DB is
   fresh). In-memory state (remux sessions, dead-feed memory, the concurrency
   tracker) starts empty, which costs one re-tune.

Rollback: if the health gate fails, `deploy-nas.sh` restores the previous
images and compose file and, because that compose has no `iptv` service, moves
`iptv.db` back to `data/` before bringing the stack up. By hand: stop
`exchange-iptv`, move `iptv/iptv.db*` back to `data/` (`chown 10001:10001`),
retag the `:rollback-<ts>` images and `docker compose up -d --no-build`.

### 9. Cutover to the Rust gateway (one time, no identity change)

The backend is now the Rust gateway. CI's docker-build job builds it from
`Dockerfile` and pushes **`ghcr.io/chrispachulski/theemeraldexchange-backend:sha-<commit>`**
(and `:main`) after booting it to `/api/health`. It is the same `backend`
compose service (`exchange-backend`, port 3001, healthcheck `/api/health`) and
carries one binary, `eex-gateway`. There is no Node in the image.

The cutover changes no identity. The gateway reads the same `PLEX_CLIENT_ID`,
`PLEX_SERVER_ID` and `PLEX_SERVER_URL` as the Node server, and the owner stays
admin as her `plex:` sub in `ADMIN_SUBS`. Members, invites and every per-sub
data row stay keyed on their `plex:` subs, so nothing moves. Session cookies
the Node server issued keep verifying (same key, derived from `SESSION_SECRET`,
and the cookie's Plex token is read back), so a signed-in household member
stays signed in. Apple devices keep their pairing because their device tokens
verify again. Nothing is re-paired and nothing is re-keyed.

Order:

1. **`.env.production`.** Keep every secret as it is (`SESSION_SECRET`,
   `STREAM_TOKEN_SECRET`, `DEVICE_TOKEN_SECRET`, `INTERNAL_PRINCIPAL_SECRET`):
   a new `SESSION_SECRET` signs everyone out and leaves the stored Anthropic
   keys undecryptable. Keep `PLEX_CLIENT_ID`, `PLEX_SERVER_ID` and
   `PLEX_SERVER_URL`. `ADMIN_SUBS` stays the owner's `plex:` sub. `ADMINS` is
   no longer read; delete the line.
2. **Merge the stacked PRs and deploy.** Netlify publishes the SPA as soon as
   main moves, so deploy the backend in the same sitting. Wait for CI to go
   green on the merge commit, then run `scripts/deploy-nas.sh`: it pulls the
   `:sha-<commit>` images (nothing compiles on the NAS), recreates the stack
   and health-gates it.
3. **Verify end to end:**
   - `/api/health` is 200, and `/api/version` shows `release` = the deployed
     short sha.
   - Plex sign-in works in a fresh browser window (the PIN is created in the
     browser), and `/api/me` shows role `admin` for the owner.
   - Play in Plex on a local library title opens that title in Plex.
   - Admin, Users lists the Plex server's users.
   - An Apple TV that was paired opens signed in; a new Apple TV completes the
     Plex sign-in through the device poll (`POST /api/auth/device/poll`).

Rollback: redeploy the previous image. `deploy-nas.sh` tags each image it
replaces as `:rollback-<stamp>`; retag that generation to `:latest` and run
`docker compose up -d --no-build`, or run `scripts/deploy-nas.sh` from the
previous commit. No data moved, so there is nothing to restore.

---

### 10. Cutover to the self-healing topology (optional, one time)

Until you do this, deploys and the running stack are exactly as described
above. `docker-compose.self-healing.yml` (its header explains the rules) is a
second compose file that lets the containers recover by themselves when the
Docker daemon dies or the backend is replaced: fixed addresses and a hosts file
instead of Docker's DNS, `restart: always`, and a tunnel that reaches the
gateway through a unix socket instead of sharing its network namespace. The
gateway then believes client-address headers only on that socket.

One line in `.env.production` turns it on. Turning it on also needs a change
in Cloudflare's dashboard, so **the public API is down for a few minutes**
between steps 3 and 5. None of this has been run on the NAS yet; read each
output before going on. Run remote commands in
`/mnt/user/appdata/exchange-backend`.

**Before, with no downtime** (after an ordinary deploy of a commit that has
the overlay):

- The merged file must be valid with the NAS's own Compose. An error here
  (`!reset` needs a 2024 or later version) means: stop, change nothing.

  ```bash
  scp docker-compose.self-healing.yml root@theemeraldexchange.local:/mnt/user/appdata/exchange-backend/
  docker compose -f docker-compose.yml -f docker-compose.self-healing.yml config -q && echo OK   # on the NAS
  ```
- `ip route` on the NAS must show nothing in `172.31.251.0/24`. Otherwise add
  `EEX_NET_PREFIX=<three free octets>` to `.env.production`.
- Every `nameserver` in the NAS's `/etc/resolv.conf` must be reachable from a
  container. If it is `127.0.0.1`, write a file with the NAS's LAN address
  instead and add `EEX_RESOLV_CONF=<its path>` to `.env.production`.
- Write down the tunnel's current service (Zero Trust → Networks → Tunnels →
  the tunnel → Public hostname → Service, normally `http://localhost:3001`).
  That is the way back.

**The evening**, with nobody watching and nothing recording:

1. On the NAS: `cp -p .env .env.pre-selfheal`.
2. In `.env.production` add
   `COMPOSE_FILE=docker-compose.yml:docker-compose.self-healing.yml`. Every
   machine you deploy from needs it: once the NAS runs the overlay,
   `deploy-nas.sh` refuses an env file without the line.
3. On the NAS: `docker compose down`. The project network gets a new subnet,
   which cannot be changed under running containers. Volumes stay. The public
   API goes down here.
4. `./scripts/deploy-nas.sh`. It health-gates over loopback, so it passes
   before the tunnel works, and rolls back to the old topology by itself if the
   stack does not come up. In that case skip step 5.
5. In the dashboard set the service to type **UNIX**, path
   `/run/eex-tunnel/gateway.sock`. The public API comes back within seconds.
6. Check: `curl` the public `/api/health` and `/api/version`; open Live TV,
   the guide and search from outside the LAN; on the NAS,
   `docker logs exchange-backend 2>&1 | grep "tunnel socket bound"`.
7. Try it: `docker restart exchange-backend`. The public API must answer again
   without anyone touching cloudflared.

After the cutover `deploy-nas.sh` removes the cloudflared watchdog's cron,
which has nothing left to repair. The Docker watchdog stays.

**Way back**, at any time: set the dashboard's service to what you wrote down,
remove the `COMPOSE_FILE` line from `.env.production`, then on the NAS
`docker compose down && cp -p .env.pre-selfheal .env` (or delete the line from
`.env`), and run `./scripts/deploy-nas.sh`. It reinstalls the watchdog.

## Ongoing deploys

The deploy payload is `git archive HEAD` — **commit first**, then deploy. An
uncommitted edit never ships (the script refuses a dirty tree for exactly this
reason).

**CI gates the deploy, and CI builds what ships.** Both `deploy-nas.sh` and
`deploy-image.sh` call `scripts/ci-gate.sh`, which refuses an unpushed HEAD
and waits (up to 25 min, polling GitHub once a minute) for every Actions
check on HEAD to finish; a red or cancelled check aborts the deploy naming the
job. Only checks started by the push itself count (and a manual run of
`ci.yml`): the daily advisory audit and the outside reachability check attach
to whatever commit is main's head when they fire, and no longer turn an
already-green commit red. On main the CI `docker-build` job pushes the five
images to GHCR as `:main` and `:sha-<commit>`, and `deploy-nas.sh` pulls the
`:sha-` images for HEAD and retags them to the compose names — the NAS never
compiles. The `binaries` job before it compiles each service on its own
runner with `scripts/ci-build-binaries.sh` (the same cargo commands and compiler image as
the Dockerfiles, so the bytes are the same) and the images copy them in
(`BIN_SOURCE=prebuilt`, `docker-bake.hcl`); the Dockerfiles' own compile stage
is unchanged and is what `--build-on-nas` and tagged releases still use. So the
working loop is `git push && ./scripts/deploy-nas.sh`: the script idles until
CI is green, then pulls, rolls, and health-gates. `--skip-ci-gate` (or
`SKIP_CI_GATE=1` for either script) ships anyway, with a warning; use it for
a hotfix soak, never as the default. `--build-on-nas` is the legacy on-box
compile for when GHCR is unreachable. The `sha-*` tags accumulate one set per
main push; prune old ones in the GHCR package settings when it matters.

**Before you push**, run `npm run hooks:install` once per clone: the pre-push
hook runs rustfmt/clippy and tsc/eslint on what the push touches, so the
cheap failure classes never reach main. `SKIP_PREPUSH=1 git push` bypasses.

| What changed | Command | Effect |
|---|---|---|
| SPA only (anything in `src/`) | `git push` | Netlify auto-builds and deploys. ~30s. |
| Backend (`crates/gateway`, `crates/auth`) | `git push && ./scripts/deploy-nas.sh` | Waits for green CI, pulls the CI-built backend image, restarts. |
| Rust sidecars (anything in `crates/`, root `Cargo.toml`/`Cargo.lock`) | `git push && ./scripts/deploy-nas.sh` | Same path — `crates/` feeds the backend, media-core, iptv, transcoder and recommender images. CI compiles them, not the NAS. |
| Both SPA + NAS | `git push && ./scripts/deploy-nas.sh` | Deploy the **frontend before the backend** when a change spans both (the SPA is the consumer). |
| Env var change in `.env.production` | `./scripts/deploy-nas.sh` | Same script; new `.env` ships and containers restart. |
| `VITE_API_BASE_URL` change | Netlify UI → trigger redeploy | Vite bakes env vars at build time, so a redeploy is required. |

After any deploy, `curl -s https://api.theemeraldexchange.com/api/version`
must report the `release` sha the script printed — if it doesn't, the NAS is
running stale code.

### IPTV artwork on upgrade

Older installations may have the `nhl_event_icons_after_legacy_sync` trigger
in `iptv.db`. It corrects the provider's shared football placeholder on
numbered NHL channels when a catalog refresh finishes. Migration 0011 removes
that trigger automatically. The updated IPTV service runs
[`nhl_event_icons.sql`](crates/iptv/src/nhl_event_icons.sql) in the catalog
transaction, using an NHL logo only if the current feed supplies one in the
same directory. Existing channel numbers and playback routes stay intact.

### Rolling back the antenna and recording release

This is for going back to an iptv image from before antenna tuners, their
recordings and series rules (schema 19 to 24). The old binary starts on the
newer database as it is: it ignores ledger versions and columns it does not
know. What it gets wrong, unless the steps below are done first:

- An antenna recording is a folder (`recordings/<id>/part-NNNN.ts` plus a
  journal); a provider channel's recording is one file, as before. The old
  binary serves `file_path` as one file and deletes `recordings/<id>.ts`, so
  an antenna recording does not play and its files are never removed.
- A recording scheduled on an antenna channel is dialled at the provider with
  an id the provider does not have. It fails, and uses a provider connection
  while it tries.
- Antenna channels are rows in `channels`; the old binary lists them as provider
  channels, and playing one fails.

Do it while nothing is recording (`GET /api/dvr/recordings` shows no
`recording` row). A recording in progress would be restarted by the old binary
into a new `<id>.ts`, apart from what it already captured.

1. Stop iptv, and keep it stopped until step 5:
   `docker stop exchange-iptv`.
2. Back up, on the NAS, in `/mnt/user/appdata/exchange-backend/iptv`: copy
   `iptv.db`, `iptv.db-wal` and `iptv.db-shm` (the last two if present) and
   the `recordings` directory somewhere outside that directory. Everything
   below changes them in place.
3. Make each antenna recording one file again. From that directory, with a
   `sqlite3` client on the stopped database (parts are numbered with four digits, so the
   shell lists them in order; ids are letters and digits only):

   ```sh
   for d in recordings/*/; do
     id=$(basename "$d")
     ls "$d"part-*.ts >/dev/null 2>&1 || continue
     cat "$d"part-*.ts > "recordings/$id.ts" || exit 1
     sqlite3 iptv.db "UPDATE dvr_recordings SET file_path = '/data/recordings/$id.ts' WHERE id = '$id' AND status = 'completed';" || exit 1
     rm -r "$d"
   done
   ```

   It needs free space for the largest recording once over. A recording with
   gaps plays as one file with a jump at each gap.
4. Take the antenna out of the database:

   ```sql
   UPDATE dvr_recordings
      SET status = 'cancelled', error = 'rolled back: antenna recording'
    WHERE status IN ('scheduled','recording')
      AND channel_stream_id >= 9000000000000;
   DELETE FROM channels WHERE source = 'tuner';
   DELETE FROM categories WHERE kind = 'live' AND category_id = 9000000000000;
   DELETE FROM epg_programs WHERE channel_id LIKE 'psip:%';
   ```

5. Deploy the old commit (iptv, backend and SPA from the same commit) and
   check `/api/version`.

What stays, and is harmless to the old binary: the tables `tuner_devices`,
`tuner_lineup`, `tuner_epg`, `dvr_rules` and `dvr_rule_history`, the added
columns, and ledger rows above its own. Leave them: deploying the new release
again then needs no migration, re-lists the antenna channels from
`tuner_lineup` at its next lineup refresh, and plays the one-file recordings.

What cannot be undone, except from the backup:

- The per-part journal of each recording (where its gaps are, and why) is
  deleted in step 3; a rolled-back recording has no gap list afterwards.
- Antenna recordings cancelled in step 4 are not rescheduled by a later
  roll-forward unless a series rule covers them.
- Under the old binary, series rules do nothing: no new episodes are scheduled
  and nothing follows the guide. Episodes a rule had already scheduled on
  provider channels are still recorded, without padding, extension or
  conflict handling.
- Two back-to-back recordings on one channel share the part that spans their
  boundary; after step 3 each file holds that whole part, so the first runs a
  little into the second programme and the second starts a little early.

### Nightly subtitle preparation

Off by default until `MEDIA_SUBTITLE_WINDOW` names the hours it may run. In
v0.11.0, an admin can also save a window live (in v0.10.0 the schedule comes
only from `MEDIA_SUBTITLE_WINDOW`). Unset `TZ` defaults to UTC in these Linux
containers, which can be the household's evening, while standalone runs follow
the host clock.

```
MEDIA_SUBTITLE_WINDOW=01:00-07:00
TZ=America/New_York
SUBTITLE_LANGUAGES=eng
```

Compose maps `SUBTITLE_LANGUAGES` to `MEDIA_SUBTITLE_LANGUAGES` and the
transcoder automatically. Inside the window the transcoder takes one file at a
time at the lowest CPU priority. It reads every subtitle track the file has,
turns picture tracks into text, reads subtitle files beside the video, and
checks each track against the audio so a late track is corrected and one that
does not fit is withheld. After that it transcribes titles spoken in the first
language of `SUBTITLE_LANGUAGES` that have no full track in it. A file cut off
when the window closes continues the next night.

In v0.11.0, the admin-only **Subtitle preparation** section
under account menu → Playback controls the schedule live through `GET` and
`PUT /api/media/subtitles/schedule`. Admins can save a window (`HH:MM-HH:MM`),
disable preparation with an override, or return to the server default
(`MEDIA_SUBTITLE_WINDOW`, off when unset). `PUT` persists the override in
`media.db`, and the scheduler applies changes within 60 s when idle so an
active file can finish. Worker count (`TRANSCODER_OCR_THREADS`), cache cap
(`TRANSCODER_SUBCACHE_MAX_MB`), and `TZ` remain manual startup settings. In
v0.10.0 this panel only previews `.env` lines.

media-core logs the inherited `MEDIA_SUBTITLE_WINDOW` env setting and its own
local clock at startup (not necessarily the active DB override) so you can
verify `TZ`.

In v0.11.0, `TRANSCODER_PLAY_OCR_MBPS` defaults to `quick` (v0.10.0 defaults
to `off`). Quick mode runs low-priority first-play
OCR on small files only (`<=32 MiB`), using one worker at a 20 MB/s target for
at most 60 s, yielding to load and stopping when the viewer leaves. Full OCR
reads the whole video and competes for disk and CPU during playback, so larger
titles still require scheduled preparation or explicit opt-in. Set
`TRANSCODER_PLAY_OCR_MBPS=off` to disable first-play OCR, or set a positive
integer MB/s (such as `50`) to opt into full-file first-play OCR (forced track
and first language, one file at a time, idle priority, waiting 20 s after any
playback starts and yielding when load reaches the CPU thread count).

In v0.11.0, an authorized member watching a movie, episode, or
video with unprepared picture subtitles can also choose **Prepare picture
subtitles** in the player subtitle menu (`POST
/api/media/subtitles/:kind/:id/prepare-picture`). That explicit opt-in reads
only the requested title during active playback, honors
`TRANSCODER_PLAY_OCR_MBPS=off` and server load or cooldown limits, and can take
several minutes without reading every non-primary image track. Ordinary
playback in `quick` mode still skips large files unless a member asks. Read rate
control is a target using Linux `/proc` PID I/O accounting, so platform support
varies.

In source builds after v0.11.0, web playback from the beginning can wait up
to eight seconds for a matching forced picture track. **Play now** starts
immediately. The server's OCR setting and the viewer's subtitle choices
still apply. For Matroska and transport streams over 32 MiB, the opening
attempt reads up to 48 MiB within the same rate and load limits. Complete
cues from PGS, DVD or DVB subtitles can play while the active title's full
track is prepared. A forced PGS track with no cues in the opening portion
can also offer closed cues as its full read gets to them. The full read
stops after the viewer's playback grant expires.

`GET /api/media/subtitles/coverage` (admin) counts what the library can show.
Its first block works before the pass has ever run.

### Diagnosing a live TV interruption

Run `scripts/live-timeline.sh 2h` from the checkout. The output combines UTC
gateway requests, current IPTV worker events and saved launch summaries.
Filtering happens on the NAS. Only timings, event labels, flags, counts and
HTTP statuses cross SSH. Successful segment downloads are omitted. A 200
playlist response alone cannot establish that a picture was moving.

- `startup_timeout` means no segment opened before the deadline. Allow up to
  18 seconds for a cold start. A serious timestamp warning can shorten that wait.
- `stall` means segment production stopped. A new session with four published
  segments can retry once in place. `retry=1` means a replacement process
  started. Check the next `resumed=1` summary for progress.
- `static=1` can be an on-screen graphic. `freeze` requires healthy motion and
  audio first, then two separate still samples with the same stalled media
  clock. This recovery reopens the same source at most once per session.
  `IPTV_FEED_CHECK=0` disables picture checks. Segment watchdogs remain active.
- `film` means the channel was padding 24 fps film to 30 fps by repeating one
  frame in five, which makes motion step unevenly. Two samples in a row must
  agree. The session then restarts in place as a re-encode with `decimate`
  (back to 24 fps), and the channel starts that way for three hours.
  `IPTV_FEED_CHECK=0` turns this off with the other picture checks.
- `IPTV_EARLY_START=1` lets a live channel start early once it has delivered
  for ten minutes without a pause. It is off by default, and every channel then
  starts on the long probe and four segments. A channel loses its early start
  at its first pause or failure, until the end of the next day (UTC). To see whether it
  is worth it here, export the launch summaries and run
  `python3 scripts/early_start_worth.py remux-runs.csv`.

- `provider_sent` on a saved launch is what the provider answered: `video`,
  `unreadable` (bytes that never opened as a picture), `refused` with its
  `http` status, or `nothing`. Read it with the outcome: a `stall` after
  `video` means the provider's feed stopped.
- `trying another feed next` means a feed gave no video: it never started, or
  stalled and its one in-place retry got nothing. For ten minutes the
  channel's other feeds are dialed before it, the one whose picture a feed
  check matched first. With no healthy sibling the feeds take turns.
- `provider check failed` is the account check in front of every play button.
  `http` is the provider's own status code. `playback=tried` means its account
  page broke (5xx) or hung, and the channel was dialed anyway.
  `playback=refused` means a 4xx or an unreachable host, where dialing on
  would feed the provider's abuse block. A 429 with `retry_after_s` is a rate
  limit. A 401 or 403 points at the subscription or its password.

Migration 0014 keeps the latest 512 failed account checks for 30 days, with no
channel, viewer, address or message text.

Migration 0012 separates the last positive picture check (`verified_at`)
from the last check attempt (`checked_at`). A retained correction of unknown
age has no verification date. Migration 0013 keeps the latest 512 completed
worker summaries in `iptv.db` and prunes entries older than seven days on
insert. The summaries contain no channel, viewer, session or media data.
Writes are best effort. A crash can leave a gap in the timeline.

During catalog imports, idle comparisons release their provider slots and
wait for a later sweep. The worker fetches episodes once for each changed
or uncached series ID. A rate limit stops the batch and preserves the
remaining IDs for a future sync. The provider's `Retry-After` also applies
across restarts. Cached episodes remain available.

If maintenance interrupts a refresh, startup checks `sync_phase` in
`iptv_sync_state`. Before the catalog commit, it retries the import. After
commit, it refreshes only the guide. For upgrades from older workers, a
channel `fetched_at` newer than `last_sync` identifies that second case.
A normal success or a recorded error clears the checkpoint.

---

## Household backup and restore

The gateway writes one private directory per successful pass under
`DB_BACKUP_DIR/gateway-<UTC timestamp>/`. The default is 03:30 local time
with seven generations retained (`DB_BACKUP_CRON`, `DB_BACKUP_KEEP`).
Use the whole directory. A loose `server-*.db` or `media-*.db` from an older
release contains only that database. The gateway leaves these files alone.
Ignore hidden staging directories.

Each set includes `server.db`, `user-policies.json`, `user-watchlist.json`,
`user-feedback.json`, `rejections.json` and `gateway-v1.json`. The last file
lists the JSON checksums and indicates whether `media.db` and `exchange.db`
were visible to the gateway and included. Each SQLite copy passes an integrity
check. The gateway holds JSON writes during the server snapshot. Database
snapshots are taken at slightly different times. If a previously included
database disappears, check its mount. The gateway leaves the earlier sets
and `last_backup_at` unchanged until the backup succeeds again.

**Keep the following separate copies off the host, encrypted and access restricted.**

- Save every gateway generation that you plan to rely on. These files contain
  household and sign-in data. Restrict access to the backup directory on
  Windows as well as the off-host copy.
- Store generated keys in a protected vault. Standalone `emerald` generates
  `secrets.env` inside its data folder (`--data`, `EMERALD_DATA_DIR`, or the OS
  default). In one-container Compose the file lives at `/data/secrets.env`
  on `emerald-data`. Separate services generate it under `EMERALD_SECRETS_DIR`
  only when configured. Environment variables override the file. An install
  that supplies every secret may have no file at all. Save the original
  environment and deployment configuration in the vault too. Gateway
  snapshots exclude the secret file and environment.
  Losing `DEVICE_TOKEN_SECRET` invalidates paired devices. Losing
  `SESSION_SECRET` invalidates sessions and prevents decryption of stored API keys.
- Preserve the authoritative `exchange.db` when the recommender uses a separate
  volume, as in NAS Compose (`recommender-db/exchange.db` under the appdata
  root). Its catalog and vectors can be rebuilt,
  but its account history and feedback must be preserved. Likewise, save any
  externally hosted `media.db` for resume positions. Use SQLite's online
  `.backup` on the host that owns each live database, or stop its service
  and copy the full volume including WAL files. Never copy a live database alone.
- Include the IPTV service's independent `iptv-*.db` snapshots, DVR recordings
  and source media separately. Audio fingerprints in `media.db` are rebuilt
  from media files. Keep the actual files and library path configuration.

### Restore drill

Before copying files or starting services, verify one generation offline with
`scripts/verify_backup.py`. It opens SQLite databases in immutable read-only
mode, checks `gateway-v1.json` against `server.db`, validates all four JSON
stores and included sidecar markers, rejects stray files, WAL sidecars and
symlinks, and prints what the generation omits.

```sh
python3 scripts/verify_backup.py /path/to/backups/gateway-2026-10-18T03-30-00-000Z \
  --require-media --stage /path/to/new-private-restore-dir
```

Pass `--require-media` or `--require-exchange` when your topology expects those
databases inside the gateway set. `--stage` writes the verified restore subset
(`server.db`, the four JSON stores and any included `media.db` or `exchange.db`)
into a new owner-only directory (`0700` directory, `0600` files on Unix) and
re-verifies every staged file before exposing it. It omits the companion
`gateway-v1.json` manifest by design (`server.db` carries the recovery record).
The staged directory is ready for the configuration and secrets step below; do
not manually copy the generation on top of it.

1. Keep the original volumes intact. Stop services on the restore target and
   isolate it from clients and providers. When staging manually (without
   `--stage`), use empty private data directories with the correct service
   owners to avoid stale `-wal` or `-shm` files.
2. Use the `--stage` directory directly for the included gateway files (or, if
   you ran verification without `--stage`, copy those verified files from one
   generation into the empty target directories with their bytes unchanged,
   keeping the original backup untouched and checking each SQLite copy with
   `sqlite3 -readonly "$copy" 'PRAGMA integrity_check'` to require only `ok`).
   Point `SERVER_DB_PATH`, `MEDIA_DB_PATH`, `RECOMMENDER_DB_PATH`,
   `USER_POLICIES_PATH`, `USER_WATCHLIST_PATH`, `USER_FEEDBACK_PATH` and
   `REJECTIONS_PATH` at the staged or copied files. Separately recover any
   external `media.db` or `exchange.db` not included in the generation and the
   matching `iptv-*.db` snapshot at `IPTV_DB_PATH`.
3. Restore the original `secrets.env` or deployment environment keys and config
   **before starting any service**. Use owner-only permissions (`0700`
   directories, `0600` files on Unix) and restore media mounts. A fresh start
   without the original secrets can generate different keys.
4. Start the services in isolation. A restored `server.db` checks the exact
   four JSON files and the generation marker in each included sidecar database
   before serving requests. A newly initialized sidecar or a database from a
   different backup fails this check. If it fails, recover a matching set. Never replace a missing policy with an empty file. Older databases
   cannot distinguish a never-configured policy from a lost one. On the first
   upgrade, a missing policy with existing members triggers an error log and
   initializes defaults. Check the original policy and family restrictions
   before admitting clients.
5. Verify the server identity, a previously paired device, a restricted
   profile's rating and section limits, separate watchlists, feedback and a
   known resume position. Review any revocations or deletions since the
   snapshot before reconnecting clients. Confirm a new backup succeeds.

Starting in v0.11.0, [the recovery guide](scripts/RECOVERY.md) shows how to
pack one verified gateway generation, boot secrets, external databases, media
and recordings into an encrypted off-host archive with the optional `age` CLI.
The generation-only `scripts/verify_backup.py` drill above remains available.

---

## Playback check

The existing NAS Docker watchdog runs [the probe](scripts/playback-probe.py)
inside `exchange-backend` every two minutes when Docker is available. Running
there exercises the same service DNS as the gateway. The public `/api/health`
check only queries `server.db`. Keep it cheap so an optional outage does not
take down the tunnel.

Run a single check from the server checkout on the Docker host with
`docker exec -i exchange-backend python3 -I - < scripts/playback-probe.py`.
For the self-host bundle use `docker compose exec -T backend python3 -I - < scripts/playback-probe.py`
with the self-host compose file selected. The self-host bundle has no NAS watchdog.

| Result | What was checked | Where to look on failure |
|---|---|---|
| `ok: dependencies` | Gateway, limits and each enabled service responded over fresh connections. No media was requested. | For `media-core`, `transcoder`, `iptv` or `recommender`, check service status and DNS from the gateway. |
| `ok: frame` | A private fixture was granted, the manifest and first segment were fetched, FFmpeg decoded one frame, and the session was stopped. | For `grant`, check fixture availability and access. For `manifest`, `segment` or `decode`, inspect the transcoder and scratch space. |
| `failed: config` | The requested playback check could not use its local configuration. | Check file ownership, permissions, media support and the fields below. |
| `failed: stop` | The stop call failed. | Check active sessions and idle cleanup. |
| `failed: probe` | The helper could not complete. | Check the staged scripts and gateway container runtime. |

The watchdog alerts through Unraid after two consecutive failures by default,
then reminds at the normal watchdog interval and reports recovery. The playback
check never restarts services. Its normal deadline is 45 seconds, with a
separate five seconds for cleanup after receiving a usable stop URL. The
watchdog bounds the Docker invocation at 60 seconds. A grant that times out
before returning its session details must expire through the server's idle reaper.

### Optional first-frame check

Use a short, rights-cleared test movie in the indexed library. The probe
expects a private JSON file at `/app/data/playback-probe.json` inside the
gateway, readable by the gateway user with mode `0600` or `0400`.
The file has two fields, a positive integer `movie_id` and a string
`device_token` from an already authorized account with access to that clip.
Keep the file outside source control, logs, shell history and shared backups.
Use a read-only secret mount where available.

For one check run
`docker exec -i exchange-backend python3 -I - --frame < scripts/playback-probe.py`.
For the existing watchdog, an empty `playback-probe.enabled` file next to
`nas-docker-watchdog.sh` on the host opts in. It contains no credential.
While the marker is present, a missing or unreadable configuration fails
the check. Removing the marker restores dependency-only checks.

This mode uses a real HLS session and a transcode slot briefly, even when
the clip supports direct play. It does not update watch progress, access an
IPTV provider or test the public network path. The probe never creates a user
or pairs a device. If no credential has been approved for this purpose, leave
the marker absent. The integration workflow exercises the complete path with a
disposable local identity and generated media.

## Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| Browser: sign-in completes but the SPA stays signed out | Cookie isn't being set cross-origin | Check `ALLOWED_ORIGINS` matches the actual frontend origin exactly; check `NODE_ENV=production` is in the backend container env (`docker exec exchange-backend env \| grep NODE_ENV`). |
| `/api/*` returns 503 | Backend not up | `docker logs exchange-backend` — usually a missing required env var. |
| `/api/*` returns 502 / never resolves | Tunnel registered but can't reach backend | The tunnel hostname config is `localhost:3001`; cloudflared joins the backend's network namespace (`network_mode: service:backend`) so `localhost:3001` resolves to the backend's own listener. If broken, check `docker ps` shows both containers Up and (since they share a netns) **restart `exchange-cloudflared` after any backend recreate** — the netns reference breaks otherwise. |
| `/api/*` returns 401 | Session cookie not present | Confirm browser is sending cookies to `api.theemeraldexchange.com`; check DevTools Network tab → Request Headers → Cookie. If missing, the browser blocked it (third-party cookie blocking on Safari is the usual culprit). |
| Tunnel shows "Inactive" in CF dashboard | cloudflared can't authenticate | Wrong `TUNNEL_TOKEN`. Re-copy from the CF dashboard, update `.env.production`, redeploy. |
| Disk-space gate firing for everyone | `MIN_FREE_GB` too high or actually no space | `df -h /mnt/user` on the NAS. The gate applies to admins too — by design. |

---

## Local recommender (replaces per-request Claude)

`crates/recommender` (binary `eex-recommender`) is a Rust sibling container in
`docker-compose.yml`. It owns a SQLite DB (sqlite-vec) at
`/mnt/user/appdata/exchange-backend/recommender-db/exchange.db` and serves
ranked picks to the gateway on the internal Docker network. CI builds the
image (`crates/recommender/Dockerfile`) with the all-MiniLM-L6-v2 and gte-small
files baked in at the pinned revisions; `deploy-nas.sh` pulls it like the other images.

### Roles

* **Per-request scoring** — `POST /score` on every `/api/suggestions/:type`
  refresh. No Claude call, no per-request cost.
* **Scheduled jobs (in process)** — the container runs its own jobs, in the
  container's local time (UTC unless `TZ` is set on the service): the
  tuner at 03:30 (replays the household's own history on the box and at most
  recommends a config; see "The nightly tuner" below), TMDB changes then
  featurize at 04:00, and the retention sweep plus ranker warm every hour and once
  at boot. The sweep trims `recently_shown` at 30 days; the suggestion log (`rec_log`) is
  kept forever unless `RECOMMENDER_REC_LOG_RETENTION_DAYS` is set above 0. There is no host cron.

### Bootstrap (one-time, multi-hour)

Migrations run at boot. Then:

```bash
ssh root@theemeraldexchange.local '
  docker exec exchange-recommender eex-recommender ingest --mode bootstrap
  docker exec exchange-recommender eex-recommender featurize
'
```

Resumable: if the ingest is killed mid-run, re-run the `bootstrap` command
and it picks up from `ingest_queue` where it left off. Expect ~120k titles
ingested at ~4 req/s = ~8 hours wall-clock.

### Flip the flag

After verifying `curl http://127.0.0.1:8001/health` on the NAS reports
non-zero `titles` and `title_vectors`, edit `.env.production`:

```
USE_LOCAL_RECOMMENDER=1
```

then redeploy with `scripts/deploy-nas.sh`. The backend will now skip
Claude on every refresh and call the recommender instead.

### Plain-language search

`PLAIN_SEARCH_ENABLED=1` also makes the recommender build its search index
(about 400 MB) and, once, a search vector for every title
(`title_search_vectors`). That runs in the background at half pace, pauses
while someone searches, survives restarts, and takes roughly half a day for
120k titles; search answers from the recommender's own vectors until it is
done, then switches by itself (`docker logs exchange-recommender` counts
along). To do it in one go at a quiet hour instead:

```bash
docker exec exchange-recommender eex-recommender search-vectors
```

A member with a rating cap is shown only titles whose US age certificate is
known. With search on, the nightly job fetches 5,000 of them a night, best
known titles first (about 24 nights for 120k titles; with search off it fetches
none). To fetch them all at once, about 8.5 hours of TMDB requests:

```bash
docker exec exchange-recommender eex-recommender ingest --mode certifications --limit 120000
```

### Removing the old host cron (one-time, at the Rust image's first deploy)

The Python image was driven by a host cron (`docker exec exchange-recommender
python -m workers.*`). The Rust image has no python and runs those jobs
itself, so the old lines would fail nightly. On the NAS, after the Rust image
is up:

```bash
rm -f /etc/cron.d/exchange-recommender /boot/config/exchange-recommender.cron
# and delete the matching `if [ -f /boot/config/exchange-recommender.cron ]` block
# from /boot/config/go
```

`/data/hf-cache` (the Python image's model download) and the old
`recommender/` build-context dir under the appdata root are no longer read.

Then confirm the first boot: `docker logs exchange-recommender` shows the
migrations (none on the existing DB) and the ranker warm, and
`curl -fsS http://127.0.0.1:8001/health` answers. Rollback is redeploying the
previous recommender image (retag its `:rollback-<ts>` image to `:latest`
and `docker compose up -d --no-build recommender`);
exchange.db's schema is unchanged by the port, so both images read it.

### Recovering ingest rows stuck at `status='error'`

Transient TMDB failures (5xx, rate-limit, brief network outage) mark
the row as `status='error'` and the regular drain only selects
`status='pending'` — so stranded rows stay invisible to bootstrap and
changes re-runs (`ON CONFLICT DO NOTHING` is a no-op for existing
rows). To recover:

```bash
# Reset every error row to pending, then drain. Capped to attempts<5
# so permanently-broken titles (removed from TMDB, etc.) don't churn.
docker exec exchange-recommender eex-recommender ingest \
  --mode retry-errors --max-attempts 5
```

`--retry-errors` is also available on `--mode bootstrap` and
`--mode changes` for a one-off run that sweeps errors as well.

### The nightly tuner

At 03:30 the recommender asks whether another ranking config would have suited
this household better than the active one, using only `exchange.db`. It calls no
other service, and it cannot change what is served: its whole output is a
report and, at most, an inactive `model_config` row. Read it with:

```bash
ssh theemeraldexchange 'docker exec exchange-recommender eex-recommender tuner-report'
```

What to expect:

* **"cannot tell yet: N judged titles, about 140 needed"**: too little history.
  A judged title is one a member added, clicked, watched or disliked; at least
  20 dislikes are needed as well. The tuner replays the member who has judged
  most, and needs one strip load after the upgrade (the gateway sends the
  library and its dates with it).
* **"... is being checked on titles from DATE on: N judged titles, about M
  needed"**: a candidate looked better on older titles. It is tested once, on
  M titles the search never saw. Nights until then only count.
* **"candidate `X` beats the active config by +0.04 AUC [low, high]"**: a
  recommendation. The report prints the command that starts it as the
  interleaving challenger, and the one that turns it down. It stands, and the
  tuner rests, until you activate something or delete the row.

The candidates are a short fixed list of single moves from the active config
(the regularization looser or firmer, a more varied strip, `ranker_prior`
when a prior is loaded). Trying several and looking every night would crown a
lucky one sooner or later, so the search and the confirmation never share a
judgment, each confirmation is looked at once, and its error budget shrinks:
over the whole life of an active config the chance of recommending something no
better is at most 5%. The design is in `crates/recommender/src/tuner.rs`.
"Cannot tell" is the normal answer for one household; only large gains show.

With a challenger running, `tuner-report` also shows how the household votes:
the challenger's share of the strips where one arm drew more engagement. That
interval is anytime-valid (a 95% confidence sequence), so read it as often as
you like and stop the trial the day it leaves 0.5. To activate a config (this
is the only way one goes live):

```bash
sqlite3 /mnt/user/appdata/exchange-backend/recommender-db/exchange.db \
  "BEGIN; UPDATE model_config SET active = 0, challenger = 0;
   UPDATE model_config SET active = 1 WHERE version = '<version>'; COMMIT"
```

A night with nothing newly judged is skipped. A scoring night uses one thread,
idles a third of the time and gives up after 20 minutes. `docker exec
exchange-recommender eex-recommender tune` runs it now; as a second process it
loads its own copy of the catalog, so prefer the scheduled run on a box short of
memory. (`optimize`, the old name, still works.) `/health` with the event
secret shows the last status under `tuner`.

This replaces the optimizer that asked Claude for config patches. After
upgrading, delete `ANTHROPIC_OPTIMIZER_KEY`, `RECOMMENDER_HOLDOUT_PATH`,
`RECOMMENDER_OPTIMIZER_MODEL`, `RECOMMENDER_OPTIMIZER_MAX_DRIFT_PCT` and
`RECOMMENDER_OPTIMIZER_MAX_TOKENS` from `.env.production` and revoke that API
key; `recommender-db/holdout.jsonl` is no longer read. The active
`model_config` row is kept as it is, whoever activated it.

### Impression ids and the funnel

Every `/score` response mints an impression id. The gateway logs it on the
`rec_log` rows of the picks it serves, each strip card carries it, and the
SPA sends it back with a card's click, add, like or dislike and with the
visibility report (`rec_log.seen_at`, set once a card is at least half on
screen). `/metrics/funnel` (admin: `/api/recommender/metrics`) then splits
its rates by `model_version`, over seen picks wherever visibility data
exists. Rows logged before migration `0009`, and outcomes from a client that
sent no id, keep the old last-touch attribution; the funnel counts them
(`attribution`, `legacy_rows`, `legacy_attributed_outcomes`) and lists a
caveat only while such rows are inside the window.

### Interleaving a challenger (owner opt-in)

Off by default, and nothing in the service turns it on: the tuner never
sets the flag, and flagging a challenger does not change which config is
active. To let a second, inactive `model_config` share the strip with the
active one (team-draft: the arms alternate picks, each credited to the arm
that drafted it), the owner flags exactly one row by hand, with any SQLite
client that can reach the file (the `sqlite3` CLI shown here):

```bash
# Pick a non-active version, then (one challenger at a time):
sqlite3 /mnt/user/appdata/exchange-backend/recommender-db/exchange.db \
  "UPDATE model_config SET challenger = 1 WHERE version = '<version>' AND active = 0"
# Stop:
sqlite3 /mnt/user/appdata/exchange-backend/recommender-db/exchange.db \
  "UPDATE model_config SET challenger = 0"
```

While a challenger is flagged `/score` runs both rankers (roughly twice the
scoring time) and the funnel adds `by_arm` and `arm_comparison`: arm `b`
minus arm `a` in add, click and veto rate with a 95% interval, and how many
interleaved strips each arm won. Cold-start households are never interleaved.
`eex-recommender tuner-report` reads the same trial with a rule that says when
to stop (see "The nightly tuner": do not stop on the funnel's plain intervals).

### Public-ratings prior (optional, owner-run, off until activated)

The `ranker` recipe knows a film only by its TMDB metadata. `ranker_prior` is
the same ranker plus what public users watched together: item vectors and
popularity / quality scalars learned from a MovieLens-format dataset
(`crates/recommender/src/prior.rs`). Films only; shows are unaffected.

**Nothing here happens by itself.** The dataset is not downloaded by any
script, image or CI job; migration `0010_title_prior` creates two empty
tables; with no prior loaded `ranker_prior` is the ranker, call for call; and
`ranker_prior` is never the default and never switched on by the service.
Loading a prior changes nothing that is served (the tuner may recommend
`ranker_prior` once one is loaded) until you make `ranker_prior`
the active recipe.

**Licence.** GroupLens publishes the MovieLens datasets for non-commercial
research use, and redistributing the data needs their permission (read the
README inside the archive you download; it is the authority, and it asks for
a citation). The prior file holds item-level aggregates only (per-title
vectors, rating counts and means; no user rows, ids or timestamps), and
records the dataset name and the SHA-256 of the files it was built from.
Whether such derived vectors may leave your machines is your call: keep the
dataset and the prior file on your workstation and the NAS, and do not commit
them, bake them into an image or publish them unless you decide to.

1. **Download** `ml-32m.zip` (or `ml-25m.zip`) yourself from
   <https://grouplens.org/datasets/movielens/> and unzip it. Only
   `ratings.csv` and `links.csv` are read.

2. **Build**, on your workstation (not the NAS; it is a multi-minute,
   multi-core compile-and-crunch):

   ```bash
   cargo run --release -p recommender --bin eex-recommender -- build-prior \
     --movielens ~/ml-32m --out ~/eex-prior/ml-32m.prior \
     --dim 64 --holdout-users 0.10 --seed 15
   ```

   It streams the ratings once (under 1 GB of RAM at 32M ratings), splits
   users by a seeded hash of `userId` (5% brand-new-household, 10% held-out,
   2% calibration, the rest train; held-out and brand-new users never touch
   training), factorizes the training users with implicit-feedback ALS on at
   most 4 threads (`--threads`), and writes the prior plus
   `ml-32m.prior.split.json` (the hash rule, seed and per-slice user counts;
   no user data). Same input and flags, same
   bytes, whatever the thread count; the dataset name is part of the file, and
   it is the folder's own name (`ml-32m` here) unless `--dataset NAME` sets it. `--alpha`, `--reg`,
   `--iters`, `--min-count` are there to tune; the defaults come from the
   literature, not from a search on this data.

3. **Evaluate** on the users the build never saw:

   ```bash
   eex() { cargo run --release -q -p recommender --bin eex-recommender -- "$@"; }
   eex prior-eval --movielens ~/ml-32m --prior ~/eex-prior/ml-32m.prior --slice heldout
   eex prior-eval --movielens ~/ml-32m --prior ~/eex-prior/ml-32m.prior --slice newhousehold
   ```

   `heldout` folds each user's first 80% of ratings in as a household and
   scores the rest; `newhousehold` gives the prior only 0, 3, 5 or 10 liked
   titles. Each prints recall@20, nDCG@10 and AUC (4 stars and up against 2
   and down) for the prior, for public popularity and for no prior, with
   bootstrap 95% intervals by user. "No prior" there is an uninformed
   ranking (MovieLens has no TMDB metadata for the content ranker); the
   household's own before/after is step 4. While iterating on build flags,
   add `--seal`: it refuses the `newhousehold` slice and leaves out the last
   half of the held-out users (`--sealed-fraction` at build time), so they
   stay untouched for one final `--grader` run, which scores only those
   reserved users and prints totals only.

4. **Check it on your own household**, offline, against a replay snapshot
   (a copy of `exchange.db`; see `eex-recommender replay-eval`):

   ```bash
   eex load-prior ~/eex-prior/ml-32m.prior --db ~/eex-recsys-snap/exchange.db
   export EEX_OWNER_SUB=...   # the household sub to replay
   eex replay-eval --kind movie --recipe ranker
   eex replay-eval --kind movie --recipe ranker_prior
   ```

5. **Load** it on the NAS (seconds; no rebuild, no restart needed):

   ```bash
   scp ~/eex-prior/ml-32m.prior theemeraldexchange:/mnt/user/appdata/exchange-backend/recommender-db/
   ssh theemeraldexchange 'docker exec exchange-recommender eex-recommender load-prior /data/ml-32m.prior'
   ```

   The server reads a newly loaded prior at its next hourly warm or restart,
   and only if `ranker_prior` is active. `eex-recommender unload-prior`
   empties both tables again.

6. **Activate**, when you are satisfied: `ranker_prior` goes live only as
   the active `model_config` row, or as `RECOMMENDER_DEFAULT_RECIPE` when no
   row is active. Once it is active and a film prior is loaded, a household
   with a library but no judgments is ranked with the folded-in prior, and
   one with nothing at all by public quality and popularity, instead of the
   trending fallback. To go back, re-activate the previous recipe; the prior
   tables can stay.

Deploy order: migration `0010` assumes `0009` ships in the same or
an earlier image. The migrator applies only versions above the highest one
already applied, so an image carrying `0010` without it would skip it
for good.

### Rolling back

```bash
# .env.production
USE_LOCAL_RECOMMENDER=0
```

then `scripts/deploy-nas.sh`. Backend returns to the original Claude path
on the next refresh. The recommender container stays running (cheap, idle)
so you can flip back without a fresh bootstrap.

### Health check

The backend's Node image does **not** ship `curl` — a `docker exec
exchange-backend curl …` fails with `exec: curl: not found` (this exact
assumption once made the backend permanently "unhealthy" and took the public
site down via cloudflared's `depends_on` gate). Probe through `node`, which is
always present:

```bash
# Backend → recommender connectivity (the gateway image ships curl)
ssh root@theemeraldexchange.local \
  'docker exec exchange-backend curl -fsS http://recommender:8000/health'

# Recommender directly (run ON the NAS — curl exists there)
ssh root@theemeraldexchange.local 'curl -s http://127.0.0.1:8001/health'
```

---

## Notes on architecture decisions

- **Netlify for SPA, NAS for backend**: Sonarr/Radarr/SAB live on the LAN and aren't reachable from a Netlify Function. The backend has to be where the services are.
- **Cloudflare Tunnel** instead of port forwarding: free SSL, no router config, no exposing the NAS to the public internet, revocable from the dashboard if compromised.
- **Backend runs as Docker on the NAS** (not bare metal): matches Unraid's pattern for everything else (Sonarr/Radarr/SAB/Plex are all containers), keeps env vars scoped to the container, easy to redeploy.
- **`network_mode: service:backend` for cloudflared**: the tunnel joins the backend's network namespace, so its "service URL" config stays `localhost:3001` (resolves to the backend's own listener) while the backend stays bound to `127.0.0.1` (LAN-invisible). Host networking was deliberately **removed** (audit 9-7): on the host netns a compromised tunnel image could reach every loopback-published admin port (recommender :8001, media-core :8002, transcoder :8003, glitchtip :8100); sharing only the backend's netns closes that. Trade-off: recreating the backend container breaks the netns reference, so cloudflared must be restarted after any backend recreate (the deploy script does this).
