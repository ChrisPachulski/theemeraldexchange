# TV, phone and Cast clients

The Android phone app is native ([android/](android/README.md)); so is [roku/](roku/). The rest is packaging that turns the web client into installable TV apps, plus the Chromecast receiver (the sender is part of the web client). Every such package
consumes **a directory of static web assets** (an `index.html` and what it references):

```sh
npm run build:tv                       # the TV-mode bundle -> dist-tv/   (lands with the TV-mode work)
scripts/build-clients.sh dist-tv       # everything that can be built on this machine
node clients/test/verify-packages.mjs  # load the results in headless Chromium
npx vitest run tests/contracts/clients-packaging.test.ts tests/contracts/clients-chromecast.test.ts tests/contracts/cast-sender-receiver.test.ts
```

Until `build:tv` exists, `scripts/build-clients.sh dist` (the normal `npm run build`) exercises the same
path. Artifacts go to `clients/build/` (ignored by git).

## Platforms

Sizes are from `scripts/build-clients.sh dist` on 2026-12-22; `dist/` carries about 18 MB of background
video, which dominates them.

| Platform | Artifact | Build command | Verified here, and how | Needs a real device or account |
|---|---|---|---|---|
| Samsung Tizen ([tizen/](tizen/README.md)) | `clients/build/emerald-tizen-unsigned.wgt` (19.0 MB), **unsigned** | `clients/tizen/package.sh <assets>` | `config.xml` rules and zip layout (vitest); page loads from the unpacked widget, keys 13 / 37-40 / 10009 reach the page, media keys registered on a stubbed `tizen`, Back falls back to history then exit, first-run form with D-pad (`verify-packages.mjs`) | Samsung developer account + certificate with the TV's DUID to sign; a TV in Developer Mode; Seller Office for the store |
| LG webOS ([webos/](webos/README.md)) | `clients/build/com.example.emerald.tv_0.9.0_all.ipk` (19.1 MB) | `clients/webos/package.sh <assets>` | `appinfo.json` rules, icon sizes, `ar` layout (vitest); built with both `ares-package` (@webos-tools/cli 3.2.6 from npm) and the direct `ar`+`tar` builder, same file list; page loads, keys 13 / 37-40 / 461 reach the page, Back falls back to history then `platformBack` (`verify-packages.mjs`) | LG developer account + Developer Mode app on a TV to install; Seller Lounge for the store |
| Android TV + Fire TV on Fire OS ([androidtv/](androidtv/README.md)) | `clients/build/emerald-androidtv-debug.apk` (20.2 MB), debug-signed | `ANDROID_HOME=… scripts/build-clients.sh <assets>` | **Compiled** with AGP 8.13.0 / SDK 35; `aapt2 dump badging` shows the leanback launcher activity and banner; lint 0 errors; address validation run with the JDK (`check-java.sh`); staged assets + Back bridge in Chromium (`verify-packages.mjs`) | **Not run** (no KVM for an emulator, no device). Release keystore, Play Console and/or Amazon Appstore accounts. Fire TV sticks on **Vega OS** are not covered: [FIRE-TV.md](androidtv/FIRE-TV.md) |
| Android phone ([android/](android/README.md)), native, no web assets | `clients/build/emerald-android-debug.apk` (15.6 MB), debug-signed | `ANDROID_HOME=… scripts/build-clients.sh <assets>` or `clients/android/check.sh apk` | **Compiled** with AGP 8.13.0 / SDK 35, lint 0 errors; client logic, API vectors and contract conformance on the JVM, also against the real gateway; UI journeys and ExoPlayer's HLS loading under Robolectric (`clients/android/check.sh`) | **Not run on a phone** ([DEVICE-TEST.md](android/DEVICE-TEST.md)). Decoding, Keystore, picture-in-picture, TalkBack; release keystore and Play Console account |
| Chromecast ([chromecast/](chromecast/README.md)) | the receiver page, published by the web client itself at `/cast/` (also `clients/build/emerald-chromecast-receiver.tar.gz`, 0.2 MB); the Cast button is in the web client | `VITE_CAST_APP_ID=<id> npm run build:spa` | The real receiver and the real web sender against each other with both Google SDKs faked (vitest and Chromium); which origins may host the receiver, asked of the real gateway (`clients/test/cast-origin.ts`) | Google Cast Developer Console account to register the receiver and get the id; a Chromecast; a public https address |

Nothing here has run on a television, a streaming stick or a Chromecast. Playback quality questions
(codecs, 4K, HDR, surround, memory limits on low-end devices) are all open.

## Join contract with the TV-mode web build

The packages do not know the web client's internals. They rely on three things, and offer three:

**The bundle must**

