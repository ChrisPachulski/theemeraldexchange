<div align="center">

# Android TV and Fire TV (Fire OS)

<em>The TV supplies the browser and the decoders. Test both with the remote.</em>

</div>

One APK hosts the TV bundle in a full-screen WebView on Android TV, Google TV and
Fire TV devices running Fire OS. The [minimum API level is 22](app/build.gradle).
The WebView and decoders still need hardware testing. [Vega OS](FIRE-TV.md) requires
a separate app.

Use Node 26 or newer, JDK 17–24 and `ANDROID_HOME` pointing to an SDK with platform
35 and build-tools 35. Run the [shared build](../README.md#build-and-check) from the
repository root. Look for a `PASS` line for `androidtv` and the file
`clients/build/emerald-androidtv-debug.apk`.

```sh
npm ci && npm run build:tv && scripts/build-clients.sh dist-tv
```

To assemble just this APK from an existing `dist-tv/`, run the two steps below.
The result is `clients/androidtv/app/build/outputs/apk/debug/app-debug.apk`.

```sh
node clients/shared/stage.mjs androidtv dist-tv clients/androidtv/app/src/main/assets/web &&
(cd clients/androidtv && ./gradlew :app:assembleDebug)
```

The exact SDK packages are `platforms;android-35` and `build-tools;35.0.0`. Allow
access to `dl.google.com` for Android Gradle Plugin 8.13.0 and AndroidX, and to
Maven Central. The Gradle 8.14.3 wrapper does not run on JDK 25. This Java project
has one direct dependency, `androidx.webkit:webkit:1.12.1`.

Build properties (`-P…`): `emeraldApplicationId` (default `com.example.emerald.tv`, a placeholder),
`emeraldServerUrl` (default server, optional), `emeraldKeystore` + `emeraldKeystorePassword` +
`emeraldKeyAlias` + `emeraldKeyPassword` (release signing; never commit them).

## How it works

| Requirement | Where |
|---|---|
| Leanback launcher + banner | `AndroidManifest.xml`: `LEANBACK_LAUNCHER` intent filter, `android:banner` (320x180 placeholder), `leanback` and `touchscreen` features declared not required. A second `LAUNCHER` filter keeps it visible on launchers without leanback. |
| Hardware accelerated, full screen | `android:hardwareAccelerated="true"`; immersive sticky flags and `FLAG_KEEP_SCREEN_ON` in `MainActivity`. |
| Media without a user gesture | `setMediaPlaybackRequiresUserGesture(false)`. |
| D-pad reaches the page | The WebView holds focus and nothing but Back/Menu is intercepted, so the page receives ordinary DOM key events: arrows 37 to 40, OK as Enter (13), media keys (MediaPlayPause 179 …). |
| Back | Android never delivers Back to a page. `MainActivity.dispatchKeyEvent` calls `EmeraldTV.dispatchBack()`, which fires a cancelable `keydown` (`key: "GoBack"`, `keyCode 4`). If the page calls `preventDefault()` it owns Back. Otherwise: leave fullscreen video, else `webView.goBack()`, else `finish()`. |
| Bundled assets over https | `WebAssets` + `WebViewAssetLoader`: `assets/web/` is served at `https://appassets.androidplatform.net/web/`. No `file://` access at all (`setAllowFileAccess(false)`), so ES modules, `fetch`, storage and cookies behave as on the web. Unknown extension-less paths answer `index.html` (client-side routes). |
| First-run server screen | `SetupActivity`: one text field and a Connect button, plain framework widgets with explicit `nextFocusDown/Up`. Checks `GET <server>/api/health`; a second Connect saves an unverified address. Only `https://` is accepted (an https page cannot call an http server). The Menu key, or `EmeraldTV.clearServerUrl()` from the page, reopens it. |
| Page/host bridge | `window.EmeraldNative` exposes `getServerUrl`, `setServerUrl`, `openSetup`, `exit` and `getAppVersion`. The activity limits top-level navigation to the bundled UI and the configured server's origin. |

**Keep `https://appassets.androidplatform.net` out of `ALLOWED_ORIGINS`.**
[MainActivity](app/src/main/java/exchange/emerald/tv/MainActivity.java) enables third-party
cookies in the WebView, but [the TV bundle](../../src/tv/deviceAuth.ts) omits cookies on
API requests. It pairs with a link code and sends a device token in `Authorization` to
the configured gateway. See [packaged TV pairing and CORS](../README.md#packaged-tv-pairing-and-cors).

The saved HTTPS address takes precedence over the build default. The shared build maps
`EMERALD_SERVER_URL` to `-PemeraldServerUrl`. For a manual Gradle build, set the property
directly. Verify an address independently before saving it after a failed health check.

<details>
<summary>Who handles Back in the Android TV WebView?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  key["Android Back"] --> dispatch["MainActivity dispatches GoBack"]
  dispatch --> page{"Page consumed the key?"}
  page -->|"Yes"| done["Leave navigation to the TV page"]
  page -->|"No"| full{"Fullscreen video?"}
  full -->|"Yes"| close["Leave fullscreen"]
  full -->|"No"| history{"WebView history?"}
  history -->|"Yes"| pop["webView.goBack"]
  history -->|"No"| exitApp["Finish the activity"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  class key,dispatch request
  class page,full,history decision
  class done,close,pop,exitApp gateway
```

</details>

## Later option: ExoPlayer hand-off

Playback through `<video>` and MSE depends on the WebView and the device's decoders.
Check H.264/AAC and HEVC on each TV. Test Dolby Vision, HDR signalling, frame-rate matching
and audio passthrough separately. Dolby Atmos / E-AC-3 JOC, DTS and TrueHD may decode to
PCM or fail. The server can transcode for the declared capabilities at a cost in CPU
and picture quality.

If that turns out to matter on the TVs in use, the way out is to play those titles natively and keep the
WebView for the interface:

1. Add `androidx.media3:media3-exoplayer`, `-exoplayer-hls` and `-ui`, and a `PlayerActivity`.
2. Add `EmeraldNative.play(grantJson)`. The page already holds a playback grant
   (`POST /api/media/playback/:kind/:id`) with a token-bearing HLS or progressive URL.
   Transcoded HLS grants also carry session controls (`heartbeatUrl` when supplied and
   `stopUrl`) and may include a WebVTT `subtitle`. The stream URLs authorize playback.
3. Request the grant with native capabilities instead of the browser's: probe `MediaCodecList` and send
   `video_codecs` (`hevc`, `av1`), `hdr`, `dolby_vision`, `audio_codecs` (`eac3`, `ac3`), `native_hls`
   (in-band multi-audio), so the server direct-plays or copy-remuxes instead of re-encoding.
4. Report progress back with `evaluateJavascript` so the page keeps saving watch state, heartbeats the
   transcoder session, and shows Up Next.

Not built: it is a second player to maintain, and whether it is needed depends on device tests.

## Verified here

- The earlier smoke build used `scripts/build-clients.sh dist` with the Android SDK and produced
  `clients/build/emerald-androidtv-debug.apk` (debug-signed). `aapt2 dump badging` shows
  `leanback-launchable-activity`, the banner, `uses-feature-not-required` for touchscreen and leanback, and
  only the INTERNET permission. `:app:lintDebug`: 0 errors (warnings: placeholder icon shape/densities,
  fixed orientation, backup attribute).
- `clients/androidtv/check-java.sh`: the address validation, with the JDK alone.
- `node clients/test/verify-packages.mjs`: the staged assets load from an http origin with a stubbed
  `EmeraldNative`; D-pad key codes reach the page; `dispatchBack()` reports claimed/unclaimed correctly.
- Manifest contract: `npx vitest run tests/contracts/clients-packaging.test.ts`.

## Not verified

- The build environment had no `/dev/kvm` for an emulator and no attached device.
  There is no Android runtime result for `MainActivity`, `SetupActivity` or `WebAssets`.
- Real remotes, the IME on the first-run screen, cookie-free pairing from `appassets`, playback of any
  kind (codecs, 4K/HDR, surround), behaviour when the renderer is killed for memory on a 1 GB stick.
- Release signing, Play Console (TV form factor review needs a real banner and screenshots) and Amazon
  Appstore submission.

## Sources

- Android TV: Get started with TV apps (leanback launcher, banner, touchscreen not required): <https://developer.android.com/training/tv/get-started/create>
- `WebViewAssetLoader`: <https://developer.android.com/reference/androidx/webkit/WebViewAssetLoader>
- Load local content in WebView: <https://developer.android.com/develop/ui/views/layout/webapps/load-local-content>

These references describe the Android APIs. Use the [device checklist](../DEVICE-DAY.md)
to test the wrapper on the intended TV or stick.
