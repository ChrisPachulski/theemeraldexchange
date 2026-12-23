# API reference

The [gateway router](../crates/gateway/src/app.rs) and [authentication router](../crates/auth/src/lib.rs)
define the public API. Tables use `:id` for a path parameter. Service routes,
feature flags and member policy determine which operations are available.

## Reading the access column

- **Public** routes can be used before sign-in. A route can still validate
  a claim, nonce, origin or rate limit.
- **Session** accepts an encrypted browser cookie or a device bearer. When a
  request presents a bearer, [the server checks that credential](../crates/auth/src/reconcile.rs)
  and rejects it if invalid. The cookie is used only for requests without a bearer.
- **Admin** additionally requires the current administrator role.
- **Section** checks the member's access to live TV, downloads or requests.
  **Rating cap** restricts which titles the member can play.
- **Stream token** authorizes a particular resource or session for playback.
  Keep the entire URL private.
- **Shared secret** identifies a service integration.

## Browser and native requests

[The origin middleware](../crates/auth/src/csrf.rs) protects writes that can
carry browser credentials. Native sign-in and device-link bootstrap requests
follow the explicit routes defined there. Link approval requires an existing
session. The suggestions route also checks the origin on reads because it can
update recommendation history.

## /api/health, /api/limits

[`crates/gateway/src/app.rs`](../crates/gateway/src/app.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/health` | public | Gateway liveness. Checks `server.db` and returns 503 on database failure. Downstream services have separate checks. |
| GET | `/api/limits` | public (session optional) | Configured limits/feature flags the SPA needs pre-login (min free space, size caps, which integrations are configured). Two fields (`defaultSonarrRootFolderPath`, `defaultRadarrRootFolderPath`) are withheld unless a session is present. `accountDeletionEnabled: true` advertises `DELETE /api/account/self` to the Apple app. `themeMusicEnabled` is false without media-core or with `THEME_MUSIC_DISABLED=1`; the Apple app hides its Theme music setting then. `originalDecoders` lists the formats (`dts`, `dtsUnpublished`, `truehd`, `dolbyVision7`) the Apple app may decode itself when it plays an original file; it is absent unless `ORIGINAL_DECODERS` names some. `roomCorrection: true` is there only with media-core and `ROOM_CORRECTION_ENABLED=1`: `/api/media/room/*` works then (crates/room-correction/README.md). `dts` alone covers what the published DTS standard gives; `dtsUnpublished` adds the parts it leaves out, which most films need. |

## /api/auth

[Apple and Google](../crates/auth/src/signin.rs) · [WorkOS](../crates/auth/src/workos.rs) · [Plex](../crates/auth/src/plex/signin.rs) · [Logout](../crates/auth/src/lib.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/auth/plex/config` | public | Non-secret `X-Plex-Client-Identifier` + product label so the SPA can create a Plex PIN in the browser. |
| GET | `/api/auth/methods` | public | Which login providers this install has configured (plex/apple/google/workos booleans). |
| GET | `/api/setup/status` | public | `{ claimed, local }`: whether the server has an owner, and whether name-and-password sign-in is offered. An unclaimed server answers `503 server_unclaimed` on every other `/api` path except `/api/health`. |
| POST | `/api/setup/claim` | claim code | First-run only. `{ code, username, password }` with the one-time code from the server's console or its `claim-code` file creates the owner (a `local:` admin) and sets the session cookie. `403 invalid_code`/`code_expired`, `429 claim_locked` after 5 wrong codes, `410 already_claimed` for good once the server has an owner (always, when `ADMIN_SUBS` is set). |
| POST | `/api/auth/local/login` | public | `{ username, password }` for a local account; sets the session cookie. `401 invalid_credentials`, 5 tries a minute per name. `404` when local accounts are off (a provider is configured and no local account exists). |
| POST | `/api/auth/local/signup` | invite | `{ inviteCode, username, password }`: redeems an invite into a new local account. `403` with the invite reason, `409 username_taken`. Same `404` rule as login. |
| POST | `/api/auth/plex/check` | public (CSRF-gated; mints the session) | Poll a Plex PIN; on success, verify identity, run the shared invite/members authZ gate, optionally auto-admit via Plex-server-share, and set the session cookie. |
| GET | `/api/auth/apple/nonce` | public (apple rate-limit bucket) | Issue a single-use, five-minute nonce for the native device-pair Sign in with Apple flow: the app gives Apple its SHA-256 hex and returns the raw value with the token. 503 when SIWA is not configured. |
| POST | `/api/auth/apple` | public (native-bootstrap CSRF exemption) | Verify a Sign in with Apple identity token against Apple's JWKS, run the shared authZ gate, then either mint a device-token Bearer (device-pair body) or set a session cookie. A device-pair body must carry a server-issued `nonce` (400 `invalid_nonce` otherwise; the nonce is burned on first use); browser sign-ins keep the client-chosen nonce. |
| POST | `/api/auth/google` | public (native-bootstrap CSRF exemption) | Same as `/apple` for Google Sign-In identity tokens. |
| GET | `/api/auth/workos/start` | public | Parks a CSRF nonce (+ optional invite code) in a short-lived HttpOnly cookie and redirects to the WorkOS AuthKit hosted login page. |
| GET | `/api/auth/workos/callback` | public | Exchanges the WorkOS authorization code, verifies the state cookie, runs the shared authZ gate, sets the session cookie, redirects back to the SPA. |
| POST | `/api/auth/workos/email/start` | public | Request an email sign-in code. |
| POST | `/api/auth/workos/email/verify` | public | Verify the email code and check membership. |
| POST | `/api/auth/workos/native/start` | public | Native (Apple app) WorkOS PKCE flow: mints a state nonce and returns the AuthKit URL for an in-app `ASWebAuthenticationSession`. |
| POST | `/api/auth/workos/native` | public | Exchanges the PKCE code + verifier, runs the shared authZ gate, mints a device-token Bearer. |
| POST | `/api/auth/logout` | public (reads the cookie if present) | Best-effort Plex sign-out, then clears the session cookie. |

[WorkOS](../crates/auth/src/workos.rs) supports hosted and email sign-in.
The [membership decision](../crates/auth/src/signin.rs) checks whether the
identity is allowed or can redeem the supplied invite.

## /api/auth/device/link

[`crates/auth/src/device_link.rs`](../crates/auth/src/device_link.rs)

A signed-in member can approve another device from the web or a paired
phone. The server generates an eight-character code. The polling device
receives the approving member's original identity, including a WorkOS
subject when applicable. A consumed code cannot be reused.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/auth/device/link/start` | public | The server issues a link code and returns its verification URL, lifetime and polling interval. |
| POST | `/api/auth/device/link/inspect` | session (cookie/bearer) | Body `{code}`. What the code would sign in: `{device_name, device_platform, age_secs, expires_in, same_network}`, the last `yes`, `no` or `unknown`. Changes nothing. The name and platform are the device's own claims, so show them as such before approving. Errors as for claim. |
| POST | `/api/auth/device/link/claim` | session (cookie/bearer) | Body `{code, typed, allow_admin}`. Approve this device as the signed-in member. `allow_admin: true` from an admin session lets the device use admin routes; otherwise it is a plain member whatever the member's role is. Unless `same_network` is `yes`, `typed` must be true, meaning the member typed the code off the device's screen rather than arriving with it in a link or QR; otherwise 403 `confirm_required`. A bearer caller that omits `typed` passes for now, and one that omits `allow_admin` hands on its own role, for apps that predate the fields. |
| POST | `/api/auth/device/link/poll` | public | Device polls the code; once claimed, mints a device-token Bearer identical in shape to the Plex device-pair path. |

**What an approval sheet has to do (the web panel does; the iPhone sheet needs it).**

1. When a scanned or opened link brings a code, call `inspect` and show the
   device's name, its type and how long ago it asked. Say "calls itself": the
   device chose them. `404` with an error other than `unknown_code` means an
   older server; show the sheet without the details.
2. If `same_network` is `yes`, one Approve tap is enough: claim with
   `typed: false`. If it is `no` or `unknown`, do not show the code. Ask the
   member to type it from the device's screen, compare it with the scanned one,
   and claim with `typed: true`. Never send `typed: true` for a code that only
   came from a link. Always send the field: leaving it out is allowed only until
   the app is updated.
3. Handle `403 confirm_required` as step 2's typing case (the phone may have
   changed network since the inspect call).
4. For an admin, offer "Also allow admin controls on this device", off by
   default, and always send the answer as `allow_admin`. An Apple TV linked
   with it off is a plain member; an app that leaves the field out hands on
   the approving device's own role. Devices linked before this keep the role they had.
5. Codes live ten minutes. A device polls until `expires_in` runs out, then
   starts a new code; its new code cancels the old one.

## /api/auth/device

[`crates/auth/src/plex/signin.rs`](../crates/auth/src/plex/signin.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/auth/device/poll` | public (native-bootstrap CSRF exemption) | Apple/tvOS device-pair: poll a Plex PIN created client-side, verify identity, run the shared authZ gate, mint a device-token Bearer JWE bound to `device_id`/`device_name`. |

## /api/me

[`crates/auth/src/lib.rs`](../crates/auth/src/lib.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/me` | public route; self-checks the session, 401 if absent/revoked | Current reconciled user (sub, username, role, auth_mode), or 401. |

## /api/version

[`crates/gateway/src/app.rs`](../crates/gateway/src/app.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/version` | public | Server id, release, which auth modes are configured, whether device pairing is accepted, and DB schema versions. Deliberately minimal, no PII, no tokens. |

## /api/devices, /api/admin/devices

[`crates/auth/src/devices.rs`](../crates/auth/src/devices.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/devices/self` | session (cookie/bearer) | List the caller's own paired devices. |
| DELETE | `/api/devices/self/:jti` | session, ownership-checked | Revoke one of the caller's own devices. |
| DELETE | `/api/devices/self` | session | Revoke every device belonging to the caller ("log out everywhere"). |
| PATCH | `/api/devices/self/:jti/name` | session, ownership-checked | Rename one of the caller's own devices. |
| GET | `/api/admin/devices` | admin | List every paired device across all users. |
| DELETE | `/api/admin/devices/:jti` | admin | Revoke any device. |
| PATCH | `/api/admin/devices/:jti/name` | admin | Rename any device. |

## /api/account

[`crates/gateway/src/account.rs`](../crates/gateway/src/account.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| DELETE | `/api/account/self` | session (cookie/bearer) | Self-service account deletion for the Apple clients (Guideline 5.1.1(v)). Revokes the caller's members row and every invite they issued in one transaction, then cascade-revokes every device token (including the one authorizing the call), IPTV playlist tokens, favorites and watch history, the API key, passkeys, policy, feedback, watchlist, and (when `USE_MEDIA_CORE=1`) media-core watch state. `204` empty on success or replay; `409 {"error":"last_admin"}` when the caller is the only remaining administrator or is listed in `ADMIN_SUBS`. Erasure steps that fail are logged, never surfaced. |

## /api/admin/updates

[`crates/gateway/src/updates.rs`](../crates/gateway/src/updates.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/admin/updates` | admin | `{ version, updates }`: the running release and what the self-updater last reported. `updates` is `null` without the updater, else `{ automatic: "on"\|"off"\|"unavailable", checked_at, last: { version, result: "applied"\|"sent_back", at, reason }, waiting: { version, since, reason }, problem }` (unix seconds; each part may be `null`). Read-only: the server cannot ask the updater for anything. |

## /api/admin/invites, /api/admin/members

[`crates/auth/src/admin.rs`](../crates/auth/src/admin.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/admin/invites` | admin | List outstanding invites (redacted, never the plaintext code). |
| POST | `/api/admin/invites` | admin | Issue a new invite; returns the plaintext code exactly once. Body `{ label?, expiresInDays?, maxUses?, role? }`; `role: 'admin'` mints an owner invite whose redeemer becomes an admin (for members whose sub is not known ahead of time). |
| DELETE | `/api/admin/invites/:prefix` | admin | Revoke an invite by its code-hash prefix. |
| GET | `/api/admin/members` | admin | List members (active + revoked), including synthesized rows for `ADMIN_SUBS` owners who never redeemed an invite. |
| DELETE | `/api/admin/members/:sub` | admin | Revoke a member; cascades to device-token and IPTV-playlist-token revocation. |

## /api/sonarr

[`crates/gateway/src/arr/sonarr.rs`](../crates/gateway/src/arr/sonarr.rs)

The proxy checks membership on reads and the `arr` section on mutations.
Write operations are rate-limited.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/sonarr/api/v3/system/status` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/qualityprofile` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/rootfolder` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/series` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/series/lookup` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/episode` | session | Forwarded read; per-series episode list (`?seriesId=`). |
| GET | `/api/sonarr/api/v3/queue` | session | Forwarded read; used by the Downloads tab. |
| POST | `/api/sonarr/api/v3/queue/clear-stuck` | admin, rate-limited | Bulk-remove queue entries stuck in `importPending`/`importBlocked`, blocklisting the bad release. |
| POST | `/api/sonarr/api/v3/command` | admin, rate-limited | Fire an allowlisted Sonarr command (`RefreshSeries`, `SeriesSearch`, `EpisodeSearch`, `RenameFiles`). |
| GET | `/api/sonarr/api/v3/release` | admin, rate-limited | Interactive release search for a series/season, projected with size/over-cap info. |
| POST | `/api/sonarr/api/v3/release` | admin, rate-limited | Grab a hand-picked release, honoring (or explicitly overriding) the per-episode size cap. |
| GET | `/api/sonarr/api/v3/rename` | admin | Preview the rename diff for a series. |
| PUT | `/api/sonarr/api/v3/episode/monitor` | admin, rate-limited | Batch-toggle `monitored` on a set of episode ids. |
| GET | `/api/sonarr/api/v3/history/series` | admin | Newest-first grab history for a series. |
| PUT | `/api/sonarr/api/v3/series/:id` | admin, rate-limited | Edit a series (monitored/qualityProfileId/rootFolderPath only, fetched, overlaid, PUT back whole). |
| POST | `/api/sonarr/api/v3/series` | session (mutation section-gated), rate-limited | Add a series. Non-admin bodies are policy-materialized/validated server-side; forces `searchForMissingEpisodes:false` upstream and instead runs the per-episode-size-capped background grab (`grabTvUnderCap`). Gated on a disk-space check against the chosen root folder. |
| POST | `/api/sonarr/api/v3/series/:id/seasons/:n/monitor` | admin, rate-limited | Flip one season to monitored and kick the capped background grab for it. |
| DELETE | `/api/sonarr/api/v3/series/:id` | admin, rate-limited | Delete a series. |

## /api/radarr

[`crates/gateway/src/arr/radarr.rs`](../crates/gateway/src/arr/radarr.rs)

As with Sonarr, reads require membership and writes also check the `arr` section.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/radarr/api/v3/system/status` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/qualityprofile` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/rootfolder` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/movie` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/movie/lookup` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/queue` | session | Forwarded read. |
| POST | `/api/radarr/api/v3/queue/clear-stuck` | admin, rate-limited | Bulk-remove stuck import-blocked queue entries. |
| POST | `/api/radarr/api/v3/command` | admin, rate-limited | Fire an allowlisted Radarr command (`RefreshMovie`, `MoviesSearch`, `RenameMovie`). |
| GET | `/api/radarr/api/v3/release` | admin, rate-limited | Interactive release search for a movie. |
| POST | `/api/radarr/api/v3/release` | admin, rate-limited | Grab a hand-picked movie release. |
| GET | `/api/radarr/api/v3/rename` | admin | Preview the rename diff for a movie. |
| GET | `/api/radarr/api/v3/history/movie` | admin | Newest-first grab history for a movie. |
| PUT | `/api/radarr/api/v3/movie/:id` | admin, rate-limited | Edit a movie (monitored/qualityProfileId/rootFolderPath only). |
| POST | `/api/radarr/api/v3/movie` | session (mutation section-gated), rate-limited | Add a movie. Forces `searchForMovie:false` upstream, runs the flat-size-capped grab (`grabBestUnderCap`), and rolls the add back on a failed/over-cap grab (`424`) or flips it to `monitored:true` when nothing is grabbable yet. |
| POST | `/api/radarr/api/v3/movie/:id/upgrade` | admin, rate-limited | Manually trigger a capped upgrade search on an existing movie. |
| DELETE | `/api/radarr/api/v3/movie/:id` | admin, rate-limited | Delete a movie. |

## /api/sab

[`crates/gateway/src/arr/sab.rs`](../crates/gateway/src/arr/sab.rs)

The `downloads` section controls both queue reads and mutations.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/sab/api?mode=queue` | session + section(downloads) | SABnzbd queue snapshot (both roles). |
| GET | `/api/sab/api?mode=history` | session + section(downloads) | SABnzbd history (both roles). |
| POST | `/api/sab/api/queue/:nzoId/pause` | session + section(downloads) + admin check in-handler, rate-limited | Pause a queue item. |
| POST | `/api/sab/api/queue/:nzoId/resume` | same | Resume a queue item. |
| DELETE | `/api/sab/api/queue/:nzoId` | same | Delete a queue item (with `del_files=1`). |

## /api/tmdb

[`crates/gateway/src/tmdb.rs`](../crates/gateway/src/tmdb.rs)

A session is required except on the trailer stream, which accepts a token bound to the video.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/tmdb/stills` | session | Episode images for a TVDB series and season; `episodes` (optional) adds each episode's TMDB `vote_average`/`vote_count` (rated only) and `directors` from the same season payload. |
| GET | `/api/tmdb/credits` | session | Cast/crew for a Sonarr (TVDB id) or Radarr (TMDB id) title. |
| GET | `/api/tmdb/person/:personId` | session | Person bio + filmography (capped to 40 credits). |
| GET | `/api/tmdb/person/:personId/credits` | session | Filmography only, no bio fetch; `crew` (when the person has any) holds crew rows with their `job`, directing first, capped to 40. |
| GET | `/api/tmdb/trending/:type` | session | TMDB week-window trending feed for `movie`/`tv`. |
| GET | `/api/tmdb/videos` | session | Trailers/extras (YouTube keys) for a title. |
| GET | `/api/tmdb/related` | session | "More like this" (TMDB recommendations, falling back to similar). |
| GET | `/api/tmdb/trailer` | session | Resolve a YouTube video id to a directly-playable URL (native Rust resolver, then yt-dlp fallback). |
| GET | `/api/tmdb/trailer/:key/stream.mp4` | stream token (`?t=`) or session | Serve a locally-muxed adaptive trailer, range-seekable. |

## /api/ratings

[`crates/gateway/src/ratings.rs`](../crates/gateway/src/ratings.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/ratings?ids=tt...` | session | IMDb/Rotten Tomatoes/Metacritic scores by IMDb id, cached in `server.db`; fills missing ids from OMDb + Wikidata + the RT page, waits briefly, returns whatever's ready plus a `pending` list. |

## /api/iptv

[`crates/gateway/src/proxy/iptv.rs`](../crates/gateway/src/proxy/iptv.rs)

The gateway checks member and live-section access before forwarding to the
IPTV service. Stream and playlist URLs carry their own grants. The live
and on-demand surfaces are absent when IPTV is disabled.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/iptv/sessions` | session | Caller's own active stream sessions (admin sees everyone's). |
| DELETE | `/api/iptv/sessions/:sessionId` | session, self or admin | Force-release a stream session; also tears down its live remux ffmpeg if applicable. |
| GET | `/api/iptv/categories` | session + section(live) | Category list for `live`/`vod`/`series`. |
| GET | `/api/iptv/live` | session + section(live) | Live channel listing. |
| GET | `/api/iptv/vod` | session + section(live) | VOD listing. |
| GET | `/api/iptv/series` | session + section(live) | Series listing. |
| GET | `/api/iptv/epg/now` | session + section(live) | Now-playing EPG entries for a channel id list. |
| GET | `/api/iptv/epg/channel/:channelId` | session + section(live) | EPG window for one channel. |
| GET | `/api/iptv/epg/grid` | session + section(live) | Full EPG grid (gzip'd when large). |
| GET | `/api/iptv/epg/search` | session + section(live), rate-limited | Server-side programme search over the entire synced EPG store. |
| GET | `/api/iptv/vod/:streamId` | session + section(live) | VOD detail. |
| GET | `/api/iptv/series/:seriesId` | session + section(live) | Series detail. |
| POST | `/api/iptv/playlist/token` | session + section(live) + rating cap | Mint a long-lived (90-day) M3U export token. |
| GET | `/api/iptv/playlist/tokens` | session | List the caller's minted playlist tokens. |
| DELETE | `/api/iptv/playlist/tokens/:jti` | session, self or admin | Revoke a playlist token. |
| GET | `/api/iptv/playlist.m3u` | playlist token (`?t=`) | Serve the full M3U export for external players (VLC, TiviMate); re-checks section + rating cap at serve time. |
| GET | `/api/iptv/favorites` | session + section(live) | Caller's favorites. |
| POST | `/api/iptv/favorites` | session + section(live) | Add a favorite. |
| DELETE | `/api/iptv/favorites/:kind/:itemId` | session + section(live) | Remove a favorite. |
| GET | `/api/iptv/history` | session + section(live) | Caller's watch history. |
| POST | `/api/iptv/history` | session + section(live) | Upsert a watch-position row; mirrors a `watched` signal to the recommender once per qualifying transition. |
| POST | `/api/iptv/stream/live/:streamId/grant` | session + section(live) + rating cap | Acquire a concurrency slot and mint a stream token for live playback (mpegts or, for AVPlayer, an HLS remux). |
| POST | `/api/iptv/stream/catchup/:streamId/grant` | session + section(live) + rating cap | Same, for a time-shifted catch-up window within the channel's archive retention. |
| GET | `/api/iptv/stream/live/:streamId.ts` | stream token (`?t=`, kind `live`) | Raw MPEG-TS byte proxy with dead-feed sibling failover. |
| GET | `/api/iptv/stream/live/:streamId/remux/index.m3u8` | stream token (`?t=`, kind `remux`) | HLS manifest for the ffmpeg remux session, with sibling failover and a startup-window wait. |
| GET | `/api/iptv/stream/live/:streamId/remux/seg` | stream token (`?t=`, kind `remux`) | One remux HLS segment. |
| GET | `/api/iptv/stream/catchup/:streamId/:startUtc/:durationMin.ts` | stream token (`?t=`, kind `catchup`) | Catch-up byte proxy against Xtream's timeshift endpoint. |
| POST | `/api/iptv/stream/vod/:streamId/grant` | session + section(live) + rating cap | Mint a VOD stream token (progressive or HLS depending on container). |
| GET | `/api/iptv/stream/vod/:streamId/:ext` | stream token (`?t=`, kind `vod`) | VOD byte proxy (range-seekable) or HLS playlist rewrite. |
| POST | `/api/iptv/stream/series/:episodeId/grant` | session + section(live) + rating cap | Mint a series-episode stream token. |
| GET | `/api/iptv/stream/series/:episodeId/:ext` | stream token (`?t=`, kind `series`) | Series-episode byte proxy or HLS playlist rewrite. |
| GET | `/api/iptv/stream/segment` | stream token (`?u=`, kind `segment`) | Generic HLS sub-resource proxy (variant playlists / media segments) with SSRF containment on the resolved upstream URL. |
| GET | `/api/iptv/export/recommender` | shared secret (`x-iptv-export-secret` header) | Dump the VOD/series catalog for the recommender sidecar's offline ingest. |
| POST | `/api/iptv/admin/sync` | admin | Kick off a background Xtream catalog sync job. |
| GET | `/api/iptv/admin/sync/:id` | admin | Poll a sync job's status. |

## /api/dvr

[The gateway](../crates/gateway/src/proxy/iptv.rs) enables DVR when IPTV is available and `DVR_ENABLED` is set to `1` or `true`.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/dvr/recordings` | admin | Schedule a new recording, validated against tuner-slot conflicts. |
| GET | `/api/dvr/recordings` | session + section(live) | List all recordings. |
| GET | `/api/dvr/recordings/:id` | session + section(live) | One recording's detail. |
| DELETE | `/api/dvr/recordings/:id` | admin | Cancel an in-flight recording (stops ffmpeg) or delete a terminal one (removes the file). |
| POST | `/api/dvr/recordings/:id/grant` | session + section(live) + rating cap | Mint a playback stream token for a completed recording. |
| GET | `/api/dvr/recordings/:id/markers` | session + section(live) | Skip spans of one recording: ad breaks the detector found, and any set by hand. |
| PUT | `/api/dvr/recordings/:id/markers` | admin | Set a span by hand, or correct one by its `id`. |
| DELETE | `/api/dvr/recordings/:id/markers/:markerId` | admin | Remove one span; the detector does not bring it back. |
| GET | `/api/dvr/recordings/:id/play` | stream token (`?t=`, kind `recording`) or session + section(live) + rating cap | Range-serve the recorded `.ts` file. |

## /api/users, /api/users/policies, /api/users/:sub/policy

[Directory](../crates/gateway/src/plex.rs) · [Policies](../crates/gateway/src/routes.rs)

The Plex integration supplies the users list. The gateway's user routes handle policy.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/users` | admin | Merge accepted/shared/home/local-PMS/pending Plex user lists into one dashboard-access roster. |
| GET | `/api/users/policies` | admin | Every stored per-user policy document. |
| PUT | `/api/users/:sub/policy` | admin | Replace one user's policy (parental rating cap, section allowlist, kid flag, family filters). |

A policy may carry `filters`, the person's family filters: one optional entry
per category (`violence`, `sex`, `language`, `flashing`), each
`{ "action": "off" | "skip" | "mute", "minLevel": 1..3 }`. `mute` is valid
only for `language`, and the player acts on marks of level `minLevel` and
above. An absent `filters` or category is off, and the key is omitted from
the document then. A PUT without the `filters` key keeps the stored filters,
so an older client cannot erase them; `null` or `{}` clears them. Unlike the rating cap, filters set on an admin's own sub
apply to that admin's viewing.

## /api/policy

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/policy` | session | The caller's own policy (default-open when unset). |

## /api/plex

[`crates/gateway/src/plex.rs`](../crates/gateway/src/plex.rs)

Library links and server ID are member operations. Remote access is an admin operation.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/plex/library-links` | session | Resolve tmdb/tvdb/imdb ids to Plex `ratingKey`s for the "Play in Plex" overlay, cached per-sub. |
| GET | `/api/plex/server-id` | session | The configured `PLEX_SERVER_ID`. |
| GET | `/api/plex/remote-access` | admin | Diagnostic summary of the Plex server's external-reachability prefs. |

## /api/notifications

[`crates/gateway/src/arr/notifications.rs`](../crates/gateway/src/arr/notifications.rs)

These operations require administrator access.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/notifications/discord` | admin | Whether the Emerald Discord webhook connector exists on Sonarr/Radarr. |
| POST | `/api/notifications/discord` | admin | Create or update the Discord webhook connector on both apps, with rollback on partial failure. |
| DELETE | `/api/notifications/discord` | admin | Remove the connector from both apps. |
| POST | `/api/notifications/discord/test` | admin | Fire a test embed via Sonarr's test endpoint. |

## /api/grabs

[`crates/gateway/src/arr/grabs.rs`](../crates/gateway/src/arr/grabs.rs)

Both operations require a session.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/grabs/recent` | admin | Full grab-event activity feed. |
| GET | `/api/grabs/by-item` | session | Per-item grab history, scoped to the caller's own events by `sub`. |

## /api/suggestions

[`crates/gateway/src/suggestions.rs`](../crates/gateway/src/suggestions.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/suggestions/:type` | session + requireTrustedOrigin | Personalized (or trending, or cold-start) movie/TV suggestions, routed to the local recommender sidecar or the legacy Claude BYO-key pipeline depending on `USE_LOCAL_RECOMMENDER`. |

## /api/settings

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

Per-user, admin-free; every route scopes to `session.sub`.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/settings/anthropic-key` | session | Whether a BYO Anthropic key is set, plus its masked last-4. |
| PUT | `/api/settings/anthropic-key` | session + `X-EEX-Expected-Sub` header match | Set/replace the caller's encrypted-at-rest Anthropic key. |
| DELETE | `/api/settings/anthropic-key` | session + `X-EEX-Expected-Sub` header match | Clear the caller's key. |

## /api/feedback

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

Feedback belongs to the acting member.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/feedback` | session | Caller's own like/dislike feedback. |
| POST | `/api/feedback` | session | Set a like/dislike signal; keeps the personal feedback store and the household rejection veto in sync, with rollback on partial failure. |
| DELETE | `/api/feedback/:type/:tmdbId/:signal` | session | Clear a signal; drops the household veto too if no other member still dissents. |

## /api/watchlist

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

The watchlist is scoped to the acting member.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/watchlist` | session | Caller's combined movie+tv watchlist, newest first. |
| PUT | `/api/watchlist/:kind/:id` | session | Add/update a watchlist entry. |
| DELETE | `/api/watchlist/:kind/:id` | session | Remove a watchlist entry. |

## /api/syncplay

[`crates/gateway/src/syncplay.rs`](../crates/gateway/src/syncplay.rs)

Poll and command operations require membership in the relevant group.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/syncplay/groups` | session | List active watch-together groups. Every member sees every group and who is in it, because any member may join. |
| POST | `/api/syncplay/groups` | session | Create a group pinned to one media item. |
| POST | `/api/syncplay/groups/:id/join` | session | Join a group. |
| POST | `/api/syncplay/groups/:id/leave` | session | Leave a group. |
| GET | `/api/syncplay/groups/:id` | session, must be a group member | Poll shared transport state; doubles as the liveness heartbeat. |
| POST | `/api/syncplay/groups/:id/command` | session, must be a group member | Drive the shared transport (play/pause/seek). |

## /api/usage

[`crates/gateway/src/usage.rs`](../crates/gateway/src/usage.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/usage/me` | session | Caller's own last-30-day Claude usage summary. |
| GET | `/api/usage/admin` | admin | Same summary keyed by every user. |
| GET | `/api/usage/log` | admin | Recent raw usage events. |

## /api/recommender

[`crates/gateway/src/recommender.rs`](../crates/gateway/src/recommender.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/recommender/metrics` | admin | Funnel metrics (impressions to added/clicked/dot-feedback with Wilson CIs). |
| POST | `/api/recommender/event` | session | Mirror a `clicked` client-side conversion signal to the local recommender. |
| POST | `/api/recommender/seen` | session | Report which cards of one suggestion lineup came on screen. |

## /api/tonight

[`crates/gateway/src/tonight.rs`](../crates/gateway/src/tonight.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/tonight` | session | Owned titles nobody in the room has finished, best first. `members` (handles from `household`) names the room; only an admin can add others unless `TONIGHT_SHARED_PICKER=1`. |
| POST | `/api/tonight/event` | session | Record that playback started from the row. |

## /api/search

[`crates/gateway/src/plain_search.rs`](../crates/gateway/src/plain_search.rs),
[`crates/gateway/src/moments.rs`](../crates/gateway/src/moments.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/search/plain` | session | Plain-language title search: `{query}` to `{scope, parsed, results}`, answered by the local recommender. Only with `PLAIN_SEARCH_ENABLED=1` and `USE_LOCAL_RECOMMENDER=1` (`/api/limits` says `plainSearchEnabled`). The member and their rating cap come from the session, never the body. "we", "us" and "our" mean every member whose access is not revoked, under the strictest cap among them. 503 `plain_search_disabled` / `plain_search_not_ready`, 502 `plain_search_unavailable`: the app then shows its title search alone. |
| POST | `/api/search/moments` | session | A remembered line of dialogue: `{query}` to `{moments: [{kind, id, title, year, season, episode, episodeTitle, line, startSecs, fidelity}]}`, best first, at most 8; `fidelity` is `exact`, `close`, or `guess` (only when nothing better was found); `kind` and `id` are the player's, `startSecs` is shortly before the line. Only with `MOMENTS_ENABLED=1` and media-core (`/api/limits` says `momentsEnabled`). Every moment passes the member's rating cap as its playback grant would; one that does not is left out without a trace. 503 `moments_disabled`, 502 `moments_unavailable`. |

## /api/telemetry

[`crates/gateway/src/telemetry.rs`](../crates/gateway/src/telemetry.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/telemetry/tunnel` | public | Relay an envelope for the configured telemetry project, subject to size and rate limits. |
| GET | `/api/telemetry/config` | public | Distributes the Sentry/Glitchtip DSN + environment so client apps can init their own SDK. |

## /api/media

[`crates/gateway/src/proxy/media.rs`](../crates/gateway/src/proxy/media.rs)

Library playback needs `USE_MEDIA_CORE=1`. The gateway checks the title
and member policy before issuing a grant. Set `force_hls` to request buffered
video when direct play would otherwise be selected. A successful
grant identifies a session but does not guarantee a decodable first frame.
See the [playback check](../DEPLOY.md#playback-check). The artwork fallback
for TMDB can also be available without media-core.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/media/playback/:kind/:id` | session + rating cap | Orchestrate a media-core playback grant: direct-play token, or start a transcoder HLS session and return a remux token + manifest/heartbeat/stop URLs. |
| any | `/api/media/*` | per route; stream token (`?t=`) or session + rating cap on `/stream/:kind/:id` | Proxy media-core's routes. Mirrors a `watched` signal to the recommender on a successful `POST /watch`. |

The proxies for `/api/media`, `/api/transcode`, `/api/iptv` and `/api/dvr`
forward only the routes in the services' own tables
([`routes.rs`](../crates/emerald-contracts/src/routes.rs)), each under the
policy stated in [`policy.rs`](../crates/gateway/src/proxy/policy.rs); any
other path or method is a 404. Under `/api/media`, scanning, refreshing and
matching titles, the duplicate and language reports, downloading or
transcribing subtitles, the subtitle coverage count, and writing markers are
admin-only.

A title's prepared subtitle tracks are listed at
`/stream/:kind/:id/subtitles` and served at `/stream/:kind/:id/subs/:key.vtt`,
under the same token or session and rating cap as the bytes. A transcoder
session has the same two under `/api/transcode/session/:sid/`. Both lists answer
`{ subtitles, pending }`; `pending` means more tracks are being read.

Watch state is per member. `GET /watch/next-up` lists the next unwatched
episode of each show the member is between episodes of. `POST /watch/bulk`
(`{ show_id, season?, completed }`) marks a show, specials aside, or one
season. `DELETE /watch/:kind/:id` forgets one title, while `DELETE /watch`
erases the member's whole history (account deletion). Only `POST /watch`
earns the recommender signal. Collections (`/collections`) belong to the
household: every member lists and opens all of them, and only the maker or an
admin changes one (`can_edit`). Playlists stay private.
`scripts/import-plex-collections.sh` copies Plex's collections in once.

Family filters skip or mute; they never alter the film file. Media-core
keeps the marks and the gateway proxies them like any other media route.
They are a help, not a guarantee.

What the scene detector finds is a suggestion. Its violence, sex and flashing
marks reach nobody's player until an admin approves them (`#/review` in the
web app). `AUTO_CATEGORIES` in media-core names the categories that apply
without review: `language` only, until the detector catches 98% of strong
moments with under 2 wrong cuts per film.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/content-marks/:kind/:id` | session + rating cap | `{ analysis, items }`: a title's approved marks ordered by `start_ms`. `analysis: null` means the title has not been checked, or its file was since replaced by one of another length, and `analysis.checked` lists only the categories that need no review or are signed off. |
| PUT | `/api/media/content-marks` | admin | Store an analyzer's marks document: replaces the title's `detected` marks nobody has reviewed, in one transaction, and records the analysis, clearing its sign-offs. Returns `{ ok, replaced }`, the number of marks stored. |
| POST | `/api/media/content-marks/manual` | admin | Add one hand-placed mark. Returns `{ ok, id }`. |
| GET | `/api/media/content-marks/review` | admin | `{ auto, films }`: every analyzed title with its `suggested`, `approved` and `rejected` counts, raw `checked`, `reviewed` and `analyzed_at`; the ones needing review first. `?media_kind=` narrows it. |
| GET | `/api/media/content-marks/review/:kind/:id` | admin | `{ title, auto, analysis, items }`: every mark of one title with its `status`, `detector` and `note`, and the raw `checked` and `reviewed` in `analysis`. |
| PUT | `/api/media/content-marks/:id` | admin | Approve, reject or adjust one mark: `{ status?, start_ms?, end_ms?, level? }`. Returns `{ ok, mark }`. |
| POST | `/api/media/content-marks/reviewed` | admin | Sign categories off: `{ media_kind, media_id, categories }`. Returns `{ ok, reviewed }`. 409 while a mark in them is still `suggested`; 400 for one the analyzer did not check. |
| DELETE | `/api/media/content-marks/:id` | admin | Remove one mark. |
| POST | `/api/media/content-reports` | session | Report a `missed` moment or a `wrong_cut` at `position_ms`, stored under the caller's sub. |
| GET | `/api/media/content-reports` | admin | With `media_kind` and `media_id`: `{ missed, wrong_cut, items }`. Without `media_id`: `{ films }`, the counts per reported title. |

A mark is `{ category, level, start_ms, end_ms, action }` on a `movie` or
`episode`: `level` 1 mild to 3 strong, `action` `skip` or `mute` (`mute` for
`language` only), and `0 <= start_ms < end_ms`. The marks document adds
`analyzer_version`, `duration_ms`, optional `analysis_secs`, `by_ear` (true when
swearing was found by listening, without subtitles; default false), `checked` (the
categories really looked at; the player says which were not) and up to 20,000
`marks` in those categories, each with optional `confidence` (0 to 1), `detector` and `note`.
A mark's `status` is `suggested`, `approved` or `rejected`. Manual marks are
always `approved`: delete one instead of rejecting it. A re-analysis keeps
every mark an admin decided on or adjusted, and drops a new one when a decided
mark of the same category covers at least half of it.
Setting a mark back to `suggested` undoes the decision and takes back its
category's sign-off. A member gets a 403 from every admin route here.
Invalid input is a 400 and stores nothing; an unknown title is a 404. The
gateway caps a proxied body at 1 MiB, so a larger document goes to media-core
directly. A member's reports are erased with their watch history
(`DELETE /watch`).

### What a player needs for family filters

The web player is the reference: `src/lib/familyFilters.ts` (the plan, the
wording and the age presets) and `src/components/media/cutPlayback.ts` (acting
on it). Any other client must turn the same marks and filters into the same
cuts; `src/lib/familyFilters.test.ts` holds the cases.

1. **Settings.** Read `filters` from `GET /api/policy`, for admins too. With
   no category on, do nothing further and show nothing.
2. **Marks.** `GET /api/media/content-marks/:kind/:id` once per movie or episode.
   Never hold playback for it. Use `analysis.checked` for the notice. Every mark
   in the answer is approved: there is no status to look at.
3. **Cut plan, in this order.** Keep marks whose category is on and whose
   `level >= minLevel`; the action is the person's, not the mark's. Clamp to
   the title's length. Merge cuts of the same action that overlap or are less
   than 1500 ms apart. Take skips out of mutes (a mute across a skip becomes
   two). Drop cuts under 200 ms.
4. **Playback.** Entering a skip seeks to its end, 40 ms early; seeking into
   one lands at its end; one that reaches the end of the title finishes it.
   Never retry a skip more than twice. A mute starts 60 ms early, touches only
   the mute state, and gives way to a viewer who mutes or unmutes. Both leads
   scale with playback speed.
5. **Reports.** "Missed one" and "Should not have cut" post `missed` and
   `wrong_cut` with the position where the viewer opened the menu, plus the
   last cut's `category` for `wrong_cut`.

The notice before playback, for a person with any category on:

| State | Text |
|---|---|
| Cuts planned | `Will skip 2 violent moments (1 min 5 s) and mute language 3 times. A help, not a guarantee.` |
| Nothing found | `Nothing found to skip or mute. A help, not a guarantee.` |
| Some filtered categories not in `checked` | Either text above with `Not checked for swearing.` before the last sentence |
| No filtered category in `checked`, no cuts | `Not checked for violence and sex. Nothing will be skipped.` |
| `checked` empty or no analysis, no cuts | `This film has not been checked. Nothing will be skipped.` |
| `analysis.by_ear`, and swearing is filtered and checked | The first two texts, with `Swearing was found by listening, so expect some misses.` before the last sentence |
| Marks failed to load | `Family filters could not be loaded. Nothing will be skipped.` |

The admin's member settings need, per category, off or skip (language also
mute) and a level: mild and above, moderate and above, strong only. The age
starting points (`AGE_PRESETS`) fill these in for editing and are not stored:

| Age | `violence` | `sex` | `language` |
|---|---|---|---|
| Under 8 | skip, 1 | skip, 1 | mute, 1 |
| 8 to 12 | skip, 3 | skip, 1 | mute, 3 |
| 13 to 16 | skip, 3 | skip, 3 | off |
| 17 and over | off | off | off |

`flashing` is separate from age and is kept when a starting point is applied.

## /api/transcode

[`crates/gateway/src/proxy/transcode.rs`](../crates/gateway/src/proxy/transcode.rs)

With `USE_MEDIA_CORE=1`, session URLs carry a session-bound stream token.
Close a video by posting to the returned `stopUrl`. The gateway adds
the stream token to relative HLS references, including initialization maps.
Grant creation, warm-up and language checks are internal service operations.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| any | `/api/transcode/sessions`, `/api/transcode/session/:sid/*` | stream token (`?t=`, kind media-HLS, on `/session/:sid/*`) or session | Authenticated proxy for the transcoder's HLS surface (manifest + segments), minting the internal-principal bearer on every forwarded request and rewriting manifest URIs to carry the token. |

## SPA fallback

[The gateway](../crates/gateway/src/app.rs) applies this fallback when SPA serving is enabled.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `*` (non-`/api` paths only) | public | Serves the built SPA (`./dist`) same-origin; `/api/*` always falls through to the JSON 404 instead of `index.html`. |
