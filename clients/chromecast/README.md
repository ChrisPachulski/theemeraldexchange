# Chromecast (Cast Web Receiver)

A custom Cast Application Framework (CAF) receiver page that plays the server's HLS and direct-play
streams, and the web sender module that drives it.

```
receiver/index.html        the page a Cast device loads (<cast-media-player> + Google's SDK)
receiver/receiver.js       wiring: hands window.cast to the logic
receiver/receiver-core.js  all logic, framework passed in as an argument (unit-tested with a mock)
sender/castSender.ts       self-contained web sender module (not yet imported by src/)
```

`scripts/build-clients.sh` collects the receiver into `clients/build/chromecast-receiver/` and a
`.tar.gz`. There is nothing to compile: host the four files over https.

## How playback is authorized in this codebase, and what the receiver does about it

Read from `crates/gateway/src/proxy/media.rs`, `proxy/transcode.rs`, `media_token.rs`,
`crates/auth/src/csrf.rs` and `src/lib/api/media.ts`:

- A title is played through a **grant**: `POST /api/media/playback/:kind/:id` with the client's
  capabilities, authenticated by the session cookie **or** a device-token `Authorization: Bearer`.
- The grant returns `{ delivery: 'progressive' | 'hls', url, durationSecs, heartbeatUrl, stopUrl,
  subtitle }`. Every URL carries a `?t=` **stream token** bound to that one file (`media:<kind>:<id>`) or
  that one transcoder session (`media:session:<sid>`), valid for `MEDIA_STREAM_TOKEN_TTL_SECS` (default 6 h).
- The gateway rewrites HLS manifests so that every variant, init map and segment URI carries the token.
  **Segment requests therefore need no header**; the token in the URL is the authorization.
- An HLS session starts at the resume offset on the server (`start_secs`), so its timeline begins at 0.
  It must be heartbeated (`POST heartbeatUrl`, 10 s) or the transcoder reaps it, and stopped
  (`POST stopUrl`) to free the slot.
- Live TV: `POST /api/iptv/stream/live/:id/grant?client=avplayer` returns an HLS remux. The raw
  `mpegts` delivery has no Cast player and is refused.

So the receiver supports two ways to get a grant, selected by the LOAD request's `customData`:

| | Grant mode (default for the web client) | Bearer mode |
|---|---|---|
| `customData` | `{ serverUrl, grant, item?, startSecs?, prefs? }` | `{ serverUrl, bearer, item: { kind, id }, startSecs?, prefs? }` |
| Who calls the grant endpoint | the sender, with the caps the receiver reported | the receiver, `Authorization: Bearer <device token>` |
| What reaches the Cast device | token-bound URLs for one title, expiring | a long-lived device token |
| Watch progress | sender saves it from media status (`progressFromStatus`) | receiver saves it (`POST /api/media/watch`, 10 s) |
| For | the browser, which has a cookie and no Bearer | native senders that hold a device token |

The Bearer is attached by the `manifestRequestHandler` / `segmentRequestHandler` /
`captionsRequestHandler` hooks **only to the configured server's origin**, and by default only to URLs
without a `t=` token (the session-gated routes, such as chapters). Token-bearing segment URLs are left
alone on purpose: they are already authorized, and an `Authorization` header turns every cross-origin
segment GET into a preflighted request. `customData.attachBearerToSegments: true` sends it on every
request to the server anyway. A grant whose URLs point at any other origin is refused
(`grant_foreign_origin`).

Recommendation for bearer mode: do not hand the Cast device the phone's own token. Pair the receiver as
its own device through the existing link flow (`/api/auth/device/link/start` on the receiver, approval
from the signed-in sender, `/poll`), so it shows up in Devices and can be revoked. That flow is not
implemented here.

### Capabilities

`castCaps()` builds the grant's capability body from `CastReceiverContext.canDisplayType()`: H.264 always;
HEVC (and `hls_fmp4_hevc`) only when both Main and Main 10 are confirmed; `max_height` 2160 / 1080 / 720;
`hdr` only with HEVC and `is_hdr_supported`; `eac3` / `ac3` when the device reports them; AAC limited to
stereo; `alt_audio: true` so the transcoder emits a master playlist with one rendition per audio track;
`dolby_vision` never. In grant mode the sender asks for these over the custom namespace first.

### Audio tracks and subtitles

- **Audio**: HLS alternate-audio renditions are exposed by the player through `AudioTracksManager`. A
  preferred language (`prefs.audioLanguage`) is applied after `PLAYER_LOAD_COMPLETE`.
- **Subtitles**: the grant's sidecar WebVTT is added to the LOAD as a `TEXT` track (id 9001,
  `text/vtt`), active when it is a forced track or `prefs.subtitles` is true. In-manifest text tracks go
  through `TextTracksManager`; `prefs.subtitleLanguage` selects one.
- Switching is the standard media command (`EDIT_TRACKS_INFO`), enabled with `Command.EDIT_TRACKS`:
  the sender calls `setActiveTracks([ids])` with ids from the receiver's `tracks` message.

### Custom namespace `urn:x-cast:emerald.exchange` (JSON)

| Direction | Message |
|---|---|
| sender to receiver | `{ type: 'caps?' }`, `{ type: 'tracks?' }` |
| receiver to sender | `{ type: 'caps', caps }`, `{ type: 'tracks', audio, text, activeAudio, activeText }`, `{ type: 'error', code }`, `{ type: 'session_lost' }` |

