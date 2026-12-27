<div align="center">

# TV, phone and Cast clients

<em>Start with the screen you have. Check the build, the pairing code and the first frame.</em>

</div>

One TV bundle runs inside [Samsung Tizen](tizen/README.md), [LG webOS](webos/README.md)
and [Android TV or Fire OS](androidtv/README.md) packages. [Android phones](android/README.md)
and [Roku](roku/DEVICE-TEST.md) have native apps. [Chromecast](chromecast/README.md)
loads a receiver page from the web, with the browser as its remote.

## Build and check

Run from the repository root with **Node 26 or newer**. Tizen needs `zip` or Python 3.
For webOS use `ares-package` or `ar` and `tar`. Android builds also need JDK 17–24 and
`ANDROID_HOME` pointing to an SDK with platform 35 and build-tools 35.

```sh
npm ci &&
npm run build:tv &&
scripts/build-clients.sh dist-tv
```

The [build script](../scripts/build-clients.sh) writes to `clients/build/` and prints
`PASS`, `SKIP` or `FAIL` per target. Missing Android tools can skip both APKs without
failing the build. Check `clients/build/logs/` for details.

Roku has its own lockfile and output directory. Its packager checks the ZIP with `unzip`.

```sh
(cd clients/roku && npm ci && npm test && npm run package)
```

