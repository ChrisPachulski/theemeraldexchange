<div align="center">

# Chromecast

<em>The browser is the remote. The Chromecast has to reach the stream itself.</em>

</div>

The browser sends playback controls and an expiring grant. The Chromecast loads
the receiver page and fetches the stream directly from the gateway.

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

The [site build](../../vite.config.ts) publishes `/cast/` for any nonblank
`VITE_CAST_APP_ID`. The [web sender](../../src/lib/cast/castConfig.ts) separately checks for
eight hexadecimal characters after trimming and uppercasing the ID. A nonempty runtime
override takes precedence. Without a valid ID, the sender neither loads Google's SDK
nor displays a Cast control. Loading the receiver page alone cannot verify the sender.

## Owner steps

Use a public **HTTPS** web site, a Google account and a Chromecast on the same
network as the sender. The device must reach both the site and the API itself.

1. **Work out the receiver's address.** The web client publishes the receiver page itself, at `/cast/`:

   `https://<the address you open the web client at>/cast/index.html`

   With a split setup (site on one host, API on another) use the **site's** address. It does not have to
   answer yet.
2. **Register the receiver.** Use the [Cast Developer Console](https://cast.google.com/publish).
   Check [Google’s registration terms](https://developers.google.com/cast/docs/registration)
   before creating a developer account. Add a **Custom Receiver** with a name
   and the URL from step 1. Copy the **Application ID**. The Emerald sender
   expects eight hexadecimal characters.
3. **Register each test device** for an unpublished receiver. On the same
   network, use **Add New Device** with the Cast serial number and a description.
   For Android TV use the software Cast serial number. Register it again
   after a factory reset. Allow 15 minutes for **Ready for Testing**, then
   disconnect and reconnect the device’s power.
4. **Build with the registered ID.** For a local web build, export `VITE_CAST_APP_ID`
   and run from the repository root with Node 26 or newer.

   ```sh
   npm ci &&
   VITE_CAST_APP_ID="${VITE_CAST_APP_ID:?Set the registered Cast ID}" npm run build:spa &&
   test -f dist/cast/index.html
   ```

   Serve `dist/` on the site. On Netlify set `VITE_CAST_APP_ID` under Environment
   variables and redeploy. For a custom self-hosted gateway image, set the same variable
   on your build machine and run
   `docker build --build-arg BUNDLE_SPA=on --build-arg VITE_CAST_APP_ID .`.
   Published images omit the ID. The separate [package script](../../scripts/build-clients.sh)
   collects static receiver files regardless of the ID.
5. **Check publication.** Open `https://<address>/cast/index.html`. Look for the dark
   receiver page and `<cast-media-player>` in its source. If you see the main site,
   check the build variable, deployed files and host routing.
6. **Check discovery.** In Chrome or Edge outside TV mode, play an eligible film
   and look for **Cast to a TV** in the player header. Choose a device and follow the
   [Chromecast tests](../DEVICE-DAY.md#chromecast).

To turn casting off, remove any runtime override, unset the build variable and rebuild.
Remove separately hosted receiver files if they are no longer needed.

**Runtime configuration.** A host that edits `index.html` can set
`window.__EXCHANGE_CONFIG__.castAppId` before the app loads. Preserve any existing
settings, including the [telemetry DSN](../../src/lib/telemetry.ts). Copy the contents
of [`receiver/`](receiver/) into `cast/` next to `index.html`. No server route sets
the ID. Replace `<id>` below with the registered ID.

```html
<script>
  window.__EXCHANGE_CONFIG__ = { ...window.__EXCHANGE_CONFIG__, castAppId: "<id>" }
</script>
```

With a valid ID, the sender can load `cast_sender.js` from `www.gstatic.com`
when an eligible player opens or the browser tries to rejoin a saved session.
That request reveals the visitor's IP address to Google. Account for it in the site's privacy notice.

## What a person sees

- After discovery, the [library player](../../src/components/media/MediaPlayer.tsx)
  offers Cast for video when [the viewer's policy](../../src/lib/hooks/usePolicy.ts)
  reports no active family filters and no review is in progress. The policy hook
  also returns no filters while loading or after a failed read. The receiver plays
  the whole title.
- The [live player](../../src/components/iptv/LivePlayerModal.tsx) offers Cast for live
  channels. TV mode, music, catch-up and recordings have no Cast button.
- Picking a device closes the player and opens a panel: "Playing on Living Room TV", play/pause, skip,
  seek, previous/next episode, audio and subtitles, volume, Stop casting; for a channel, Change channel.
- Closing the panel leaves a bar at the bottom while browsing. Picking another eligible title or live channel sends it to the TV.
- Stop casting plays on in the browser from the same point. If the TV drops the connection, the bar offers
  "Play here".
- The browser can rejoin after a reload or in another tab. With autoplay enabled, the
  [controller](../../src/lib/cast/castController.ts) advances to the next available episode
  until three episodes have played unattended.
- Keep a sender tab open to save progress, advance episodes and replace expired streams.
  Closing all tabs leaves the receiver playing on the current grant.

## How playback is authorized in this codebase, and what the receiver does about it

The [media API](../../src/lib/api/media.ts) requests a [playback grant](../../crates/gateway/src/proxy/media.rs).
The gateway enforces [origin checks](../../crates/auth/src/csrf.rs), issues
[stream tokens](../../crates/gateway/src/media_token.rs) and rewrites
[transcoder manifests](../../crates/gateway/src/proxy/transcode.rs).

- A title is played through a **grant**: `POST /api/media/playback/:kind/:id` with the client's
  capabilities, authenticated by the session cookie **or** a device-token `Authorization: Bearer`.
- Both library deliveries carry `url` and `durationSecs`. A `progressive` grant points to
  a file. It has no transcoder heartbeat or stop URL. For video it can include a
  `subtitlesUrl` for prepared tracks, which [the sender](../../src/lib/cast/castSender.ts)
  omits. An `hls` grant can carry a sidecar `subtitle` and session controls.
- The `?t=` **stream token** is bound to the file (`media:<kind>:<id>`) or transcoder
  session (`media:session:<sid>`) for `MEDIA_STREAM_TOKEN_TTL_SECS` (default 6 h).
- The gateway rewrites HLS manifests so that every variant, init map and segment URI carries the token.
  **Segment requests therefore need no header**; the token in the URL is the authorization.
- An HLS session starts at the resume offset on the server (`start_secs`), so its timeline begins at 0.
  The receiver posts to `heartbeatUrl` every 10 seconds when supplied and to `stopUrl`
  to release the slot. A seek outside the encoded window may require a new grant.
  The sender asks for the current edge with `edge?`.
- For live TV the [web sender](../../src/lib/api/iptv.ts) calls
  `POST /api/iptv/stream/live/:id/grant` with `client=web` for a tuner channel when the
  browser has Media Source Extensions, otherwise `client=avplayer`. In bearer mode
  the receiver requests `client=avplayer` for live channels. Cast needs the HLS remux
  and rejects raw `mpegts` delivery.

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

<details>
<summary>How the web sender starts a library title on the receiver</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  sender["Signed-in browser"] -->|"POST /api/media/playback/:kind/:id"| api["Gateway"]
  api --> grant["Playback grant with a stream URL"]
  grant -->|"Cast LOAD"| receiver["Custom Web Receiver"]
  receiver --> kind{"Delivery?"}
  kind -->|"Progressive"| file["Read the signed file URL"]
  kind -->|"HLS"| hls["Read the signed playlist"]
  hls --> segments["Fetch the signed segments"]
  hls -.->|"When supplied"| beat["Refresh the session heartbeat"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class sender,receiver request
  class kind decision
  class api,grant gateway
  class file,hls,segments,beat service
```

</details>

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

- **The receiver** gets the playback fields selected by `grantForReceiver` plus the
  server URL, item, preferences and start position where supplied. In web grant mode,
  the session cookie, device bearer and IPTV `sessionId` stay off the receiver. There
  is no separate member ID field, but the [stream token](../../crates/gateway/src/media_token.rs)
  in a grant URL contains the member's subject (`sub`). Treat the whole URL as a
  credential and redact it from logs and screenshots.
- **Other connected senders** can read media status. The [receiver](receiver/receiver-core.js)
  reports only `{ serverUrl, item, delivery, startSecs, durationSecs }` in `customData`.
  Its `withoutStreamUrls` helper removes token-bearing stream and track URLs from status.
- **The browser** keeps a reload record in `localStorage` under `eex.cast`. It includes
  the member, title, episode list when present, start offset, delivery, duration and a
  watch cursor or live session ID where applicable. It stores no stream URL or token
  in this record. Another member signing in on the same browser does not inherit the
  cast. Signing out disconnects the browser while the receiver can keep playing.

## Hosting: which origins work

The receiver page fetches playlists, segments and subtitles from the gateway.
For cross-origin reads, the API must permit the page's origin. The
[Chromium check](../test/cast-origin.ts) exercises the [gateway's CORS rules](../../crates/gateway/src/app.rs)
and [origin checks](../../crates/auth/src/csrf.rs) from three origins. Each receiver
gets a grant made by a signed-in web session.

| Receiver page on | Playlists, segments, subtitles, live, by `?t=` alone | Heartbeat and stop |
|---|---|---|
| the API's own origin (one-host setup) | 200: same origin, no CORS needed | 200 |
| an origin in `ALLOWED_ORIGINS` (the site of a split setup) | 200, `Access-Control-Allow-Origin` is that site | 200 |
| any other origin | the server answers, the browser withholds it ("blocked") | they reach the transcoder, the answer is withheld |

In the first two cases the direct file check returns 206, while expired tokens and
tokens for another session return 401. A stream token alone also gets 401 on `/api/me`.
The web sender's grant request gets 200 with a session cookie from the gateway or
an allow-listed origin, 403 from an unknown origin and 401 without a session.

Hosting the receiver alongside a working web client requires **no extra CORS entry**.
A separate origin needs its own entry in `ALLOWED_ORIGINS`. This permits credentialed
requests, so only list hosts you control. The [packaged TV exception](../README.md#packaged-tv-pairing-and-cors)
for `null` and the Android WebView host does not apply to a hosted receiver.

Check that the Chromecast can resolve and reach both addresses, especially for private
networks or VPNs. The gateway sends `X-Frame-Options: DENY`. The device opens the page
directly, so it does not need to embed it in a frame.

## Verified here / not verified

- `npx vitest run tests/contracts/clients-chromecast.test.ts`: the receiver's logic against a mocked
  `cast.framework`, and the sender's message building.
- `npx vitest run tests/contracts/cast-sender-receiver.test.ts`: the web client's real controller and the
  real receiver against each other, with stand-ins for both SDKs (`clients/test/fake-cast.js`): start,
  controls, tracks, seeking, progress, stop and return, reload, next episode, live and simulated failures.
- `npx playwright test --project=chromium cast.spec.ts`: the same in Chromium, the app in one page and the
  real receiver page in another.
- [The hosting check](../test/cast-origin.ts) runs a local Rust gateway with simulated
  media, transcoder and IPTV services. After `npm ci` and `npx playwright install chromium`,
  run `cargo build -p gateway --bin eex-gateway` and `npx tsx clients/test/cast-origin.ts`
  from the repository root. The default is `target/debug/eex-gateway`. For a custom build,
  set `EEX_GATEWAY_BIN` to an **absolute path** because the child process starts in a
  temporary directory. `EEX_CAST_PORT` overrides the default port 3135.
- `node clients/test/verify-packages.mjs --cast clients/chromecast/receiver` checks
  page startup and LOAD rewriting. It intercepts the official SDK URL with a stub.
- **Not verified**: anything on a Cast device or against Google's real SDKs; the stand-ins follow Google's
  reference. In particular: how long a cast takes to start; which HLS player the SDK uses (Google's
  migration page lists 2026-05-18 as the switch to Shaka by default);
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

The [device checklist](../DEVICE-DAY.md) covers sender and receiver behavior
to verify after registration.
