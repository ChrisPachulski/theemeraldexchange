# Fire TV: Fire OS or Vega OS? (decision for the owner)

Check **Settings → My Fire TV → About** before building. The [Android TV
APK](README.md) is for Fire OS. A Vega OS device needs a separate app.

The original research on 2026-12-22 used search excerpts. The model entries
below were checked against [Amazon’s device table](https://developer.amazon.com/docs/device-specs/identify-fire-tv-devices)
on 2026-12-27. They identify the operating system. Playback on the hardware
still needs a device test.

## Finding

1. **The model year matters.** The Fire TV Stick HD with Alexa Voice Remote
   (2024, `AFTSS`) runs Fire OS. The HD (2026, `AFTCL001`) runs Vega OS,
   as do the 4K Select (2025, `AFTCA002`) and 4K third generation (2026,
   `AFTCR001`). Amazon’s July 2026 guide uses the 4K Select for testing.
2. **Fire OS runs Android apps.** Examples include the 4K Max second
   generation (`AFTKRT`), 4K Plus (`AFTMA08C15`) and Cube third generation
   (`AFTGAZL`). Check the model ID for a television or any other stick.
3. **Vega OS requires a separate build.** Amazon’s [porting guide](https://developer.amazon.com/apps-and-games/blogs/2026/10/port-your-tv-app-to-react-native-with-adbt)
   describes its Linux-based runtime and the WebView route for web apps.
   The [Vega tools](https://developer.amazon.com/docs/vega/2.0/build-an-app)
   produce `.vpkg` files per architecture. Use `armv7` for the stick and
   `aarch64` or `x86_64` for the matching virtual device. A developer can
   [run a build](https://developer.amazon.com/docs/vega/2.0/run-apps)
   before submitting it to the Amazon Appstore.
4. **There is a bridge, but not one this project can count on.** Amazon's Cloud App Program streams
   selected Fire OS apps from Amazon's cloud to Vega devices. The app must already be published in the
   Amazon Appstore and Amazon decides eligibility.

## What it means here

- The [Android TV APK](README.md) targets Android TV, Google TV and Fire OS with
  [API level 22 or newer](app/build.gradle). That is an installation floor. The WebView,
  remote and media decoders still need tests on each model. Vega OS sticks require a
  separate package.
- One route to test is hosting the TV bundle in a React Native for Vega
  shell around [Vega WebView](https://developer.amazon.com/docs/vega/2.0/overview-of-webview).
  The shell would need to support the [shared interface](../README.md#join-contract-with-the-tv-mode-web-build)
  (`window.EmeraldTV`, Back as a cancelable `keydown`), relay messages and
  implement `exit` and server-address storage.
- Costs that are not known yet: whether the Vega WebView plays the server's HLS (Media Source Extensions,
  HEVC, E-AC-3) on a 1 GB stick, Appstore review of an app that points at a private server, and the Vega
  SDK's own platform requirements for the build machine.

## Decision needed

Whether to build a Vega shell now, later, or not at all. Inputs the owner has and this document does not:
which Fire TV devices the household and invited members actually own (Settings, My Fire TV, About shows
"Fire OS n" or "Vega OS"), and whether Amazon Appstore distribution is wanted at all. **No Vega app was
built.**

## Sources

Amazon (primary):

- Announcing Vega OS (Sept 2025): <https://developer.amazon.com/apps-and-games/blogs/2025/09/announcing-vega-os>
- Guide to building for Fire TV on Vega OS (July 2026): <https://developer.amazon.com/apps-and-games/blogs/2026/07/guide-to-building-for-fire-tv-on-vega-os>
- React Native for Vega overview: <https://developer.amazon.com/docs/vega/2.0/vega-rn-overview.html>
- Vega WebView overview: <https://developer.amazon.com/docs/vega/2.0/overview-of-webview>
- [Build a Vega app for each architecture](https://developer.amazon.com/docs/vega/2.0/build-an-app)
- Amazon Cloud App Program: <https://developer.amazon.com/docs/cloud-app-program/amazon-cap>

The original third-party reporting includes forecasts about future sticks.
Use Amazon’s device table and the device itself for a purchase or build decision.

- AFTVnews, 3rd-gen Fire TV Stick 4K runs Vega OS: <https://www.aftvnews.com/amazon-announces-new-3rd-gen-fire-tv-stick-4k-running-vega-os-with-an-all-new-remote/>
- 9to5Google, Amazon will ditch Android on all future Fire TV Sticks: <https://9to5google.com/2026/04/17/amazon-fire-tv-android-vega-switch/>
- Fire OS (Wikipedia): <https://en.wikipedia.org/wiki/Fire_OS>
- Per-model table: <https://www.marketcast.co/blog-fire-tv-vega-os-or-fire-os.html>

Points on which the third-party sources disagree with each other: whether any form of ADB sideloading
works on Vega for non-developers, and some model dates. Check the device's own About screen.
