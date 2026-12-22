# LG webOS TV

A webOS web app: the web client's static bundle plus `appinfo.json`, packaged as an `.ipk`.

```sh
clients/webos/package.sh [web-assets-dir] [out-dir]   # default dist-tv/ -> clients/build/<id>_<version>_all.ipk
```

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
| `version` | stamped from `package.json` | three dot-separated non-negative integers, no leading zeros |
| `type` / `main` | `web` / `index.html` | `main` is relative to `appinfo.json` |
| `title`, `vendor` | | |
| `icon` / `largeIcon` | 80x80 / 130x130 PNG | placeholders rendered from the brand mark (`clients/shared/make-icons.mjs`) |
| `bgColor`, `iconColor`, `splashBackground`, `resolution` | `1920x1080` | |
| `disableBackHistoryAPI` | `true` | see below |
| `requiredACG` | `[]` | no Luna bus APIs are called; `ares-package` warns when the field is absent |

### Back key (461): the contract

By default webOS maps the remote's Back button to `history.back()` and the page never sees a key. With
`"disableBackHistoryAPI": true` the platform stops doing that and delivers `keydown` with **`keyCode 461`**;
from then on the app is responsible for Back, including leaving the app from its first screen.

- The page gets `keydown` 461. `preventDefault()` means the page owns it; at its root it calls
  `EmeraldTV.exit()`.
- Unclaimed, `emerald-platform.js` calls `history.back()`, and when no navigation follows, hands Back to
  the system with `PalmSystem.platformBack()` (what `webOS.platformBack()` from LG's webOSTV.js calls), which
  returns to the launcher. `webOSTV.js` itself is not bundled; add it if the TV UI needs other webOS services.
- Enter is 13, arrows 37 to 40, Play 415, Pause 19, Stop 413, Rewind 412, Fast-forward 417. No registration.

A forum thread reports Back not being delivered on some 2022 (webOS 7.3.0) sets even with the flag; there
is no confirmed fix in what could be read. Treat Back on a real 2022 set as a required device test.

## Installing on a TV (needs the owner's LG developer account)

Not done here.

1. Install the *Developer Mode* app from the LG Content Store on the TV, sign in with an LG developer
   account, turn Dev Mode on (the session expires and has to be extended periodically).
2. `ares-setup-device` (add the TV), `ares-novacom --device <tv> --getkey` (passphrase from the app).
3. `ares-install --device <tv> clients/build/com.example.emerald.tv_<version>_all.ipk` and
   `ares-launch --device <tv> com.example.emerald.tv`; `ares-inspect` opens the remote debugger.
4. Store release: LG Seller Lounge.

## Verified here / not verified

- Verified: `appinfo.json` rules, icon sizes, archive layout from both builders
  (`npx vitest run tests/contracts/clients-packaging.test.ts`); the packaged page loads in headless
  Chromium, key codes 13/37-40/461 reach page listeners, Back falls back to history then
  `PalmSystem.platformBack()` (stubbed), first-run form works with D-pad + OK
  (`node clients/test/verify-packages.mjs`).
- Not verified: installation, a real webOS engine and remote, playback, memory limits, cross-origin
  requests from the packaged page.

The same two requirements on the web bundle as for Tizen apply: classic (non-module) scripts with relative
paths, and the server address read from `window.__EMERALD_CONFIG__.apiBaseUrl`.

Engine by webOS version, for choosing a floor (recalled, **not re-verified here**): webOS 3.x (2016/17)
Chromium 38, 4.x (2018/19) Chromium 53, 5 (2020) Chromium 68, 6 (2021) Chromium 79, 22 Chromium 87,
23 Chromium 94, 24 Chromium 108, 25 Chromium 120. webOS has no manifest field equivalent to Tizen's
`required_version`; the floor is set per model year in Seller Lounge.

## Sources

- LG, appinfo.json reference: <https://webostv.developer.lge.com/develop/references/appinfo-json>
- LG, Back Button guide (`disableBackHistoryAPI`): <https://webostv.developer.lge.com/develop/guides/back-button>
- LG, webOSTV.js `platformBack`: <https://webostv.developer.lge.com/develop/references/webostvjs-webos>
- LG, ACG guide (`requiredACG`): <https://webostv.developer.lge.com/develop/guides/acg-guide>
- LG forum, Back key 461 on a 2022 model: <https://forum.webostv.developer.lge.com/t/unsupported-back-key-on-lg-2022-model/3543>

Read through web-search excerpts; the LG site itself was not reachable from the build sandbox.