For Cast, `scripts/build-clients.sh` collects receiver files only. To publish the receiver and enable
the web sender, [register its URL](chromecast/README.md#owner-steps), set
`VITE_CAST_APP_ID` and run `npm run build:spa`. Serve the resulting `dist/` over HTTPS.

Run these checks before signing the Samsung widget. They use `unzip`, `ar` and `tar`.

```sh
npx playwright install chromium &&
node clients/test/verify-packages.mjs &&
npx vitest run tests/contracts/clients-packaging.test.ts tests/contracts/clients-chromecast.test.ts tests/contracts/cast-sender-receiver.test.ts
```

The [browser checks](test/verify-packages.mjs) simulate the platforms and expect
first-run setup, so leave `EMERALD_SERVER_URL` unset when packaging for these checks.
A `WARN` or `SKIP` can still exit successfully. The Android check can run on staged
web assets even when APK compilation was skipped.
If several builds are present, select exact inputs with `--wgt`, `--ipk`, `--android-assets`
or `--cast`. Supplying any one of these checks only the inputs you name.

## Platforms

| Target and guide | Build from the repository root | Output |
|---|---|---|
| [Samsung Tizen](tizen/README.md) | `clients/tizen/package.sh dist-tv` | `clients/build/emerald-tizen-unsigned.wgt`, unsigned |
| [LG webOS](webos/README.md) | `clients/webos/package.sh dist-tv` | `clients/build/com.example.emerald.tv_<version>_all.ipk`, version from [package.json](../package.json) by default |
| [Android TV and Fire OS](androidtv/README.md) | `scripts/build-clients.sh dist-tv` with the Android SDK | `clients/build/emerald-androidtv-debug.apk`, debug-signed |
| [Android phone](android/README.md) | `scripts/build-clients.sh dist-tv` with the SDK, or `clients/android/check.sh apk` alone | Debug-signed `clients/build/emerald-android-debug.apk` with the script. The standalone build writes `clients/android/app/build/outputs/apk/debug/app-debug.apk` |
| [Roku](roku/DEVICE-TEST.md) | `(cd clients/roku && npm ci && npm run package)` | `clients/roku/out/emerald-exchange-roku.zip` |
| [Chromecast](chromecast/README.md) | `npm run build:spa` with `VITE_CAST_APP_ID` set | `dist/cast/index.html` on the site. The package script also writes `clients/build/emerald-chromecast-receiver.tar.gz` |

### What the lab checks cover

| Target | Evidence | Still needs hardware or an account |
|---|---|---|
| Samsung | Vitest checks `config.xml` and ZIP layout. Chromium exercises keys 13, 37–40 and 10009, media key registration on a stubbed `tizen`, Back through history to exit and D-pad setup. | Samsung developer account, certificate with the TV's DUID, a TV in Developer Mode and Seller Office for distribution |
| LG | Vitest checks `appinfo.json`, icon sizes and direct `ar` layout. A separate comparison with `ares-package` 3.2.6 found the same files. Chromium exercises keys 13, 37–40 and 461, history and a stubbed `platformBack`. | LG developer account, Developer Mode app on the TV and Seller Lounge for distribution |
| Android TV | AGP 8.13.0 and SDK 35 compiled the APK. `aapt2 dump badging` showed the leanback launcher and banner. Lint reported no errors. `check-java.sh` exercises address validation and Chromium checks the Back bridge. | No emulator or device run. Check the WebView and remote. Release needs a keystore and Play Console or Amazon Appstore. [Vega OS](androidtv/FIRE-TV.md) cannot use this APK. |
| Android phone | AGP 8.13.0 and SDK 35 compiled the APK with no lint errors. JVM checks cover logic, API vectors and gateway contracts. Robolectric exercises the UI and ExoPlayer HLS loading. | [Phone tests](android/DEVICE-TEST.md) cover decoding, Keystore, picture-in-picture and TalkBack. Release needs a keystore and Play Console. |
| Roku | BrightScript unit tests, recorded requests, a mock server and the gateway route inventory | [Test on Roku](roku/DEVICE-TEST.md) for focus, playback, captions and audio switching |
| Cast | Vitest and Chromium run the sender and receiver with stand-ins for both Google SDKs. [Origin checks](test/cast-origin.ts) use the gateway. | Google Cast Developer Console, registered receiver ID, public HTTPS address and Chromecast |

The build record from 2026-12-22 used `scripts/build-clients.sh dist`. That web bundle
included about 18 MB of background video. The Samsung, LG, Android TV, phone and Cast
artifacts measured 19.0, 19.1, 20.2, 15.6 and 0.2 MB respectively. The TV build
removes the background videos. Use the sizes printed for your own build.

There are no recorded hardware runs here. Use [Device day](DEVICE-DAY.md) to check
codecs, 4K, HDR, surround sound and memory limits on the devices you plan to support.

## Join contract with the TV-mode web build

[`npm run build:tv`](../vite.config.tv.ts) enables TV mode, emits `dist-tv/index.html`
with relative paths and classic scripts, and targets `chrome 85` by default
(`TV_TARGET`). The intended starting points are 2022 Samsung Tizen 6.5 and LG webOS 22.
An installable package can still fail on an older browser.

The normal `npm run build` output in `dist/` can exercise the packagers. Its module
scripts can fail from `file://` on Tizen and webOS even if Android's HTTPS WebView
loads them. [`stage.mjs`](shared/stage.mjs) rewrites root-absolute `src` and `href`
paths in `index.html` only.

1. Staging loads `emerald-config.js` first, then [`emerald-platform.js`](shared/emerald-platform.js)
   before the bundle. The shim sets `window.__EMERALD_CONFIG__` with `platform`,
   `tvMode: true` and `apiBaseUrl`.
2. `window.EmeraldTV` exposes `platform`, `keys`, `getServerUrl()`, `setServerUrl()`,
   `clearServerUrl()` and `exit()`.
3. Remote keys arrive as `keydown` events. Back is 10009 on Tizen, 461 on webOS and
   a synthesized 4 on Android. [The page](../src/tv/remote.ts) calls `preventDefault()`
   when it handles Back. At the root, the shim or Android activity handles navigation and exit.

## Packaged TV pairing and CORS

Enter the **gateway origin**, including the scheme and any non-default port.
On a split deployment the TV connects to the API host and you approve the code on the
web site. Check `/api/version` on the gateway from a computer on the same network.
The [gateway](../crates/gateway/src/app.rs) returns only `release` until the server
has an owner. After setup, `accepting_device_pairs: true` confirms a device token
secret is configured. Test the TV's connection separately.

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  saved{"Saved address or package default?"}
  setup["Enter and verify the gateway address"]
  start["TV requests a link code"]
  member["Signed-in member checks the code"]
  poll["TV polls the gateway"]
  token["TV gets its device token"]
  saved -->|"No"| setup
  saved -->|"Yes"| start
  setup --> start
  start -->|"Code on TV"| member
  start -->|"Code and device ID"| poll
  member -->|"Approve"| token
  poll -->|"Authorized reply"| token
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef client fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef paired fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  class saved decision
  class setup,start,member,poll client
  class token paired
```

A saved address overrides `EMERALD_SERVER_URL` supplied to the package script.
Without either, [Samsung and LG](shared/emerald-setup.html) show a D-pad form.
[Android TV](androidtv/README.md) uses a native HTTPS-only form. Keep personal addresses
out of source control.

**If Connect fails**, verify the address separately. The form checks `GET /api/health`.
A packaged `file://` page may be unable to read that response before pairing. Pressing
**Connect** again with the same address saves it without verification. Check that a
link code appears and that the signed-in browser recognizes the request before approval.

The [API client](../src/lib/api/base.ts) reads `window.__EMERALD_CONFIG__.apiBaseUrl`
first. The standalone TV bundle also checks `?api=` (saved locally), the saved pairing
address and `window.__EEX_CONFIG__.apiBase` in `dist-tv/config.js`, in that order.
`VITE_TV_API_BASE` sets that file's default. With no runtime address the client
falls back to `VITE_API_BASE_URL`, if configured. A local file with no address opens
the [standalone address form](../src/tv/TvPairing.tsx). The hosted site ignores TV query
and storage overrides.

The [packaged client](../src/tv/packaged.ts) starts pairing without a session cookie.
Android TV uses `https://appassets.androidplatform.net`. Tizen and webOS load a
`file://` page with origin `null`. **Keep both origins out of `ALLOWED_ORIGINS`.**
Neither identifies the viewer.

- The [gateway](../crates/auth/src/csrf.rs) permits cookie-free POSTs to
  `/api/auth/device/link/start` and `/api/auth/device/link/poll`.
- A signed-in member checks the displayed code and chooses **Link device**.
  If the server cannot confirm a shared network, type the code from the device.
  Admin controls are off by default in the [approval dialog](../src/components/auth/LinkDeviceModal.tsx).
- After approval, the [TV](../src/tv/deviceAuth.ts) sends a device token in `Authorization`
  on API requests to the configured server. A successful cookie-free GET or HEAD on
  designated stream routes can also be read with a stream token alone. A refused device
  token can look like a network error to the page.

The hosted site uses its normal session. The [Cast receiver](chromecast/README.md#hosting-which-origins-work)
loads at `/cast/` on that site. Separate hosting requires a trusted, allow-listed origin.

## Layout

```text
shared/emerald-platform.js   ES5 platform shim
shared/emerald-setup.html    first-run form for Tizen and webOS
shared/stage.mjs             copy assets and inject config, then shim
shared/make-icons.mjs        regenerate placeholder icons from public/brand
shared/browser.mjs           Playwright Chromium launcher
tizen/ webos/ androidtv/     TV packages
android/ roku/               native clients
chromecast/receiver/         hosted Cast receiver
test/verify-packages.mjs     browser checks for the built artifacts
```

For further checks, run `clients/androidtv/check-java.sh` with a JDK and
`npm run test:tv` with Chromium. The [gateway pairing tests](../tests/tv/gateway.journey.spec.ts)
need `dist-tv/` and `EEX_GATEWAY_BIN`. The [live tests](../tests/tv/live-gateway.journey.spec.ts)
also need `EEX_IPTV_BIN` and FFmpeg. Check the skipped tests before recording results.
The client Vitest files are part of `npm test`.

To check what happens when someone presses OK repeatedly as a movie opens,
run the [remote focus test](../tests/tv/review-round4.journey.spec.ts).
It holds the network replies and sends four presses in one simulated second.
Playback must stay closed. Once the replies arrive, exactly one control
should receive focus. Measure actual response time on the target TV.

```sh
npm run test:tv -- review-round4.journey.spec.ts --grep 'sheets and dialogs'
```

## Needed from the owner

- Developer accounts for Samsung, LG, Google Play or Amazon Appstore, Google Cast and
  Roku for store distribution.
- Final Tizen package ID, webOS app ID and Android application IDs before publication.
  The defaults are placeholders. Keep Android release signing keys private.
- A Samsung TV, LG TV, Android TV or Fire OS device, Android phone, Roku and Chromecast.
- Confirm the oldest supported model years against device results, set Tizen
  `required_version` and the bundle target accordingly, decide whether to build for
  Vega OS, and replace placeholder launcher artwork.

[Contributing](../CONTRIBUTING.md) · [License](../LICENSE)
