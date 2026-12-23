# Chromecast

Casting has two halves:

```
receiver/index.html        the page a Cast device loads (<cast-media-player> + Google's SDK)
receiver/receiver.js       wiring: hands window.cast to the logic
receiver/receiver-core.js  all logic, framework passed in as an argument
../../src/lib/cast/        the sender, part of the web client:
  castConfig.ts              is casting configured?
  castSender.ts              the protocol: Google's sender SDK, the LOAD request, messages
  castController.ts          what is casting: progress, seeking, next episode, errors, reload
../../src/components/cast/  the Cast button, the "now casting" panel and bar
```

Casting is off until the web client is given a Cast application id. Off means off: no Cast button, no
script from Google, no request, no receiver page.

## Owner steps

You need a web client on a public **https** address (Chrome refuses to cast from anything else, and the
Cast device fetches everything itself), a Google account, and a Chromecast on the same network as the
computer you cast from.

1. **Work out the receiver's address.** The web client publishes the receiver page itself, at `/cast/`:

   `https://<the address you open the web client at>/cast/index.html`

   With a split setup (site on one host, API on another) use the **site's** address. It does not have to
   answer yet.
2. **Register it.** Sign in at <https://cast.google.com/publish> and pay the one-time registration fee if
   asked. *Add new application*, *Custom Receiver*, any name, and the address from step 1 as the *Receiver
   Application URL*. Copy the **Application ID** (8 characters, digits and A to F).
3. **Register the Chromecast.** On the same site, *Add new device*, and enter its serial number (printed on
   the device or its box). Wait until it is listed as *Ready For Testing* (about 15 minutes), then unplug
   the Chromecast and plug it back in. Without this only a *published* receiver runs. Do it for each
   Chromecast, or publish the application later to cover all of them.
4. **Give the id to the web client** and rebuild it:
   - Netlify: Site settings, Environment variables, `VITE_CAST_APP_ID` = the id. Trigger a deploy.
   - Self-hosted image: `docker build --build-arg BUNDLE_SPA=on --build-arg VITE_CAST_APP_ID=<id> .`
     (the published image is built without an id).
   - Any other build: `VITE_CAST_APP_ID=<id> npm run build:spa`.
5. **Check the page.** `https://<address>/cast/index.html` must show a dark page with the logo's background,
   not the web client. The web client here means the build ran without the id.
6. **Cast.** Open the web client in Chrome or Edge, play a film, and press the Cast button at the top right
   of the player. Then follow the Chromecast steps in [DEVICE-DAY.md](../DEVICE-DAY.md).

To turn casting off again, remove the variable and rebuild.

**Without a rebuild:** the id is also read at runtime from `window.__EXCHANGE_CONFIG__.castAppId`, which
wins over the built-in one (the same object as the telemetry DSN, `src/lib/telemetry.ts`). A host that
already edits `index.html` can add `<script>window.__EXCHANGE_CONFIG__ = { castAppId: "<id>" }</script>`
before the app's script and copy `receiver/` to `cast/` next to it. No server route sets it today.

With an id configured, Chrome loads `cast_sender.js` from `www.gstatic.com` when a player first opens.
That tells Google the visitor's address, which your privacy policy may need to say.

## What a person sees

- A Cast button in the header of the film/episode player and of the live player, once Chrome has found a
  device. Never in TV mode, for music, catch-up or recordings.
- Picking a device closes the player and opens a panel: "Playing on Living Room TV", play/pause, skip,
  seek, previous/next episode, audio and subtitles, volume, Stop casting; for a channel, Change channel.
- Closing the panel leaves a bar at the bottom while browsing. A title or channel picked now plays on the TV.
- Stop casting plays on in the browser from the same point. If the TV drops the connection, the bar offers
  "Play here".
- The page can be reloaded; another tab shows the same cast. The next episode follows by itself, with the
  player's autoplay setting and its "still watching" limit of three.
- One page of the web client has to stay open for that: it saves the resume point, starts the next episode
  and replaces an expired stream. With every page closed the TV plays the current title to its end.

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
  (`POST stopUrl`) to free the slot. It grows while it is encoded, so a seek before its start or past what
  exists needs a new grant; the sender asks the receiver how far it has got (`edge?`).
- Live TV: `POST /api/iptv/stream/live/:id/grant?client=avplayer` returns an HLS remux. The raw
  `mpegts` delivery has no Cast player and is refused.

So the receiver supports two ways to get a grant, selected by the LOAD request's `customData`:

| | Grant mode (the web client, always) | Bearer mode |
|---|---|---|
| `customData` | `{ serverUrl, grant, item?, startSecs?, prefs? }` | `{ serverUrl, bearer, item: { kind, id }, startSecs?, prefs? }` |
| Who calls the grant endpoint | the sender, with the caps the receiver reported | the receiver, `Authorization: Bearer <device token>` |
| What reaches the Cast device | token-bound URLs for one title, expiring | a long-lived device token |
| Watch progress | sender saves it (`castController.ts`) | receiver saves it (`POST /api/media/watch`, 10 s) |
| For | the browser, whose cookie never leaves it | native senders that hold a device token |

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
| sender to receiver | `{ type: 'caps?' }`, `{ type: 'tracks?' }`, `{ type: 'edge?' }` |
| receiver to sender | `{ type: 'caps', caps }`, `{ type: 'tracks', audio, text, activeAudio, activeText }`, `{ type: 'edge', secs }`, `{ type: 'error', code }`, `{ type: 'session_lost' }` |

