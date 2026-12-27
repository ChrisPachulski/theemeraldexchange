<div align="center">

# LG webOS TV

<em>The test that matters starts on the remote. Press Back at the first screen.</em>

</div>

The LG package combines the [TV bundle](../README.md#join-contract-with-the-tv-mode-web-build)
with `appinfo.json` in an `.ipk`. Run from the repository root with Node 26 or newer.

## Quick start

```sh
npm ci && npm run build:tv && clients/webos/package.sh dist-tv
```

The [packager](package.sh) takes an optional assets directory and output directory.
Defaults are `dist-tv/` and `clients/build/`. Use the exact path on the last output line.
The default filename is `com.example.emerald.tv_<version>_all.ipk`, with the version
from [package.json](../../package.json). `WEBOS_APP_ID` and `EMERALD_APP_VERSION` override
the ID and version.

## Two builders, one layout

| Builder | When | How |
|---|---|---|
| `ares-package` | on `PATH`, in `clients/webos/node_modules/.bin`, or `ARES_PACKAGE=…` | LG's CLI: `npm i --prefix clients/webos @webos-tools/cli` |
| direct | otherwise (or `WEBOS_PACKAGER=direct`) | `ar` + `tar`, no LG tooling |

`@webos-tools/cli` 3.2.6 **does install from npm** in the build sandbox and `ares-package` ran; it is not a
dependency of this repository, so the default run here used the direct builder. Both were run on the same
input and produce the same archive members and the same file list:

```
ar: debian-binary ("2.0"), control.tar.gz, data.tar.gz
control.tar.gz: control        (Package, Version, Architecture: all, webOS-Package-Format-Version: 2 …)
data.tar.gz:    usr/palm/applications/<id>/…        the app, with appinfo.json
                usr/palm/packages/<id>/packageinfo.json
```

An `.ipk` is not signed by the developer. Developer Mode installs it as is; LG signs store builds.

## `appinfo.json`

| Property | Value | Rule |
|---|---|---|
| `id` | `com.example.emerald.tv` (placeholder, `WEBOS_APP_ID`) | lowercase letters, digits, `-`, `.`; reverse-DNS; must not start with `com.palm`, `com.webos`, `com.lge`, `com.palmdts`. Cannot change after publishing. |
| `version` | stamped from `package.json` by default | three dot-separated non-negative integers, no leading zeros |
| `type` / `main` | `web` / `index.html` | `main` is relative to `appinfo.json` |
| `title`, `vendor` | The Emerald Exchange | Both come from [appinfo.json](appinfo.json) |
| `icon` / `largeIcon` | 80x80 / 130x130 PNG | placeholders rendered from the brand mark (`clients/shared/make-icons.mjs`) |
| `bgColor`, `iconColor` | `#0e1612` | Background and icon colours |
| `splashBackground`, `resolution` | `splash.png`, `1920x1080` | Splash image and app resolution |
| `disableBackHistoryAPI` | `true` | see below |
| `requiredACG` | `[]` | no Luna bus APIs are called; `ares-package` warns when the field is absent |

### Back key (461): the contract

By default webOS maps the remote's Back button to `history.back()` and the page never sees a key. With
`"disableBackHistoryAPI": true` the platform stops doing that and delivers `keydown` with **`keyCode 461`**;
from then on the app is responsible for Back, including leaving the app from its first screen.

- The [TV page](../../src/tv/remote.ts) calls `preventDefault()` when it handles
  `keydown` 461. It leaves Back unclaimed at the root.
- For unclaimed Back, [the shim](../shared/emerald-platform.js) calls `history.back()`.
  If no navigation follows, it hands Back to the system with `PalmSystem.platformBack()`
  to return to the launcher. It can also call `webOS.platformBack()` if available.
  LG's `webOSTV.js` is not bundled. Add it if the TV UI needs other webOS services.
- Enter is 13, arrows 37 to 40, Play 415, Pause 19, Stop 413, Rewind 412, Fast-forward 417. No registration.

A forum thread reports Back not being delivered on some 2022 (webOS 7.3.0) sets even with the flag; there
is no confirmed fix in what could be read. Treat Back on a real 2022 set as a required device test.

<details>
<summary>Where does Back go when the TV page leaves it unclaimed?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  back["Back key 461"] --> page{"Page called preventDefault?"}
  page -->|"Yes"| inside["The page handles Back"]
  page -->|"No"| history["The shim calls history.back"]
  history --> moved{"Did navigation follow?"}
  moved -->|"Yes"| prior["Return to the previous page"]
  moved -->|"No"| os["Hand Back to webOS via platformBack"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class back request
  class page,moved decision
  class inside,prior,os gateway
  class history service
```

</details>

## Installing on a TV (needs the owner's LG developer account)

Installation on an LG TV still needs verification. Have the LG CLI on `PATH`.

1. Install the *Developer Mode* app from the LG Content Store on the TV, sign in with an LG developer
   account, turn Dev Mode on (the session expires and has to be extended periodically).
2. Turn Key Server on in the app. Add the TV with `ares-setup-device`, then set `TV_NAME`
   to its name and `IPK` to the path the packager printed.
3. Use the passphrase from the app when prompted. For a custom ID, keep `WEBOS_APP_ID`
   set to the value used at build time.

   ```sh
   ares-novacom --device "${TV_NAME:?Set TV_NAME}" --getkey &&
   ares-install --device "$TV_NAME" "${IPK:?Set IPK to the package path}" &&
   ares-launch --device "$TV_NAME" "${WEBOS_APP_ID:-com.example.emerald.tv}"
   ```

   Use `ares-inspect` for remote debugging.
4. Publish store releases through LG Seller Lounge.

## Verified here / not verified

- `npx vitest run tests/contracts/clients-packaging.test.ts` checks `appinfo.json`,
  icon sizes and the **direct builder's** archive layout. The comparison with
  `ares-package` 3.2.6 above was a separate build.
- `node clients/test/verify-packages.mjs` loads the packaged page in headless Chromium.
  Keys 13, 37–40 and 461 reach page listeners. The check exercises D-pad setup and
  Back through history to a stubbed `PalmSystem.platformBack()`.
- Not verified: installation, a real webOS engine and remote, playback, memory limits, cross-origin
  requests from the packaged page.

`npm run build:tv` provides classic scripts with relative paths. The app reads
`window.__EMERALD_CONFIG__.apiBaseUrl` from the package shim. If the first-run health
check fails, verify the gateway address separately before pressing **Connect** again
to save it. [Pairing uses a device token](../README.md#packaged-tv-pairing-and-cors).
Keep the `file://` origin `null` out of `ALLOWED_ORIGINS`.

The [TV build](../../vite.config.tv.ts) targets `chrome 85` by default and uses
webOS 22 as its starting point for LG device tests.

Use [LG’s web engine list](https://webostv.developer.lge.com/develop/specifications/web-api-and-web-engine)
to choose test devices. The browser target alone cannot establish playback
support. Confirm the intended model years in Seller Lounge.

| Model year | webOS TV | Chromium |
|---|---|---|
| 2016–2017 | 3.x | 38 |
| 2018–2019 | 4.x | 53 |
| 2020 | 5.x | 68 |
| 2021 | 6.x | 79 |
| 2022 | 22 | 87 |
| 2023 | 23 | 94 |
| 2024 | 24 | 108 |
| 2025 | 25 | 120 |
| 2026 | 26 | 132 |

## Sources

- LG, appinfo.json reference: <https://webostv.developer.lge.com/develop/references/appinfo-json>
- LG, Back Button guide (`disableBackHistoryAPI`): <https://webostv.developer.lge.com/develop/guides/back-button>
- LG, webOSTV.js `platformBack`: <https://webostv.developer.lge.com/develop/references/webostvjs-webos>
- LG, ACG guide (`requiredACG`): <https://webostv.developer.lge.com/develop/guides/acg-guide>
- LG forum, Back key 461 on a 2022 model: <https://forum.webostv.developer.lge.com/t/unsupported-back-key-on-lg-2022-model/3543>

LG documents Back as key code 461. Use the [device checklist](../DEVICE-DAY.md)
to verify how the real remote behaves with this package.