1. have `index.html` at its root and reference its assets with **relative** paths
   (`stage.mjs` rewrites root-absolute `src`/`href` inside `index.html` only, as a convenience);
2. use **classic scripts** for Tizen and webOS. Those apps are loaded from local files, and browsers
   refuse `<script type="module">` from `file://`. `verify-packages.mjs` reports exactly this for today's
   `npm run build` output ("web app rendered": WARN on Tizen/webOS, PASS on Android, where the origin is
   https);
3. take its API base URL at runtime from `window.__EMERALD_CONFIG__.apiBaseUrl`.

**The packages provide** (`shared/emerald-platform.js`, injected as the first script of `index.html`)

1. `window.__EMERALD_CONFIG__ = { platform, tvMode: true, apiBaseUrl }`, set before any bundle code runs;
2. `window.EmeraldTV`: `platform`, `keys` (this remote's key codes, `keys.BACK` etc.), `getServerUrl()`,
   `setServerUrl()`, `clearServerUrl()`, `exit()`;
3. remote keys as plain `keydown` events. Back is 10009 (Tizen), 461 (webOS), a synthesized 4 (Android).
   `preventDefault()` on it means "the page handled Back"; left alone, the package goes back in history
   and leaves the app at the root.

If the TV-mode build reads its base URL from somewhere else, the one-line adapter belongs in
`emerald-platform.js`, next to where `__EMERALD_CONFIG__` is set.

The server address comes from, in order: what the viewer entered on the TV (first-run screen: a packaged
D-pad form on Tizen/webOS, a native screen on Android), else `EMERALD_SERVER_URL` given at build time,
else nothing (first run). It is never committed.

## Origin and CORS (open integration point)

The gateway authenticates browsers with a cookie and answers cross-origin requests only for
`ALLOWED_ORIGINS`; state-changing requests need a trusted `Origin` unless they are Bearer-only
(`crates/gateway/src/app.rs`, `crates/auth/src/csrf.rs`). A packaged app is not served from the server, so:

| Package | Page origin | What has to be true |
|---|---|---|
| Android TV | `https://appassets.androidplatform.net` | add that origin to `ALLOWED_ORIGINS`; third-party cookies are enabled in the WebView for the session cookie. (Any Android app can serve pages at that origin inside its own WebView; it is not a secret, only a name.) |
| Tizen, webOS | `file://` (Origin `null`) | cannot be allow-listed. Both runtimes are documented or reported to exempt packaged apps from the same-origin policy (Tizen through `<access origin>`), but that is **unproven here**. |
| Chromecast receiver | the web client's address (`/cast/`) | nothing: it is the server's own origin, or the site already in `ALLOWED_ORIGINS`. Hosted anywhere else it needs its origin listed ([why](chromecast/README.md#hosting-which-origins-work)) |

Two ways out if the `file://` platforms turn out to enforce CORS: sign the TV in with the device-link
flow and use the Bearer (the gateway's Origin gate already passes Bearer-only requests; only the CORS
response headers remain, which needs a server-side decision about `null`), or make the packages thin
launchers that open the TV UI from the server itself (same origin, nothing to configure, updates without
a store release). Neither was built; it is the first thing to test on a real TV.

## Layout

```
shared/emerald-platform.js   the platform shim (ES5)
shared/emerald-setup.html    first-run server form for Tizen/webOS
shared/stage.mjs             copy assets + inject shim + config, per platform
shared/make-icons.mjs        regenerate the placeholder icons from public/brand
shared/browser.mjs           Playwright Chromium launcher used by the scripts
tizen/ webos/ androidtv/ chromecast/
test/verify-packages.mjs     browser checks for the built artifacts
```

Re-runnable checks: `scripts/build-clients.sh <assets>`, `node clients/test/verify-packages.mjs`,
`clients/androidtv/check-java.sh`, and the two vitest files under `tests/contracts/clients-*.test.ts`
(part of `npm test`).

Steps for one sitting with every device: [DEVICE-DAY.md](DEVICE-DAY.md).

## Needed from the owner

- Accounts: Samsung developer (certificate), LG developer (Developer Mode / Seller Lounge), Google Play
  Console and/or Amazon Appstore, Google Cast Developer Console.
- Identities that can never change once published: Tizen package id, webOS app id, Android application id
  (all placeholders today), plus a release keystore for Android.
- Devices: at least one Samsung TV, one LG TV, one Android TV or Fire OS device, one Chromecast.
- Decisions: oldest supported TV model year per brand (sets Tizen `required_version` and the legacy
  bundle's targets); whether to build a Vega OS app for newer Fire TV sticks; how packaged apps authenticate (see "Origin and CORS"); real launcher artwork.
