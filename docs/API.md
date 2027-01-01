<div align="center">

# API reference

<em>Start with what the client needs to do. Check who can make the request before wiring it up.</em>

</div>

This reference covers the v0.11.0 [gateway](../crates/gateway/src/app.rs) and
[authentication routes](../crates/auth/src/lib.rs). Tables use `:id` for a path
parameter. Availability depends on the server's features and the caller's role.
Programs outside this repository should rely only on the routes in the
[Emerald contract](../spec/CONTRACT.md).

| Task | Routes and guidance |
|---|---|
| Connect a client | [Access](#reading-the-access-column) · [Browser and native requests](#browser-and-native-requests) · [Health and limits](#apihealth-apilimits) · [Version](#apiversion) · [Setup and sign-in](#apiauth) · [Current user](#apime) |
| Manage access | [Link a device](#apiauthdevicelink) · [Plex pairing](#apiauthdevice) · [Devices](#apidevices-apiadmindevices) · [Account](#apiaccount) · [Invites and members](#apiadmininvites-apiadminmembers) · [User policies](#apiusers-apiuserspolicies-apiuserssubpolicy) · [My policy](#apipolicy) |
| Find something to watch | [Search](#apisearch) · [TMDB](#apitmdb) · [Ratings](#apiratings) · [Suggestions](#apisuggestions) · [Tonight](#apitonight) · [Feedback](#apifeedback) · [Watchlist](#apiwatchlist) |
| Browse and play | [Library](#apimedia) · [Watch history](#watch-history) · [Subtitles](#subtitle-availability) · [Family filters](#what-a-player-needs-for-family-filters) · [HLS sessions](#apitranscode) · [SyncPlay](#apisyncplay) · [Plex](#apiplex) |
| Watch and record live TV | [IPTV and tuners](#apiiptv) · [DVR](#apidvr) · [Native clients](#antenna-and-recording-for-native-clients) · [Error codes](#error-codes) |
| Request and download | [Sonarr](#apisonarr) · [Radarr](#apiradarr) · [SABnzbd](#apisab) · [Grabs](#apigrabs) · [Notifications](#apinotifications) |
| Manage integrations | [Updates](#apiadminupdates) · [Jellyfin import](#apiadminimportjellyfin) · [Settings](#apisettings) · [App layout](#apilayout) · [Usage](#apiusage) · [Agents](#apiagents-apimcp) · [Recommender](#apirecommender) · [Telemetry](#apitelemetry) · [SPA fallback](#spa-fallback) |

## Reading the access column

- **Public** routes can be used before sign-in. A route can still validate
  a claim, nonce, origin or rate limit.
- **Session** accepts an encrypted browser cookie or a device bearer.
  [The server checks the bearer first](../crates/auth/src/reconcile.rs).
  An invalid bearer fails even when the request also carries a valid cookie.
- **Admin** requires an administrator session. Section and rating restrictions
  do not apply to admins. A paired device can have a lower role than its owner.
- **Section** checks access to live TV (`live`), downloads (`downloads`) or
  requests (`arr`).
- **Rating cap** checks the title's certification. Under a cap, unknown ratings
  block playback. Music tracks and audiobooks are exempt.
- **Uncapped** means any rating cap blocks the operation because the catalog
  has no certification.
- **Stream token** authorizes a particular resource or session for playback.
  Keep the entire URL private.

Before the first owner claims the server, the gateway allows `/api/health`,
`/api/setup/status` and `/api/setup/claim`. `GET /api/version` returns only
`{ release }`. Other API requests that reach the ownership check return
`503 server_unclaimed`. The tables below describe a claimed server.

<details>
<summary>Which identity does a session route use on a claimed server?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  req["Request to a session route"] --> bearer{"Device bearer supplied?"}
  bearer -->|"Yes"| valid{"Valid bearer?"}
  valid -->|"No"| refuse["Authentication fails"]
  valid -->|"Yes"| device["Use the paired device identity"]
  bearer -->|"No"| cookie{"Valid session cookie?"}
  cookie -->|"No"| refuse
  cookie -->|"Yes"| member["Use the browser identity"]
  device --> policy["Check role and route policy"]
  member --> policy
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class req request
  class bearer,valid,cookie decision
  class device,member,policy gateway
  class refuse service
```

</details>

## Browser and native requests

[The origin middleware](../crates/auth/src/csrf.rs) checks browser writes
against the request host or `ALLOWED_ORIGINS`. Bearer-only requests and
token-only writes to a transcoder session can omit `Origin`. The middleware
lists which native sign-in and device-link requests can start without cookies
or an origin. Link approval requires a session. Reads of `/api/suggestions`
can update history, so they require a trusted origin unless the request uses
a bearer alone.

## /api/health, /api/limits

[`crates/gateway/src/app.rs`](../crates/gateway/src/app.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/health` | public | Gateway liveness. Checks `server.db` and returns 503 on database failure. Downstream services have separate checks. |
| GET | `/api/limits` | public (cookie optional) | Minimum free space, size caps, configured integrations and client feature flags. The root folder paths require a valid session cookie. |

Read the flags before offering the corresponding controls.

- `defaultSonarrRootFolderPath` and `defaultRadarrRootFolderPath` are `null`
  without a valid cookie or a configured path. A device bearer alone does not
  reveal them.
- `iptvEnabled`, `dvrEnabled` and `mediaEnabled` report which services the
  gateway exposes. `musicEnabled` and `youtubeEnabled` also require the
  corresponding library paths. `accountDeletionEnabled: true` advertises
  `DELETE /api/account/self` to the Apple app.
- The Apple app hides its Theme music setting when `themeMusicEnabled` is
  false (no media-core or `THEME_MUSIC_DISABLED` set to `1` or `true`).
  `roomCorrection: true` appears only with media-core and
  `ROOM_CORRECTION_ENABLED` set to `1` or `true`. See
  [room correction](../crates/room-correction/README.md).
- `agents: true` advertises [agent tokens and `/api/mcp`](#apiagents-apimcp).
- `originalDecoders` lists the original-file formats the Apple app may decode
  (`dts`, `dtsUnpublished`, `truehd`, `dolbyVision7`). It is absent unless
  `ORIGINAL_DECODERS` enables at least one. `dts` covers the published standard.
  `dtsUnpublished` also permits decoding extensions outside that standard.
- `layout: true` means the server keeps the apps' arrangement. See
  [app layout](#apilayout).
- `useLocalRecommender` is true with `USE_LOCAL_RECOMMENDER=1` and takes
  precedence over external ranking. The gateway includes `externalRankingEnabled`
  only when local ranking is off and `ALLOW_EXTERNAL_RANKING=1`. Clients require
  both `useLocalRecommender === false` and `externalRankingEnabled === true`
  before offering paid key setup, replacement, automatic migration of a
  subject-scoped key or paid personalized ranking.

## /api/auth

<details>
<summary>Discover providers, check setup, sign in and end a session</summary>

[Apple and Google](../crates/auth/src/signin.rs) · [WorkOS](../crates/auth/src/workos.rs) · [Plex](../crates/auth/src/plex/signin.rs) · [Logout](../crates/auth/src/lib.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/auth/plex/config` | public | Non-secret `X-Plex-Client-Identifier` + product label so the SPA can create a Plex PIN in the browser. |
| GET | `/api/auth/methods` | public | Which login providers this install has configured (plex/apple/google/workos booleans). |
| GET | `/api/setup/status` | public | `{ claimed, local }` reports whether the server has an owner and whether it offers name-and-password sign-in. Before claim, `local` is false. |
| POST | `/api/setup/claim` | public + claim code | Send `{ code, username, password }` using the one-time code from the console or `claim-code` file. Creates the first local admin and sets the session cookie. Wrong or expired codes return `403 invalid_code` or `403 code_expired`. Five wrong attempts replace the code and lock claiming for ten minutes (`429 claim_locked`). Once claimed, including when `ADMIN_SUBS` names an owner, the route returns `410 already_claimed`. |
| POST | `/api/auth/local/login` | public | Send `{ username, password }` to set the session cookie. Invalid credentials return `401 invalid_credentials`. The limit is five tries per minute per name. Returns `404` when a provider is configured and no local accounts exist. |
| POST | `/api/auth/local/signup` | public + invite | Send `{ inviteCode, username, password }` to create a local account. `403` with the invite reason, `409 username_taken`. Same `404` rule as login. |
| POST | `/api/auth/plex/check` | public (origin check) | Poll a Plex PIN. On success, verify identity, check membership or the invite, optionally admit users through a Plex server share and set the session cookie. |
| GET | `/api/auth/apple/nonce` | public, Apple rate limit | Get a single-use, five-minute nonce for native Apple pairing. Send its SHA-256 hex digest to Apple and the raw value back with the identity token. Returns `503` if Apple sign-in is disabled. |
| POST | `/api/auth/apple` | public (native bootstrap) | Verify the Apple identity token against Apple's JWKS and check membership. Browser sign-in uses a client-chosen nonce and sets a cookie. Device pairing consumes a server-issued `nonce` on first use and returns a device bearer. A missing or invalid pairing nonce gives `400 invalid_nonce`. |
| POST | `/api/auth/google` | public (native bootstrap) | Verify `identityToken` or `idToken` and check membership, then set a cookie or issue a device bearer. Google sign-in accepts an optional `nonce` and compares it as sent. |
| GET | `/api/auth/workos/start` | public | Parks a CSRF nonce (+ optional invite code) in a short-lived HttpOnly cookie and redirects to the WorkOS AuthKit hosted login page. |
| GET | `/api/auth/workos/callback` | public | Exchanges the WorkOS authorization code, verifies the state cookie, runs the shared authZ gate, sets the session cookie, redirects back to the SPA. |
| POST | `/api/auth/workos/email/start` | public | Request an email sign-in code. |
| POST | `/api/auth/workos/email/verify` | public | Verify the email code and check membership. |
| POST | `/api/auth/workos/native/start` | public (native bootstrap) | Create a state nonce and return the AuthKit URL for the Apple app's PKCE flow in `ASWebAuthenticationSession`. |
| POST | `/api/auth/workos/native` | public (native bootstrap) | Exchange the PKCE code and verifier, check membership and issue a device bearer. |
| POST | `/api/auth/logout` | public (reads the cookie if present) | Best-effort Plex sign-out, then clears the session cookie. |

[WorkOS](../crates/auth/src/workos.rs) supports hosted and email sign-in.
The [membership decision](../crates/auth/src/signin.rs) checks whether the
identity is allowed or can redeem the supplied invite.

</details>

## /api/auth/device/link

[`crates/auth/src/device_link.rs`](../crates/auth/src/device_link.rs)

A signed-in member can approve another device from the web or a paired
phone. The server generates an eight-character code. The polling device
receives the approving member's original identity, including a WorkOS
subject when applicable. A consumed code cannot be reused.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/auth/device/link/start` | public | Send `{ device_id, device_name, device_platform }` to get `{ code, verify_url, expires_in, interval }`. |
| POST | `/api/auth/device/link/inspect` | session | Send `{ code }` for `{ device_name, device_platform, age_secs, expires_in, same_network }` without approving. `same_network` is `yes`, `no` or `unknown`. Requests from other web origins, including packaged TV apps, give `unknown`. |
| POST | `/api/auth/device/link/claim` | session | Send `{ code, typed, allow_admin }` to approve the device. For a current client, set `typed: true` when `same_network` is not `yes` or the claim returns `403 confirm_required`. An admin can delegate admin controls with `allow_admin: true`. |
| POST | `/api/auth/device/link/poll` | public | Poll with `{ code, device_id }`. The result can be `pending`, `denied` with a reason, or `authorized` with a device bearer, server ID and user as in Plex device pairing. |

Both `inspect` and `claim` can return `400 invalid_code`, `404 unknown_code`,
`409 already_claimed` or `410 expired`. For older bearer clients only, an
omitted `typed` counts as confirmation and an omitted `allow_admin` passes on
the approving device's role. Cookie clients must opt in explicitly.

**Approving a device**

1. When a scanned or opened link brings a code, call `inspect`. Show the
   device's name, type and request age. Say "calls itself" because the device
   supplied the name and type. On `404` with an error other than
   `unknown_code`, show the approval sheet without details for older servers.
2. If `same_network` is `yes`, claim on one Approve tap with `typed: false`.
   For `no` or `unknown`, hide the code. Ask the member to type it from the
   device's screen, compare it with the scanned one and claim with
   `typed: true`. Never send `typed: true` for a code that only came from a
   link. Always send the field.
3. On `403 confirm_required`, recheck the device and ask the member to type
   the code if needed. The network may have changed. The
   [web panel](../src/components/auth/LinkDeviceModal.tsx) returns to code
   entry after a claim error and inspects the code again on submission.
4. For an admin, offer "Also allow admin controls on this device", off by
   default. Always send the answer as `allow_admin`. With this off, the linked
   device has member access only. Previously linked devices keep their role.
5. Codes live ten minutes. Poll at the returned interval until `expires_in`
   runs out, then request a new code. A new code cancels the same device's
   earlier unclaimed code.

## /api/auth/device

[`crates/auth/src/plex/signin.rs`](../crates/auth/src/plex/signin.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/auth/device/poll` | public (native bootstrap) | Poll a client-created Plex PIN for Apple or tvOS pairing. After identity and membership checks, issue a device bearer (JWE) bound to `device_id` and `device_name`. |

## /api/me

<details>
<summary>Read the signed-in identity</summary>

[`crates/auth/src/lib.rs`](../crates/auth/src/lib.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/me` | session | Returns `{ user: { sub, username, role, auth_mode } }` after checking membership. With a device bearer, `username` is the device name. Responds with `401` for an absent or revoked session. |

</details>

## /api/version

<details>
<summary>Read release and schema information before and after claim</summary>

[`crates/gateway/src/app.rs`](../crates/gateway/src/app.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/version` | public | Before claim, only `{ release }`. After claim, also `server_id`, configured provider `auth_modes`, `accepting_device_pairs` and database `schemas`. No personal data or tokens. |

</details>

## /api/devices, /api/admin/devices

<details>
<summary>List paired devices and revoke access</summary>

[`crates/auth/src/devices.rs`](../crates/auth/src/devices.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/devices/self` | session (cookie/bearer) | List the caller's own paired devices. |
| DELETE | `/api/devices/self/:jti` | session, ownership-checked | Revoke one of the caller's own devices. |
| DELETE | `/api/devices/self` | session | Revoke all the caller's paired device tokens. Browser session cookies remain valid. |
| PATCH | `/api/devices/self/:jti/name` | session, ownership-checked | Rename one of the caller's own devices. |
| GET | `/api/admin/devices` | admin | List every paired device across all users. |
| DELETE | `/api/admin/devices/:jti` | admin | Revoke any device. |
| PATCH | `/api/admin/devices/:jti/name` | admin | Rename any device. |

</details>

## /api/account

<details>
<summary>Delete the current account and check the limits on self-deletion</summary>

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

</details>

## /api/admin/updates

<details>
<summary>Read the running version and the last updater report</summary>

[`crates/gateway/src/updates.rs`](../crates/gateway/src/updates.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/admin/updates` | admin | Read `{ version, updates }` for the running release and the updater's last report. The gateway cannot initiate updates. |

`updates` is null when no readable report is available. Otherwise it includes
`automatic` (`on`, `off` or `unavailable`) and four nullable fields.
`checked_at`, `at` and `since` use Unix seconds.

- `checked_at` records the last check.
- `last` contains `{ version, result, at, reason }`. Results are `applied`
  or `sent_back`.
- `waiting` contains `{ version, since, reason }` for a pending update.
- `problem` explains why updates are unavailable.

</details>

## /api/admin/import/jellyfin

<details>
<summary>Bring watch history and favourites over from a Jellyfin server</summary>

[`crates/gateway/src/jellyfin_import.rs`](../crates/gateway/src/jellyfin_import.rs) ·
[Steps for a household](SWITCHING.md)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/admin/import/jellyfin` | admin | Send `{ base_url, api_key, users?, apply?, old_positions? }`. Reports what an import would change, or makes the change with `apply: true`. |

`users` is a list of `{ jellyfin, member }`: a Jellyfin user's name or id, and
the `sub` of a member here. Without it the answer only lists both sides.
`apply` is false by default, and applying needs at least one pair.
`old_positions: true` also carries titles left half-played over 16 weeks ago.
The server uses the key for this request only and does not store it.

The answer is `{ applied, backup, jellyfin_users, members, results }`. Each
result has `{ jellyfin_user, member, watch, watchlist, unmatched }`. Every title
that stays behind is in `unmatched` with `{ what, kind, title, year, season,
episode, reason, detail }`. `backup` is the copy of the library database made
before the change. In the five-container install media-core makes that copy and
writes the history, so `backup` is a path inside its container: the `backups`
folder beside `media.db`.

| Status | `error` |
|---|---|
| 400 | `invalid_body`, `invalid_base_url`, `invalid_api_key`, `users_required`, `unknown_jellyfin_user`, `unknown_member`, `jellyfin_user_named_twice`, `member_named_twice` |
| 409 | `import_running`, `media_db_not_writable` (the gateway may only read the library database, and `USE_MEDIA_CORE` is off), `media_db_other_version` |
| 500 | `backup_failed`, `import_stopped` (`results` lists the members already done; run it again to finish) |
| 502 | `jellyfin_unreachable`, `jellyfin_auth_failed`, `jellyfin_error`, `jellyfin_bad_answer` |
| 503 | `media_db_unavailable` |

</details>

## /api/admin/invites, /api/admin/members

<details>
<summary>Manage invitations and household membership</summary>

[`crates/auth/src/admin.rs`](../crates/auth/src/admin.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/admin/invites` | admin | List all invites, newest first, including their status and use counts. Codes stay redacted. |
| POST | `/api/admin/invites` | admin | Send `{ label?, expiresInDays?, maxUses?, role? }`. The `201` response contains the plaintext code once. A `role` of `admin` grants administrator access to the person who redeems it. |
| DELETE | `/api/admin/invites/:prefix` | admin | Revoke an invite by its code-hash prefix. |
| GET | `/api/admin/members` | admin | List members (active + revoked), including synthesized rows for `ADMIN_SUBS` owners who never redeemed an invite. |
| DELETE | `/api/admin/members/:sub` | admin | Revoke membership, then attempt to revoke paired-device and IPTV playlist tokens. Targeting an `ADMIN_SUBS` owner or yourself returns `409`. |

</details>

## /api/sonarr

<details>
<summary>Look up series and manage Sonarr requests</summary>

[`crates/gateway/src/arr/sonarr.rs`](../crates/gateway/src/arr/sonarr.rs)

The proxy checks membership on reads and the `arr` section on mutations.
Write operations are rate-limited.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/sonarr/api/v3/system/status` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/qualityprofile` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/rootfolder` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/series` | session | Forwarded read. |
| GET | `/api/sonarr/api/v3/series/lookup` | session | Text searches merge matching library titles into the results and rank owned matches first. `tvdb:`, `tmdb:` and `imdb:` lookups pass through unchanged. |
| GET | `/api/sonarr/api/v3/episode` | session | Get episodes for a series with `?seriesId=`. |
| GET | `/api/sonarr/api/v3/queue` | session | Read the queue used by the Downloads tab. |
| POST | `/api/sonarr/api/v3/queue/clear-stuck` | admin, rate-limited | Bulk-remove queue entries stuck in `importPending`/`importBlocked`, blocklisting the bad release. |
| POST | `/api/sonarr/api/v3/command` | admin, rate-limited | Fire an allowlisted Sonarr command (`RefreshSeries`, `SeriesSearch`, `EpisodeSearch`, `RenameFiles`). |
| GET | `/api/sonarr/api/v3/release` | admin, rate-limited | Interactive release search for a series/season, projected with size/over-cap info. |
| POST | `/api/sonarr/api/v3/release` | admin, rate-limited | Grab a hand-picked release, honoring (or explicitly overriding) the per-episode size cap. |
| GET | `/api/sonarr/api/v3/rename` | admin | Preview the rename diff for a series. |
| PUT | `/api/sonarr/api/v3/episode/monitor` | admin, rate-limited | Batch-toggle `monitored` on a set of episode ids. |
| GET | `/api/sonarr/api/v3/history/series` | admin | Newest-first grab history for a series. |
| PUT | `/api/sonarr/api/v3/series/:id` | admin, rate-limited | Edit a series (monitored/qualityProfileId/rootFolderPath only, fetched, overlaid, PUT back whole). |
| POST | `/api/sonarr/api/v3/series` | session + section(arr), rate-limited | Add a series after checking disk space. The gateway fills in or validates member policy fields and disables both upstream search options. It runs a background grab with a per-episode size cap unless `addOptions.searchForMissingEpisodes` is false and `searchForCutoffUnmetEpisodes` is absent or false. |
| POST | `/api/sonarr/api/v3/series/:id/seasons/:n/monitor` | admin, rate-limited | Flip one season to monitored and kick the capped background grab for it. |
| DELETE | `/api/sonarr/api/v3/series/:id` | admin, rate-limited | Delete a series. |

</details>

## /api/radarr

<details>
<summary>Look up films and manage Radarr requests</summary>

[`crates/gateway/src/arr/radarr.rs`](../crates/gateway/src/arr/radarr.rs)

As with Sonarr, reads require membership. Writes also check the `arr` section.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/radarr/api/v3/system/status` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/qualityprofile` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/rootfolder` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/movie` | session | Forwarded read. |
| GET | `/api/radarr/api/v3/movie/lookup` | session | Text searches merge matching library titles into the results and rank owned matches first. `tvdb:`, `tmdb:` and `imdb:` lookups pass through unchanged. |
| GET | `/api/radarr/api/v3/queue` | session | Forwarded read. |
| POST | `/api/radarr/api/v3/queue/clear-stuck` | admin, rate-limited | Bulk-remove stuck import-blocked queue entries. |
| POST | `/api/radarr/api/v3/command` | admin, rate-limited | Fire an allowlisted Radarr command (`RefreshMovie`, `MoviesSearch`, `RenameMovie`). |
| GET | `/api/radarr/api/v3/release` | admin, rate-limited | Interactive release search for a movie. |
| POST | `/api/radarr/api/v3/release` | admin, rate-limited | Grab a hand-picked movie release. |
| GET | `/api/radarr/api/v3/rename` | admin | Preview the rename diff for a movie. |
| GET | `/api/radarr/api/v3/history/movie` | admin | Newest-first grab history for a movie. |
| PUT | `/api/radarr/api/v3/movie/:id` | admin, rate-limited | Edit a movie (monitored/qualityProfileId/rootFolderPath only). |
| POST | `/api/radarr/api/v3/movie` | session + section(arr), rate-limited | Add a movie after checking disk space. The gateway disables upstream search. Unless `addOptions.searchForMovie` is false, it attempts a size-capped grab, tries to roll back a failed or over-cap grab (`424`), or enables monitoring if no release is available yet. |
| POST | `/api/radarr/api/v3/movie/:id/upgrade` | admin, rate-limited | Manually trigger a capped upgrade search on an existing movie. |
| DELETE | `/api/radarr/api/v3/movie/:id` | admin, rate-limited | Delete a movie. |

</details>

## /api/sab

<details>
<summary>Inspect the download queue and history</summary>

[`crates/gateway/src/arr/sab.rs`](../crates/gateway/src/arr/sab.rs)

The `downloads` section controls reads. Queue changes require an admin.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/sab/api` | session + section(downloads) | Use `?mode=queue` for the SABnzbd queue or `?mode=history` for history (`limit` defaults to 10, maximum 100). |
| POST | `/api/sab/api/queue/:nzoId/pause` | admin, rate-limited | Pause a queue item. |
| POST | `/api/sab/api/queue/:nzoId/resume` | admin, rate-limited | Resume a queue item. |
| DELETE | `/api/sab/api/queue/:nzoId` | admin, rate-limited | Delete a queue item with `del_files=1`. |

</details>

## /api/tmdb

<details>
<summary>Look up titles and metadata</summary>

[`crates/gateway/src/tmdb.rs`](../crates/gateway/src/tmdb.rs)

All routes require a session except the trailer stream, which also accepts
a token bound to the video.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/tmdb/stills` | session | Get episode images by `tvdbId` and `season`. The optional `episodes` field includes available TMDB `vote_average`, `vote_count` and `directors` from the same season. |
| GET | `/api/tmdb/credits` | session | Cast/crew for a Sonarr (TVDB id) or Radarr (TMDB id) title. |
| GET | `/api/tmdb/person/:personId` | session | Person bio + filmography (capped to 40 credits). |
| GET | `/api/tmdb/person/:personId/credits` | session | Get filmography without a biography. The optional `crew` list includes each `job`, directing first, with at most 40 entries. |
| GET | `/api/tmdb/trending/:type` | session | TMDB week-window trending feed for `movie`/`tv`. |
| GET | `/api/tmdb/videos` | session | Trailers/extras (YouTube keys) for a title. |
| GET | `/api/tmdb/related` | session | "More like this" (TMDB recommendations, falling back to similar). |
| GET | `/api/tmdb/art` | session | Pass `type` (`movie` or `tv`) and `tmdbId` for a logo, season posters and a show rating when available. |
| GET | `/api/tmdb/reviews` | session | Pass `type` (`movie` or `tv`) and `tmdbId` for up to 10 reviews from the first page, newest first. |
| GET | `/api/tmdb/trailer` | session | Resolve a YouTube video id to a directly-playable URL (native Rust resolver, then yt-dlp fallback). |
| GET | `/api/tmdb/trailer/:key/stream.mp4` | stream token (`?t=`) or session | Serve a locally-muxed adaptive trailer, range-seekable. |

</details>

## /api/ratings

<details>
<summary>Look up ratings for a title</summary>

[`crates/gateway/src/ratings.rs`](../crates/gateway/src/ratings.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/ratings` | session | Supply up to 60 comma-separated IMDb IDs in `ids`. Returns IMDb, Rotten Tomatoes and Metacritic scores cached in `server.db`. The gateway requests missing scores from OMDb, Wikidata and Rotten Tomatoes, waits briefly and lists outstanding IDs in `pending`. |

</details>

## /api/iptv

<details>
<summary>Browse channels and the guide, start playback and administer tuners</summary>

[`crates/gateway/src/proxy/iptv.rs`](../crates/gateway/src/proxy/iptv.rs)

Check `iptvEnabled` in [`/api/limits`](#apihealth-apilimits). Setting
`IPTV_DISABLED` to `1` or `true` disables both IPTV and DVR. Browsing requires
the `live` section. Playback grants and playlist export require an uncapped
member with live access.
A member can still close a stream or revoke a playlist token after losing
access to the section. Use the grant's URL unchanged, including the file
suffix and query parameters.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/iptv/sessions` | session | Caller's own active stream sessions (admin sees everyone's). |
| DELETE | `/api/iptv/sessions/:sessionId` | session, self or admin | Release a stream session and stop its live remux if present. Recorder sessions return `409 dvr_recording_session` to admins. Cancel the recording through the DVR instead. |
| GET | `/api/iptv/categories` | session + section(live) | Category list for `live`/`vod`/`series`. |
| GET | `/api/iptv/live` | session + section(live) | List live channels. Antenna rows appear in the `Antenna` category and add `source: "tuner"`, `guide_number` (e.g. `"5.1"`), `video_codec` and `audio_codec` (e.g. `HEVC` and `AC4` for unencrypted ATSC 3.0). Xtream rows keep their usual fields. |
| GET | `/api/iptv/vod` | session + section(live) | VOD listing. |
| GET | `/api/iptv/series` | session + section(live) | Series listing. |
| GET | `/api/iptv/epg/now` | session + section(live) | Now-playing EPG entries for a channel id list. |
| GET | `/api/iptv/epg/channel/:channelId` | session + section(live) | EPG window for one channel. |
| GET | `/api/iptv/epg/grid` | session + section(live) | Full EPG grid (gzip'd when large). |
| GET | `/api/iptv/epg/search` | session + section(live), rate-limited | Search programmes with `q` (at least two characters). The default window runs from now to four hours from now. Set `from` and `to` to change it, and `categoryIds` to filter. |
| GET | `/api/iptv/vod/:streamId` | session + section(live) | VOD detail. |
| GET | `/api/iptv/series/:seriesId` | session + section(live) | Series detail. |
| POST | `/api/iptv/playlist/token` | session + section(live) + uncapped | Mint a long-lived (90-day) M3U export token. |
| GET | `/api/iptv/playlist/tokens` | session | List the caller's minted playlist tokens. |
| DELETE | `/api/iptv/playlist/tokens/:jti` | session, self or admin | Revoke a playlist token. |
| GET | `/api/iptv/playlist.m3u` | playlist token (`?t=`) | Export an M3U playlist for external players such as VLC or TiviMate. Each fetch rechecks membership, live access and the absence of a rating cap. |
| GET | `/api/iptv/favorites` | session + section(live) | Caller's favorites. |
| POST | `/api/iptv/favorites` | session + section(live) | Add a favorite. |
| DELETE | `/api/iptv/favorites/:kind/:itemId` | session + section(live) | Remove a favorite. |
| GET | `/api/iptv/history` | session + section(live) | Caller's watch history. |
| POST | `/api/iptv/history` | session + section(live) | Save a watch position (`201`). With local recommendations enabled, a qualifying VOD or episode transition can send one `watched` event for the matching TMDB title. |
| POST | `/api/iptv/stream/live/:streamId/grant` | session + section(live) + uncapped | Acquire a slot and token for MPEG-TS (`live`) or HLS (`remux`). See [tuner playback](#tuner-playback) for client and warm-up options. |
| POST | `/api/iptv/stream/catchup/:streamId/grant` | session + section(live) + uncapped | Request a catch-up window using `startUtc` and `durationMin` within the channel's archive retention. |
| GET | `/api/iptv/stream/live/:file` | stream token (`?t=`, kind `live`) | Raw MPEG-TS with sibling failover. The file must be `:streamId.ts`. |
| GET | `/api/iptv/stream/live/:streamId/remux/index.m3u8` | stream token (`?t=`, kind `remux`) | HLS manifest for the ffmpeg remux session, with sibling failover and a startup-window wait. |
| GET | `/api/iptv/stream/live/:streamId/remux/seg` | stream token (`?t=`, kind `remux`) | One remux HLS segment. |
| GET | `/api/iptv/stream/catchup/:streamId/:startUtc/:file` | stream token (`?t=`, kind `catchup`) | Xtream catch-up stream. The start time is URL-encoded and the file must be `:durationMin.ts`. |
| POST | `/api/iptv/stream/vod/:streamId/grant` | session + section(live) + uncapped | Mint a VOD stream token for progressive or HLS playback, depending on the container. |
| GET | `/api/iptv/stream/vod/:streamId/:ext` | stream token (`?t=`, kind `vod`) | Range-seekable VOD or a rewritten HLS playlist. The extension is a separate segment such as `mp4` or `m3u8`. |
| POST | `/api/iptv/stream/series/:episodeId/grant` | session + section(live) + uncapped | Mint a series-episode stream token. |
| GET | `/api/iptv/stream/series/:episodeId/:ext` | stream token (`?t=`, kind `series`) | Episode bytes or a rewritten HLS playlist. Use the extension segment from the grant. |
| GET | `/api/iptv/stream/segment` | stream token (`?u=`, kind `segment`) | Generic HLS sub-resource proxy (variant playlists / media segments) with SSRF containment on the resolved upstream URL. |

### Tuner playback

Antenna playback uses a tuner and does not need a provider account.
Viewers and recordings on the same channel share a tuner. The grant includes
`source: "tuner"`. With `client=web`, HLS uses AAC audio and blocking playlist
reloads. With `client=avplayer`, it carries broadcast AC-3 audio and announces
CEA-608 captions in the master playlist.

Send `intent=warm` to hint that the viewer may open a tuner channel next.
The request takes no playback slot, evicts nobody and returns
`{"ok":true,"warm":bool}`. A full tuner pool or a device that refuses to
tune can return [`503 tuner_busy`](#error-codes) on the grant or byte route.

### Tuner management

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/iptv/tuners` | admin | List network tuners, lineup counts, signal readings, active streams and leases. See [tuner states](#tuner-states). |
| POST | `/api/iptv/tuners` | admin | Send `{"host":"host[:port]"}`. The device must identify itself as a tuner via `discover.json`. Returns `201` with the device, `400 bad_host` or `502 tuner_unreachable` / `not_a_tuner`. |
| DELETE | `/api/iptv/tuners/:deviceId` | admin | Forget a tuner and its channels. Discovery ignores it until explicitly added by address or `HDHOMERUN_HOSTS`, which restores its channel IDs. Scheduled recordings may move to another tuner or show `tuner_removed`. Errors include `409 tuner_in_use`, `409 tuner_configured` while named by `HDHOMERUN_HOSTS` and `404 unknown_device`. |
| POST | `/api/iptv/tuners/discover` | admin | Run a discovery pass now (configured hosts, known devices, UDP broadcast when enabled) and refresh every lineup. Returns the device list plus `found` and `failed`. |
| POST | `/api/iptv/tuners/:deviceId/scan` | admin | Start a channel scan with an optional source the device offers, e.g. `{"source":"Antenna"}`. Releases idle warm and background leases first. Returns `202` with status, `409 tuner_in_use` if leases remain, or `409 scan_not_possible`. The service imports the lineup again after the scan. |
| GET | `/api/iptv/tuners/:deviceId/scan` | admin | Read `{ inProgress, possible, progress, found, source, sourceList }`. The `progress`, `found` and `source` fields may be null. |
| GET | `/api/iptv/tuners/:deviceId/lineup` | admin | Read the stored lineup and guide matches. `unmatched` counts enabled channels without a guide. `skippedProtected` counts protected channels, which the service never stores, lists or tunes. |
| POST | `/api/iptv/tuners/:deviceId/lineup` | admin | Fetch the device lineup again and return the same fields as GET. |
| PUT | `/api/iptv/tuners/:deviceId/channels/:streamId` | admin | Send `enabled` to show or hide a channel, `epgId` to set its XMLTV match, or both. Manual matches survive sync until cleared with null. Returns `{ ok, streamId, enabled?, epgId?, epgProgrammes? }`. The count stays zero until a configured feed delivers that ID. See [error codes](#error-codes). |

Each `channels` entry includes `streamId`, `guideNumber`, `name`, `videoCodec`,
`audioCodec`, `hd`, `atsc3`, `enabled`, `epgId` and `epgSource` (`manual`,
`auto` or `unmatched`). `epgMatchedBy` is null unless the match was automatic.
Automatic matches can use `number+callsign`, `number+name`,
`number+affiliation`, `callsign` or `psip`.

</details>

## /api/dvr

<details>
<summary>Schedule, play and remove recordings or set a series rule</summary>

[The gateway](../crates/gateway/src/proxy/iptv.rs) enables DVR when IPTV is available and `DVR_ENABLED` is set to `1` or `true`.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/dvr/recordings` | admin | Schedule a recording. A valid request returns `201 { recording }` even when there is a tuner conflict. Overlapping recordings of the same channel return `400 channel_overlap`. |
| GET | `/api/dvr/recordings` | session + section(live) | List all recordings. |
| GET | `/api/dvr/recordings/:id` | session + section(live) | One recording's detail. |
| DELETE | `/api/dvr/recordings/:id` | admin | Cancel a scheduled or active recording and stop any capture, or delete a finished recording and its files. |
| POST | `/api/dvr/recordings/:id/grant` | session + section(live) + uncapped | Mint a playback stream token for a completed recording. |
| PATCH | `/api/dvr/recordings/:id` | admin | Edit `pad_start_secs`, `pad_stop_secs`, `extend_secs`, `priority` (while scheduled or recording) or `protected`. |
| GET | `/api/dvr/recordings/:id/play` | stream token (`?t=`, kind `recording`) or session + section(live) + uncapped | Range-serve the recording as one resource, however many parts it was captured in. |
| GET | `/api/dvr/recordings/:id/hls/:file` | stream token (`?t=`, kind `recording`) or session + section(live) + uncapped | For antenna recordings, `index.m3u8` lists the full recording. Each `N.ts` segment is encoded on demand (H.264 + AAC, at most 720 lines). A third concurrent viewer gets `503 recording_players_busy`, including at grant time. |
| GET | `/api/dvr/recordings/:id/markers` | session + section(live) | List detected ad breaks and manually placed skip markers. |
| PUT | `/api/dvr/recordings/:id/markers` | admin | Set a span by hand, or correct one by its `id`. |
| DELETE | `/api/dvr/recordings/:id/markers/:markerId` | admin | Delete a manual mark. Removing a detected mark hides it and prevents later analysis from restoring it. |
| GET | `/api/dvr/conflicts` | session + section(live) | Return `conflicts` and `trimmed` across the future schedule, soonest first. Limited to 60 requests per minute per caller (`429` above that). See [recording fields](#recording-fields). |
| GET | `/api/dvr/rules` | session + section(live) | List series rules, each with `scheduled` and `recorded` counts. |
| POST | `/api/dvr/rules` | admin | Create a series rule and schedule what the guide shows of it. `409 rule_exists` (with `rule_id`) for the same series on the same channel scope. |
| POST | `/api/dvr/rules/preview` | admin | Preview a rule without saving it. Send the create body, a guide entry's `channel_stream_id` and `start_utc` as for `from-programme` (`404 programme_not_found` if missing), or a saved rule's `id` with overrides. See [rule fields](#rule-fields) for the two kinds of result. Limited separately to 60 requests per minute per caller. |
| POST | `/api/dvr/rules/from-programme` | admin | Create a series rule from the guide entry at `channel_stream_id` and `start_utc`. Other rule fields are optional. Returns `404 programme_not_found` when the guide entry is missing. |
| GET | `/api/dvr/rules/:id` | session + section(live) | One rule. |
| PATCH | `/api/dvr/rules/:id` | admin | Update a rule, keeping omitted fields unchanged. |
| DELETE | `/api/dvr/rules/:id` | admin | Delete a rule and the recordings it scheduled that have not started. |
| GET | `/api/dvr/rules/:id/upcoming` | session + section(live) | What the rule has scheduled or is recording, soonest first. |

### Recording fields

Send `channel_stream_id`, `channel_name`, `title`, `start_utc` and `stop_utc`
to `POST /api/dvr/recordings`. Optional fields are `priority` (−100 to 100,
default 0), `pad_start_secs` and `pad_stop_secs` (0–3600 each) and `extend_secs`
(0–10800). An antenna recording defaults to 60 seconds before and 180 seconds
after, with an extra hour for live programmes or sports identified by the
guide. A provider recording defaults to zero for all three because the extra
time occupies a connection. When capacity is short, padding and extension
yield to another programme's scheduled time.

The response also includes these fields.

| Field | Meaning |
|---|---|
| `pad_start_secs`, `pad_stop_secs`, `extend_secs`, `priority`, `protected` | As set. `protected` exempts it from keep-last-N. |
| `rule_id`, `program_key`, `sub_title`, `season`, `episode`, `original_air_date` | The rule ID is null for a one-off. Missing guide metadata is null. |
| `is_live` | Boolean. False when there is no matching guide entry. |
| `captured_secs`, `gap_secs`, `bytes` | Antenna coverage in seconds on disk (including padding), programme seconds missing and file size. Null until measured. |
| `partial` | True for a completed antenna recording missing more than two seconds of programme time. |
| `parts` | Antenna capture intervals, each with `{ part, start_utc, stop_utc, bytes }`. |
| `gaps` | Missing intervals in the antenna programme window, each with `{ start_utc, stop_utc, secs, reason }`. See [recording states](#recording-states). |
| `conflict` | `null`, or `{lost_to, lost_to_title, reason}` when it has no tuner as scheduled. |
| `record_start_utc`, `record_stop_utc`, `padding_trimmed_secs`, `padding_trimmed_by` | For a pending recording with a tuner, the planned capture window, padding lost and recording that took precedence. |

Provider retries append to the same file. Provider coverage totals stay null,
`parts` and `gaps` stay empty, and `partial` does not measure missing
time. Cancelling an episode scheduled by a rule keeps the `cancelled` row
so the rule skips that episode. Deleting the row removes that exclusion.

Each `conflicts` entry includes `recording`, `lost_to` (the winning
recording if known), `reason`, `source_group` (`provider` or `tuner:<n>`),
`tuner_count` (null for unlimited) and `airings`. A `no_tuner` conflict means
insufficient capacity. With `tuner_removed` the device is gone, `lost_to` is
null and `tuner_count` is zero. Each `trimmed` entry identifies the recording,
`trimmed_by`, `trimmed_start_secs` and `trimmed_stop_secs`.

`airings` lists up to 12 other showings of the same episode in the guide,
soonest first, using the same matching rules as series scheduling. Each has
`channel_stream_id`, `channel_name`, `start_utc`, `stop_utc`, `title`,
`sub_title`, `season`, `episode`, `is_new` and `is_repeat`.

### Rule fields

A rule needs `title` unless created from a programme. If both the rule and
guide entry have a `series_id`, their IDs must match. Otherwise the rule
matches the normalized title. Supply `channel_stream_id` unless `any_channel`
is true. The service can fill in `channel_name`. With `any_channel`, the rule
prefers the selected channel but can record from others.

Other fields are `new_only`, `keep_last` (null keeps all), `priority`,
`pad_start_secs`, `pad_stop_secs`, `extend_mode` (`auto`, `always` or `never`),
`extend_secs` and `enabled`. A new antenna rule defaults to 60 seconds of padding
before, 180 seconds after and `auto` extension. A new provider rule or a rule
without a channel defaults to zero padding and `never`.

A preview returns `airings[]`. All rows include `scheduled`, `channel_stream_id`,
`channel_name`, `title`, `sub_title`, `season`, `episode`, `start_utc`,
`stop_utc`, `is_live`, `program_key`, `extend_secs`, `would_record` and `conflict`.

- Proposed airings have `scheduled: false`, `is_new`, `is_repeat`, `airings`
  (number of showings) and `moved_to_repeat`.
- A saved rule's existing schedule also appears, with `scheduled: true`,
  `recording_id` and `status`. Those rows omit `is_new`, `is_repeat`, `airings` and
  `moved_to_repeat`.

</details>

## Antenna and recording for native clients

<details>
<summary>Handle recording states, tuner availability and errors on native clients</summary>

Check `iptvEnabled` and `dvrEnabled` in [`/api/limits`](#apihealth-apilimits).
On a claimed server, disabled routes return `404`. Control requests and
responses use JSON. Times are ISO-8601 UTC with milliseconds, for example
`2026-10-15T03:00:00.000Z`. Recording and rule fields use snake_case, tuner
fields use camelCase. Allow additional fields when decoding.

In the table below, member operations require the `live` section. Playback
grants also require an uncapped member. IPTV stream URLs require the stream
token. DVR playback accepts a recording token or an uncapped session with
live access. The player can use a valid token without a session.

- A missing session on a session route gives `401 unauthenticated`. An invalid
  token can return `401 invalid_token`.
- A non-admin calling an admin route gets
  `403 {"error":"forbidden","reason":"admin_only"}`. Section and rating
  restrictions give `403 section_blocked` or `403 rating_blocked`.

### Routes

| Purpose | Route | Who |
|---|---|---|
| Antenna channels in the channel list (`source: "tuner"`, `guide_number`, in the `Antenna` category) | `GET /api/iptv/live` | member |
| Guide for a channel / the grid | `GET /api/iptv/epg/channel/:id`, `GET /api/iptv/epg/grid` | member |
| Watch a channel | `POST /api/iptv/stream/live/:streamId/grant`, then the returned URL | uncapped member |
| Tuners, their status and who holds them | `GET /api/iptv/tuners` | admin |
| Add a tuner by address | `POST /api/iptv/tuners` `{host}` | admin |
| Remove a tuner | `DELETE /api/iptv/tuners/:deviceId` | admin |
| Look for tuners now | `POST /api/iptv/tuners/discover` | admin |
| Start a scan or check progress | `POST` / `GET /api/iptv/tuners/:deviceId/scan` | admin |
| A tuner's channels and their guide match | `GET /api/iptv/tuners/:deviceId/lineup` (`POST` re-reads the device) | admin |
| Show or hide a channel and set its guide by hand | `PUT /api/iptv/tuners/:deviceId/channels/:streamId` `{enabled}` / `{epgId}` | admin |
| List recordings or read one | `GET /api/dvr/recordings`, `GET /api/dvr/recordings/:id` | member |
| Record one programme | `POST /api/dvr/recordings` | admin |
| Change padding, priority, protection | `PATCH /api/dvr/recordings/:id` | admin |
| Cancel (scheduled or recording) or delete (finished) | `DELETE /api/dvr/recordings/:id` | admin |
| Play a finished recording | `POST /api/dvr/recordings/:id/grant`, then play the returned `url` according to `delivery`. Provider recordings use `progressive` (MPEG-TS with `Range`), antenna recordings use `hls`. | uncapped member |
| What will not record, and why | `GET /api/dvr/conflicts` | member |
| List rules, read one or see its schedule | `GET /api/dvr/rules`, `/api/dvr/rules/:id`, `/api/dvr/rules/:id/upcoming` | member |
| "Record series" from a guide entry | `POST /api/dvr/rules/from-programme` `{channel_stream_id, start_utc, ...}` | admin |
| Create / change / delete a rule | `POST /api/dvr/rules`, `PATCH` / `DELETE /api/dvr/rules/:id` | admin |
| What a rule would record | `POST /api/dvr/rules/preview` | admin |

### Recording states

| `status` | Meaning | Show |
|---|---|---|
| `scheduled` | Waiting to start. A non-null `conflict` names the reason and, when known, the winner. `padding_trimmed_secs` reports lost padding. | "Scheduled", "Tuner removed" or "Conflict" with the winner and alternatives from `/api/dvr/conflicts`. |
| `recording` | Capturing or waiting to resume. Antenna coverage updates during capture. Playback is unavailable until completion. | "Recording" or "Recording (signal interrupted)" if `gaps` is growing. |
| `completed` | Finished with media on disk. For antenna recordings, `partial` flags more than two seconds missing. Use `gap_secs` and `gaps[].reason` for details. | "Recorded", or "Recorded, N min missing" when `partial`. |
| `failed` | Capture could not start, ended without media or hit a terminal recording error. A failure can occur before the window closes. | "Failed", with `error`. |
| `missed` | The programme passed without capture starting. Possible causes include downtime, unavailable capacity (`conflict: no_tuner`, optionally `, lost to <id>`) and a removed device (`tuner removed: …`). | "Missed", with the reason when present. |
| `cancelled` | An admin cancelled it. A series rule skips that episode until the cancelled row is deleted. | "Cancelled". |

Antenna gaps can be `not_started` (late start), `interrupted` (service or host
stopped), `stall: no data for Ns`, `ffmpeg exited ...`, `handover to <id>` or
`stop`. A handover can continue capture into the next recording without a gap.
A provider capture retries with increasing delays. After eight consecutive
short-lived runs, it completes if media exists and fails otherwise.

A programme already on air can start recording now. An antenna recording may
show a first gap of `not_started`. A programme that has ended returns
`400 already_ended`.

### Tuner states

`GET /api/iptv/tuners` reports whether UDP discovery is enabled (`discover`).
Each device includes its tuner count, lineup counts (`channels`,
`enabledChannels`, `skippedProtected`, `skippedInvalid`) and current status.

| Field | Meaning | Show |
|---|---|---|
| `online: false` | The device did not answer `status.json`. Its channels stay listed while unavailable. | "Offline". |
| `scanning: true` | The service is following a scan. `GET .../scan` may return null for `progress` and `found`. | "Scanning" with a percentage when available. |
| `tuners[]` | Each device-reported tuner has a `resource` and Boolean `inUse`. `channel`, `name`, `frequency`, `signalStrength`, `signalQuality` and `symbolQuality` may be null. The device-level `inUse` counts tuners held by this service. | Show signal bars only for reported measurements. |
| `leases[]` | Each lease has `purpose`, `title`, `channel`, `sinceMs` and `idle`. A `live` lease is a viewer, `record` a recording and `preview` a guide preview that can yield to a recording. `warm` and `background` (guide collection) yield first. | Show the channel, purpose and title. |
| `streams[]` | Each connection reports `channel`, `guideNumber`, `phase` (`tuning`, `live` or `reconnecting`), `purpose`, `readers`, `bufferedMs`, `bufferedBytes`, `lockMs`, `reconnects` and `continuityErrors`. `wholeFrequency` gives Hz when receiving the full frequency. | Show tuning or reconnection progress. |
| `pictures[]` | Viewer output includes `channel`, `sourceHeight`, `height` and `reducedForCpu`, with the relevant settings in `changeWith`. | Explain reductions from broadcast resolution. |
| `warm` | Warming policy and held tuners (`max`, `spare`, `held`). | Show how many tuners are being kept ready. |
| Lineup `epgSource` | A guide match can be `auto` or `manual`. For `unmatched` channels, an admin can set `epgId` by hand. | Show a guide picker for unmatched channels. |

### Error codes

| HTTP | `error` | When | Show |
|---|---|---|---|
| 503 | `tuner_busy` | Every tuner carrying the requested channel is busy. The body includes `holders` (`purpose`, `title`, `channel`, `sinceMs`, `idle`), `devices` and `external` (true when the device reported no available tuner). | Show "All tuners are in use" with the active viewers and recordings. An admin can end idle viewing sessions. Offer a manual retry. |
| 409 | `tuner_in_use` | A scan or removal still has leases after releasing idle warm and background tuners. | "Stop watching, previewing and recording on this tuner first." |
| 409 | `tuner_configured` | Removing a device still named in `HDHOMERUN_HOSTS`. | Remove the configured host before forgetting the device. |
| 409 | `scan_not_possible` | The device says it cannot scan now. | "The tuner cannot scan right now." |
| 400 | `bad_host` | A tuner address does not match `host[:port]`. | Inline field error. |
| 502 | `tuner_unreachable`, `not_a_tuner` | The host did not respond or did not identify itself as a tuner. Read `detail` for more information. | "No tuner answered at that address." |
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
| 416 | `Content-Range: bytes */<size>` | A `Range` past the end of the recording. | Seek within the size. |
| 503 | `recording_players_busy` | Both antenna recording players are occupied. | Wait for a player to become available. |
| 503 | `segment_not_ready` | An antenna recording segment is still unavailable. | Retry the segment. |
| 429 | `rate_limited` (with `retry_after_ms`, `Retry-After`) | Too many changes, previews or conflict lookups (separate budgets). | Wait and retry once after `retry_after_ms`. |

A shortage of tuners does not reject a valid scheduling request. The scheduler
can move a recording to the same channel on another tuner. For a series rule
it can also choose a different airing. If no slot fits, the recording shows a
`conflict` and becomes `missed` if it never starts.

</details>

## /api/users, /api/users/policies, /api/users/:sub/policy

<details>
<summary>Look up users and manage viewing policies</summary>

[Directory](../crates/gateway/src/plex.rs) · [Policies](../crates/gateway/src/routes.rs)

The Plex integration supplies the roster. It requires a Plex token in the
admin's session cookie (`409 no_plex_token` without one). The two policy
routes use the gateway's own records and work without Plex.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/users` | admin + Plex token | Combine the owner, accepted users, shared-server invitees, Plex Home users, local accounts and pending invites into one roster. |
| GET | `/api/users/policies` | admin | Every stored per-user policy document. |
| PUT | `/api/users/:sub/policy` | admin | Replace one user's policy (parental rating cap, section allowlist, kid flag, family filters). |

A policy may carry `filters`, the person's family filters, with one optional
entry per category (`violence`, `sex`, `language`, `flashing`), each
`{ "action": "off" | "skip" | "mute", "minLevel": 1..3 }`. `mute` is valid
only for `language`, and the player acts on marks of level `minLevel` and
above. An absent `filters` or category is off, and the key is omitted from
the document then. A PUT without the `filters` key keeps the stored filters,
so older clients can update the policy safely. Send `null` or `{}` to clear
the filters. Filters also apply to an admin's own viewing.

</details>

## /api/policy

<details>
<summary>Read the current viewer’s policy</summary>

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/policy` | session | The caller's own policy (default-open when unset). |

</details>

## /api/plex

<details>
<summary>Resolve library links, read the server ID and check Plex remote access</summary>

[`crates/gateway/src/plex.rs`](../crates/gateway/src/plex.rs)

Library links and remote access need the caller's Plex token from a Plex
sign-in cookie. A device bearer alone returns `409 no_plex_token` after the
role check. The server ID requires only membership.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/plex/library-links` | session + Plex token | Resolve TMDB, TVDB and IMDb IDs to Plex `ratingKey` values for the "Play in Plex" overlay, cached per member. |
| GET | `/api/plex/server-id` | session | Return `serverId` from `PLEX_SERVER_ID` or null when unset. |
| GET | `/api/plex/remote-access` | admin + Plex token | Summarize the Plex server's remote access preferences. |

</details>

## /api/notifications

<details>
<summary>Configure and test Discord notifications</summary>

[`crates/gateway/src/arr/notifications.rs`](../crates/gateway/src/arr/notifications.rs)

These operations require administrator access.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/notifications/discord` | admin | Whether the Emerald Discord webhook connector exists on Sonarr/Radarr. |
| POST | `/api/notifications/discord` | admin | Create or update the Discord webhook connector on both apps, with rollback on partial failure. |
| DELETE | `/api/notifications/discord` | admin | Remove the connector from both apps. |
| POST | `/api/notifications/discord/test` | admin | Fire a test embed via Sonarr's test endpoint. |

</details>

## /api/grabs

<details>
<summary>Look up recent grabs or match one to an item</summary>

[`crates/gateway/src/arr/grabs.rs`](../crates/gateway/src/arr/grabs.rs)

Both operations return the newest events first. Set `limit` to change the
default of 20.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/grabs/recent` | admin | Household activity across all members, maximum 200 events. |
| GET | `/api/grabs/by-item` | session | Supply `app` (`sonarr` or `radarr`) and `itemId`. Returns up to 100 recent events for that item from the caller, plus legacy rows without a `sub`. The same scope applies to admins. |

</details>

## /api/suggestions

<details>
<summary>Fetch recommendations and handle unavailable services</summary>

[`crates/gateway/src/suggestions.rs`](../crates/gateway/src/suggestions.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/suggestions/:type` | session + trusted origin unless bearer-only | Get suggestions for `movie` or `tv`. With TMDB configured, `?force=trending` requests Trending in any mode. A failed library lookup returns `502 library_unavailable`. |

`USE_LOCAL_RECOMMENDER=1` selects local ranking even when the operator
also set `ALLOW_EXTERNAL_RANKING=1`. Otherwise the gateway requires TMDB
(`503 tmdb_not_configured`) and uses these rules in order.

1. A library with fewer than ten titles of the requested type gets Trending.
2. Without `ALLOW_EXTERNAL_RANKING=1`, the gateway serves filtered Trending
   without loading a saved paid key.
3. External ranking uses the provider, model and key that
   [AI settings](#apisettings) resolve for the caller. By default that is
   Anthropic with the caller's saved key. A missing key returns
   `402 api_key_required`.
4. When a spending cap is reached, the gateway makes no paid call and serves
   filtered Trending. `_diag.reason` says why: `ai_cap_reached` (with
   `capScope` `member` or `household`), `ai_price_unknown` or
   `ai_base_url_not_allowed`.

Every provider receives the same request content.

In v0.11.0, the server filters library titles, rejections, likes, dislikes
and recent suggestions locally. The provider receives only public candidates,
release years and approximate genre preferences. In v0.10.0 external ranking
could send the library and rejection lists, likes and recent titles to
Anthropic, but did not send all dislikes. TMDB and other configured lookups
are separate.

</details>

## /api/settings

<details>
<summary>Choose an AI provider, model, key and spending cap</summary>

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs),
[`crates/gateway/src/ai.rs`](../crates/gateway/src/ai.rs)

The member routes use the caller's `session.sub`. For their `PUT` and
`DELETE`, `X-EEX-Expected-Sub` must match that subject. A missing or stale
value returns `409 principal_changed`.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/settings/anthropic-key` | session | Whether a BYO Anthropic key is set, plus its masked last-4. Remains available so members can see and clear a saved key even when external ranking setup is disabled. |
| PUT | `/api/settings/anthropic-key` | session + `X-EEX-Expected-Sub` header match | Set or replace the caller's encrypted-at-rest Anthropic key. Requires `USE_LOCAL_RECOMMENDER` off and `ALLOW_EXTERNAL_RANKING=1`, returning `403 external_ranking_disabled` when setup is disabled. |
| DELETE | `/api/settings/anthropic-key` | session + `X-EEX-Expected-Sub` header match | Clear the caller's key. Works even when external ranking is disabled or local ranking is active. |
| GET | `/api/settings/ai` | session | The caller's choice, masked key, cap and 30-day spending, plus `effective` (what would be used) and `blocked` (why nothing would be, or null). |
| PUT | `/api/settings/ai` | session + `X-EEX-Expected-Sub` header match | Replace the caller's choice. `403 external_ranking_disabled` while external ranking is off, `403 own_ai_not_allowed` when the household keeps members to its own provider. A cap alone is always accepted. |
| DELETE | `/api/settings/ai` | session + `X-EEX-Expected-Sub` header match | Forget the caller's choice, cap and every saved key, the Anthropic key included. |
| POST | `/api/settings/ai/test` | session | Make one minimal call with what the caller would use. At most 60 a minute. |
| GET | `/api/settings/ai/household` | admin | The household's defaults, masked key, cap and total 30-day spending. |
| PUT | `/api/settings/ai/household` | admin | Replace the household's defaults. |
| POST | `/api/settings/ai/household/test` | admin | Make one minimal call with the household's provider and key. |

Both `PUT` bodies are whole documents. An omitted or null field returns to
its default, and an unknown one is a `400 unknown_key`.

| Field | Values |
|---|---|
| `provider` | `anthropic`, `openai_compatible` (OpenAI, OpenRouter, Ollama, LM Studio and similar), or null to use the next default: the household's, then the server's. |
| `model` | The provider's model name. Required for `openai_compatible`. |
| `baseUrl` | `openai_compatible` only, for example `https://api.openai.com/v1`. It must be a public https address, or on an origin in `allowedLocalUrls`. |
| `key` | Write only. Omit it to keep the saved key; null or `""` removes it. A saved `openai_compatible` key is dropped when `baseUrl` changes. |
| `prices` | `{ inputCentsPerMTok, outputCentsPerMTok }`, `openai_compatible` only. Anthropic's prices are built in, and OpenRouter reports its own. |
| `monthlyCapCents` | A whole number of cents over the last 30 days, or null for no cap. |
| `membersMayBringOwn` | Household only. Default true. When false, members use only the household's provider and key. |
| `allowedLocalUrls` | Household only. Up to 16 local origins, such as `http://192.168.1.20:11434`, that an `openai_compatible` address may use. |

A cap is checked against the usage log before each call. A call's cost is
known only afterwards, so the last call can end above the cap. With a cap set,
a model without known prices is not called. A local server without `prices`
counts as free, and caps do not stop it.

A test answers `200` with `{ ok: true, provider, model, latencyMs }`, where
`model` is the one that answered, or `{ ok: false, error }`. An `error` of
`call_failed` adds the provider's `message` and `status`. Tests count toward
the caps.

</details>

## /api/feedback

<details>
<summary>Record a viewer’s reaction</summary>

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

Feedback belongs to the acting member.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/feedback` | session | Caller's own like/dislike feedback. |
| POST | `/api/feedback` | session | Set a like or dislike and update the household rejection veto. Partial failures trigger a rollback. |
| DELETE | `/api/feedback/:type/:tmdbId/:signal` | session | Clear a signal and drop the household veto if no other member dissents. |

</details>

## /api/watchlist

<details>
<summary>List, add and remove saved titles</summary>

[`crates/gateway/src/routes.rs`](../crates/gateway/src/routes.rs)

The watchlist is scoped to the acting member.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/watchlist` | session | Caller's combined movie+tv watchlist, newest first. |
| PUT | `/api/watchlist/:kind/:id` | session | Add/update a watchlist entry. |
| DELETE | `/api/watchlist/:kind/:id` | session | Remove a watchlist entry. |

</details>

## /api/syncplay

<details>
<summary>Coordinate playback across devices</summary>

[`crates/gateway/src/syncplay.rs`](../crates/gateway/src/syncplay.rs)

Poll and command operations require membership in the relevant group.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/syncplay/groups` | session | List active watch-together groups. Every member sees every group and who is in it, because any member may join. |
| POST | `/api/syncplay/groups` | session | Create a group pinned to one media item. |
| POST | `/api/syncplay/groups/:id/join` | session | Join a group. |
| POST | `/api/syncplay/groups/:id/leave` | session | Leave a group. |
| GET | `/api/syncplay/groups/:id` | session, must be a group member | Poll shared transport state and renew the membership heartbeat. |
| POST | `/api/syncplay/groups/:id/command` | session, must be a group member | Drive the shared transport (play/pause/seek). |

</details>

## /api/layout

<details>
<summary>Arrange the apps’ tabs and rows, read the history and undo a change</summary>

[`crates/gateway/src/layout`](../crates/gateway/src/layout/mod.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/layout` | session | The current layout as `{ rev, doc }`. Before the first change, `rev` is 0 and `doc` is `{ "schema": 1 }`. Sends an `ETag` and answers a matching `If-None-Match` with `304`. |
| PUT | `/api/layout` | admin | Replace the whole document. The body is the document itself. Returns the new `{ rev }`. |
| GET | `/api/layout/history` | admin | The last 50 revisions, newest first, as `{ revisions: [{ rev, at, actor }] }`. `actor` is `{ kind: "member", sub, name }` or `{ kind: "agent", name }`. |
| POST | `/api/layout/revert` | admin | Send `{ rev }` to make a new revision equal to that one. Returns the new `{ rev }`. Revision 0 restores the apps' own arrangement. |

```json
{ "schema": 1,
  "tabs": [ { "id": "home", "visible": true }, { "id": "music", "visible": false } ],
  "home": { "rows": [ { "id": "continue", "visible": true, "title": "Keep watching" } ] },
  "movies": { "rows": [] }, "tv": { "rows": [] },
  "theme": { "accent": "emerald" } }
```

Only `schema` is required, plus an `id` on each tab and row. Array order is
display order. A tab or row that is not listed keeps the app's default place
after the listed ones. Apps ignore ids they do not know, and the server does
not check them against a list. Today's tabs are `home`, `movies`, `tv`,
`live`, `music`, `search`, `downloads`, `browse`, `users` and `account`.

- Ids and `theme.accent` match `^[a-z0-9._-]{1,64}$`. An id appears once per
  array, and an array holds at most 200 entries.
- A row's `title` is 1 to 60 characters on one line. Tabs have no title.
- The document is at most 64 KB. Unknown keys are refused.

Errors carry `{ error, message }`: `400 unsupported_schema`,
`400 invalid_layout`, `400 account_tab_hidden` (the `account` tab holds the
settings and always shows) and `404 revision_not_found`. `413 body_too_large`,
`400 invalid_json` and `400 invalid_rev` can come without a `message`.

</details>

## /api/usage

<details>
<summary>Read usage information</summary>

[`crates/gateway/src/usage.rs`](../crates/gateway/src/usage.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/usage/me` | session | Caller's own last-30-day AI usage summary, with `models` (calls and cost per provider and model), `capCents` and `leftCents` (null without a cap). |
| GET | `/api/usage/admin` | admin | Array of 30-day summaries for subjects with logged usage, highest `costCents` first. Same fields as `/api/usage/me`. |
| GET | `/api/usage/log` | admin | Recent raw usage events. The default `limit` is 50, maximum 200. |

</details>

## /api/agents, /api/mcp

<details>
<summary>Let a coding agent read and change the server, and review what it did</summary>

[`crates/gateway/src/agents/mod.rs`](../crates/gateway/src/agents/mod.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/agents/tokens` | admin | List agent tokens, newest first, with `status` (`active`, `expired` or `revoked`) and `changesLast24h`. Secrets are never listed. |
| POST | `/api/agents/tokens` | admin | Send `{ name, scopes, expiresInDays?, dailyChangeLimit? }`. The defaults are 90 days (maximum 365) and 50 changes (maximum 1000). The `201` response holds the secret in `token`, shown only this once. |
| DELETE | `/api/agents/tokens/:id` | admin | Revoke a token. Its next call fails. |
| GET | `/api/agents/changes` | admin | List change records, newest first, as `{ changes }`. Filter with `status`. The default `limit` is 50, maximum 200. |
| POST | `/api/agents/changes/:id/approve` | admin | Apply a pending change. `409` carries an `error` code and a `message` when it can no longer be applied, and it stays pending. |
| POST | `/api/agents/changes/:id/reject` | admin | Close a pending change without applying it. |
| POST | `/api/agents/changes/:id/undo` | admin | Revert an applied change. |
| GET | `/api/agents/activity` | admin | Read the newest log lines as `{ activity }`, one per tool call and per change. The default `limit` is 50, maximum 200. |
| POST | `/api/mcp` | agent token | Send one MCP message (JSON-RPC 2.0) and get one JSON answer. |
| GET | `/api/mcp` | public | Always `405`. The endpoint has no event stream. |

An agent sends its token as `Authorization: Bearer eexa_...`. Only
`/api/mcp` accepts it. The agent acts for the admin who created the token,
and the token stops working when they stop being an admin. Each token may
call 120 times a minute.

The endpoint speaks MCP revisions `2025-11-25`, `2025-06-18` and
`2025-03-26`. Another `MCP-Protocol-Version` gets `400` with JSON-RPC error
`-32022`, which lists them. Batches are refused.

| Tool | Scope | Arguments |
|---|---|---|
| `search_library` | `library:read` | `query`, `type` (`movie`, `show` or `episode`), `limit`, `offset` |
| `get_title` | `library:read` | `type`, `id` |
| `list_recent_activity` | `library:read` | `limit` |
| `list_live_channels` | `live:read` | `query`, `limit`, `offset` |
| `get_layout` | `layout:read` | none |
| `propose_change` | the kind's write scope | `kind`, `params` |
| `list_changes` | the kind's read or write scope | `status`, `limit` |
| `undo_change` | the kind's write scope | `id` of a change this token made |

`tools/list` leaves out the tools a token may not use. Calling one anyway is
JSON-RPC error `-32003`. The scope `live:write` can be granted, but no tool
uses it yet.

| Change kind | Scope | Applied | Effect |
|---|---|---|---|
| `suggestions.hide` | `library:write` | at once | Never suggest a title to the household. Params are `type` (`movie` or `tv`), `tmdbId` and an optional `title`. |
| `suggestions.unhide` | `library:write` | after an admin approves | Allow a hidden title again. Refused while a member dislikes it. |
| `layout.set` | `layout:write` | at once | Replace the [app layout](#apilayout). Params are `doc`, the whole document. A refusal has the layout's own error code. `before` and `after` hold `{ rev, doc }`. |

A change record holds `actor`, `createdAt`, `before`, `after` and a `status`
of `pending`, `applied`, `rejected`, `undone` or `failed`. Proposals count
toward the daily limit, whatever becomes of them, except a `layout.set` whose
document is not valid. Undoing is free. Undoing a `layout.set` is refused with
`changed_since` when the layout is no longer what the change made it.

</details>

## /api/recommender

<details>
<summary>Read funnel metrics and report clicks or visible cards</summary>

[`crates/gateway/src/recommender.rs`](../crates/gateway/src/recommender.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/recommender/metrics` | admin | Funnel metrics from impressions to adds, clicks and feedback with Wilson confidence intervals, plus Tonight metrics. Returns `503 recommender_disabled` if local ranking is off, or `502 metrics_unavailable` if the metrics request fails. |
| POST | `/api/recommender/event` | session | Report a `clicked` signal with `kind`, `tmdbId` and optional `impressionId`. |
| POST | `/api/recommender/seen` | session | Report visible cards for one impression with `kind`, `impressionId` and up to 200 `tmdbIds`. |

Both POST routes validate input even when local ranking is off. In that
case, valid requests succeed without forwarding events to the recommender.

</details>

## /api/tonight

<details>
<summary>Choose a title together</summary>

[`crates/gateway/src/tonight.rs`](../crates/gateway/src/tonight.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/tonight` | session | Owned titles for the room, subject to every viewer's rating cap. Returns `{ items, source, room, household }`. |
| POST | `/api/tonight/event` | session | Record that playback started from the row. |

The room defaults to the caller. Pass `members` as up to eight comma-separated
handles from `household`, including the caller. Only admins can see and select
other members unless `TONIGHT_SHARED_PICKER` is `1` or `true`. Omitting the
caller from a nonempty room or naming an unavailable member returns `403`.

With a readable media-core library, `source` is `recommender` for a ranked
result or `recent` when local ranking is off or fails. The fallback lists
recent additions nobody in the room has finished. Without a readable library,
the response has `source: "none"` and empty `items`.

</details>

## /api/search

<details>
<summary>Search with a phrase and handle unavailable search</summary>

[`crates/gateway/src/plain_search.rs`](../crates/gateway/src/plain_search.rs),
[`crates/gateway/src/moments.rs`](../crates/gateway/src/moments.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/search/plain` | session, rate-limited | Find titles using `{ query }`. Returns `{ scope, parsed, results }` from the local recommender. Errors include `503 plain_search_disabled`, `503 plain_search_not_ready` and `502 plain_search_unavailable`. The app then shows its title search alone. |
| POST | `/api/search/moments` | session + rating cap, rate-limited | Find a remembered line with `{ query }`. Returns up to eight movie or episode matches, best first, omitting titles the caller cannot play. Errors include `503 moments_disabled` and `502 moments_unavailable`. |

Check [`/api/limits`](#apihealth-apilimits) before offering either search.

- `plainSearchEnabled` requires `USE_LOCAL_RECOMMENDER=1` and
  `PLAIN_SEARCH_ENABLED` set to `1` or `true`. The session supplies the member
  and rating policy. Household wording such as "we", "our" or "the two of us"
  searches for active household members under their strictest cap. A title
  such as "The Last of Us" does not select the household.
- `momentsEnabled` requires `USE_MEDIA_CORE=1` and `MOMENTS_ENABLED` set to
  `1` or `true`. Each entry in `moments` has `kind`, `id`, `title`, `year`,
  `season`, `episode`, `episodeTitle`, `line`, `startSecs` and `fidelity`.
  Use `kind` and `id` for playback. `startSecs` is shortly before the line.
  Fidelity is `exact`, `close` or, when no better match exists, `guess`.

</details>

## /api/telemetry

<details>
<summary>Deliver error reports</summary>

[`crates/gateway/src/telemetry.rs`](../crates/gateway/src/telemetry.rs)

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/telemetry/tunnel` | public | Relay an envelope for the configured telemetry project, subject to size and rate limits. |
| GET | `/api/telemetry/config` | public | Distributes the Sentry/Glitchtip DSN + environment so client apps can init their own SDK. |

</details>

## /api/media

<details>
<summary>Browse, play and manage the library, subtitles, viewing history and content marks</summary>

[`crates/gateway/src/proxy/media.rs`](../crates/gateway/src/proxy/media.rs)

Start with [playback](#library-playback), or jump to the
[catalog](#library-catalog), [playlists and collections](#playlists-and-collections),
[podcasts](#podcasts), [room correction](#room-correction),
[library administration](#library-administration), [subtitles](#subtitle-availability),
[watch history](#watch-history) or [content marks](#content-marks-and-reports).

Library routes require `USE_MEDIA_CORE=1` except for the public TMDB artwork
redirect. The proxies for media, transcoding, IPTV and DVR forward only
[registered service routes](../crates/emerald-contracts/src/routes.rs) under
[each route's access policy](../crates/gateway/src/proxy/policy.rs). They
accept `HEAD` on `GET` routes. Unmatched methods and paths return `404`.
Control request bodies over 1 MiB return `413 payload_too_large`. Room
captures have a separate limit.

### Library playback

Use `POST /api/media/playback/:kind/:id` to start a movie, episode, video
or music track. For audiobooks, use the `streamUrl` from the book details.
Set `force_hls` to request buffered video even when direct play is available.
Tracks always play directly. The gateway checks member policy before issuing
a grant. Only HLS creates a transcoder session. A successful grant does not
guarantee a decodable first frame. See the
[playback check](../DEPLOY.md#playback-check).

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/media/playback/:kind/:id` | session + rating cap | Get a progressive URL with a title token or an HLS manifest with a session token, `sessionId`, `heartbeatUrl` and `stopUrl`. |
| POST | `/api/media/play/:kind/:id/grant` | session + rating cap | Ask media-core for the capability decision, including `directPlay`, `transcoderRequired`, `reason`, file details and `streamUrl`. |
| GET | `/api/media/stream/:kind/:id` | stream token (`?t=`, kind `vod`) or session + rating cap | Stream the file with range support. Video requests that advertise client capabilities can return a transcoder handoff. |
| GET | `/api/media/stream/:kind/:id/subtitles` | stream token or session + rating cap | List prepared tracks for direct playback of a movie, episode or video. |
| GET | `/api/media/stream/:kind/:id/subs/:file` | stream token or session + rating cap | Read a prepared WebVTT file. Use `:key.vtt` from the track list. |
| GET | `/api/media/chapters/:kind/:id` | session + rating cap | Read embedded chapters for a movie, episode or video. |
| GET | `/api/media/markers` | session | Get intro, recap and credits markers by `media_kind` and `media_id`. |

### Library catalog

Movie, show and episode lists accept `q`, `limit` and `offset`. The default
page size is 50, with a maximum of 200. Offsets start at zero. A listing
can include titles the caller's rating cap blocks at playback.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/movies` | session | List or search movies. |
| GET | `/api/media/movies/:id` | session | Get one movie. |
| GET | `/api/media/shows` | session | List or search shows. |
| GET | `/api/media/shows/:id` | session | Get one show. |
| GET | `/api/media/shows/:id/episodes` | session | List a show's episodes in playback order. |
| GET | `/api/media/episodes` | session | List or search episodes across shows. |
| GET | `/api/media/episodes/:id` | session | Get one episode. |
| GET | `/api/media/music/artists` | session | List artists. |
| GET | `/api/media/music/albums` | session | List albums, optionally filtered by `artist_id`. |
| GET | `/api/media/music/tracks` | session | List tracks, optionally filtered by `album_id`. |
| GET | `/api/media/audiobooks` | session | List audiobooks. |
| GET | `/api/media/audiobooks/:id` | session | Get a book's chapters, cover and direct `streamUrl`. |
| GET | `/api/media/photos` | session | List photos in timeline order. |
| GET | `/api/media/photos/:id/file` | session | Read the original photo. |
| GET | `/api/media/images/:kind/:id` | session | With media-core, serve resized WebP artwork for `album`, `audiobook`, `photo` or `tmdb`. Set `w` for width. |
| GET | `/api/media/images/tmdb/:name` | public, only without media-core | Redirect a valid TMDB JPG or PNG filename to the CDN. The optional `w` selects a size. With media-core, the preceding session rule applies. |
| GET | `/api/media/theme/show/:id` | session | Serve a show's theme as MP3. Returns `404` when absent. |
| GET | `/api/media/youtube/channels` | session + uncapped | List channels in the local YouTube library. |
| GET | `/api/media/youtube/channel-art` | session + uncapped | Read artwork by `channel` and `kind` (`poster` by default, or `fanart`). |
| GET | `/api/media/youtube/videos` | session + uncapped | List videos, optionally filtered by `channel`. |
| GET | `/api/media/youtube/videos/:id/thumb` | session + uncapped | Read a video's thumbnail. |

### Playlists and collections

Playlists are private, ordered lists of movies and episodes. Collections
are shared, unordered groups of movies and shows. Every member can open a
collection. Its creator or an admin can edit it (`can_edit`).
`scripts/import-plex-collections.sh` copies Plex collections in once.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/playlists` | session | List the caller's playlists. |
| POST | `/api/media/playlists` | session | Create a playlist with `{ name }`. |
| GET | `/api/media/playlists/:id` | session, owner | Get a playlist and its items. |
| PUT | `/api/media/playlists/:id` | session, owner | Rename a playlist with `{ name }`. |
| DELETE | `/api/media/playlists/:id` | session, owner | Delete a playlist. |
| POST | `/api/media/playlists/:id/items` | session, owner | Add `{ media_kind, media_id }` to a playlist. |
| PUT | `/api/media/playlists/:id/items` | session, owner | Reorder with `{ items }`, listing every item exactly once. |
| DELETE | `/api/media/playlists/:id/items` | session, owner | Remove an item by query parameters `media_kind` and `media_id`. |
| GET | `/api/media/collections` | session | List household collections. |
| POST | `/api/media/collections` | session | Create a collection with `{ name }`. |
| GET | `/api/media/collections/:id` | session | Get a collection and its items. |
| PUT | `/api/media/collections/:id` | creator or admin | Rename a collection with `{ name }`. |
| DELETE | `/api/media/collections/:id` | creator or admin | Delete a collection. |
| POST | `/api/media/collections/:id/items` | creator or admin | Add `{ media_kind, media_id }` to a collection. |
| DELETE | `/api/media/collections/:id/items` | creator or admin | Remove an item by query parameters `media_kind` and `media_id`. |

### Podcasts

Subscriptions are shared. Only an admin can change a legacy subscription
with no recorded owner.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/podcasts` | session | List household subscriptions and episode counts. |
| POST | `/api/media/podcasts` | session | Subscribe with `{ feed_url }`. |
| GET | `/api/media/podcasts/:id/episodes` | session | List podcast episodes. |
| POST | `/api/media/podcasts/:id/refresh` | subscriber or admin | Refresh the feed. |
| DELETE | `/api/media/podcasts/:id` | subscriber or admin | Remove the subscription. |

### Room correction

Check `roomCorrection` in [`/api/limits`](#apihealth-apilimits). Members
can read the household's measurements and profiles. Only a profile's
creator or an admin can start a verification session for it.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/room/sessions` | session | List measurement sessions. |
| POST | `/api/media/room/sessions` | session | Start with `{ name, layout, verify_profile? }`. |
| DELETE | `/api/media/room/sessions/:id` | creator or admin | Delete the measurement session and its captures. |
| GET | `/api/media/room/sessions/:id/signal.m4a` | session | Play the measurement signal. |
| POST | `/api/media/room/sessions/:id/captures` | creator or admin | Send a mono WAV recording up to 24 MiB with `seat` and `spot` query parameters. |
| POST | `/api/media/room/sessions/:id/solve` | creator or admin | Compute or verify a correction profile from accepted captures. |
| GET | `/api/media/room/profiles` | session | List profiles. |
| DELETE | `/api/media/room/profiles/:id` | creator or admin | Delete a profile. |

### Library administration

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/api/media/scan` | admin | Start a library scan. Returns `202` with a job ID or `409` when already running. |
| GET | `/api/media/scan/status` | admin | Read current or last scan status. |
| POST | `/api/media/refresh/:kind/:id` | admin | Refresh metadata for a `movie` or `show`. |
| GET | `/api/media/match/:kind/:id/candidates` | admin | Find alternative TMDB matches for a movie or show. Optional filters are `q` and `year`. |
| POST | `/api/media/match/:kind/:id` | admin | Set a movie or show's match with `{ tmdb_id }`. |
| GET | `/api/media/duplicates` | admin | Review duplicate files. |
| GET | `/api/media/language-checks` | admin | Review files flagged by language checks. |
| GET | `/api/media/second-reading` | admin | Read open match proposals and counts by type. |
| GET | `/api/media/moments` | admin | Check subtitle indexing progress. Members search via [`/api/search/moments`](#apisearch). |
| PUT | `/api/media/markers` | admin | Add or update an intro, recap or credits marker. |
| DELETE | `/api/media/markers` | admin | Remove a marker using `media_kind`, `media_id` and `marker_type`. |
| GET | `/api/media/markers/coverage` | admin | Check detection progress and marker counts by source. |

### Playback recovery

A grant with `videoCopied: true` uses the source video in HLS. In v0.11.0,
the web player tries one automatic conversion on a decode error during
active, visible playback. It asks the server to stop the failed session
and requests a new grant at the last title position with
`start_secs`, `force_hls: true` and `force_reencode: true` for a fresh
H.264/AAC encode. Recovery stays manual during review, while paused or
hidden, at the "Still watching?" prompt or if stopping the session times out.
Version 0.10.0 offered manual recovery only. Plain `force_hls` still allows
a video copy. Paired devices on one account have separate sessions.

A `504` with `transcode_planning_timeout` means planning ran out of time.
A `415` with `dolby_vision_unsupported` means the server cannot perform
the required conversion. Retrying that same conversion will not help.

### Subtitle availability

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/subtitles/status` | session | Check the transcription job. |
| GET | `/api/media/subtitles/coverage` | admin | Check library subtitle preparation coverage. |
| GET | `/api/media/subtitles/schedule` | admin | Read the effective nightly schedule. |
| PUT | `/api/media/subtitles/schedule` | admin | Update the nightly schedule. |
| GET | `/api/media/subtitles/:kind/:id` | session + rating cap | List saved subtitles for a movie or episode. |
| GET | `/api/media/subtitles/:kind/:id/file` | session + rating cap | Read a saved subtitle by `language` and `source`. |
| POST | `/api/media/subtitles/:kind/:id/download` | admin | Download a movie or episode subtitle from OpenSubtitles. |
| POST | `/api/media/subtitles/:kind/:id/transcribe` | admin | Start transcription for a movie or episode. |
| POST | `/api/media/subtitles/:kind/:id/prepare-picture` | session + rating cap | Request on-demand OCR for a movie, episode or video. |

A grant's optional `pictureSubtitleCount` counts the image-based tracks in
the file. Compare with the number of offered `ocr` tracks. A gap indicates
unavailable picture subtitles. Only show a running job when `pending` is
true. See [nightly preparation](../DEPLOY.md#nightly-subtitle-preparation).

For direct play, fetch `subtitlesUrl` under `/api/media/stream/:kind/:id`.
For HLS, use the [session's subtitle list](#apitranscode). Both return
`{ subtitles, pending }`. A true `pending` means more tracks are being read.
Each `subs/:key.vtt` URL uses the same authorization as the corresponding
video. A missing or unreachable worker can give direct play an empty list
with `pending: false`.

In v0.11.0, admins can read and update the nightly schedule with
`GET` and `PUT` on `/api/media/subtitles/schedule`. Version 0.10.0 lacks
live schedule editing. `GET` reads the effective schedule. `PUT` persists
changes in `media.db`. The scheduler checks for changes within 60 seconds
when idle and lets any active file finish. Send up to 4 KiB of JSON with
`{"mode":"off"}`, `{"mode":"inherit"}` (uses `MEDIA_SUBTITLE_WINDOW`, off by
default) or `{"mode":"window","window":"HH:MM-HH:MM"}`. Invalid schedule
values return `400`.

Both routes return JSON such as
`{"mode":"window","window":"23:17-06:01","timezone":"UTC+00:00","available":true}`,
where `window` is the effective `HH:MM-HH:MM` string or `null`, `timezone` is
the server UTC offset, and `available` reports whether a transcoder is
configured. Worker count, cache cap, and `TZ` remain manual startup settings.

In v0.11.0, send `Content-Type: application/json` and `{}` to
`POST /api/media/subtitles/:kind/:id/prepare-picture` (1 KiB maximum).
A stream token alone cannot request OCR. The caller must own an active
session for the file or have polled its direct-play subtitles within the
last 150 seconds. Preparation reads the primary eligible picture tracks,
respects the server's explicit `off` setting and load or cooldown limits,
and may take several minutes.

A new or running job returns `202 {"pending":true}`. When ready,
`200 {"pending":false}` means the client can recheck `subtitlesUrl`.
Invalid JSON, nonempty objects and an incorrect content type return `400`.
Other responses include `404` for a missing source, `409 picture_read_disabled`
or `409 playback_inactive`, `429 picture_read_busy`,
`422 picture_read_unavailable` and `503 picture_read_worker_unavailable`
for an absent, unreachable or misbehaving worker.

### Watch history

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/watch` | session | List the caller's watch state, newest first. |
| POST | `/api/media/watch` | session | Save `media_kind`, `media_id` and `position_secs`, optionally with `duration_secs` and `completed`. Only a committed sample can emit a watched signal. |
| DELETE | `/api/media/watch` | session | Clear the caller's history, progress ordering, content reports and Plex watch import marker. Account deletion also uses this operation. |
| GET | `/api/media/watch/next-up` | session | Get up to 40 next unwatched episodes, one per eligible show. |
| POST | `/api/media/watch/bulk` | session | Send `{ show_id, season?, completed }` to mark a season or a whole show watched or unwatched. Whole-show updates exclude specials. |
| DELETE | `/api/media/watch/:kind/:id` | session | Forget one title. |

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

Next Up looks back 112 days. A show's latest watch row must be complete,
with no episode in progress. The next episode must be on a different file
from the one just watched. Specials are skipped unless the latest episode
was itself a special.

### Content marks and reports

Family filters skip or mute during playback and leave the file unchanged.
Media-core stores the marks. Some scenes may go undetected.

An admin must approve detected violence, sex and flashing marks in the web
app (`#/review`) before a player receives them. Media-core's `AUTO_CATEGORIES`
applies only language marks automatically. The target for widening automatic
approval is to catch 98% of strong moments with fewer than two wrong cuts
per film.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/media/content-marks/:kind/:id` | session + rating cap | Get `{ analysis, items }` with approved marks in start order. `analysis.checked` lists only automatically applied or signed-off categories. |
| PUT | `/api/media/content-marks` | admin | Store the analyzer's document in one transaction, replacing unreviewed detections and clearing category sign-offs. Returns `{ ok, replaced }` with the number stored. |
| POST | `/api/media/content-marks/manual` | admin | Add a hand-placed mark. Returns `{ ok, id }`. |
| GET | `/api/media/content-marks/review` | admin | Get `{ auto, films }` with suggested, approved and rejected counts, raw `checked`, `reviewed` and `analyzed_at`. Titles needing review come first. Filter with `media_kind`. |
| GET | `/api/media/content-marks/review/:kind/:id` | admin | Get `{ title, auto, analysis, items }` with every mark's `status`, `detector` and `note`, plus the raw `checked` and `reviewed` in `analysis`. |
| PUT | `/api/media/content-marks/:id` | admin | Approve, reject or adjust a mark with at least one of `status`, `start_ms`, `end_ms` and `level`. Returns `{ ok, mark }`. |
| POST | `/api/media/content-marks/reviewed` | admin | Sign off with `{ media_kind, media_id, categories }`. Returns `{ ok, reviewed }`, `409` for outstanding suggestions or `400` for a category the analyzer did not check. |
| DELETE | `/api/media/content-marks/:id` | admin | Remove one mark. |
| POST | `/api/media/content-reports` | session | Report `missed` or `wrong_cut` at `position_ms`. The limit is 200 reports per member per title. |
| GET | `/api/media/content-reports` | admin | With `media_kind` and `media_id`, get `{ missed, wrong_cut, items }` with up to 500 recent reports. Without `media_id`, get `{ films }` with counts per reported title. |

A mark has `category`, `level` (1 mild to 3 strong), `start_ms`, `end_ms` and
`action` (`skip` or `mute`, with `mute` only for `language`). The span must
satisfy `0 <= start_ms < end_ms` and end within 48 hours. Manual marks and
analysis documents identify a `movie` or `episode` by `media_kind` and `media_id`.

An analysis document also includes `analyzer_version`, `duration_ms`,
`checked` (distinct categories examined) and up to 20,000 `marks` in those
categories. `analysis_secs` is optional. `by_ear` defaults to false and means
the analyzer found swearing by listening without subtitles. Each mark may
carry `confidence` (0 to 1), `detector` and `note`. The public gateway accepts
at most 1 MiB, even though media-core's own document limit is 8 MiB.

Detected marks can be `suggested`, `approved` or `rejected`. Manual marks stay
`approved` until deleted. A new analysis keeps manual marks and detections an
admin reviewed or adjusted. It drops a new detection when a retained detection
in the same category covers at least half the new span. Returning a detection
to `suggested` undoes the decision and that category's sign-off.

The player reads `analysis: null` for an unchecked title. If the known file
duration differs from the analyzed duration by more than five seconds, the
player receives `{ analysis: null, items: [] }` to avoid applying marks to a
different cut. The player lookup can also return an empty result for an
unknown title. Under a rating cap, an unresolved title is blocked first.

Non-admins get `403` on admin routes. Invalid spans or report fields return
`400`. Submitting an analysis, manual mark, sign-off or report for a missing
title returns `404`, as does opening its admin review. Clearing watch history
also erases the member's reports.

### What a player needs for family filters

Use the web player's [cut plan and age presets](../src/lib/familyFilters.ts)
and [playback behavior](../src/components/media/cutPlayback.ts) as the
reference. Other clients must produce the same cuts for the same inputs.
See the [test cases](../src/lib/familyFilters.test.ts).

1. **Settings.** Read `filters` from `GET /api/policy`, for admins too. With
   no category on, do nothing further and show nothing.
2. **Marks.** `GET /api/media/content-marks/:kind/:id` once per movie or episode.
   Never hold playback for it. Use `analysis.checked` for the notice. The
   response includes only approved marks and omits their status.
3. **Cut plan.** Keep enabled categories with `level >= minLevel`. Apply the
   member's chosen action. Clamp to zero and, when known, the title's length.
   Merge same-action cuts that overlap or are less than 1500 ms apart. Drop
   skips shorter than 200 ms **before** subtracting skips from mutes. Then
   drop any remaining mute spans shorter than 200 ms.
4. **Playback.** Start a skip 40 ms early and seek to its end, including when
   the viewer seeks into it. Treat the final 10 ms as past the cut. If the
   skip ends within 1500 ms of the title's end, finish playback. Allow two
   seek attempts total per encounter. Never retry during a seek or after a
   playback handoff. Start a mute 60 ms early, change only the mute state
   and yield to the viewer's own mute or unmute. Scale both leads with speed.
5. **Reports.** "Missed one" and "Should not have cut" send `missed` and
   `wrong_cut` with the position where the viewer opened the menu. For
   `wrong_cut`, include the first category of the last applied cut if known.

Show a notice before playback when at least one category is enabled.

| State | Text |
|---|---|
| Cuts planned | `Will skip 2 violent moments (1 min 5 s) and mute language 3 times. A help, not a guarantee.` |
| Nothing found | `Nothing found to skip or mute. A help, not a guarantee.` |
| Some filtered categories not in `checked` | Either text above with `Not checked for swearing.` before the last sentence |
| No filtered category in `checked`, no cuts | `Not checked for violence and sex. Nothing will be skipped.` |
| `checked` empty or no analysis, no cuts | `This film has not been checked. Nothing will be skipped.` |
| `analysis.by_ear`, and swearing is filtered and checked | The first two texts, with `Swearing was found by listening, so expect some misses.` before the last sentence |
| Marks failed to load | `Family filters could not be loaded. Nothing will be skipped.` |

In member settings, let an admin choose off or skip per category, or mute
for language. Levels are mild and above, moderate and above, or strong only.
Age presets (`AGE_PRESETS`) fill these settings for editing. Only the
resulting settings are stored.

| Age | `violence` | `sex` | `language` |
|---|---|---|---|
| Under 8 | skip, 1 | skip, 1 | mute, 1 |
| 8 to 12 | skip, 3 | skip, 1 | mute, 3 |
| 13 to 16 | skip, 3 | skip, 3 | off |
| 17 and over | off | off | off |

`flashing` is separate from age and is kept when a starting point is applied.

</details>

## /api/transcode

<details>
<summary>Use a playback grant, fetch HLS assets, seek, send a heartbeat and stop</summary>

[`crates/gateway/src/proxy/transcode.rs`](../crates/gateway/src/proxy/transcode.rs)

With `USE_MEDIA_CORE=1`, use the URLs from the
[playback grant](#library-playback).
A player can use the `?t=` stream token (kind `remux`) bound to a session.
A signed-in owner or admin can also access that session. The gateway
forwards the caller's identity and adds the stream token to relative HLS
references, including initialization maps. The session list requires sign-in.
Grant creation, warm-up and language checks remain internal service operations.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/transcode/sessions` | session | List the caller's sessions with media IDs and positions, plus total `active` and `active_cpu` counts. Admins see full details for all sessions. |
| GET | `/api/transcode/session/:sid/index.m3u8` | stream token or session (owner or admin) | Read the HLS media playlist. |
| GET | `/api/transcode/session/:sid/:segment` | stream token or session (owner or admin) | Read an asset named by the grant or playlist, including a segment, initialization file or additional playlist. |
| GET | `/api/transcode/session/:sid/subtitles` | stream token or session (owner or admin) | List prepared tracks and whether more are pending. |
| GET | `/api/transcode/session/:sid/subs/:file` | stream token or session (owner or admin) | Fetch a WebVTT track using `:key.vtt` from the list. |
| POST | `/api/transcode/session/:sid/heartbeat` | stream token or session (owner or admin) | Keep a session alive. An expired or unknown session returns `404`. |
| POST | `/api/transcode/session/:sid/seek` | stream token or session (owner or admin) | Seek with `?to=` in whole seconds. Returns `503 seek_respawn_failed` if the worker cannot restart, `404` if the session is gone. |
| POST | `/api/transcode/session/:sid/stop` | stream token or session (owner or admin) | Post to `stopUrl` when closing the player. The owner releases one playback grant. An admin stopping another member's session ends it. An already closed session returns `200`. |

</details>

## SPA fallback

[The gateway](../crates/gateway/src/app.rs) applies this fallback when SPA
serving is enabled, including before the first owner claims the server.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET, HEAD | `*` (paths outside the `/api` prefix) | public | Serve the built SPA from `./dist`. Unknown page paths return `index.html` for deep links. |

After claim, unknown API paths and unsupported methods return a JSON `404`.
Before claim, the [ownership check](#reading-the-access-column) returns
`503 server_unclaimed` for other API paths and allows the setup shell.
