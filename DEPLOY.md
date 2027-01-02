<div align="center">

# Deploying The Emerald Exchange

<em>A page can load while the server is down. Check the release on both sides.</em>

</div>

**Installing your own server?** Use the [self-host quick start](README.md#quick-start-run-your-own-emerald-server).
It runs the web app and gateway together on your machine. You can claim it
locally without a domain or an external sign-in provider.

This runbook covers the owner's NAS and Netlify deployment (V2). The web
client and gateway ship independently. A working home page proves the web
build loaded. Check the gateway release and playback separately.

| Task | Start here |
|---|---|
| Set up the NAS | [One-time setup](#one-time-setup) · [Media and GPU](#7-media-library--gpu-media-core--transcoder) |
| Ship a change | [Ongoing deploys](#ongoing-deploys) · [Verify the release](#6-verify-gateway-connectivity-and-release) |
| Investigate a problem | [Troubleshooting](#troubleshooting) · [Login](docs/operations/login-auth-runbook.md) · [Live TV](#diagnosing-a-live-tv-interruption) · [Playback](#playback-check) |
| Protect or recover data | [Household backups](#household-backup-and-restore) · [Restore drill](#restore-drill) · [Off-host recovery](scripts/RECOVERY.md) |
| Configure media services | [Subtitle preparation](#nightly-subtitle-preparation) · [Local recommender](#local-recommender-replaces-per-request-claude) |

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  main["GitHub main"]
  web["Netlify web app"]
  ci{{"CI builds five service images"}}
  deploy["scripts/deploy-nas.sh"]
  tunnel["Cloudflare Tunnel"]
  gateway["exchange-backend · 3001"]
  requests["Sonarr, Radarr and SAB"]
  library["media-core · 8002"]
  video{{"Transcoder · 8003"}}
  live["IPTV and DVR · 8004"]
  rec["Recommender · host 8001"]
  store[("exchange.db")]
  logs["GlitchTip · host 8100"]
  main --> web
  main --> ci
  ci -->|"Commit-tagged images"| deploy
  deploy -->|"Roll and check"| gateway
  web -->|"Browser API requests"| tunnel
  tunnel -->|"Loopback or Unix socket"| gateway
  gateway --> requests
  gateway --> library
  library -->|"HLS grant"| video
  gateway --> live
  gateway --> rec
  rec --> store
  gateway -.->|"Optional errors"| logs
  classDef source fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef transport fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef core fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  classDef data fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  class main,web source
  class ci,deploy,tunnel transport
  class gateway core
  class requests,library,video,live,rec,logs service
  class store data
```

[The root Compose file](docker-compose.yml) defines five core services,
Cloudflare Tunnel (`remote-cloudflare`), Tailscale (`remote`) and four
GlitchTip services (`telemetry`). The owner template enables
`remote-cloudflare,telemetry`. The deploy script adds that combination to
the staged environment if the `COMPOSE_PROFILES` line is absent. See
[ports, storage and trust boundaries](ARCHITECTURE.md#2-ports) for the
differences between the base file and socket overlay.

## One-time setup

Prepare a Cloudflare tunnel **and its public API route** before the first
base deployment. The deploy script starts the connector and then checks
the public endpoint. Set up the workstation's `.env.production` and the
Netlify build. Set the GlitchTip variables only if you enable that profile.
For an existing installation, preserve the active secrets and database paths.
Sections 8 and 9 apply only to migrations from the old Node deployment.
Section 10 is an optional change to the tunnel.

### 1. Cloudflare Tunnel

<details>
<summary>Point the public API hostname at the gateway on the NAS</summary>

The [base deployment](scripts/deploy-nas.sh#L400-L431) checks both the NAS
loopback address and `https://api.theemeraldexchange.com/api/health`.
It needs the route in place when it starts `cloudflared`.

1. In [Cloudflare](https://developers.cloudflare.com/tunnel/get-started/),
   open **Networking → Tunnels**. Create a remotely managed Cloudflared
   tunnel named `theemeraldexchange`.
2. From the Docker setup command, copy only the private token after
   `--token` into `TUNNEL_TOKEN` in step 2. The [NAS Compose service](docker-compose.yml)
   runs the connector. Do not start an extra copy on the workstation.
3. Return to the tunnel list and select this tunnel. Under **Routes**,
   add a **Published application** for `api.theemeraldexchange.com`. Set
   the service to `http://localhost:3001` for the base layout. The tunnel
   container shares the gateway's network namespace.
4. Verify the hostname routes to the intended tunnel. Keep its DNS record
   proxied. The connector can stay inactive until the NAS deploy starts it.

If the wizard waits for a connected server before it lets you add the
route, use Cloudflare’s [route and DNS setup before connector installation](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/get-started/create-remote-tunnel-api/).
Finish that setup before running the deploy script. For an existing socket
deployment, preserve the Unix service configured in step 10.

</details>

### 2. `.env.production` on the laptop

```bash
test ! -e .env.production && (umask 077 && cp .env.production.example .env.production)
```

Run the copy once, from the repository root. If the file already exists,
edit it in place. The [deployment preflight](scripts/deploy-nas.sh#L142-L154)
checks for the tunnel token, all five secrets, allowed origins and the three
upstream API keys. The production gateway also validates the configured
providers, secrets, service roots and telemetry guard.

**Check the values below before using the template.** Some template comments
describe an older deployment. The NAS pulls images from CI, the device key
covers all paired clients and the telemetry profile is optional.

<details>
<summary>Set credentials, library paths, allowed origins and service switches</summary>

Generate a fresh value for each secret. Use different values for development
and production. On an existing installation, preserve the matching keys
when you restore or redeploy.

| Var | Where it comes from |
|---|---|
| `TUNNEL_TOKEN` | The `eyJhI…` you copied above. |
| `SESSION_SECRET` | `openssl rand -base64 48`. The deploy script rejects known placeholders and values shorter than 32 bytes. |
| `STREAM_TOKEN_SECRET` | `openssl rand -base64 48`. Signs IPTV/media stream tokens (HMAC-SHA256). |
| `DEVICE_TOKEN_SECRET` | `openssl rand -base64 48`. Protects the token a TV or phone gets from [device linking](docs/API.md#apiauthdevicelink). Its [initial lifetime is 180 days](crates/emerald-contracts/src/device_token.rs#L22-L24). Changing the key requires clients to pair again. |
| `INTERNAL_PRINCIPAL_SECRET` | `openssl rand -base64 48`. Use the same value on the gateway and receiving services. It authenticates the caller identity sent to the recommender, media-core, transcoder and IPTV. Production [recommender settings](crates/recommender/src/config.rs#L106-L119) default to enforcement. |
| `RECOMMENDER_EVENT_SECRET` | `openssl rand -base64 48`. Required by the deploy script. The [gateway](crates/gateway/src/recommender.rs#L80-L95) sends it as `x-recommender-secret` to the recommender. |
| `ADMIN_SUBS` | For provider-based ownership, preserve the exact approved subject (`plex:…`, `workos:user_…`, `apple:…` or `google:…`). On a new server with no such entry, use the [one-time local claim](docs/operations/login-auth-runbook.md). |
| `PLEX_CLIENT_ID` *(optional)* | Enables Plex sign-in. Any stable UUID (`uuidgen`). Leave unset for a server without Plex: the Plex routes then answer 503 `plex_not_configured`. |
| `PLEX_SERVER_ID` *(conditional)* | Your home Plex server's machineIdentifier; scopes Plex sign-ins to your household. Required in production when `PLEX_CLIENT_ID` is set, unless `ALLOW_UNSCOPED_PLEX_LOGIN=1` permits an emergency boot (it bypasses no membership gate). |
| `PLEX_SERVER_URL` *(optional)* | Your Plex Media Server's URL, for Play in Plex links, the Users tab and the remote-access check. Default `http://theemeraldexchange.local:32400`. |
| `WORKOS_CLIENT_ID`, `WORKOS_API_KEY`, `WORKOS_REDIRECT_URI` *(optional)* | WorkOS dashboard → API keys. Redirect URI is `https://api.theemeraldexchange.com/api/auth/workos/callback`, registered verbatim in the dashboard. Turn "Sign up" off there; add your `workos:user_…` id to `ADMIN_SUBS` for owner access. |
| `ALLOWED_ORIGINS` | `https://theemeraldexchange.com` |
| `SONARR_URL`, `SONARR_API_KEY` | Existing Sonarr install. |
| `RADARR_URL`, `RADARR_API_KEY` | Existing Radarr install. |
| `SAB_URL`, `SAB_API_KEY` | Existing SAB install. |
| `DEFAULT_SONARR_ROOT_FOLDER_PATH`, `DEFAULT_RADARR_ROOT_FOLDER_PATH` | Replace the template examples with the exact roots visible inside Sonarr and Radarr. Each overrides `DEFAULT_ROOT_FOLDER_PATH`. To use one common root, clear both overrides. |
| `MEDIA_LIBRARY_HOST_PATH`, `USE_MEDIA_CORE` | Set the NAS directory to mount read-only as `/media`. Use `USE_MEDIA_CORE=1` to enable the gateway's library and playback routes. |
| `MIN_FREE_GB` | Default 100. |
| `GLITCHTIP_SECRET_KEY`, `GLITCHTIP_DB_PASSWORD`, `GLITCHTIP_DOMAIN` | For the telemetry profile, generate a separate secret key and hex database password. Supply the full base URL with scheme. See section 4. |
| `EEX_TELEMETRY_DSN`, `TELEMETRY_ENABLED` | The template sets the guard to `1`. Set `0` before the first deploy if the project DSN is still empty. |

Set each service URL to the address the service really answers on. A redirect to
another host or port is refused, and the gateway log names the address to use
instead; only a service's own upgrade from `http` to `https` on the same host is
followed. Check any configured URL base, including the path, from the gateway network.

The [template](.env.production.example) is a starting point. Check the
[Compose service environment](docker-compose.yml) before relying on a value
in the file.

- **Proxy headers.** Compose fixes `TRUST_CLIENT_IP_HEADERS=1` for the owner
  tunnel. Changing the env file alone has no effect on that mapping. See
  [trusted ingress](docs/operations/login-auth-runbook.md#deployment-configuration).
- **Ranking.** Set `USE_LOCAL_RECOMMENDER=1` for local ranking. It takes
  precedence over `ALLOW_EXTERNAL_RANKING`. With both flags off, suggestions
  use filtered Trending. External ranking requires explicit enablement and
  a member’s saved key. The [gateway](crates/gateway/src/config.rs#L248-L249)
  defaults to `claude-haiku-4-5` for this path. Changing `SUGGESTIONS_MODEL`
  in the env file also requires a corresponding Compose mapping.
- **Images.** The normal deploy pulls the matching CI images. Keep the job
  limit for the [guarded fallback](scripts/nas-safe-build.sh) if GHCR is
  unavailable.

Keep a private backup of the environment. Losing `SESSION_SECRET` invalidates
sessions and can make saved API keys unreadable. Restore the matching secrets
with the databases. See [off-host recovery](scripts/RECOVERY.md).

</details>

### 3. Netlify

<details>
<summary>Connect the web build, the API origin and DNS</summary>

1. From the [Netlify team dashboard](https://docs.netlify.com/start/quickstarts/deploy-from-repository/),
   add a project by importing the GitHub repository. Choose `main` as the
   production branch. [netlify.toml](netlify.toml#L24-L26) runs
   `npm run build:spa` and publishes `dist`.
2. Under [Project configuration → Environment variables](https://docs.netlify.com/build/environment-variables/get-started/),
   set `VITE_API_BASE_URL=https://api.theemeraldexchange.com` for the web
   build. For Chromecast, also set the [registered application ID](clients/chromecast/README.md#owner-steps)
   in `VITE_CAST_APP_ID`. Values embedded in the web build are public.
3. In **Domain management**, add the existing domain `theemeraldexchange.com`.
   Copy the [external DNS records](https://docs.netlify.com/manage/domains/configure-domains/configure-external-dns/)
   Netlify requests into Cloudflare. Use **DNS only** for the website records
   so Netlify serves the certificate directly. Leave the proxied `api`
   tunnel record from step 1 alone.
4. Deploy with the new settings. Once DNS resolves, open the website and
   check the web release. API requests need the NAS deployment in step 5.

</details>

### 4. Glitchtip secrets (BEFORE the first compose up)

**Without telemetry**, set `COMPOSE_PROFILES=remote-cloudflare` and
`TELEMETRY_ENABLED=0`. Leave both DSNs unset. The guard controls whether
a missing client DSN stops startup. A configured DSN still enables reporting.

**With telemetry**, the profile adds `glitchtip`, `glitchtip-db`,
`glitchtip-redis` and `glitchtip-worker`. Before first boot, generate
`GLITCHTIP_SECRET_KEY` with `openssl rand -base64 48` and
`GLITCHTIP_DB_PASSWORD` with `openssl rand -hex 24`. Compose interpolates
the password into `DATABASE_URL`. Use a full URL for `GLITCHTIP_DOMAIN`.

If the project does not exist yet, deploy once with the guard set to `0`.
After an authorized administrator sets up the project, copy its client DSN
(`https://<key>@<host>/<project-id>`) to `EEX_TELEMETRY_DSN`. If containers
cannot resolve the public host, set
`EEX_TELEMETRY_DSN_INTERNAL` for server delivery too. Set
`TELEMETRY_ENABLED=1` and redeploy to require the client DSN on future
starts. Check telemetry separately from the five core health checks.

### 5. First NAS deploy

The deploying workstation needs Python 3, Git, SSH, rsync and an authenticated
`gh` for the resolver download. The NAS needs Docker Compose v2 and curl.
For an existing stack, run `scripts/live-timeline.sh 5m` first and choose
a quiet window. Confirm the intended, pushed commit and check for edits.
Run the deploy script from the repository root.

<details>
<summary>Check the revision, deploy the published images and review scheduled jobs</summary>

```bash
git status --short --branch
git log -1 --oneline
./scripts/deploy-nas.sh
```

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

GlitchTip health is reported separately. A failed core check triggers a
rollback attempt on an existing deployment, even when telemetry is off.

The deploy waits for CI before it pulls and recreates containers. CI
compiles the five binaries on separate runners using cached dependencies.

</details>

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

If the public check fails, check tunnel connectivity and gateway logs as
described in [Troubleshooting](#troubleshooting). A failed public request
alone cannot identify which service failed.

### 7. Media library + GPU (media-core / transcoder)

`media-core` and `transcoder` both mount the media library read-only at
`/media` from `MEDIA_LIBRARY_HOST_PATH` (compose default is a test dir —
point it at the real share, e.g. `/mnt/user/media`). Check the following before testing a title.

<details>
<summary>Check permissions, artwork, hardware acceleration and pre-encoded titles</summary>

- **Library permissions.** The media-core and transcoder containers run as
  UIDs 10002 and 10003. Both need permission to traverse every parent
  directory and read each media file. Check the share's ownership, groups
  and access rules if a successful mount still shows an empty library.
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
`TRANSCODER_HW_ENCODER=vaapi`. Once the container starts, its hardware probe can fall back to software
libx264. A missing device mapping can prevent the container from starting
at all. Confirm the host device and group before deploying. Verify after first boot:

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
installs when `TRANSCODER_PREENCODE_DIR` is an absolute path (`scripts/preencode-refresh.sh`): the host exports the watch history
read-only and pipes it to `preencode-plan` inside the transcoder container,
which replaces the queue atomically. Set the window to open after 00:40. It
queues only for client caps recorded in `plays.jsonl`, so the queue stays empty
until step 1 has seen a play; `/var/log/exchange-preencode.log` says what each
run queued and why. Details and the offline replay:
[the pre-encode predictor guide](scripts/preencode-predictor.md).

To turn it off, unset `TRANSCODER_PREENCODE_DIR` and redeploy; the directory can
then be deleted. Deleting `entries/` at any time is safe too: a missing title is
just a normal live transcode.

</details>

### HEVC / AV1 re-encode (off by default)

<details>
<summary>Choose the codec order and check client compatibility</summary>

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

</details>

### 8. Moving iptv.db to the iptv service (one time)

**Legacy installations only.** Skip this on a new install or when IPTV
already owns the database. If both locations contain a database, establish
which one is authoritative and verify a backup before changing either.

<details>
<summary>Move a legacy Node gateway database before replacing the service</summary>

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

1. Confirm the intended commit has passed main CI and all five images
   are available. Back up the current data and recordings first.
2. Check the migration ledger. The Rust migrator stops the boot on a checksum
   mismatch, where the Node one only warned. The command reads it through the
   running Node backend, so do this before the step 9 cutover replaces it:

   ```bash
   ssh theemeraldexchange "docker exec exchange-backend node -e \"const D=require('better-sqlite3');const d=new D('/app/data/iptv.db',{readonly:true});for(const r of d.prepare('SELECT version,checksum FROM schema_migrations ORDER BY version').all())console.log(r.version,r.checksum)\""
   shasum -a 256 crates/iptv/migrations/*.sql
   ```

   Compare each applied version with the corresponding SQL file. The old
   Node database can have fewer versions than the current
   [migration directory](crates/iptv/migrations). The Rust migrator fills
   empty legacy checksums and applies newer migrations on startup. Stop on
   a nonempty mismatch and check the original migration and backup.
   `ALLOW_MIGRATION_CHECKSUM_MISMATCH=1` is for a deliberate, reviewed
   repair only. Clear it immediately afterwards.
3. Stop the legacy backend and keep it stopped until deployment. The
   public API will be unavailable. Work from the NAS appdata directory.
   Check the backup, confirm the destination is unused and move the database
   together with any SQLite sidecars. Stop on any error and inspect both
   directories before resuming.

   ```bash
   ssh theemeraldexchange 'set -e
     cd /mnt/user/appdata/exchange-backend
     test -f data/iptv.db
     mkdir -p iptv
     for f in iptv.db iptv.db-wal iptv.db-shm iptv.db-journal; do
       test ! -e "iptv/$f"
     done
     docker stop exchange-backend
     for f in iptv.db iptv.db-wal iptv.db-shm iptv.db-journal; do
       if test -f "data/$f"; then mv "data/$f" "iptv/$f"; fi
     done
     chown 10004:10004 iptv iptv/iptv.db*
     ls -la iptv'
   ```

   If `DVR_ENABLED` was ever on, also preserve `data/recordings` under
   `iptv/recordings`. Verify the paths in `dvr_recordings.file_path` and
   migrate the old `/app/data/recordings/` prefix to `/data/recordings/`
   before restarting.

4. `./scripts/deploy-nas.sh`. It pulls the five images, starts `exchange-iptv`
   and the backend, and health-gates both.
5. Verify: `curl -s https://api.theemeraldexchange.com/api/health`, the
   `/api/version` release sha, then tune one live channel in a client.
   `ssh theemeraldexchange 'docker logs exchange-iptv --tail=30'` shows
   `iptv listening` and no bootstrap sync (`last_sync` in the moved DB is
   fresh). In-memory state (remux sessions, dead-feed memory, the concurrency
   tracker) starts empty, which costs one re-tune.

If deployment fails, inspect the saved generation and both database paths.
When reverting to a Compose file without an IPTV service, the deploy script
can move the database and its WAL and SHM files back to `data/` and restore
UID 10001. Confirm the result before starting either service. Keep the verified
backup for the recordings and any schema or path changes. A preflight failure
can leave the manually moved database in `iptv/`.

</details>

### 9. Cutover to the Rust gateway (one time, no identity change)

**Legacy installations only.** New installations already use the Rust gateway.

<details>
<summary>Preserve membership, sessions and device pairing during the switch</summary>

CI's docker-build job builds the gateway from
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
2. **Deploy the matching release.** Netlify builds the web app independently,
   so verify its release and deploy the backend in the same sitting. Wait for CI to go
   green on the merge commit, then run `scripts/deploy-nas.sh`: it pulls the
   `:sha-<commit>` images (nothing compiles on the NAS), recreates the stack
   and health-gates it.
3. **Verify end to end:**
   - `/api/health` is 200, and `/api/version` shows `release` = the deployed
     short sha.
   - Plex sign-in works in a fresh browser window (the PIN is created in the
     browser), and `/api/me` shows role `admin` for the owner.
   - Play in Plex on a local library title opens that title in Plex.
   - A Plex administrator can open Users and see the Plex roster.
   - An Apple TV that was paired opens signed in; a new Apple TV completes the
     Plex sign-in through the device poll (`POST /api/auth/device/poll`).

Rollback: redeploy the previous image. `deploy-nas.sh` tags each image it
replaces as `:rollback-<stamp>`; retag that generation to `:latest` and run
`docker compose up -d --no-build`, or run `scripts/deploy-nas.sh` from the
previous commit. Image rollback does not restore a database that was migrated
separately. Check the previous schema and backup before reverting.

</details>

---

### 10. Cutover to the self-healing topology (optional, one time)

<details>
<summary>Switch to the socket overlay, test recovery and return to the base layout if necessary</summary>

Until you do this, deploys and the running stack are exactly as described
above. `docker-compose.self-healing.yml` (its header explains the rules) is a
second compose file that lets the containers recover by themselves when the
Docker daemon dies or the backend is replaced: fixed addresses and a hosts file
instead of Docker's DNS, `restart: always`, and a tunnel that reaches the
gateway through a unix socket instead of sharing its network namespace. The
gateway then believes client-address headers only on that socket.

One line in `.env.production` turns it on. Turning it on also needs a change
in Cloudflare's dashboard, so **the public API is down for a few minutes**
between steps 3 and 5. Inspect the current layout and each result before
continuing. Run remote commands in
`/mnt/user/appdata/exchange-backend`.

**Before, with no downtime** (after an ordinary deploy of a commit that has
the overlay):

- The merged file must be valid with the NAS's own Compose. An error here
  such as unsupported `!reset` syntax means stop before changing live services.

  ```bash
  scp docker-compose.self-healing.yml root@theemeraldexchange.local:/mnt/user/appdata/exchange-backend/
  docker compose -f docker-compose.yml -f docker-compose.self-healing.yml config -q && echo OK   # on the NAS
  ```
- `ip route` on the NAS must show nothing in `172.31.251.0/24`. Otherwise add
  `EEX_NET_PREFIX=<three free octets>` to `.env.production`.
- Every `nameserver` in the NAS's `/etc/resolv.conf` must be reachable from a
  container. If it is `127.0.0.1`, write a file with the NAS's LAN address
  instead and add `EEX_RESOLV_CONF=<its path>` to `.env.production`.
- In **Networking → Tunnels**, select the tunnel and open **Routes**.
  Save the current service for `api.theemeraldexchange.com`, normally
  `http://localhost:3001`. Restore that value if you roll back.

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
   `/run/eex-tunnel/gateway.sock`. Verify public connectivity before resuming use.
6. Check: `curl` the public `/api/health` and `/api/version`; open Live TV,
   the guide and search from outside the LAN; on the NAS,
   `docker logs exchange-backend 2>&1 | grep "tunnel socket bound"`.
7. Try it: `docker restart exchange-backend`. The public API must answer again
   without anyone touching cloudflared.

After the cutover `deploy-nas.sh` removes the cloudflared watchdog's cron,
which has nothing left to repair. The Docker watchdog stays.

**Way back** during the cutover window: set the dashboard's service to what you wrote down,
remove the `COMPOSE_FILE` line from `.env.production`, then on the NAS
`docker compose down && cp -p .env.pre-selfheal .env` (or delete the line from
`.env`), and run `./scripts/deploy-nas.sh`. It reinstalls the watchdog.

</details>

## Ongoing deploys

**Commit and push to main before a full NAS deploy.** Run
`npm run hooks:install` once per clone. The pre-push hook checks the files
you touched with rustfmt and Clippy or TypeScript and ESLint.
`SKIP_PREPUSH=1 git push` bypasses only that local hook.

<details>
<summary>Choose a full or targeted deploy, verify the result and troubleshoot an image pull</summary>

- **Full stack** — [deploy-nas.sh](scripts/deploy-nas.sh) stages tracked files
  from `git archive HEAD`, your private `.env.production` and the resolver
  binary. It refuses tracked edits by default. Even `--allow-dirty` ships the
  committed code. It pulls all five CI images by `:sha-<full commit>`,
  retags them for Compose, recreates the stack and verifies it. Just before
  that it saves the outgoing live TV log as `logs/iptv/<stamp>.log.gz` (UTC
  stamp, last 60 kept). Read one on the NAS with `zcat`.
- **Selected images** — [deploy-image.sh](scripts/deploy-image.sh) builds
  `linux/amd64` images from the workstation's local build context and sends
  them over SSH. Local edits can ship under HEAD's release ID. Use a clean
  checkout and unchanged NAS configuration. It accepts only `backend`,
  `recommender`, `media-core` and `transcoder`. A backend roll explicitly
  recreates `cloudflared`, so use the full deploy if that profile is disabled.

Both scripts normally require a pushed commit. [The CI gate](scripts/ci-gate.sh)
polls once a minute for up to 25 minutes. Failed or cancelled checks block
deployment. Push checks, manual runs of `ci.yml` and checks the script cannot
classify count. Known scheduled jobs, including the daily advisory audit and
outside reachability check, do not.

On main, the `binaries` job uses [ci-build-binaries.sh](scripts/ci-build-binaries.sh)
on separate runners. The `docker-build` job packages the results with
`BIN_SOURCE=prebuilt` in [docker-bake.hcl](docker-bake.hcl) and publishes
`:main` and `:sha-<commit>` tags to GHCR. Keep tags needed for rollback when
pruning old sets. Tagged releases use the Dockerfiles' compile stages.

**Missing image tag?** Check the build for that exact commit. A manual run
of `ci.yml` on main can publish the missing set for main's current HEAD.
`--skip-ci-gate` on the full deploy or `SKIP_CI_GATE=1` on either script
waives the push and CI checks. It cannot supply missing images. For a
hotfix with one unrelated failing check, set `CI_GATE_ALLOW_RED` to its
exact name to limit the exception. Only use `--build-on-nas` if GHCR is
unreachable. It runs [nas-safe-build.sh](scripts/nas-safe-build.sh).

| What changed | Command | Effect |
|---|---|---|
| SPA only (`src/`) | `git push` | Netlify builds the frontend from main. Verify its release tag. |
| Backend (`crates/gateway`, `crates/auth`) | `git push && ./scripts/deploy-nas.sh` | Wait for CI and deploy the full set. |
| Rust sidecars, `Cargo.toml` or `Cargo.lock` | `git push && ./scripts/deploy-nas.sh` | Refresh backend, media-core, IPTV, transcoder and recommender together. |
| Both SPA and NAS | `git push`, verify the SPA, then `./scripts/deploy-nas.sh` | Netlify and the NAS deploy independently. Check the frontend first. |
| NAS setting in `.env.production` | `./scripts/deploy-nas.sh` | Ship a new `.env`. Compose recreates services whose configuration changed. |
| `VITE_API_BASE_URL` | Trigger a Netlify redeploy | Vite embeds the value at build time. |

Check each component you changed against its intended commit. The SPA's
`<meta name="release">` normally contains the first seven characters of
Netlify's `COMMIT_REF`. The gateway's `release` can use a different prefix
length. `/api/version` identifies the gateway only.

```sh
curl -fsS https://theemeraldexchange.com/ | grep -o '<meta name="release"[^>]*>'
curl -fsS https://api.theemeraldexchange.com/api/version
```

</details>

### IPTV artwork on upgrade

Older installations may have the `nhl_event_icons_after_legacy_sync` trigger
in `iptv.db`. It corrects the provider's shared football placeholder on
numbered NHL channels when a catalog refresh finishes. Migration 0011 removes
that trigger automatically. The updated IPTV service runs
[`nhl_event_icons.sql`](crates/iptv/src/nhl_event_icons.sql) in the catalog
transaction, using an NHL logo only if the current feed supplies one in the
same directory. Existing channel numbers and playback routes stay intact.

### Rolling back the antenna and recording release

Use this procedure only when the target IPTV image predates antenna
support (migrations 0019–0024). The v0.10.0 tag already includes those
migrations. Test the older image on a copy first. The migrator checks
versions it knows and leaves newer ledger rows alone. The older recorder
expects one `<id>.ts` per recording. It cannot play or remove a directory
of antenna parts. It may also try to open a tuner channel against the
provider, wasting a connection.

<details>
<summary>Back up the stopped service and convert recordings on a separate copy</summary>

**1. Stop writes and preserve the original.** Check `GET /api/dvr/recordings`
for active recordings and imminent starts. Wait for a quiet window. An old
worker resuming a capture would start a separate file. On the NAS run
`docker stop exchange-iptv`, confirm it stays stopped and prevent automatic
restarts during maintenance. Keep clients out until verification.

Back up the entire `/mnt/user/appdata/exchange-backend/iptv` directory,
including `iptv.db`, any `-wal`, `-shm` or `-journal` sidecars, and
`recordings/` with its journals and manifests. Verify the backup outside
the live tree. Make a **separate working copy** named `iptv-rollback` in a
private staging directory. Use independent files, with no symlinks or hard
links back to the originals. Allow room for the backup, the working copy and
all flattened recordings. Keep the live tree untouched until cutover.

**2. Review the copy.** From the staging directory, list active recordings
and all antenna rows. Save the schedule and compare each completed ID to
its directory. Investigate unmatched directories separately.

```sh
sqlite3 -readonly iptv-rollback/iptv.db \
  "SELECT id, status, start_utc, file_path FROM dvr_recordings
   WHERE status='recording'
      OR (channel_stream_id >= 9000000000000 AND channel_stream_id < 10000000000000)"
```

**3. Export only completed antenna recordings.** Two adjacent programmes
can share a part by hard link. [Playback](crates/iptv/src/dvr/playback.rs)
uses the [journal](crates/iptv/src/dvr/journal.rs) to start at `offset`
and stop before `limit`, in part-number order. The example below accepts
finalized MPEG-TS recordings at the NAS default `/data/recordings`.
It checks each range against the stored coverage before trimming an
incomplete final 188-byte packet. Original part directories stay in place.

```sh
python3 - <<'PY'
import json, os, sqlite3
from pathlib import Path

os.umask(0o077)
root = Path("iptv-rollback/recordings")

def require(ok, item):
    if not ok:
        raise ValueError(f"Stop and check {item}")

require(root.is_dir() and not root.is_symlink() and not root.parent.is_symlink(), root)
require((root.parent / "iptv.db").is_file(), "missing database")
for path in root.parent.glob("iptv.db*"):
    require(path.is_file() and not path.is_symlink() and path.stat().st_nlink == 1, path)

with sqlite3.connect("file:iptv-rollback/iptv.db?mode=rw", uri=True) as db:
    db.execute("BEGIN IMMEDIATE")
    require(not db.execute("SELECT 1 FROM dvr_recordings WHERE status='recording'").fetchone(),
            "active recordings")
    rows = db.execute("""SELECT id, file_path, coverage_json FROM dvr_recordings
                         WHERE status='completed'
                         AND channel_stream_id >= 9000000000000
                         AND channel_stream_id < 10000000000000""")
    for rid, old, raw in rows.fetchall():
        require(rid.isascii() and rid.isalnum(), rid)
        base = "/data/recordings/" + rid
        folder, dest = root / rid, root / (rid + ".ts")
        if old == base + ".ts":
            require(dest.is_file() and not dest.is_symlink() and dest.stat().st_size > 0, dest)
            continue
        require(old == base and folder.is_dir() and not folder.is_symlink(), rid)
        require(all(not p.is_symlink() for p in folder.iterdir()), rid)
        journal = folder / "journal.jsonl"
        require(journal.is_file(), journal)
        events = [json.loads(line) for line in journal.read_text().splitlines()]
        require(events and events[-1]["e"] == "final", folder)
        parts = json.loads(raw)["parts"]
        names = [f"part-{p['part']:04d}.ts" for p in parts]
        sources = list(folder.glob("part-*.ts"))
        require(all(p.is_file() for p in sources), folder)
        files = {p.name for p in sources if p.stat().st_size}
        require(files == set(names) and len(files) == len(parts), folder)
        with dest.open("xb") as out:
            for p in sorted(parts, key=lambda x: x["part"]):
                src = folder / f"part-{p['part']:04d}.ts"
                events_for_part = [e for e in events if e.get("part") == p["part"]]
                start, = [e for e in events_for_part if e["e"] == "start"]
                end, = [e for e in events_for_part if e["e"] == "end"]
                size = src.stat().st_size
                lo, hi = start.get("offset", 0), end.get("limit", size)
                require(0 <= lo <= hi <= size and hi == end["bytes"], src)
                require(hi - lo == p["bytes"] and lo % 188 == 0, src)
                require("limit" not in end or hi % 188 == 0, src)
                left = min(hi, size - size % 188) - lo
                print(src, "start", lo, "playable bytes", left, "tail omitted", hi - lo - left)
                with src.open("rb") as f:
                    require(f.read(1) == b"\x47", src)
                    if left and lo:
                        f.seek(lo)
                        require(f.read(1) == b"\x47", src)
                    f.seek(lo)
                    while left:
                        block = f.read(min(left, 1024 * 1024))
                        require(block, src)
                        out.write(block)
                        left -= len(block)
            require(out.tell() > 0, dest)
            out.flush()
            os.fsync(out.fileno())
        changed = db.execute("""UPDATE dvr_recordings SET file_path=?
                                WHERE id=? AND status='completed' AND file_path=?""",
                             (base + ".ts", rid, old))
        require(changed.rowcount == 1, rid)
PY
```

An error rolls back the database transaction. Any files already written
remain in staging. **Do not promote a failed copy.** Inspect the source
and start again from a fresh copy. For a damaged journal or an ambiguous
range, keep the current release until you can verify the boundaries.
Check each output size against the printed playable bytes and play across
the joins. Gaps in the broadcast still produce jumps.

**4. Disable antenna schedules and listings in the working copy.** Review
the affected schedules first. The transaction cancels scheduled antenna
recordings and removes the projected tuner listings, their broadcast guide
entries and the antenna category. Leave provider schedules and the tuner
and series tables intact.

```sh
sqlite3 -bail 'file:iptv-rollback/iptv.db?mode=rw' \
  "BEGIN IMMEDIATE" \
  "UPDATE dvr_recordings SET status='cancelled', error='rolled back: antenna recording'
   WHERE status='scheduled'
     AND channel_stream_id >= 9000000000000 AND channel_stream_id < 10000000000000" \
  "DELETE FROM epg_programs WHERE channel_id IN
   (SELECT 'psip:' || stream_id FROM channels WHERE source='tuner')" \
  "DELETE FROM channels WHERE source='tuner'" \
  "DELETE FROM categories WHERE kind='live' AND category_id=9000000000000" \
  "COMMIT" "PRAGMA integrity_check"
```

**5. Verify and switch.** Require `PRAGMA integrity_check` to return only
`ok` and repeat the inventory. Check that every completed antenna path
points to a playable file and no antenna schedule remains active. Preserve
the original stopped directory under a separate name. Install the entire
working copy at the original path with UID and GID 10004. Deploy matching
SPA, gateway and IPTV revisions. Recreate the IPTV container from the
target image so its bind mount follows the replacement. Verify both
release identifiers, provider playback, a converted recording and the
remaining schedule before admitting clients. If verification fails,
stop the services, retain the failed tree and restore the original
directory and matching images together.

**Rolling forward.** Keep `tuner_devices`, `tuner_lineup`, `tuner_epg`,
`dvr_rules`, `dvr_rule_history`, the added columns and the migration ledger.
Also retain `tuner_removed`, `tuner_protected`, `tuner_frequencies` and
`tuner_programmes`. The newer worker repopulates channels on lineup refresh and accepts flat
files. The row's `coverage_json` still holds the parts and gaps. Keep the
journals for the original byte boundaries. A cancelled row can suppress
series scheduling, so review future episodes and explicitly reschedule as
needed. During rollback, rules stop expanding and following guide changes.
Existing provider episodes can still record without padding, extension or
conflict handling. Preserve any recordings made since cutover before
restoring an earlier tree.

</details>

### Nightly subtitle preparation

The nightly pass needs a transcoder connection and an open schedule.
Without an override, `MEDIA_SUBTITLE_WINDOW` sets the hours. An empty value
leaves the pass off. The v0.11.0 source adds live admin overrides.
In v0.10.0 the panel only previews environment settings.

<details>
<summary>Set hours, choose languages and monitor progress</summary>

Use local hours on the media-core clock. Compose defaults to UTC, which can
put the job in the household's evening. Standalone runs use the host clock.
For example, to prepare English subtitles from 1 to 7 a.m. Eastern, set

```
MEDIA_SUBTITLE_WINDOW=01:00-07:00
TZ=America/New_York
SUBTITLE_LANGUAGES=eng
```

Compose maps `SUBTITLE_LANGUAGES` to `MEDIA_SUBTITLE_LANGUAGES` and
`TRANSCODER_SUBTITLE_LANGUAGES`. Inside the window the transcoder works on
one file at a time at the lowest CPU priority. It reads embedded tracks and
subtitle files beside the video, turns picture tracks into text and checks
timing against the audio. It corrects late tracks and withholds mismatches.
With transcription available, it then transcribes titles spoken in the first
listed language that lack a full track in it. Work interrupted by the end of
the window resumes on a later pass.

In the v0.11.0 source, the admin-only **Subtitle preparation** section
under account menu → Playback controls the schedule through `GET` and
`PUT /api/media/subtitles/schedule`. Admins can save a window (`HH:MM-HH:MM`),
disable preparation with an override, or return to the server default
(`MEDIA_SUBTITLE_WINDOW`, off when unset). `PUT` persists the override in
`media.db`, and the scheduler applies changes within 60 s when idle so an
active file can finish. Check the schedule endpoint for the effective
setting. At startup media-core logs the inherited window and its local clock,
which you can use to verify `TZ`.

Both self-host Compose layouts pass through the worker count
(`TRANSCODER_OCR_THREADS`) and cache cap (`TRANSCODER_SUBCACHE_MAX_MB`)
at startup. The NAS Compose file needs explicit transcoder environment
entries for those two settings. It maps `TZ` to media-core and
`TRANSCODER_TZ` to the transcoder. A standalone process reads its own
environment.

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

</details>

### Diagnosing a live TV interruption

Run `scripts/live-timeline.sh 2h` from the checkout. The output combines UTC
gateway requests, current IPTV worker events and saved launch summaries.
Filtering happens on the NAS. Only timings, event labels, flags, counts and
HTTP statuses cross SSH. Successful segment downloads are omitted. A 200
playlist response alone cannot establish that a picture was moving.

<details>
<summary>Read the request timeline and identify where the interruption began</summary>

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

- `provider_sent` records what FFmpeg observed at launch. `video` means it
  opened the input, `unreadable` means bytes arrived without a usable input,
  `refused` records an HTTP error and `nothing` means no input or response
  was detected. A later `stall` means output stopped. Check the worker,
  network and upstream feed before deciding where it failed.
- `trying another feed next` means a feed gave no video: it never started, or
  stalled and its one in-place retry got nothing. For ten minutes the
  channel's other feeds are dialed before it, the one whose picture a feed
  check matched first. With no healthy sibling the feeds take turns.
- `provider check failed` refers to the Xtream account endpoint. Live tuner
  grants and hint-only requests skip it. Concurrent checks share a probe.
  Success is cached for 60 seconds and failures are uncached.
  `playback=tried` means a timeout or 5xx still allowed a stream attempt.
  `playback=refused` covers 4xx, connection failures and blocked or failed
  redirects. Check `http` and `retry_after_s` for rate limits (429). For
  401 or 403 check the subscription and credentials.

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

After an interrupted refresh, startup considers a `sync_phase` checkpoint in
`iptv_sync_state` only when it is newer than `last_sync` or that row is
missing. A `guide` checkpoint up to seven days old resumes just the guide.
An older checkpoint or an interrupted catalog import triggers a full sync.
Without a newer checkpoint, a missing `last_sync` or one older than seven
days also triggers a full sync. For older workers, a fresh `last_sync`
followed by an Xtream channel's `fetched_at` no later than now signals a
guide-only retry.
A recorded success or error clears the checkpoint.

---

</details>

## Household backup and restore

The gateway writes one private directory per successful pass under
`DB_BACKUP_DIR/gateway-<UTC timestamp>/`. The default is 03:30 local time
with seven generations retained (`DB_BACKUP_CRON`, `DB_BACKUP_KEEP`).
Use the whole directory. A loose `server-*.db` or `media-*.db` from an older
release contains only that database. The gateway leaves these files alone.
Ignore hidden staging directories.

<details>
<summary>Check the contents and identify which services need separate backups</summary>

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

</details>

### Restore drill

Before copying files or starting services, verify one generation offline with
`scripts/verify_backup.py`. It opens SQLite databases in immutable read-only
mode, checks `gateway-v1.json` against `server.db`, validates all four JSON
stores and included sidecar markers, rejects stray files, WAL sidecars and
symlinks, and prints what the generation omits.

<details>
<summary>Verify a generation and rehearse the restore in a fresh location</summary>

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
Keep the verified generation untouched. Never overlay it onto a staged
directory.

1. Keep the original volumes intact. Stop services on the restore target and
   isolate it from clients and providers. When staging manually (without
   `--stage`), use empty private data directories with the correct service
   owners to avoid stale `-wal` or `-shm` files.
2. Use the staged directory directly only when the target keeps the files
   together under the same owner. For split services, use the
   [restore paths and owners](scripts/RECOVERY.md#restore-safely-into-fresh-locations)
   to place each database in the right volume. The gateway must still see
   each database included in that generation. If you copy manually, keep
   the bytes unchanged and require only `ok` from
   `sqlite3 -readonly "$copy" 'PRAGMA integrity_check'` on each copy.
   Check `SERVER_DB_PATH`, `MEDIA_DB_PATH`, `RECOMMENDER_DB_PATH`,
   `USER_POLICIES_PATH`, `USER_WATCHLIST_PATH`, `USER_FEEDBACK_PATH` and
   `REJECTIONS_PATH` against the actual mounts. Separately recover any
   external `media.db` or `exchange.db` omitted from the generation and
   the matching `iptv-*.db` snapshot at `IPTV_DB_PATH`.
3. Restore the original `secrets.env` or deployment environment keys and
   configuration **before starting any service**. Use private directories
   and owner-only secrets (`0700` directories, `0600` files on Unix).
   Restore media mounts and access for each service, including the
   gateway's access to the shared media database. A fresh start without
   the originals can generate different keys.
4. Start the services in isolation. A restored `server.db` checks the exact
   four JSON files and the generation marker in each included sidecar database
   before serving requests. A newly initialized sidecar or a database from a
   different backup fails this check. If it fails, recover a matching set.
   Never replace a missing policy with an empty file. Older databases
   cannot distinguish a never-configured policy from a lost one. On the first
   upgrade, a missing policy with existing members triggers an error log and
   initializes defaults. Check the original policy and family restrictions
   before admitting clients.
5. Verify the server identity, a previously paired device, a restricted
   profile's rating and section limits, separate watchlists, feedback and a
   known resume position. Review any revocations or deletions since the
   snapshot before reconnecting clients. Confirm a new backup succeeds.

For the v0.11.0 source, [the recovery guide](scripts/RECOVERY.md) shows how to
pack one verified gateway generation, boot secrets, external databases, media
and recordings into an encrypted off-host archive with the optional `age` CLI.
The generation-only `scripts/verify_backup.py` drill above remains available.

---

</details>

## Playback check

The existing NAS Docker watchdog runs [the probe](scripts/playback-probe.py)
inside `exchange-backend` every two minutes when Docker is available.
Running there exercises the gateway's own service name resolution. The
public `/api/health` check queries only `server.db` so an optional service
outage can leave gateway health green.

<details>
<summary>Choose the probe for each layout and interpret its result</summary>

Use a matching source checkout on the Docker host for the Python probe.
For self-hosting, select the installed Compose project first. If you run
from the install directory, use the absolute path to the probe in the
checkout.

| Layout | Command | Scope |
|---|---|---|
| NAS | `docker exec -i exchange-backend python3 -I - < scripts/playback-probe.py` | Gateway, limits and enabled services |
| Self-host, separate services | `docker compose exec -T backend python3 -I - < scripts/playback-probe.py` | Same Python probe in the split gateway |
| Self-host, one container | `docker compose exec -T emerald emerald --healthcheck` | Liveness only. Play a known title in a client to check playback. |

The self-host layouts have no NAS watchdog. The one-container image omits
Python and curl. The results and optional frame check below apply to the
split gateway.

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

</details>

### Optional first-frame check

Use a short, rights-cleared test movie in the indexed library. The probe
expects a private JSON file at `/app/data/playback-probe.json` inside the
gateway, readable by the gateway user with mode `0600` or `0400`.
The file has two fields, a positive integer `movie_id` and a string
`device_token` from an already authorized account with access to that clip.
Keep the file outside source control, logs, shell history and shared backups.
Use a read-only secret mount where available.

<details>
<summary>Run the frame check and configure the NAS watchdog</summary>

For a single frame check, add `--frame` to the Python probe. Use
`docker exec -i exchange-backend python3 -I - --frame < scripts/playback-probe.py`
on the NAS or `docker compose exec -T backend python3 -I - --frame < scripts/playback-probe.py`
for separate self-host services. For the NAS watchdog, an empty
`playback-probe.enabled` file next to `nas-docker-watchdog.sh` on the host
opts in. It contains no credential.
While the marker is present, a missing or unreadable configuration fails
the check. Removing the marker restores dependency-only checks.

This mode uses a real HLS session and a transcode slot briefly, even when
the clip supports direct play. It does not update watch progress, access an
IPTV provider or test the public network path. The probe never creates a user
or pairs a device. If no credential has been approved for this purpose, leave
the marker absent. The integration workflow exercises the complete path with a
disposable local identity and generated media.

</details>

## Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| Browser: sign-in completes but the SPA stays signed out | Cookie isn't being set cross-origin | Check `ALLOWED_ORIGINS` matches the actual frontend origin exactly; check `NODE_ENV=production` is in the backend container env (`docker exec exchange-backend env \| grep NODE_ENV`). |
| `/api/health` returns 503 with `db_unavailable` | The gateway failed its `server.db` query | Inspect `docker logs exchange-backend`, the data mount, ownership and available space. |
| Another API route returns 503 while health is green | A feature or upstream service is unavailable | Read the response error. For `<service>_not_configured` check that integration's settings. For a sidecar failure run the [playback check](#playback-check). |
| Public health returns 502 or times out | The tunnel may have lost its gateway | Check the gateway on NAS loopback first. In base Compose verify the origin `http://localhost:3001`. After replacing the backend, run `docker compose up -d --no-deps --no-build --force-recreate cloudflared` in the NAS project if the tunnel is enabled. In the [socket layout](#10-cutover-to-the-self-healing-topology-optional-one-time) check the shared socket mount and `unix:/run/eex-tunnel/gateway.sock` origin. |
| Completed SABnzbd import stuck in Sonarr or Radarr | Temporary lock, numbering conflict or damaged file | Preview the affected queue with [Import recovery](scripts/import-recovery.md) before applying any changes. |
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
files baked in at the pinned revisions. `deploy-nas.sh` pulls it with the other images.

### Roles

<details>
<summary>Check scoring, scheduled jobs and retention</summary>

- **Scoring** — With `USE_LOCAL_RECOMMENDER=1`, the gateway uses
  `POST /score` for local suggestions. External ranking stays off while
  local ranking is enabled.
- **Scheduled jobs** — The [in-process scheduler](crates/recommender/src/schedule.rs)
  uses the container clock. NAS Compose leaves the recommender on UTC. Its
  `TZ` setting applies to media-core. At 03:30 the tuner replays household
  history and can recommend a configuration. At 04:00 the service fetches
  TMDB changes, backfills certificates if search is enabled, then featurizes.
  At boot and hourly it sweeps retention and warms an active ranker.
- **Retention** — `recently_shown` expires after 30 days. The default keeps
  `rec_log` indefinitely. A positive `RECOMMENDER_REC_LOG_RETENTION_DAYS`
  removes older rows only when no outcome references them. To use that
  variable or change the recommender time zone, add the corresponding
  environment entry to that service in Compose and recreate it.

</details>

### Bootstrap (one-time, multi-hour)

<details>
<summary>Populate the catalog and check the initial ingest</summary>

Migrations run at boot. Configure TMDB access first. The container's
[entrypoint](crates/recommender/docker-entrypoint.sh) drops privileges to
`recommender` (10001:10001). `docker exec` bypasses that entrypoint, so
specify the same user for every database job. Run bare Docker examples on
the NAS. Run `ssh` examples from the workstation.

```bash
ssh theemeraldexchange '
  docker exec --user recommender exchange-recommender eex-recommender ingest --mode bootstrap &&
  docker exec --user recommender exchange-recommender eex-recommender featurize
'
```

If interrupted, repeat bootstrap. Enumeration preserves existing queue
rows and the worker drains pending work. At four requests per second,
120,000 titles take about eight hours just to fetch.

</details>

### Flip the flag

Check that `curl -fsS http://127.0.0.1:8001/health` on the NAS reports
nonzero `titles` and `title_vectors`. Confirm that the gateway and
recommender share the original `RECOMMENDER_EVENT_SECRET` and
`INTERNAL_PRINCIPAL_SECRET`. In `.env.production` set

```
USE_LOCAL_RECOMMENDER=1
```

Redeploy with `scripts/deploy-nas.sh`. Verify `useLocalRecommender` is true
in `/api/limits`, then refresh suggestions in a signed-in client.

### Plain-language search

<details>
<summary>Enable the search model and inspect its readiness</summary>

Set `PLAIN_SEARCH_ENABLED=1` alongside `USE_LOCAL_RECOMMENDER=1` to expose
search in the app. The search flag also starts the recommender's index build
(about 400 MB) and a one-time search vector build for every title
(`title_search_vectors`). That runs in the background at half pace, pauses
while someone searches, survives restarts, and takes roughly half a day for
120k titles; search answers from the recommender's own vectors until it is
done, then switches by itself (`docker logs exchange-recommender` counts
along). To do it in one go at a quiet hour instead:

```bash
docker exec --user recommender exchange-recommender eex-recommender search-vectors
```

A member with a rating cap is shown only titles whose US age certificate is
known. With search on, the nightly job fetches 5,000 of them a night, best
known titles first (about 24 nights for 120k titles; with search off it fetches
none). To fetch them all at once, about 8.5 hours of TMDB requests:

```bash
docker exec --user recommender exchange-recommender eex-recommender ingest --mode certifications --limit 120000
```

</details>

### Removing the old host cron (one-time, at the Rust image's first deploy)

<details>
<summary>Identify the Python jobs before removing any duplicate schedules</summary>

Only installations migrating from the Python worker need this step.
The Rust image runs the jobs in process. The old `python -m workers.*`
commands would fail nightly.

1. Preserve the previous image, configuration and a consistent backup of
   `exchange.db` before upgrading. The Rust migrator recognizes the Python
   ledger through migration 0008 and applies later migrations as needed.
2. Check `docker logs exchange-recommender` for migration or cache errors
   and run `curl -fsS http://127.0.0.1:8001/health` on the NAS.
3. Archive the old `/etc/cron.d/exchange-recommender` and
   `/boot/config/exchange-recommender.cron` files outside the cron paths.
   Back up `/boot/config/go` and remove only the matching
   `if [ -f /boot/config/exchange-recommender.cron ]` block. Check that no
   old worker command is scheduled. The Rust image no longer uses the
   Python model cache at `/data/hf-cache` or the old `recommender/` build
   context under the appdata root.

To revert the port, confirm the prior image can read a copy of the database.
Retag the matching `:rollback-<ts>` image as `:latest` and run
`docker compose up -d --no-build recommender` from the NAS project. Restore
the saved host jobs only for the Python image. Verify health and one job
before relying on the old schedule. If the prior schema is required,
preserve newer data before restoring the matching backup.

</details>

### Recovering ingest rows stuck at `status='error'`

<details>
<summary>Inspect and retry failed rows</summary>

A transient TMDB failure can leave a row in `error`. The normal drain selects
only `pending` rows. Bootstrap preserves existing rows. A later TMDB change
for the same title can reset it to pending with zero attempts. To retry other
errors now, requeue rows with fewer than five attempts and drain the pending
queue. The cap keeps permanently broken titles from cycling through this run.

```bash
docker exec --user recommender exchange-recommender eex-recommender ingest \
  --mode retry-errors --max-attempts 5
```

`--retry-errors` is also available on `--mode bootstrap` and
`--mode changes` for a one-off run that sweeps errors as well.

</details>

### The nightly tuner

At 03:30 the recommender asks whether another ranking config would have suited
this household better than the active one, using only `exchange.db`. It calls no
other service, and it cannot change what is served: its whole output is a
report and, at most, an inactive `model_config` row. Read it with:

<details>
<summary>Read the report, test a recipe and change or restore the active model</summary>

```bash
ssh theemeraldexchange 'docker exec --user recommender exchange-recommender eex-recommender tuner-report'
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
you like and stop the trial the day it leaves 0.5.

**Activate a version.** Record the current active and challenger versions
first. If no row has `active=1`, the configured default applies.
Use Python 3 with SQLite JSON support for the switch. Run host-side SQLite
and Python commands in this section on the NAS as 10001:10001 so SQLite
can write the service's WAL files. Back up the existing database first.
Inspect the candidate's recipe and parameters against
[the registry](crates/recommender/src/recipes.rs).

```sh
sqlite3 -readonly /mnt/user/appdata/exchange-backend/recommender-db/exchange.db \
  'SELECT version, recipe, active, challenger, params_json FROM model_config'
```

Replace `VERSION` with the exact version from the report. The transaction
checks the target before clearing either flag. A missing version, unknown
recipe, invalid JSON object or failed update leaves the previous selection
in place.

```sh
python3 - VERSION <<'PY'
import json, sqlite3, sys

version = sys.argv[1]
db_uri = "file:/mnt/user/appdata/exchange-backend/recommender-db/exchange.db?mode=rw"
with sqlite3.connect(db_uri, uri=True) as db:
    db.execute("BEGIN IMMEDIATE")
    row = db.execute("""SELECT recipe, params_json FROM model_config
                        WHERE version=? AND json_valid(params_json)""", (version,)).fetchone()
    recipes = {"baseline_cosine", "mmr_diverse", "cold_start_trending",
               "fused", "ranker", "ranker_prior"}
    if not row or row[0] not in recipes or not isinstance(json.loads(row[1]), dict):
        raise ValueError("Choose an existing version with a known recipe and JSON object")
    db.execute("UPDATE model_config SET active=0, challenger=0 WHERE active=1 OR challenger=1")
    changed = db.execute("UPDATE model_config SET active=1 WHERE version=?", (version,))
    if changed.rowcount != 1:
        raise RuntimeError("Activation failed")
PY
```

Check `active_model_version` in `/health` and refresh suggestions. To undo,
activate the saved version the same way. If the default was in use, clear
only the version you activated with `UPDATE model_config SET active=0 WHERE
version='<version>' AND active=1`. Restore a previous challenger separately
if desired. The service falls back to its default recipe when an active row
has an unknown recipe or `params_json` is not a JSON object.

A night with nothing newly judged is skipped. A scoring night uses one
thread, idles a third of the time and gives up after 20 minutes.
`docker exec --user recommender exchange-recommender eex-recommender tune`
runs it now. The separate process loads its own catalog, so prefer the
scheduled run on a box short of memory. `optimize` still works as an alias.
An authenticated `/health` request with the event secret includes `tuner`.

This replaces the optimizer that asked Claude for config patches. After
upgrading, delete `ANTHROPIC_OPTIMIZER_KEY`, `RECOMMENDER_HOLDOUT_PATH`,
`RECOMMENDER_OPTIMIZER_MODEL`, `RECOMMENDER_OPTIMIZER_MAX_DRIFT_PCT` and
`RECOMMENDER_OPTIMIZER_MAX_TOKENS` from `.env.production` and revoke that API
key; `recommender-db/holdout.jsonl` is no longer read. The active
`model_config` row is kept as it is, whoever activated it.

</details>

### Impression ids and the funnel

<details>
<summary>Trace a recommendation from display to playback</summary>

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

</details>

### Interleaving a challenger (owner opt-in)

<details>
<summary>Evaluate a challenger without making it the active model</summary>

A challenger is an inactive model version that can share a strip with the
active version. The two rankers alternate picks and get credit for the items
they draft. The tuner never enables this trial. Review the candidate as in
[The nightly tuner](#the-nightly-tuner), then flag one inactive version
using the NAS database owner. Replace `<version>` in both commands.
The unique index allows one challenger. Confirm the first command returns
the intended version.

```bash
sqlite3 -bail 'file:/mnt/user/appdata/exchange-backend/recommender-db/exchange.db?mode=rw' \
  "UPDATE model_config SET challenger=1 WHERE version='<version>' AND active=0" \
  "SELECT version FROM model_config WHERE challenger=1"
```

To end that trial, clear only the matching flag. The query should now
return no rows.

```bash
sqlite3 -bail 'file:/mnt/user/appdata/exchange-backend/recommender-db/exchange.db?mode=rw' \
  "UPDATE model_config SET challenger=0 WHERE version='<version>' AND challenger=1" \
  "SELECT version FROM model_config WHERE challenger=1"
```

For eligible households `/score` runs both rankers, roughly doubling scoring
time. A cold-start household never interleaves. An unusable challenger or
failed challenger score leaves the active arm serving alone. The funnel's
`by_arm` and `arm_comparison` show arm `b` minus arm `a` in add, click
and veto rates with a 95% interval and the number of strips each won.
Use `tuner-report`'s confidence sequence to decide when to stop. The
funnel intervals describe the current sample.

</details>

### Public-ratings prior (optional, owner-run, off until activated)

The `ranker` recipe uses TMDB metadata. `ranker_prior` adds title vectors,
popularity and quality estimates learned from films people rated together
in a MovieLens-format dataset. The [prior builder](crates/recommender/src/prior.rs)
uses film ratings. Shows keep the ordinary ranker behavior.

<details>
<summary>Prepare the dataset, build vectors and evaluate the prior</summary>

The operator supplies the dataset. Migration `0010_title_prior` creates two
empty tables. With no prior for the requested kind, `ranker_prior` scores
like `ranker`. The tuner may recommend the recipe but never activates it.
**Check active, default and challenger recipes before importing.** A
challenger using `ranker_prior` can already affect non-cold-start strips.

**Licence.** Check the README for the exact dataset before using it.
[MovieLens 32M](https://files.grouplens.org/datasets/movielens/ml-32m-README.html)
allows redistribution of the data and transformations under the same conditions.
[MovieLens 25M](https://files.grouplens.org/datasets/movielens/ml-25m-README.html)
requires separate permission for redistribution. Both describe research use,
require acknowledgement in resulting publications and require advance
permission from a GroupLens faculty member for commercial use.

The [prior file](crates/recommender/src/prior/file.rs) contains
per-title vectors, counts and means. Its header includes the dataset name,
input SHA-256 digests and the latest rating's Unix timestamp for the dataset
as a whole. It excludes individual user IDs and rating histories. Keep the
data and derived files on the workstation and NAS, outside source control
and images. Check the dataset terms before any redistribution.

1. **Download** `ml-32m.zip` (or `ml-25m.zip`) from the
   [GroupLens archive](https://files.grouplens.org/datasets/movielens/)
   and unzip it. The builder reads `ratings.csv` and `links.csv`.

2. **Build on the workstation.** Allow several minutes and use a fresh
   output path. The builder writes the prior and its split manifest.

   ```bash
   mkdir -p "$HOME/eex-prior" &&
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

4. **Compare the two recipes on one offline household snapshot.**
   Use [export-recommender-snapshot.sh](scripts/export-recommender-snapshot.sh)
   on the NAS with a new private output directory. Work on a writable
   copy outside the checkout. The replay reads `exchange.db`, `library.json`
   (including each title's `tmdbId` and `added` date), `user-feedback.json`
   and `rejections.json`. Keep the full snapshot private. Replay opens the
   database as immutable, so a nonempty `exchange.db-wal` requires a
   checkpoint on the offline copy or a fresh export. Never discard the WAL.

   For an unsealed snapshot, use the `eex` function from step 3 in the same
   shell. Set `EEX_SNAP` to the copy, export the actual household member's
   `EEX_OWNER_SUB` and set `CUTOFF` to a date (`YYYY-MM-DD`) inside that
   member's history, with judgments on both sides. The CLI's default
   cutoff is `2026-07-01`. Pass your date to both runs. If `seal-after`
   exists, keep it intact and use `rolling-eval` on the export's `working/`
   copy instead. [household-eval.sh](scripts/household-eval.sh) illustrates
   the sealed workflow.

   ```bash
   (
     set -eu
     snap="${EEX_SNAP:?set EEX_SNAP to a disposable snapshot directory}"
     export EEX_OWNER_SUB="${EEX_OWNER_SUB:?set the member sub}"
     cutoff="${CUTOFF:?set CUTOFF to YYYY-MM-DD}"
     test ! -e "$snap/seal-after"
     test ! -s "$snap/exchange.db-wal"
     for name in exchange.db library.json user-feedback.json rejections.json
     do
       test -s "$snap/$name"
     done
     eex load-prior ~/eex-prior/ml-32m.prior --db "$snap/exchange.db"
     eex replay-eval --snap "$snap" --cutoff "$cutoff" --kind movie --recipe ranker
     eex replay-eval --snap "$snap" --cutoff "$cutoff" --kind movie --recipe ranker_prior
   )
   ```

   Compare the reported judgment counts, AUC and future recall. Without
   usable positive and negative judgments the AUC comparison is inconclusive.

5. **Load the prior on the NAS.** Keep the previous prior file for rollback.
   The import replaces that kind's rows in one transaction. Run from the
   workstation. The service account writes the file under `/data`
   (`recommender-db/` on the NAS). The shell refuses to overwrite an
   existing file. For another import change both destination paths.

   ```bash
   ssh theemeraldexchange "docker exec -i --user recommender exchange-recommender sh -ec '
     umask 077
     set -C
     cat > /data/ml-32m.prior
     eex-recommender load-prior /data/ml-32m.prior
   '" < ~/eex-prior/ml-32m.prior
   ```

   Check the imported title and vector counts. The first uncached score
   can read the new data immediately. The hourly job refreshes an existing
   cache only when `ranker_prior` is the effective active recipe. A
   challenger alone can keep a cached prior or cached absence. Restart
   the recommender during a quiet window if it needs an immediate refresh,
   then check health and the next score. No rebuild is required.

6. **Activate or revert.** Use [the guarded switch](#the-nightly-tuner)
   for a `ranker_prior` version. `RECOMMENDER_DEFAULT_RECIPE` applies
   when no usable active row exists. With a film prior loaded, an active
   `ranker_prior` can rank a new household from its library. With no
   library or judgments it uses public quality and popularity. Cold-start
   households never receive a challenger.

   To revert, restore the prior selection and end any `ranker_prior` trial.
   The tables can stay. To replace a dataset, load its saved file. To clear
   **all** loaded kinds, `docker exec --user recommender exchange-recommender eex-recommender unload-prior`
   empties both tables. The same cache rules apply.

Keep migration `0009` in the same image as `0010` or an earlier image.
The migrator applies only versions above the highest one recorded.
Installing `0010` alone would leave `0009` skipped on future upgrades.

</details>

### Rolling back

For household-filtered Trending, set both flags in `.env.production`.

```bash
USE_LOCAL_RECOMMENDER=0
ALLOW_EXTERNAL_RANKING=0
```

Run `scripts/deploy-nas.sh`. Check `/api/limits` for
`useLocalRecommender: false` and verify `externalRankingEnabled` is absent.
Refresh suggestions. Trending needs a configured TMDB integration.
The recommender stays up with its scheduled jobs and existing database,
so you can switch back without bootstrapping. The app's
plain-language search needs local ranking. Set `PLAIN_SEARCH_ENABLED=0`
as well if you want to stop background search work.

External Claude ranking requires explicit `ALLOW_EXTERNAL_RANKING=1`,
local ranking off and the member's own key. A small library can still
take the Trending path.

### Health check

<details>
<summary>Check the Rust worker and reconcile its view with the gateway</summary>

The split Rust gateway includes curl. From the workstation, compare what
the gateway can reach over the service network with the NAS loopback port.

```bash
ssh theemeraldexchange \
  'docker exec exchange-backend curl -fsS http://recommender:8000/health'
ssh theemeraldexchange 'curl -fsS http://127.0.0.1:8001/health'
```

Both should return `ok: true` and the same catalog counts on a quiet
system. If only the gateway call fails, check service name resolution
and the Compose network. If both fail, inspect the recommender logs,
database ownership and migrations. A healthy response with zero `titles`
or `title_vectors` means the catalog still needs work. The old Node image
lacked curl, so a curl-based health check on that image could keep the
tunnel's dependency gate closed.

---

</details>

## Notes on architecture decisions

<details>
<summary>Review the deployment decisions and network boundaries</summary>

- **Netlify for SPA, NAS for backend**: Sonarr/Radarr/SAB live on the LAN and aren't reachable from a Netlify Function. The backend has to be where the services are.
- **Cloudflare Tunnel** instead of port forwarding: free SSL, no router config, no exposing the NAS to the public internet, revocable from the dashboard if compromised.
- **Backend runs as Docker on the NAS** (not bare metal): matches Unraid's pattern for everything else (Sonarr/Radarr/SAB/Plex are all containers), keeps env vars scoped to the container, easy to redeploy.
- **Base Cloudflare Tunnel** — `network_mode: service:backend` lets the tunnel
  use `http://localhost:3001` while the NAS publishes the gateway on loopback
  only. Host networking would expose other loopback admin ports to a
  compromised tunnel, including recommender (8001), media-core (8002),
  transcoder (8003) and GlitchTip (8100). When the gateway container changes,
  the tunnel needs a new namespace reference. The full deploy force-recreates
  the enabled tunnel. A plain restart keeps the old container ID.
- **Self-healing overlay** — cloudflared has its own network and connects
  through the shared `/run/eex-tunnel/gateway.sock`. A new connection finds
  the replacement gateway by path. The gateway trusts forwarded client
  addresses only on that socket.

</details>
