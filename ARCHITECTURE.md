<div align="center">

# Architecture

<em>Follow a Play request from the screen to the file on disk.</em>

</div>

The browser, [packaged and native clients](clients/README.md) and Apple apps
use the same Rust gateway. Start
with [the self-host guide](README.md) to install the server or [the operations
runbook](DEPLOY.md) to maintain the owner deployment.

The default self-host layout runs [one program](crates/emerald) with all
five services and the web client. The [single-container bundle](selfhost/docker-compose.one.yml)
uses that program. The [split bundle](selfhost/docker-compose.yml) runs separate
services and serves the web app from the gateway. The [owner deployment](docker-compose.yml)
normally pulls commit-tagged images, serves the web app on Netlify and adds
optional tunnel and telemetry services.

## 1. Services

- The **web client** uses React, Vite and TypeScript. Its entry point is [src/main.tsx](src/main.tsx).
  The [Dockerfile](Dockerfile) can bundle the static build into the gateway
  image. The owner deployment sets `SERVE_SPA=0`.
- The **Apple clients** live in `theemeraldexchange-apple` alongside Top Shelf
  and the Swift SDK. EmeraldMobile and EmeraldTV query
  `/api/auth/methods` for configured providers and `/api/limits` for feature flags.
- **TV and phone clients** use the same [device approval contract](docs/API.md#apiauthdevicelink).
  Tizen, webOS and Android TV wrap the TV web build. Android phones and
  Roku have their own clients. A Cast receiver can play a signed grant
  from the sender. See [what the receiver sees](clients/chromecast/README.md#who-gets-to-see-what).
- The **Rust gateway** [eex-gateway](crates/gateway/src/main.rs) starts the Axum
  server, opens the account database, and starts backups and credential
  maintenance. [The router](crates/gateway/src/app.rs) combines the
  [auth crate](crates/auth/src/lib.rs), upstream integrations, user stores and
  playback proxies. Request IDs, redacted logging, origin checks, and body
  limits apply at this layer. Media routes depend on `USE_MEDIA_CORE`.
  `IPTV_DISABLED` disables live TV and DVR. DVR also needs `DVR_ENABLED`.

- [**media-core**](crates/media-core/src/main.rs) scans the read-only library
  into `media.db`, serves metadata and direct file streams, and hands HLS
  requests to the transcoder. Its periodic scanner [protects the catalog](crates/media-core/src/scanner/prune.rs)
  if a configured library becomes unreadable, appears empty or loses all of
  its indexed files. It also holds a loss of more than half the files when
  at least three disappear. Other healthy roots can still reconcile.
  If you deliberately removed that much media, verify the mount and its
  contents first. Put a regular file named `.emerald-prune-missing` directly
  in that library root for one scan, then remove it. While present it permits
  deletion of absent titles and their progress. It cannot override I/O errors.
- [**iptv**](crates/iptv/src/main.rs) owns `iptv.db`, provider connections, the
  guide, live and catch-up streams, recording and nightly snapshots. The
  [gateway proxy](crates/gateway/src/proxy/iptv.rs) applies membership,
  section and rating checks before forwarding requests.
- The [**transcoder**](crates/transcoder/src/main.rs) validates hardware
  support at startup and can fall back to CPU encoding. It shares the
  read-only media mount with media-core. FFmpeg writes HLS segments to
  disk-backed scratch space so viewers can seek back through a title.
- The [**recommender**](crates/recommender/src/http.rs) scores titles on
  the internal network using SQLite, sqlite-vec and MiniLM embeddings.
  Its [scheduler](crates/recommender/src/schedule.rs) runs the tuner,
  metadata updates, retention and ranking jobs.
- **Remote access** uses Tailscale Serve under the `remote` profile.
  The owner deployment also supports `remote-cloudflare`. Each tunnel
  shares the backend network namespace in the base owner configuration.
  Recreate the tunnel when replacing that backend. The single-container
  bundle and the optional socket overlay use different paths, detailed below.
- **Telemetry** runs under an optional owner profile that adds GlitchTip,
  its worker, PostgreSQL and Valkey. Deployment reports its health separately.

## 2. Ports

**Start with the layout.** A default [single-container installation](selfhost/docker-compose.one.yml)
publishes `EMERALD_PORT` (default 3001) to the `emerald` program. The
[native binary](crates/emerald/src/main.rs) also defaults to 3001 and
takes `--port` and `--bind`. In both cases the four internal services use
loopback ports chosen by the OS. They have no fixed host ports. Optional
Tailscale in the one-container bundle reaches `http://emerald:3001`.

The [owner deployment](docker-compose.yml) publishes these ports on host loopback.
The tunnel rows describe the base file.

| Service | Container port | Host publish | Reachability |
| --- | --- | --- | --- |
| backend | 3001 | `127.0.0.1:3001` | loopback-only |
| recommender | 8000 | `127.0.0.1:8001` | loopback-only, admin debugging |
| media-core | 8002 | `127.0.0.1:8002` | loopback-only |
| iptv | 8004 | `127.0.0.1:8004` | loopback-only |
| transcoder | 8003 | `127.0.0.1:8003` | loopback-only |
| glitchtip | 8000 (in-container) | `127.0.0.1:8100` | loopback-only |
| cloudflared | n/a | none (`network_mode: service:backend`) | reaches the backend at `localhost:3001` inside its network namespace |
| tailscale | n/a | none (`network_mode: service:backend`) | tailnet-only via Tailscale Serve |

The [self-healing overlay](docker-compose.self-healing.yml) gives both tunnels
independent network namespaces. Cloudflared connects to the gateway's
`/run/eex-tunnel/gateway.sock` on a shared volume. Tailscale uses
[`http://backend:3001`](deploy/tailscale-serve.self-healing.json).
The gateway strips client address headers on TCP when the socket is active.

The [five-container bundle](selfhost/docker-compose.yml) publishes the gateway for LAN access.

| Service | Container port | Host publish | Reachability |
| --- | --- | --- | --- |
| backend | 3001 | `EMERALD_PORT` (default 3001, all interfaces) | LAN access by default. For tailnet-only access see the host binding in the Compose file. |
| media-core, transcoder, iptv, recommender | 8002/8003/8004/8000 | none published | reachable only over the compose network, from the backend |
| tailscale | n/a | none (`network_mode: service:backend`) | opt-in private remote access |

## 3. Trust boundaries

- [Browser sessions](crates/auth/src/session.rs) use the encrypted
  `eex.session` cookie. With `SERVE_SPA` on, it uses `SameSite=Lax` and adds
  `Secure` on HTTPS. A separate production web origin uses `SameSite=None`
  with `Secure`. [Origin checks](crates/auth/src/csrf.rs) apply to
  state-changing browser requests and to selected reads with side effects.
- [Device pairing](crates/auth/src/device_link.rs) returns the approving
  member's original subject. The server issues the [device
  token](crates/auth/src/device_tokens.rs). [Authentication](crates/auth/src/reconcile.rs)
  checks the bearer when present and reconciles current membership and role.
  A rejected bearer cannot fall back to a cookie. The web approval form
  requires an explicit choice to let a linked device use admin controls.
  [Packaged TVs](clients/README.md#packaged-tv-pairing-and-cors) use
  cookie-free pairing and bearer requests.
- [Media grants](crates/gateway/src/proxy/media.rs) authorize a title or
  session. A player receives a signed URL and the [HLS
  proxy](crates/gateway/src/proxy/transcode.rs) carries the grant into
  relative playlist references. The signed `?t=` token uses `STREAM_TOKEN_SECRET`.
  Avoid logging these URLs.
- [Internal principals](crates/gateway/src/principal.rs) convey the acting
  member on authenticated service calls. The compose defaults enable
  enforcement. The gateway uses `INTERNAL_PRINCIPAL_SECRET` to create a
  60-second encrypted bearer (JWE). Calls to recommender event endpoints
  also use `X-Recommender-Secret` from `RECOMMENDER_EVENT_SECRET`.
  See [the recommender router](crates/recommender/src/http.rs).

- [The fetcher](crates/fetch/src/lib.rs) carries every outbound request the
  Rust services make. A `PublicFetcher` (URLs a member typed or an upstream
  supplied) refuses private addresses and connects to the address it checked;
  an `InternalFetcher` reaches only its configured origin. Its
  [scan](crates/fetch/tests/no_bypass.rs) fails when a client is built
  elsewhere.
- [The content security policy](crates/gateway/src/csp.txt) for the web app is
  sent by both Netlify and the gateway, report-only until switched on (see
  `netlify.toml`).

### Remembered lines

With `MOMENTS_ENABLED=1`, media-core walks the library in the background and
indexes its text subtitles: files beside the video, downloaded ones, and
embedded tracks that [the transcoder](crates/transcoder/src/subtext.rs) copies
out with FFmpeg while nothing is transcoding. No audio is decoded. [The gateway
route](crates/gateway/src/moments.rs) passes each match through the same
rating gate as its playback grant. media-core's own search route takes only the
gateway's service principal and the media proxy refuses it, because a line is
a title's content.

### Playback and health

The gateway sends a movie or episode playback request to media-core. Compatible
files can play directly. For HLS, media-core starts a transcode session.
Optional probes share 1.5 seconds within the five-second grant deadline.
On a damaged copy, the server keeps the segment numbers and discontinuity
markers it already advertised. See the [client contract](docs/API.md#playback-recovery)
for conversion, subtitle availability and ordered progress.

The gateway gives manifest readiness and optional preview discovery a
shared 12-second budget after handoff. Preview discovery gets at most one
second. If the manifest takes longer, the player still gets the grant so
it can retry. The gateway records `manifest_not_ready`. The
[segment wait budget](crates/media-core/src/playback_budget.rs) is separate.

`/api/health` checks the account database. The [playback
check](DEPLOY.md#playback-check) runs inside the owner or five-container
gateway, where it can also detect service DNS failures. The single-container
image uses `emerald --healthcheck` for liveness. With an explicit test clip and an
existing credential, it verifies a first decoded frame and closes the session.
Physical client playback and live provider availability require separate checks.

## 4. Data stores

The [single program](crates/emerald/src/env_setup.rs) keeps its databases
in the selected data directory (`/data` in the single container), along
with `secrets.env`, `emerald.conf`, `backups/` and `recordings/`. Its
transcode scratch space defaults to `cache/transcode/`. The service mounts
and paths below describe the separate containers. For a move between
machines, [back up the databases and the matching secrets](scripts/RECOVERY.md).

| Store | Path | Owner | Notes |
| --- | --- | --- | --- |
| `server.db` | `SERVER_DB_PATH` | gateway / auth | Server ID, owner claim, local accounts, members, invites, paired devices and revocations. The gateway also maintains [file-backed user stores](crates/gateway/src/stores.rs). |
| `media.db` | `MEDIA_DB_PATH` | media-core | Library metadata and watch state. The gateway shares the live database for reads and [verified snapshots](crates/gateway/src/backup.rs). |
| `moments.db` | beside `MEDIA_DB_PATH` | media-core | Only with `MOMENTS_ENABLED=1`: the library's spoken lines and their times, read from text subtitles, with an FTS index ([`crates/media-core/src/moments`](crates/media-core/src/moments/mod.rs)). A file of its own because it outweighs `media.db`. Rebuilt from the subtitles, so not backed up. |
| `iptv.db` | `IPTV_DB_PATH`, `/data/iptv.db` in the iptv image (`crates/iptv/Dockerfile`) | iptv service | Xtream catalog + EPG, favorites, watch history, playlist tokens, feed checks, DVR schedule (`crates/iptv/migrations`); snapshotted nightly to `/data/backups` (`crates/iptv/src/backup.rs`) |
| recommender sqlite-vec DB | `RECOMMENDER_DB_PATH`, default `./data/exchange.db` (`crates/recommender/src/config.rs`); `/data/exchange.db` in both composes | recommender | SQLite with `sqlite-vec` statically linked and registered on every connection (`crates/recommender/src/db.rs`); the `title_vec` `vec0` virtual table holds title embeddings (`crates/recommender/src/db.rs`); migrations in `crates/recommender/migrations` |
| transcoder scratch | `TRANSCODER_TMP_DIR` = `/scratch` on a disk bind mount (owner) or the `transcoder-scratch` volume (five containers). VOD sessions retain every HLS segment so viewers can seek across the title. | transcoder | Swept on boot. The idle sweep removes sessions after more than 30 seconds of inactivity. Heartbeats and media requests refresh the timer. |
| Glitchtip Postgres/Valkey | `glitchtip-pgdata` / in-memory Valkey | glitchtip stack | owner-deployment-only, `telemetry` profile |

## 5. Shared contracts

[The Rust crate](crates/emerald-contracts/README.md) owns token formats,
key derivation and account identifiers. [The subject parser](crates/emerald-contracts/src/sub.rs)
accepts Plex, local, Apple, Google and WorkOS identities. Preserve the complete
subject across authentication, playback and profile restoration.

The server owns [the test vectors](tests/vectors). Rust tests exercise the
contract here. The Apple SDK checks copies of the key derivation, subject,
stream token, device token and show-title normalization files. When changing
a shared example, run the Swift assertions too. A cross-repository byte
comparison detects cases missing from either copy.

## 6. Deploy path

The [self-host installer](selfhost/install.sh) fetches release files and
starts the selected layout. The first owner can claim a local account
with the printed code. Configuring a provider and naming an owner in
`ADMIN_SUBS` is an alternative. See [the quick start](README.md#quick-start-run-your-own-emerald-server)
and [login recovery](docs/operations/login-auth-runbook.md).

[The NAS deployment script](scripts/deploy-nas.sh) uses the committed revision
and refuses dirty tracked files by default. It stages the compose files and
watchdog scripts from that revision, pulls the CI-built images, validates
the incoming configuration, snapshots the current setup, recreates services and
refreshes the tunnel. [The guarded build helper](scripts/nas-safe-build.sh)
is reserved for the explicit local-build fallback.

All five core containers must report healthy. If promotion or verification
fails on an existing install, the script attempts
to restore both configuration and images, then checks the restored services
again. It also compares the release from `/api/version` to the intended
revision after a successful health check. See [DEPLOY.md](DEPLOY.md) for
the exact procedure, including backup locations and troubleshooting.

## 7. Request flow

A client reaches one gateway through the LAN or a configured tunnel.
This diagram labels ports inside the **split** layout. The same calls in
a single program use the loopback listeners described in [Ports](#2-ports).

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
    Browser["Web browser"]
    Device["Paired TV or phone"]
    Path{"Server address"}
    Direct["Local network"]
    TS["Tailscale Serve"]
    CF["Cloudflare Tunnel"]
    Gateway["Rust gateway · 3001"]
    Media["media-core · 8002"]
    Transcoder{{"Transcoder · 8003"}}
    Recs["Recommender · 8000"]
    IPTV["IPTV · 8004"]
    Player["Player on the requesting device"]

    Browser -->|"Session cookie"| Path
    Device -->|"Device bearer"| Path
    Path --> Direct
    Path -.->|"Private remote"| TS
    Path -.->|"Public owner endpoint"| CF
    Direct --> Gateway
    TS --> Gateway
    CF --> Gateway
    Gateway -->|"Library and grants"| Media
    Gateway -->|"HLS requests"| Transcoder
    Gateway -->|"Rank and log events"| Recs
    Gateway -->|"Guide, live TV and DVR"| IPTV
    Media -.->|"POST /api/transcode/grant"| Transcoder
    Gateway -->|"Signed playback URL"| Player

    classDef client fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
    classDef ingress fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
    classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
    classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
    class Browser,Device,Player client
    class Path,Direct,TS,CF ingress
    class Gateway gateway
    class Media,Transcoder,Recs,IPTV service
```
