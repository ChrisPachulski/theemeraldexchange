<div align="center">

# The Emerald Exchange for Android phones

<em>Pair on the phone. Keep your place when the player moves into a corner.</em>

</div>

The native phone app uses Kotlin, Jetpack Compose and Media3 ExoPlayer. It talks to
your server through the same API as the web client. For a TV, use the separate
[Android TV WebView app](../androidtv/README.md).

The recorded checks use a JVM and Android build tools. Follow the [phone checklist](DEVICE-TEST.md)
to verify playback, Keystore, picture-in-picture, audio focus and accessibility on hardware.

```
core/   pure Kotlin/JVM: API client, models, link-code state machine, playback lifecycle, resume and
        seek maths, capability rules, guide windowing, WebVTT, error messages
app/    Android: Compose UI, ExoPlayer, MediaCodecList, Keystore, picture-in-picture
```

## Build and check

Run from the repository root with JDK 17–24. The Gradle 8.14.3 wrapper does not run
on JDK 25. Set `GRADLE` to override it. For UI and APK checks, set `ANDROID_HOME` to an
SDK with platform 35 and build-tools 35. The native app builds without `dist-tv/`.

For the JVM-only `core` and `gateway` checks on a machine without an Android
SDK, set `export GRADLE_ARGS=--configure-on-demand` as in the
[integration workflow](../../.github/workflows/e2e-integration.yml). This
keeps the check focused on the core module.

```sh
clients/android/check.sh core         # unit tests, tests/vectors/api-*.json, playback lifecycle
clients/android/check.sh ui           # UI journeys and real ExoPlayer under Robolectric
clients/android/check.sh apk          # debug APK, lint, permissions, SDK levels
```

Run `clients/android/check.sh all` for all three checks in order.
The standalone APK lands at `clients/android/app/build/outputs/apk/debug/app-debug.apk`.
Robolectric renders invented titles into `clients/android/screenshots/`. These images
are excluded from version control.

The separate [gateway check](gateway-check.ts) needs Node 26 or newer, the repository's
npm dependencies and a gateway binary. It starts a local gateway with temporary databases
and simulated upstream services.

```sh
npm ci &&
cargo build -p gateway --bin eex-gateway &&
EEX_GATEWAY_BIN=target/debug/eex-gateway clients/android/check.sh gateway
```

The app uses `minSdk 26` for picture-in-picture and `targetSdk 35`. The application ID
is a placeholder. Set `-PemeraldPhoneApplicationId` before the first release, as it becomes
permanent. See [the Gradle configuration](app/build.gradle.kts) for `-PemeraldKeystore`
and the other release signing properties. Keep them out of source control.

<details>
<summary>Which credential travels with a phone playback request?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  phone["Paired Android phone"] --> request["Ask the gateway for a playback grant"]
  request -->|"Bearer at the configured origin"| grant{"Stream URL stays on that origin?"}
  grant -->|"No"| refuse["Refuse playback"]
  grant -->|"Yes"| token["Use the stream URL and its token"]
  token --> player["ExoPlayer"]
  player -->|"Startup fails"| retry["Request H.264 and AAC"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  class phone,request request
  class grant decision
  class refuse,retry service
  class token,player gateway
```

</details>

## How it behaves

**Address and transport.** No scheme means https; a private address or local name also tries http. http to a
public host is refused. Android's cleartext switch cannot name an address typed at run time, so it is on in the
manifest and the rule is enforced in the one HTTP client (`Api.kt`, `ServerAddress.kt`): cleartext only to the
configured origin, whose name must also resolve to a private address, and no redirects.

**Pairing.** The phone checks `accepting_device_pairs` on `/api/version`. Compare the
code with the signed-in browser and approve the link. The browser leaves admin controls
off by default. Use **Change server** on the code screen to choose another address.

**Credentials.** The bearer goes to the configured origin only. Stream URLs from a grant carry `?t=` and get no
bearer; a grant that points at another host is not played. The token is sealed with AES-GCM under an Android
Keystore key and tied to the server's address. A `401 unauthenticated` returns to the code screen. Signing out
revokes the token on the server first, and says so when the server could not be told.

**Playback.** The app declares what `MediaCodecList` and the screen report (`Capabilities.kt` has the rules). A
transcode session's clock starts at its offset, so positions, progress and seeks are converted to title time; a
seek outside what the session holds starts a new one. If a title fails to start, it is asked for again in
H.264/AAC. Leaving the app without picture-in-picture stops the session and frees the transcoder or tuner;
coming back resumes paused (a channel resumes playing). There is no audio-only background playback.

**Subtitles.** The app draws the server's WebVTT files itself, in title time. Text tracks inside a directly
played file go through ExoPlayer.

**Audio languages.** The server adds a title's other languages only to a transcode session that starts at the
beginning (`alt_audio_advertisable`, `crates/transcoder/src/session.rs`), so a resumed title may offer one. The
picker says so.

**Rating limits and DVR.** The app hides titles above the profile's rating limit and
hides live TV under a cap. The server enforces access. Recordings require live access
and DVR enabled. Scheduling, cancelling and deleting also require admin controls on
this device. See the [access rules](core/src/main/kotlin/exchange/emerald/core/Shelves.kt).

## Not here

Requesting titles, watchlist, music, downloads, casting, chapters, skip-intro, scrub previews, quality cap,
channel favourites, catch-up and channel logos (many are plain http on other hosts).
