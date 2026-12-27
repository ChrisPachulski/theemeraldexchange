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
| GET | `/api/limits` | public (session optional) | Configured limits/feature flags the SPA needs pre-login (min free space, size caps, which integrations are configured). Two fields (`defaultSonarrRootFolderPath`, `defaultRadarrRootFolderPath`) are withheld unless a session is present. `accountDeletionEnabled: true` advertises `DELETE /api/account/self` to the Apple app. `themeMusicEnabled` is false without media-core or with `THEME_MUSIC_DISABLED=1`; the Apple app hides its Theme music setting then. `originalDecoders` lists the formats (`dts`, `dtsUnpublished`, `truehd`, `dolbyVision7`) the Apple app may decode itself when it plays an original file; it is absent unless `ORIGINAL_DECODERS` names some. `roomCorrection: true` is there only with media-core and `ROOM_CORRECTION_ENABLED=1`: `/api/media/room/*` works then (crates/room-correction/README.md). `dts` alone covers what the published DTS standard gives; `dtsUnpublished` adds the parts it leaves out, which most films need. `useLocalRecommender` is true when `USE_LOCAL_RECOMMENDER=1` is active, and local ranking takes precedence over external ranking. `externalRankingEnabled` is true only when `USE_LOCAL_RECOMMENDER` is off and the operator explicitly set `ALLOW_EXTERNAL_RANKING=1`, and is false or omitted otherwise. Clients require both `useLocalRecommender === false` and `externalRankingEnabled === true` before enabling paid key setup, replacement, automatic migration of a subject-scoped key or paid personalized ranking. |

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
| POST | `/api/auth/device/link/inspect` | session (cookie/bearer) | Body `{code}`. What the code would sign in: `{device_name, device_platform, age_secs, expires_in, same_network}`, the last `yes`, `no` or `unknown` (always `unknown` for a code a web page other than the site's own asked for, which includes the packaged TV apps). Changes nothing. The name and platform are the device's own claims, so show them as such before approving. Errors as for claim. |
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
| DELETE | `/api/account/self` | session (cookie/bearer) | Self-service account deletion (Guideline 5.1.1(v)). One transaction revokes the caller's membership and issued invites and queues cleanup in `server.db`. An empty `204` confirms revocation, including an authenticated replay. A revoked credential gets `401`. The last administrator and owners listed in `ADMIN_SUBS` get `409 {"error":"last_admin"}` with no changes. |

The gateway revokes paired device tokens and removes the member's API key,
passkeys, local sign-in credentials, policy, gateway feedback and watchlist.
When enabled, IPTV clears playlist tokens, favorites and watch history, and
media-core clears watch state, content reports and the Plex watch import marker.
The gateway logs failures and retries unfinished steps at startup and every
five minutes. Rejoining cancels outstanding cleanup for the old membership.

The server keeps the revoked membership and device audit records, private
media playlists and their items, shared household collections, and the
recommender's data, including feedback, impressions and imported watch history.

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
| GET | `/api/iptv/live` | session + section(live) | Live channel listing. A network-tuner (antenna) channel additionally carries `source: "tuner"`, `guide_number` ("5.1"), `video_codec` and `audio_codec` (e.g. `HEVC`/`AC4` for an unencrypted ATSC 3.0 service); Xtream rows are unchanged. Tuner channels sit in the `Antenna` live category. |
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
| POST | `/api/iptv/stream/live/:streamId/grant` | session + section(live) + rating cap | Acquire a concurrency slot and mint a stream token for live playback (mpegts or, for AVPlayer, an HLS remux). A tuner channel needs no provider panel: it takes one of its device's tuners instead of an Xtream connection, the response adds `source: "tuner"`, and when no tuner is free the answer is `503 {"error": "tuner_busy", "reason": "tuner_busy", "devices": [...], "holders": [{purpose: live\|preview\|record, channel, title, sinceMs, idle}], "external": bool}` (`external` = the device itself reported all tuners in use). The byte routes answer the same body when the device refuses the dial. Viewers and recordings of one tuner channel share one tuner. `client=web` (hls.js: AAC sound, blocking playlist reloads) and `client=avplayer` (Apple: AC-3 as broadcast, a master playlist announcing CEA-608 captions) both give HLS. `intent=warm` is a hint that a tuner channel may be opened next: it takes no slot, evicts nobody and answers `{"ok": true, "warm": bool}`. |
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
| GET | `/api/iptv/tuners` | admin | Network tuners (HDHomeRun-class): each device with its tuner count, lineup counts (`channels`, `enabledChannels`, `skippedProtected`, `skippedInvalid`), `online`, per-tuner status from the device's `status.json` (`tuners[]`: `resource`, `channel`, `name`, `signalStrength`, `signalQuality`, `symbolQuality`, `inUse`) and the tuner leases this service holds (`leases[]`, purpose `background` \| `warm` \| `preview` \| `live` \| `record`). `streams[]` is each open tuner connection (`channel`, `guideNumber`, `phase` = `tuning` \| `live` \| `reconnecting`, `purpose`, `readers`, `bufferedMs`, `bufferedBytes`, `lockMs`, `reconnects`, `continuityErrors`, and `wholeFrequency` in Hz when it comes from a connection to everything on that frequency), `pictures[]` what each viewer is getting (`channel`, `sourceHeight`, `height`, and `reducedForCpu` with the settings that change it in `changeWith[]` when there is not enough CPU for the broadcast's own size), and `warm` the warming policy and what it holds (`max`, `spare`, `held[]`). `discover` says whether UDP discovery is on. |
| POST | `/api/iptv/tuners` | admin | Add a tuner by address: body `{"host": "host[:port]"}`. The host must answer `discover.json` as a tuner; `400 bad_host`, `502 tuner_unreachable` / `not_a_tuner` otherwise. `201` with the device. |
| DELETE | `/api/iptv/tuners/:deviceId` | admin | Forget a tuner and its channels. It is not taken up again when it merely answers discovery, only when named (this `POST`, or `HDHOMERUN_HOSTS`), and then gets its old channel ids back. Recordings scheduled on it stay, and fail. `409 tuner_in_use` while somebody watches or records with it, `409 tuner_configured` while `HDHOMERUN_HOSTS` names it, `404 unknown_device`. |
| POST | `/api/iptv/tuners/discover` | admin | Run a discovery pass now (configured hosts, known devices, UDP broadcast when enabled) and refresh every lineup. Returns the device list plus `found` and `failed`. |
| POST | `/api/iptv/tuners/:deviceId/scan` | admin | Start a channel scan (optional body `{"source": "Antenna"}`; must be one the device offers). `202` with the scan status; `409 tuner_in_use` while anything is tuned on the device, `409 scan_not_possible`. The lineup is re-imported when the device reports the scan finished. |
| GET | `/api/iptv/tuners/:deviceId/scan` | admin | Scan progress from the device: `{inProgress, possible, progress, found, source, sourceList}`. |
| GET | `/api/iptv/tuners/:deviceId/lineup` | admin | The stored lineup (`channels[]`: `streamId`, `guideNumber`, `name`, `videoCodec`, `audioCodec`, `hd`, `atsc3`, `enabled`, and the channel's guide: `epgId`, `epgSource` = `manual` \| `auto` \| `unmatched`, `epgMatchedBy` = `number+callsign` \| `number+name` \| `number+affiliation` \| `callsign` \| `psip`), `unmatched` (enabled channels with no guide) and `skippedProtected`: how many lineup entries were left out because they are content-protected (those are never stored, listed or tuned). |
| POST | `/api/iptv/tuners/:deviceId/lineup` | admin | Fetch the device's lineup again now; same body as the GET. |
| PUT | `/api/iptv/tuners/:deviceId/channels/:streamId` | admin | Body `{"enabled": bool}`: list a tuner channel in the guide or take it out. And/or `{"epgId": "wews-dt.us"}`: the XMLTV channel it is on, set by hand (wins over any automatic match and survives every sync); `null` clears it. Answers `{ok, streamId, enabled?, epgId?, epgProgrammes?}` (`epgProgrammes` is 0 until a configured feed delivers that id). `400 invalid_body` / `invalid_epg_id`, `404 unknown_device` / `unknown_channel`, `409 channel_disabled`. |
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
| PATCH | `/api/dvr/recordings/:id` | admin | Edit `pad_start_secs`, `pad_stop_secs`, `extend_secs`, `priority` (while scheduled or recording) or `protected`. |
| GET | `/api/dvr/recordings/:id/play` | stream token (`?t=`, kind `recording`) or session + section(live) + rating cap | Range-serve the recording as one resource, however many parts it was captured in. |
| GET | `/api/dvr/recordings/:id/hls/:file` | stream token (`?t=`, kind `recording`) or session + section(live) + rating cap | An antenna recording encoded for the viewer: `index.m3u8` lists all of it, `N.ts` is made when asked for (H.264 + AAC, at most 720 lines). Two at a time; 503 `recording_players_busy` past that, and from the grant. |
| GET | `/api/dvr/recordings/:id/markers` | session + section(live) | Skip spans of one recording: ad breaks the detector found, and any set by hand. |
| PUT | `/api/dvr/recordings/:id/markers` | admin | Set a span by hand, or correct one by its `id`. |
| DELETE | `/api/dvr/recordings/:id/markers/:markerId` | admin | Remove one span; the detector does not bring it back. |
| GET | `/api/dvr/conflicts` | session + section(live) | Pending recordings with no tuner and those whose padding was trimmed (`trimmed`), over the whole future schedule. Each of `conflicts[]`: `recording`, `lost_to` (the winning recording), `reason`, `source_group` (`provider`, or `tuner:<n>` for a device), `tuner_count` (how many the group has in all; null = unlimited) `reason` is `no_tuner`, or `tuner_removed` when the tuner device its channel is on is no longer set up (`lost_to` is then null, `tuner_count` 0; a recording left like that ends as `missed` with an `error` starting `tuner removed`). Limited to 60 requests a minute per caller (429 past that). `airings[]`: the other showings of the same episode in the guide now (`channel_stream_id`, `channel_name`, `start_utc`, `stop_utc`, `title`, `sub_title`, `season`, `episode`, `is_new`, `is_repeat`), matched the way rules dedupe, soonest first, at most 12. |
| GET | `/api/dvr/rules` | session + section(live) | List series rules, each with `scheduled` and `recorded` counts. |
| POST | `/api/dvr/rules` | admin | Create a series rule and schedule what the guide shows of it. `409 rule_exists` (with `rule_id`) for the same series on the same channel scope. |
| POST | `/api/dvr/rules/preview` | admin | Which airings a rule would record now; nothing is saved. Body as in create; or `channel_stream_id` + `start_utc` of a guide entry (seeded from it exactly as `from-programme` would, so it matches by the feed's series id; `404 programme_not_found`); or `id` of a saved rule with changes on top, in which case what the rule already has scheduled is listed too with `scheduled: true`, `recording_id` and `status`. Each of `airings[]`: `scheduled`, `channel_stream_id`, `channel_name`, `title`, `sub_title`, `season`, `episode`, `start_utc`, `stop_utc`, `is_new`, `is_repeat`, `is_live`, `program_key`, `extend_secs`, `airings` (showings of the episode), `would_record`, `moved_to_repeat`, `conflict`. Rate limited on its own (60 a minute per caller), apart from changes. |
| POST | `/api/dvr/rules/from-programme` | admin | "Record series": create a rule from the guide entry at `channel_stream_id` + `start_utc` (other rule fields optional). `404 programme_not_found`. |
| GET | `/api/dvr/rules/:id` | session + section(live) | One rule. |
| PATCH | `/api/dvr/rules/:id` | admin | Update a rule; absent fields keep their value. |
| DELETE | `/api/dvr/rules/:id` | admin | Delete a rule and the recordings it scheduled that have not started. |
| GET | `/api/dvr/rules/:id/upcoming` | session + section(live) | What the rule has scheduled or is recording, soonest first. |

### Recording fields

`POST /api/dvr/recordings` takes `channel_stream_id`, `channel_name`, `title`, `start_utc`, `stop_utc` and optionally `pad_start_secs`, `pad_stop_secs`, `extend_secs` (at most 10800). When they are not sent, a recording on a tuner (antenna) channel gets 60 s before, 180 s after, and 3600 s of extension when the guide marks the programme live or sports; a recording on a provider channel gets none (0 / 0 / 0), because every extra minute there holds one of the account's connections. Send them to pad a provider recording. and `priority` (-100..100, default 0). `start_utc`/`stop_utc` are the hard programme time; padding and extension are extra capture time that yields to another recording's programme time when tuners are short.

A recording carries, in addition to its original fields:

| Field | Meaning |
|---|---|
| `pad_start_secs`, `pad_stop_secs`, `extend_secs`, `priority`, `protected` | As set. `protected` exempts it from keep-last-N. |
| `rule_id`, `program_key`, `sub_title`, `season`, `episode`, `original_air_date`, `is_live` | The series rule that scheduled it and the episode it is (null for a one-off with no guide entry). |
| `captured_secs`, `gap_secs`, `bytes` | Wall-clock seconds on disk (padding included), seconds of the programme window that are not, and size. Null until it starts. |
| `partial` | `completed`, but with more than 2 s of the programme missing. |
| `parts` | `[{part, start_utc, stop_utc, bytes}]`: each capture attempt's interval. |
| `gaps` | `[{start_utc, stop_utc, secs, reason}]`: each stretch of the programme not captured and why (`not_started`, `interrupted`, `stall: ...`, `ffmpeg exited ...`, `stop`). |
| `conflict` | `null`, or `{lost_to, lost_to_title, reason}` when it has no tuner as scheduled. |
| `record_start_utc`, `record_stop_utc`, `padding_trimmed_secs`, `padding_trimmed_by` | For a pending recording with a tuner: the window it will really capture, and how much padding yielded to which recording. |

`status` is unchanged (`scheduled`, `recording`, `completed`, `failed`, `missed`, `cancelled`). A recording interrupted inside its window stays `recording` and resumes; it is `failed` only when its window closed with nothing captured, and `missed` carries `error: "conflict: no_tuner, lost to <id>"` when it lost its tuner. Cancelling an episode a rule scheduled keeps the row as `cancelled` so the rule does not schedule that episode again; deleting the cancelled row forgets that.

### Rule fields

`title` (required unless created from a programme), `series_id` (the feed's series id; matched instead of the title when the guide row has one), `channel_stream_id` + `channel_name`, `any_channel` (record from any channel carrying it, preferring `channel_stream_id`), `new_only`, `keep_last` (null keeps all), `priority`, `pad_start_secs`, `pad_stop_secs`, `extend_mode` (`auto` | `always` | `never`), `extend_secs`, `enabled`. A new rule on a tuner channel defaults to 60 / 180 and `auto`; a new rule on a provider channel (or with no channel) defaults to 0 / 0 and `never` unless those are sent.

## Antenna and recording for native clients

Everything a native app needs to show antenna channels, record them and play recordings back. All bodies are JSON; times are ISO-8601 UTC with milliseconds (`2026-10-15T03:00:00.000Z`); recording and rule fields are snake_case, tuner fields camelCase (as the tables above). Additive fields may appear: decode leniently. Admin routes answer `403 {"error":"forbidden","reason":"admin_only"}` to anyone else; every route answers `401 {"error":"unauthorized"}` without a session, and `404` when the feature is off (`dvrEnabled` in `/api/health` is false, or IPTV is disabled).

### Routes

| Purpose | Route | Who |
|---|---|---|
| Antenna channels in the channel list (`source: "tuner"`, `guide_number`, in the `Antenna` category) | `GET /api/iptv/live` | member |
| Guide for a channel / the grid | `GET /api/iptv/epg/channel/:id`, `GET /api/iptv/epg/grid` | member |
| Watch a channel | `POST /api/iptv/stream/live/:streamId/grant`, then the returned URL | member |
| Tuners, their status and who holds them | `GET /api/iptv/tuners` | admin |
| Add a tuner by address | `POST /api/iptv/tuners` `{host}` | admin |
| Remove a tuner | `DELETE /api/iptv/tuners/:deviceId` | admin |
| Look for tuners now | `POST /api/iptv/tuners/discover` | admin |
| Channel scan: start / progress | `POST` / `GET /api/iptv/tuners/:deviceId/scan` | admin |
| A tuner's channels and their guide match | `GET /api/iptv/tuners/:deviceId/lineup` (`POST` re-reads the device) | admin |
| Show or hide a channel; set its guide by hand | `PUT /api/iptv/tuners/:deviceId/channels/:streamId` `{enabled}` / `{epgId}` | admin |
| Recordings: list / one | `GET /api/dvr/recordings`, `GET /api/dvr/recordings/:id` | member |
| Record one programme | `POST /api/dvr/recordings` | admin |
| Change padding, priority, protection | `PATCH /api/dvr/recordings/:id` | admin |
| Cancel (scheduled or recording) or delete (finished) | `DELETE /api/dvr/recordings/:id` | admin |
| Play a finished recording | `POST /api/dvr/recordings/:id/grant`, then play the returned `url` as its `delivery` says: `progressive` (the .ts, with `Range`) for a provider channel, `hls` for an antenna channel | member |
| What will not record, and why | `GET /api/dvr/conflicts` | member |
| Series rules: list / one / what it has scheduled | `GET /api/dvr/rules`, `/api/dvr/rules/:id`, `/api/dvr/rules/:id/upcoming` | member |
| "Record series" from a guide entry | `POST /api/dvr/rules/from-programme` `{channel_stream_id, start_utc, ...}` | admin |
| Create / change / delete a rule | `POST /api/dvr/rules`, `PATCH` / `DELETE /api/dvr/rules/:id` | admin |
| What a rule would record | `POST /api/dvr/rules/preview` | admin |

### Recording states

| `status` | Meaning | Show |
|---|---|---|
| `scheduled` | Waiting for its start. `conflict` is non-null when it has no tuner as things stand (`lost_to_title` names the winner); `padding_trimmed_secs` > 0 when it will start late or end early by that much. | "Scheduled", or "Conflict: <winner> is recording then" with the `airings` from `/api/dvr/conflicts` as alternatives. |
| `recording` | Being captured, or interrupted inside its window and about to resume (a restart, a lost signal). `parts`, `gaps`, `captured_secs` update as it goes. Not playable yet. | "Recording". If `gaps` is growing, "Recording (signal interrupted)". |
| `completed` | Finished with something on disk. `partial: true` when more than 2 s of the programme is missing; `gap_secs` says how much and `gaps[].reason` why. Playable. | "Recorded", or "Recorded, N min missing" when `partial`. |
| `failed` | Its window closed with nothing captured; `error` says why (`no data captured: ...`, or the spawn error). | "Failed", with `error`. |
| `missed` | Never started: the service was down for the whole programme, or it lost its tuner (`error: "conflict: no_tuner, lost to <id>"`). | "Missed", or "Missed: no tuner was free". |
| `cancelled` | Cancelled by an admin. For a rule's episode this also tells the rule not to schedule that episode again; deleting the row forgets that. | "Cancelled". |

`gaps[].reason` values: `not_started` (the recording began after the programme did: scheduled while on air, or the service was down), `interrupted` (the service or host stopped mid-capture), `stall: no data for Ns` (the signal went silent), `ffmpeg exited ...` (the connection dropped or the tuner refused), `handover to <id>` (never a real gap: the capture carried on into the next recording), `stop`.

A programme that is already on air can be scheduled: it records from now and ends up `completed` with `partial: true` and a first gap of `not_started`. One that has ended is refused (`already_ended`).

### Tuner states

From `GET /api/iptv/tuners`, per device:

| Field | Meaning | Show |
|---|---|---|
| `online: false` | The device did not answer its status. Its channels stay listed; watching or recording them will fail until it is back. | "Offline". |
| `scanning: true` | A channel scan is running; `GET .../scan` gives `progress` and `found`. Tuning is refused by the device meanwhile. | "Scanning, N%". |
| `tuners[]` | One entry per physical tuner: idle (only `resource`), or tuned (`channel`, `name`, signal percentages). `inUse` counts the ones this service holds. | Signal bars per tuner. |
| `leases[]` | What this service is using each held tuner for: `purpose` = `live` (someone watching), `preview` (a guide preview; gives way to a recording), `record`, `warm` (kept ready) or `background` (reading the broadcast's guide), which both give way to anything; with `title`, `channel`, `sinceMs`, `idle`. | "Tuner 1: recording <title>". |
| lineup `epgSource` | `auto`, `manual`, or `unmatched`: the channel has no guide and an admin can pick one (`PUT ... {"epgId"}`). | A "no guide" marker with a picker. |

### Error codes

| HTTP | `error` | When | Show |
|---|---|---|---|
| 503 | `tuner_busy` | Watching a tuner channel and every tuner that carries it is taken. Body also has `holders[]` (`purpose`, `title`, `channel`, `sinceMs`, `idle`), `devices[]` and `external` (true when the device itself said so, i.e. something outside this service holds a tuner). | "All tuners are in use" and who has them: "Recording <title>", "<n> watching". Offer to retry. If a holder is `idle`, an admin can end that session. Never retry in a loop: each try can pre-empt nothing. |
| 409 | `tuner_in_use` | Starting a channel scan while anything is tuned on the device. | "Stop watching and recording on this tuner first." |
| 409 | `scan_not_possible` | The device says it cannot scan now. | "The tuner cannot scan right now." |
| 400 | `bad_host` | Adding a tuner: not a `host[:port]`. | Inline field error. |
| 502 | `tuner_unreachable`, `not_a_tuner` | Adding a tuner: nothing answered there, or it is not a tuner (`detail` says more). | "No tuner answered at that address." |
| 404 | `unknown_device`, `unknown_channel` | The device or channel id is not known (removed, or a stale list). | Refresh the list. |
| 409 | `channel_disabled` | Setting a guide on a channel that is hidden. | "Show the channel first." |
| 400 | `invalid_body`, `invalid_epg_id` | Malformed tuner channel update. | Client bug. |
| 400 | `invalid_json`, `invalid_channel`, `missing_channel_name`, `missing_title`, `invalid_time`, `stop_before_start`, `invalid_padding`, `invalid_priority`, `invalid_protected` | Malformed recording request. | Client bug, except `invalid_time` / `stop_before_start` when the user typed the times. |
| 400 | `already_ended` | Recording a programme that is over. | "That programme has already ended." |
| 400 | `channel_overlap` | A second recording of the same channel over the same time. | "This is already being recorded." |
| 409 | `already_finished` | Changing the padding or priority of a recording that is over (`protected` can still change). | Disable those controls for finished recordings. |
| 400 | `missing_title`, `missing_channel`, `unknown_channel`, `invalid_keep_last`, `invalid_extend_mode`, `invalid_flag` | Malformed rule. | Inline field errors. |
| 409 | `rule_exists` (with `rule_id`) | A rule for that series on that channel scope exists. | Open the existing rule. |
| 404 | `programme_not_found` | "Record series" or a preview from a guide entry the guide no longer has (it changed under the user). | Refresh the guide. |
| 404 | `not_found` | Unknown recording or rule id. | Refresh the list. |
| 404 | `not_ready` | Playing a recording that is not `completed`. | Disable play until it is. |
| 404 | `file_missing` | The recording's files are gone from disk. | "This recording is no longer available." |
| 416 | (none; `Content-Range: bytes */<size>`) | A `Range` past the end of the recording. | Seek within the size. |
| 429 | `rate_limited` (with `retry_after_ms`, `Retry-After`) | Too many changes, or too many previews (separate budgets). | Wait and retry once after `retry_after_ms`. |

A recording that cannot get a tuner is never an HTTP error: it is accepted, shown with a `conflict`, moved to a repeat when it belongs to a rule and one fits, and ends as `missed` if nothing frees up.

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
| GET | `/api/suggestions/:type` | session + requireTrustedOrigin | Personalized (or trending, or cold-start) movie/TV suggestions. Routes to the local recommender sidecar when `USE_LOCAL_RECOMMENDER=1` (local takes precedence over `ALLOW_EXTERNAL_RANKING`). When local ranking is off and `ALLOW_EXTERNAL_RANKING=1` is explicitly set, a member who opts in with a paid key uses external ranking. In unreleased source builds, the server filters the household library, rejections, likes, dislikes, and recent titles locally and sends Anthropic only public candidates with release years and approximate genre preferences. In published v0.10.0, when external ranking is opted in and used, it can send library and rejection lists, likes, and recent titles (not all dislikes) to Anthropic. Configured TMDB and other external lookups stay separate. When neither mode is enabled (including upgrades with local ranking off and `ALLOW_EXTERNAL_RANKING=1` unset), the route serves filtered Trending without loading or using any saved paid key. |

## /api/settings

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

Per-user, admin-free; every route scopes to `session.sub`.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/settings/anthropic-key` | session | Whether a BYO Anthropic key is set, plus its masked last-4. Remains available so members can see and clear a saved key even when external ranking setup is disabled. |
| PUT | `/api/settings/anthropic-key` | session + `X-EEX-Expected-Sub` header match | Set or replace the caller's encrypted-at-rest Anthropic key. Requires `USE_LOCAL_RECOMMENDER` off and `ALLOW_EXTERNAL_RANKING=1`, returning `403 external_ranking_disabled` when setup is disabled. |
| DELETE | `/api/settings/anthropic-key` | session + `X-EEX-Expected-Sub` header match | Clear the caller's key. Works even when external ranking is disabled or local ranking is active. |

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
| POST | `/api/media/watch` | session | Save a progress sample. Only a committed sample can emit a watched signal. |
| any | `/api/media/*` | per route, stream token (`?t=`) or session + rating cap on `/stream/:kind/:id` | Proxy the media-core routes listed below. |

The proxies for `/api/media`, `/api/transcode`, `/api/iptv` and `/api/dvr`
forward only the routes in the services' own tables
([`routes.rs`](../crates/emerald-contracts/src/routes.rs)), each under the
policy stated in [`policy.rs`](../crates/gateway/src/proxy/policy.rs); any
other path or method is a 404. Under `/api/media`, scanning, refreshing and
matching titles, the duplicate and language reports, downloading or
transcribing subtitles, the subtitle coverage count, the subtitle preparation
schedule, and writing markers are admin-only.

### Playback recovery

A grant with `videoCopied: true` uses the source video in HLS. In unreleased
source builds, on an active, visible copied-video HLS decode error the player
automatically runs one conversion recovery attempt, releasing the failed
session first and requesting a new grant at the last title position with
`start_secs`, `force_hls: true` and `force_reencode: true` for a fresh
H.264/AAC encode. Recovery stays manual when playback is paused or hidden,
during review, or if stopping the failed session times out (published v0.10.0
offered manual recovery only). Plain `force_hls` still allows a video copy.
Paired devices on one account have separate sessions.

A `504` with `transcode_planning_timeout` means planning ran out of time.
A `415` with `dolby_vision_unsupported` means the server cannot perform
the required conversion. Retrying that same conversion will not help.

### Subtitle availability

A grant's optional `pictureSubtitleCount` counts the image-based tracks in
the file. Compare with the number of offered `ocr` tracks. A gap indicates
unavailable picture subtitles. Only show a running job when `pending` is
true. See [nightly preparation](../DEPLOY.md#nightly-subtitle-preparation).

A title's prepared subtitle tracks are listed at
`/stream/:kind/:id/subtitles` and served at `/stream/:kind/:id/subs/:key.vtt`,
under the same token or session and rating cap as the bytes. A transcoder
session has the same two under `/api/transcode/session/:sid/`. Both lists answer
`{ subtitles, pending }`; `pending` means more tracks are being read.

In unreleased source builds, admins read and update the nightly schedule live
with `GET /api/media/subtitles/schedule` and `PUT /api/media/subtitles/schedule`
(published v0.10.0 does not include live schedule editing). Both routes require
admin auth. `GET` reads the current effective schedule, while `PUT` persists
changes in `media.db` and takes effect within 60 s when idle so an active file
can finish. `PUT` accepts `{"mode":"off"}`, `{"mode":"inherit"}` (uses
`MEDIA_SUBTITLE_WINDOW`, off by default), or
`{"mode":"window","window":"HH:MM-HH:MM"}` and returns `400` on invalid input.
Both routes return JSON such as
`{"mode":"window","window":"23:17-06:01","timezone":"UTC+00:00","available":true}`,
where `window` is the effective `HH:MM-HH:MM` string or `null`, `timezone` is
the server UTC offset, and `available` reports whether a transcoder is
configured. Worker count, cache cap, and `TZ` remain manual startup settings.

In unreleased source builds, `POST /api/media/subtitles/:kind/:id/prepare-picture`
(signed-in session plus title rating gate, no token-only access, `kind` in
`movie`, `episode`, or `video`, empty `{}` body only) lets a member explicitly
request on-demand OCR for the currently playing title. It prepares primary
eligible picture tracks for that title only, requires active playback, honors
explicit server `off` and load or cooldown limits, and may take several minutes.
It answers `202 {"pending":true}` when started or already running and
`200 {"pending":false}` when ready, after which the client rechecks the live
grant's `subtitlesUrl`. Errors return `409` (`picture_read_disabled` or
`playback_inactive`), `429` (`picture_read_busy`), `422`
(`picture_read_unavailable`), `503` when the OCR worker is unavailable, or
standard auth and `404` statuses.

### Watch history

For movies, episodes and videos, send `ordered_progress: true` with the
playback request. When the grant includes `watchEpoch`, send that value
as `watch_epoch` on every progress report along with `watch_sequence`, a
positive integer increasing within the grant. Assign the sequence when
taking the sample. Use the same counter for ordinary saves, completion and
the final keepalive. Omit both fields for an older server or client.

A new grant takes over on its first accepted sample. A later sequence may
rewind. Duplicates and superseded samples return `202` with
`{"ok":true,"ignored":true}`. They change no progress or recommendations.
A committed write returns `200`. A partial or nonpositive pair returns
`400`. Forgetting a title, clearing history or marking a season invalidates
the affected cursors. Legacy reports still use arrival order.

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
