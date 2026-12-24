# Android TV and Fire TV (Fire OS)

One Gradle project, one APK: a full-screen WebView that hosts the bundled web client. It installs on
Android TV / Google TV and on Fire TV devices that run Fire OS. It does **not** run on Fire TV sticks that
run Vega OS; see [FIRE-TV.md](FIRE-TV.md).

```sh
ANDROID_HOME=/path/to/android-sdk scripts/build-clients.sh dist-tv
# or by hand:
node clients/shared/stage.mjs androidtv dist-tv clients/androidtv/app/src/main/assets/web
cd clients/androidtv && ./gradlew :app:assembleDebug        # app/build/outputs/apk/debug/app-debug.apk
```

Needs JDK 17 to 24 (Gradle 8.14 does not run on 25), Android SDK `platforms;android-35` and `build-tools;35.0.0`, and network access to
`dl.google.com` (Android Gradle Plugin, AndroidX) and Maven Central. Android Gradle Plugin 8.13.0, Gradle
8.14.3 (wrapper), Java sources only (no Kotlin), one dependency: `androidx.webkit:webkit:1.12.1`.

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
| Page/host bridge | `window.EmeraldNative`: `getServerUrl`, `setServerUrl`, `openSetup`, `exit`, `getAppVersion`. Top-level navigation is limited to the bundled UI and the configured server's origin, so no other site ever sees the bridge. |

The session cookie belongs to the server's origin while the page is on `appassets.androidplatform.net`, so
third-party cookies are enabled for this WebView, and the server has to allow that origin: see
`clients/README.md`, "Origin and CORS".

## Later option: ExoPlayer hand-off

The WebView plays what its Chromium build and the device's decoders play through `<video>`/MSE: H.264 and
AAC everywhere, HEVC on most TV hardware, with no reliable Dolby Vision, no audio passthrough (Dolby
Atmos / E-AC-3 JOC, DTS, TrueHD are decoded to PCM or refused), no frame-rate matching, and uneven HDR
signalling across devices. The server already copes by transcoding to whatever the client declares, so
this costs quality and server CPU, not playback.

If that turns out to matter on the TVs in use, the way out is to play those titles natively and keep the
WebView for the interface:

1. Add `androidx.media3:media3-exoplayer`, `-exoplayer-hls` and `-ui`, and a `PlayerActivity`.
2. Add `EmeraldNative.play(grantJson)`. The page already holds a playback grant
   (`POST /api/media/playback/:kind/:id`): a token-bearing HLS or progressive URL plus `heartbeatUrl`,
   `stopUrl` and an optional WebVTT `subtitle`. ExoPlayer needs exactly that, and no credentials of its own.
3. Request the grant with native capabilities instead of the browser's: probe `MediaCodecList` and send
   `video_codecs` (`hevc`, `av1`), `hdr`, `dolby_vision`, `audio_codecs` (`eac3`, `ac3`), `native_hls`
   (in-band multi-audio), so the server direct-plays or copy-remuxes instead of re-encoding.
4. Report progress back with `evaluateJavascript` so the page keeps saving watch state, heartbeats the
   transcoder session, and shows Up Next.

Not built: it is a second player to maintain, and whether it is needed depends on device tests.

## Verified here

- **Compiled**: `ANDROID_HOME=/opt/android-sdk scripts/build-clients.sh dist` produced
  `clients/build/emerald-androidtv-debug.apk` (debug-signed). `aapt2 dump badging` shows
  `leanback-launchable-activity`, the banner, `uses-feature-not-required` for touchscreen and leanback, and
  only the INTERNET permission. `:app:lintDebug`: 0 errors (warnings: placeholder icon shape/densities,
  fixed orientation, backup attribute).
- `clients/androidtv/check-java.sh`: the address validation, with the JDK alone.
- `node clients/test/verify-packages.mjs`: the staged assets load from an http origin with a stubbed
  `EmeraldNative`; D-pad key codes reach the page; `dispatchBack()` reports claimed/unclaimed correctly.
- Manifest contract: `npx vitest run tests/contracts/clients-packaging.test.ts`.

## Not verified

- **Not run.** No emulator: the sandbox has no `/dev/kvm`, and no device was attached. Nothing in
  `MainActivity`, `SetupActivity` or `WebAssets` has executed on Android.
- Real remotes, the IME on the first-run screen, cookies across the `appassets` origin, playback of any
  kind (codecs, 4K/HDR, surround), behaviour when the renderer is killed for memory on a 1 GB stick.
- Release signing, Play Console (TV form factor review needs a real banner and screenshots) and Amazon
  Appstore submission.

## Sources

- Android TV: Get started with TV apps (leanback launcher, banner, touchscreen not required): <https://developer.android.com/training/tv/get-started/create>
- `WebViewAssetLoader`: <https://developer.android.com/reference/androidx/webkit/WebViewAssetLoader>
- Load local content in WebView: <https://developer.android.com/develop/ui/views/layout/webapps/load-local-content>

The Android URLs are cited from memory; they were not opened from the build sandbox.