Error codes: `no_custom_data`, `bad_server_url`, `bad_bearer`, `bad_item`, `bad_grant`,
`nothing_to_play`, `unsupported_delivery`, `grant_foreign_origin`, `server_unreachable`, `unauthorized`,
`forbidden`, `not_found`, `grant_failed`.

### Who gets to see what

- **The receiver** gets the grant's own fields and nothing else (`grantForReceiver`): URLs with a stream
  token for one title, expiring. No cookie, no Bearer, no member id; an IPTV grant's `sessionId` spells out
  the member, so it stays in the browser.
- **Other senders** on the network read the device's media status. The receiver reports only
  `{ serverUrl, item, delivery, startSecs, durationSecs }` in `customData` and takes the stream URLs out of
  the status (`withoutStreamUrls`), because they carry the token.
- **The browser** remembers what it is casting in `localStorage` (`eex.cast`: the member, the title, its
  episodes, the start offset; no URL, no token) to survive a reload. Another member signing in on the same
  browser does not inherit it. Signing out leaves the TV playing and disconnects the browser.

## Hosting: which origins work

The receiver's origin is wherever its page was loaded from. The player fetches playlists, segments and
subtitles by script from there, so the API must answer CORS for that origin. Read from
`crates/gateway/src/app.rs` (`cors`) and `crates/auth/src/csrf.rs`, and asked of the real gateway by
`clients/test/cast-origin.ts`, which loads the receiver page in Chromium from each place and gives it only
a grant that a cookie session minted:

| Receiver page on | Playlists, segments, subtitles, live, by `?t=` alone | Heartbeat and stop |
|---|---|---|
| the API's own origin (one-host setup) | 200: same origin, no CORS needed | 200 |
| an origin in `ALLOWED_ORIGINS` (the site of a split setup) | 200, `Access-Control-Allow-Origin` is that site | 200 |
| any other origin | the server answers, the browser withholds it ("blocked") | they reach the transcoder, the answer is withheld |

In the first two an expired token, or one for another title, gets 401, and the token opens nothing else
(`/api/me` is 401). The grant itself is made by the browser, not the receiver: 200 with the session cookie
from the API's origin or an allow-listed one, 403 from elsewhere, 401 without a session.

So hosting the receiver with the web client needs **no server change and no configuration** in either
setup. Hosting it anywhere else needs that origin in `ALLOWED_ORIGINS`, which also lets it make
credentialed requests: do not list a host you do not control. The packaged TV apps' exception
(`packaged_app_access`) is for `null` and the Android WebView host only and does not apply here.

Two limits: the Cast device must reach both addresses itself, so a name that only resolves on a private
network or VPN will probably not work; and all pages answer `X-Frame-Options: DENY`, which is fine for a
page the device opens directly.

## Verified here / not verified

- `npx vitest run tests/contracts/clients-chromecast.test.ts`: the receiver's logic against a mocked
  `cast.framework`, and the sender's message building.
- `npx vitest run tests/contracts/cast-sender-receiver.test.ts`: the web client's real controller and the
  real receiver against each other, with stand-ins for both SDKs (`clients/test/fake-cast.js`): start,
  controls, tracks, seeking, progress, stop and return, reload, next episode, live, and every failure path.
- `npx playwright test --project=chromium cast.spec.ts`: the same in Chromium, the app in one page and the
  real receiver page in another.
- `EEX_GATEWAY_BIN=<binary> npx tsx clients/test/cast-origin.ts`: the hosting table above.
- `node clients/test/verify-packages.mjs --cast clients/chromecast/receiver`: the page loads, requests the
  official SDK URL, starts and rewrites a LOAD.
- **Not verified**: anything on a Cast device or against Google's real SDKs; the stand-ins follow Google's
  reference. In particular: how long a cast takes to start; which HLS player the SDK uses (Google's
  migration page says Shaka became the default for HLS on 2026-05-18 and that `useShakaForHls` can opt out);
  whether it treats a still-growing playlist as seekable; live channels; fMP4 + HEVC, E-AC-3 passthrough,
  4K/HDR; alternate-audio switching and the sidecar WebVTT; the exact order of status messages when a title
  ends or is stopped; rejoining after a reload; memory behaviour on older Chromecasts; and the request
  handlers' exact `requestInfo` shape under Shaka.

## Sources

- Custom Web Receiver, core features (message interceptors, `PlaybackConfig`): <https://developers.google.com/cast/docs/web_receiver/core_features>
- `cast.framework.PlaybackConfig` (`manifestRequestHandler`, `segmentRequestHandler`): <https://developers.google.com/cast/docs/reference/web_receiver/cast.framework.PlaybackConfig>
- Web Receiver streaming protocols (HLS, segment formats): <https://developers.google.com/cast/docs/mpl/streaming_protocols>
- HLS on Shaka Player migration: <https://developers.google.com/cast/docs/web_receiver/shaka_migration>
- Registration (Cast Developer Console): <https://developers.google.com/cast/docs/registration>

The first four were read as web-search excerpts; the registration steps, their wording and the fee are
cited from memory and may have moved.
