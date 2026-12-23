# The Emerald Exchange for Android phones

A native client: Kotlin, Jetpack Compose, Media3 ExoPlayer. It talks to the member's own server with the
same API as the web client. The WebView TV app is separate: [../androidtv](../androidtv/README.md).

**Never run on a phone.** Everything below was checked on a JVM. What needs a person with a phone is in
[DEVICE-TEST.md](DEVICE-TEST.md).

```
core/   pure Kotlin/JVM: API client, models, link-code state machine, playback lifecycle, resume and
        seek maths, capability rules, guide windowing, WebVTT, error messages
app/    Android: Compose UI, ExoPlayer, MediaCodecList, Keystore, picture-in-picture
```

## Build and check

JDK 17+, `ANDROID_HOME` with platform 35 and build-tools 35. `GRADLE` picks a Gradle; the default is the wrapper.

```sh
clients/android/check.sh core         # unit tests, tests/vectors/api-*.json, playback lifecycle
clients/android/check.sh conformance  # what the client sent, held against contract/openapi.json
clients/android/check.sh ui           # UI journeys and real ExoPlayer under Robolectric
clients/android/check.sh apk          # debug APK, lint, permissions, SDK levels
EEX_GATEWAY_BIN=target/debug/eex-gateway clients/android/check.sh gateway   # against the real gateway
```

`conformance` and `gateway` need the repository's `npm ci`. `screenshots/` comes from `check.sh ui`: rendered
by Robolectric from invented titles, not taken on a device.

minSdk 26 (picture-in-picture), targetSdk 35. The application id is a placeholder; set
`-PemeraldPhoneApplicationId` before the first release, it can never change afterwards. Release signing:
`-PemeraldKeystore` and friends, see `app/build.gradle.kts`.

## How it behaves

**Address and transport.** No scheme means https; a private address or local name also tries http. http to a
public host is refused. Android's cleartext switch cannot name an address typed at run time, so it is on in the
manifest and the rule is enforced in the one HTTP client (`Api.kt`, `ServerAddress.kt`): cleartext only to the
configured origin, whose name must also resolve to a private address, and no redirects.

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

**Rating limits.** A capped profile does not see titles it may not play, nor live TV, as on the web. The server
decides; the app only hides.

## Not here

Requesting titles, watchlist, music, downloads, casting, chapters, skip-intro, scrub previews, quality cap,
channel favourites, catch-up and channel logos (many are plain http on other hosts).
