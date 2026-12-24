# Samsung Tizen TV

A Tizen web app: the web client's static bundle plus `config.xml`, zipped as a `.wgt`.

```sh
clients/tizen/package.sh [web-assets-dir] [out.wgt]   # default dist-tv/ -> clients/build/emerald-tizen-unsigned.wgt
```

The result is **unsigned**. A TV refuses an unsigned widget, so the last step (below) needs the
owner's Samsung account.

## What is in `config.xml`, and why

| Line | Reason |
|---|---|
| `<tizen:application id="<pkg>.EmeraldExchange" package="<pkg>" required_version="…"/>` | App identity. `package` is 10 alphanumeric characters and the id is `<package>.<name>`. `EmrldExch0` is a placeholder (`TIZEN_PACKAGE_ID`); the real one is fixed when the app is registered with Samsung. |
| `<tizen:privilege name="http://tizen.org/privilege/internet"/>` | Network access. |
| `<tizen:privilege name="http://tizen.org/privilege/tv.inputdevice"/>` | Lets `tizen.tvinputdevice.registerKey()` claim the media keys. Without it the call throws and Play/Pause/Rewind/Fast-forward never reach the page. |
| `<access origin="*" subdomains="true"/>` | The server address is typed on the TV at first run, so the origin is not known at build time. |
| `<tizen:profile name="tv"/>` | TV profile. |
| `<tizen:setting … hwkey-event="enable"/>` | Hardware key events (Back) are delivered to the page. |

### Remote keys

`clients/shared/emerald-platform.js` is injected as the first script of `index.html`.

- Arrow keys (37 to 40), Enter (13) and **Back (10009)** are delivered by the platform without registration.
- The shim registers `MediaPlay` (415), `MediaPause` (19), `MediaPlayPause` (10252), `MediaStop` (413),
  `MediaRewind` (412), `MediaFastForward` (417), `MediaTrackPrevious` (10232), `MediaTrackNext` (10233),
  with `registerKeyBatch` where it exists (2016 models onward) and one by one otherwise.
- Back contract: the page gets `keydown` with `keyCode 10009`. If it calls `preventDefault()` it owns Back
  (and calls `EmeraldTV.exit()` at its root). If nobody claims it, the shim calls `history.back()` and,
  when there is nothing to go back to, `tizen.application.getCurrentApplication().exit()`.

### `required_version`: the decision, and what is still the owner's

`required_version` is the lowest Tizen platform version the widget installs on. Samsung's own guidance is
that `"2.3"` reaches every Samsung Smart TV released since 2015, and that the value must be edited by hand
(selecting a newer profile does not change it).

**The manifest default is `2.3`**, for one reason: while the app is being sideloaded for testing, a floor that
is too high only hides TVs you could have tested on. It is a floor for *installing*, not a promise that the
UI *runs*: whether it runs is decided by the TV's browser engine and by what the legacy web bundle
(`npm run build:tv`) is transpiled and polyfilled for.

Before a store submission, raise it to the oldest model year the TV bundle has actually been seen working
on (`TIZEN_REQUIRED_VERSION=5.0 clients/tizen/package.sh …`). Model year to platform, for orientation only
(recalled from Samsung's "Web Engine Specifications" page and a third-party table; **not re-verified here**,
check the Samsung page before relying on it):

| Model year | Tizen | Engine (approx.) |
|---|---|---|
| 2015 / 2016 | 2.3 / 2.4 | WebKit-era, no ES2015 |
| 2017 | 3.0 | Chromium 47 |
| 2018 | 4.0 | Chromium 56 |
| 2019 | 5.0 | Chromium 63 |
| 2020 | 5.5 | Chromium 69 |
| 2021 | 6.0 | Chromium 76 |
| 2022 | 6.5 | Chromium 85 |
| 2023 | 7.0 | Chromium 94 |
| 2024 | 8.0 | Chromium 108 |
| 2025 | 9.0 | Chromium 120 |

**Owner decision: oldest supported model year.** Everything from 2017 on has a Chromium engine with Media
Source Extensions; 2015/2016 sets are a different engine and should be assumed unsupported until proven.

## Two things the web bundle must do for this package to work

1. **Classic scripts, relative paths.** The app is loaded from the widget's files, not from a web server.
   `clients/test/verify-packages.mjs` shows what happens with today's `npm run build` output: its
   `<script type="module">` is refused under `file://` and nothing renders. The TV bundle has to be the
   legacy (non-module) build with relative asset paths. `stage.mjs` rewrites root-absolute `src`/`href` in
   `index.html` only.
2. **Read the server address from the shim**: `window.__EMERALD_CONFIG__.apiBaseUrl` (also
   `EmeraldTV.getServerUrl()`). See `clients/README.md`, "Join contract".

## Signing and installing (needs the owner's Samsung account)

Not done here: no certificate, no TV.

1. Install Tizen Studio with the *TV Extensions* and *Samsung Certificate Extension* packages.
2. Put the TV in Developer Mode (Apps, type `12345`, enter the PC's IP) and note the TV's **DUID**.
3. In Certificate Manager create a **Samsung** certificate profile (not a "Tizen" one: Samsung TVs reject
   those): an author certificate, and a distributor certificate that lists the DUID of every test TV. This
   signs in with the Samsung developer account.
4. Sign and install:
   ```sh
   tizen package -t wgt -s <profile> -- clients/build/emerald-tizen-unsigned.wgt   # re-signs in place
   sdb connect <tv-ip>
   tizen install -n emerald-tizen-unsigned.wgt -t <tv-name>
   ```
5. Store release goes through Samsung Apps TV Seller Office (app registration fixes the package id; Samsung
   re-signs with the store certificate after review).

## Verified here / not verified

- Verified: manifest rules and archive layout (`npx vitest run tests/contracts/clients-packaging.test.ts`);
  the packaged page loads in headless Chromium, key codes 13/37-40/10009 reach page listeners as trusted
  events, media keys are registered against a stubbed `tizen` object, Back falls back to history then exit,
  first-run form is usable with D-pad + OK (`node clients/test/verify-packages.mjs`).
- Not verified: installation, signing, a real Tizen engine, the real remote, playback (codecs, 4K/HDR,
  surround), memory limits, and whether the TV's web runtime lets a `file://` page call the server
  cross-origin (see `clients/README.md`, "Origin and CORS").

## Sources

- Samsung, Configuring TV Applications (config.xml): <https://developer.samsung.com/smarttv/develop/guides/fundamentals/configuring-tv-applications.html>
- Samsung, Remote Control (key registration, `tv.inputdevice` privilege): <https://developer.samsung.com/smarttv/develop/guides/user-interaction/remote-control.html>
- Samsung, TVInputDevice API: <https://developer.samsung.com/smarttv/develop/api-references/tizen-web-device-api-references/tvinputdevice-api.html>
- Samsung, Importing Web Applications (`required_version` "2.3" for all TVs since 2015): <https://developer.samsung.com/smarttv/develop/getting-started/creating-tv-applications/importing-tv-applications.html>
- Samsung sample `config.xml`: <https://github.com/Samsung/TizenTVApps/blob/master/TVDemoAvPlayer/config.xml>
- Third-party model-year table (unofficial): <https://tvapplab.com/blog/samsung-tizen-versions-supported-model-years>

These pages were read through web-search excerpts; the Samsung site itself was not reachable from the
build sandbox.