Error codes: `no_custom_data`, `bad_server_url`, `bad_bearer`, `bad_item`, `bad_grant`,
`nothing_to_play`, `unsupported_delivery`, `grant_foreign_origin`, `server_unreachable`, `unauthorized`,
`forbidden`, `not_found`, `grant_failed`.

The media object the receiver reports in status keeps only `{ serverUrl, item, delivery, startSecs }` in
`customData`: status is broadcast to every sender connected to the device, so the Bearer and the grant
are removed. The content URL itself (with its stream token) is still part of the standard media status.

## Hosting: the receiver's origin matters

The Cast device loads the receiver page itself, so the URL must be https and reachable from the device.
The player fetches manifests and segments with XHR, which is subject to CORS, and the gateway only answers
CORS for origins in `ALLOWED_ORIGINS` (`crates/gateway/src/app.rs`). Two ways to satisfy that:

1. **Serve the receiver from the server's own origin** (recommended): copy
   `clients/build/chromecast-receiver/` into the SPA directory the gateway serves, e.g. `dist/cast/`, and
   register `https://<server>/cast/index.html`. Same origin: no CORS, no configuration.
2. Host it elsewhere and add that origin to `ALLOWED_ORIGINS`.

With neither, the grant call and every manifest request fail, and the receiver reports
`server_unreachable`.

## Web sender hook (what to add to the web client)

Nothing under `src/` was edited. To wire it in:

1. Copy or import `clients/chromecast/sender/castSender.ts` (e.g. as `src/lib/cast/castSender.ts`).
2. Configuration: `VITE_CAST_APP_ID` (the id Google issues, 8 hex characters). No id, no Cast button.
3. On app start, where Cast should be offered:
   ```ts
   if (import.meta.env.VITE_CAST_APP_ID && (await loadCastSdk())) initCast(import.meta.env.VITE_CAST_APP_ID)
   ```
   and render Google's `<google-cast-launcher>` element in the player chrome
   (`src/components/media/MediaControls.tsx`).
4. In `src/components/media/MediaPlayer.tsx`, when a Cast session is active, start the title on the
   device instead of locally:
   ```ts
   const { grant } = await castTitle({
     serverUrl: new URL(apiUrl('/')).origin,
     item: { kind, id },
     metadata: { title, imageUrl },
     startSecs: startPositionSecs,
     prefs: { subtitles: subtitlesOn, audioLanguage },
     // the same call the local player makes, with the receiver's caps instead of the browser's
     mintGrant: (caps, start) => mediaApi.playback(kind, id, caps, start),
   })
   ```
5. Progress: on the SDK's `RemotePlayerController` time updates, call
   `mediaApi.saveWatch({ kind, id, ...progressFromStatus({ delivery: grant.delivery, startSecs,
   currentTime, grantDurationSecs: grant.durationSecs }) })` on the same 10 s cadence the local player uses.
6. `onReceiverMessage(session, …)`: fill the Audio / Subtitles menus from `tracks`; on `session_lost`
   or `error`, show the same re-grant-able error the local player shows.

The sender must **not** start its own heartbeat or stop for a cast grant: the receiver owns the
transcoder session once it has loaded it.

## Needed from the owner

- A **Google Cast SDK Developer Console** account (one-time registration fee) to register the receiver
  URL as a *Custom Receiver* and obtain the application id.
- The serial number of each Chromecast used for testing, registered in the console, until the receiver is
  published.
- The decision where the receiver is hosted (see above).

## Verified here / not verified

- Verified: `npx vitest run tests/contracts/clients-chromecast.test.ts` (52 tests): customData
  validation, capability mapping, the grant request (URL, Bearer, body, no cookie), HLS segment-format
  detection, Bearer scoping, LOAD rewriting for HLS/fMP4/TS/direct play, sidecar subtitle track, heartbeat
  and stop lifecycle, a second LOAD replacing the first, progress math, sender/receiver round trip.
- Verified: `node clients/test/verify-packages.mjs --cast clients/chromecast/receiver`: the page loads in
  headless Chromium, requests the official SDK URL (answered by a stub), starts the receiver context and
  rewrites a LOAD in the page.
- **Not verified**: anything on a Cast device or against Google's real SDK. In particular: which HLS
  player the SDK uses (Google's migration page says Shaka became the default for HLS on 2026-05-18 and
  that `useShakaForHls` can opt out; untested which one this server's playlists need), fMP4 + HEVC,
  E-AC-3 passthrough, 4K/HDR, alternate-audio switching, the sidecar WebVTT, memory behaviour on older
  Chromecasts, and the request handlers' exact `requestInfo` shape under Shaka.

## Sources

- Custom Web Receiver, core features (message interceptors, `PlaybackConfig`): <https://developers.google.com/cast/docs/web_receiver/core_features>
- `cast.framework.PlaybackConfig` (`manifestRequestHandler`, `segmentRequestHandler`): <https://developers.google.com/cast/docs/reference/web_receiver/cast.framework.PlaybackConfig>
- Web Receiver streaming protocols (HLS, segment formats): <https://developers.google.com/cast/docs/mpl/streaming_protocols>
- HLS on Shaka Player migration: <https://developers.google.com/cast/docs/web_receiver/shaka_migration>
- Registration (Cast Developer Console): <https://developers.google.com/cast/docs/registration>

The first four were read as web-search excerpts; the registration URL and the fee are cited from memory.
