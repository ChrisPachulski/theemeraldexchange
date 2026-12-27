<div align="center">

# Samsung Tizen TV

<em>A widget can install on a TV whose browser is too old to run it.</em>

</div>

The Samsung widget packages the [TV bundle](../README.md#join-contract-with-the-tv-mode-web-build)
and `config.xml` into a ZIP with the `.wgt` extension. From the repository root with Node 26
or newer, use `zip` or the packager's Python 3 fallback.

```sh
npm ci && npm run build:tv && clients/tizen/package.sh dist-tv
```

The result is **unsigned**. The default command `clients/tizen/package.sh` reads `dist-tv/`
and writes `clients/build/emerald-tizen-unsigned.wgt`. Pass the assets directory and
output filename as the first and second arguments to override either. Installation
requires a Samsung certificate tied to the test TV.

## What is in `config.xml`, and why

| Line | Reason |
|---|---|
| `<tizen:application id="<pkg>.EmeraldExchange" package="<pkg>" required_version="…"/>` | App identity. `package` is 10 alphanumeric characters and the id is `<package>.<name>`. `EmrldExch0` is a placeholder (`TIZEN_PACKAGE_ID`); the real one is fixed when the app is registered with Samsung. |
| `<tizen:privilege name="http://tizen.org/privilege/internet"/>` | Network access. |
| `<tizen:privilege name="http://tizen.org/privilege/tv.inputdevice"/>` | Lets `tizen.tvinputdevice.registerKey()` claim the media keys. Without it the call throws and Play/Pause/Rewind/Fast-forward never reach the page. |
| `<access origin="*" subdomains="true"/>` | Viewers can enter the gateway address at first run. Its origin can differ for each installation. |
| `<tizen:profile name="tv"/>` | TV profile. |
| `<tizen:setting … hwkey-event="enable"/>` | Hardware key events (Back) are delivered to the page. |

### Remote keys

[Staging](../shared/stage.mjs) injects `emerald-config.js` first, then
[`emerald-platform.js`](../shared/emerald-platform.js) before the TV bundle.

- Arrow keys (37 to 40), Enter (13) and **Back (10009)** are delivered by the platform without registration.
- The shim registers `MediaPlay` (415), `MediaPause` (19), `MediaPlayPause` (10252), `MediaStop` (413),
  `MediaRewind` (412), `MediaFastForward` (417), `MediaTrackPrevious` (10232), `MediaTrackNext` (10233),
  with `registerKeyBatch` where it exists (2016 models onward) and one by one otherwise.
- The [TV page](../../src/tv/remote.ts) claims `keydown` 10009 with `preventDefault()`
  when it handles Back. At the root it leaves Back unclaimed. The shim tries
  `history.back()` and calls `tizen.application.getCurrentApplication().exit()` if
  no navigation follows.

### `required_version`: the decision, and what is still the owner's

`required_version` is the lowest Tizen platform version the widget installs on. Samsung's own guidance is
that `"2.3"` reaches every Samsung Smart TV released since 2015, and that the value must be edited by hand
(selecting a newer profile does not change it).

The packager defaults to `2.3` so older TVs remain available for sideload tests.
The UI also needs a compatible browser engine, transpiled scripts and polyfills.
For a build targeting Tizen 6.5, run `TIZEN_REQUIRED_VERSION=6.5 clients/tizen/package.sh dist-tv`.

Use [Samsung’s web engine table](https://developer.samsung.com/smarttv/develop/specifications/web-engine-specifications.html)
to choose test devices. The manifest controls installation. The engine determines
which JavaScript and browser APIs the widget can use.

| Model year | Tizen | Web engine |
|---|---|---|
| 2015 / 2016 | 2.3 / 2.4 | WebKit r152340 |
| 2017 | 3.0 | Chromium 47 |
| 2018 | 4.0 | Chromium 56 |
| 2019 | 5.0 | Chromium 63 |
| 2020 | 5.5 | Chromium 69 |
| 2021 | 6.0 | Chromium 76 |
| 2022 | 6.5 | Chromium 85 |
| 2023 | 7.0 | Chromium 94 |
| 2024 | 8.0 | Chromium 108 |
| 2025 | 9.0 | Chromium 120 |
| 2026 | 10.0 | Chromium 130 |

**Where to start testing.** The [TV build](../../vite.config.tv.ts) targets
`chrome 85` by default. Start with a 2022 set. Verify media playback on
each intended model year before choosing a store minimum.

## Two things the web bundle must do for this package to work

1. **Load local scripts.** `npm run build:tv` emits classic scripts and relative paths.
   The normal `npm run build` uses `<script type="module">`, which can leave a `file://`
   widget blank. `stage.mjs` rewrites root-absolute `src` and `href` in `index.html` only.
2. **Read the gateway address.** The [API client](../../src/lib/api/base.ts) reads
   `window.__EMERALD_CONFIG__.apiBaseUrl`, also available from `EmeraldTV.getServerUrl()`.
   A saved address overrides the package's `EMERALD_SERVER_URL` default. If neither is set,
   the [first-run form](../shared/emerald-setup.html) asks for it. If the health check fails,
   verify the address separately before pressing **Connect** again to save it.

## Signing and installing (needs the owner's Samsung account)

These steps still need a certificate and a TV for verification.

1. Install Tizen Studio with the *TV Extensions* and *Samsung Certificate Extension* packages.
2. Put the TV in Developer Mode (Apps, type `12345`, enter the PC's IP) and note the TV's **DUID**.
3. In Certificate Manager create a **Samsung** certificate profile (not a "Tizen" one: Samsung TVs reject
   those): an author certificate, and a distributor certificate that lists the DUID of every test TV. This
   signs in with the Samsung developer account.
4. Set `TIZEN_PROFILE` to the profile name, `TV_IP` to the device address and
   `TV_NAME` to the target name. From the repository root, follow
   [Samsung’s repackaging procedure](https://developer.samsung.com/smarttv/develop/getting-started/using-sdk/command-line-interface.html)
   in a fresh directory. The unsigned widget from this build contains no
   signature files. Keep it separate from the signed output.

   ```sh
   (
     set -eu
     project=$(mktemp -d /tmp/emerald-tizen.XXXXXX)
     echo "Building in $project"
     unzip -q clients/build/emerald-tizen-unsigned.wgt -d "$project"
     test -f "$project/config.xml"
     tizen build-web -- "$project"
     build="$project/.buildResult"
     tizen package -t wgt -s "${TIZEN_PROFILE:?Set TIZEN_PROFILE}" -- "$build"
     set -- "$build"/*.wgt
     test "$#" -eq 1
     test -s "$1"
     sdb connect "${TV_IP:?Set TV_IP}"
     tizen install -t "${TV_NAME:?Set TV_NAME}" --name "${1##*/}" -- "$build"
   )
   ```
5. Store release goes through Samsung Apps TV Seller Office (app registration fixes the package id; Samsung
   re-signs with the store certificate after review).

<details>
<summary>Which widget goes on the Samsung TV?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  bundle["dist-tv"] --> stage{{"Stage assets and config.xml"}}
  stage --> widget["Unsigned widget"]
  widget --> unpack["Extract into a fresh directory"]
  unpack --> build["tizen build-web"]
  build --> packageTV{{"Sign the build result"}}
  certificate["Samsung profile with the TV DUID"] --> packageTV
  packageTV --> signed["Signed widget"]
  signed --> install["tizen install"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class bundle,certificate request
  class widget decision
  class signed,install gateway
  class stage,unpack,build,packageTV service
```

</details>

## Verified here / not verified

- Verified: manifest rules and archive layout (`npx vitest run tests/contracts/clients-packaging.test.ts`);
  the packaged page loads in headless Chromium, key codes 13/37-40/10009 reach page listeners as trusted
  events, media keys are registered against a stubbed `tizen` object, Back falls back to history then exit,
  first-run form is usable with D-pad + OK (`node clients/test/verify-packages.mjs`).
- Not verified: installation, signing, a real Tizen engine, the real remote, playback (codecs, 4K/HDR,
  surround), memory limits and pairing on the TV's own web runtime. The gateway already
  [supports packaged pairing](../README.md#packaged-tv-pairing-and-cors) without cookies.
  Keep `null` out of `ALLOWED_ORIGINS`.

## Sources

- Samsung, Configuring TV Applications (config.xml): <https://developer.samsung.com/smarttv/develop/guides/fundamentals/configuring-tv-applications.html>
- Samsung, Remote Control (key registration, `tv.inputdevice` privilege): <https://developer.samsung.com/smarttv/develop/guides/user-interaction/remote-control.html>
- Samsung, TVInputDevice API: <https://developer.samsung.com/smarttv/develop/api-references/tizen-web-device-api-references/tvinputdevice-api.html>
- Samsung, Importing Web Applications (`required_version` "2.3" for all TVs since 2015): <https://developer.samsung.com/smarttv/develop/getting-started/creating-tv-applications/importing-tv-applications.html>
- Samsung sample `config.xml`: <https://github.com/Samsung/TizenTVApps/blob/master/TVDemoAvPlayer/config.xml>
- [Samsung web engine versions by model year](https://developer.samsung.com/smarttv/develop/specifications/web-engine-specifications.html)
