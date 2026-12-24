# Fire TV: Fire OS or Vega OS? (decision for the owner)

*Researched 2026-12-22. Amazon's own pages could not be opened from the build sandbox
(`developer.amazon.com` is not an allowed host), so the Amazon sources below were read as web-search
excerpts, not in full. Where only third-party sites say something, that is stated.*

## Finding

1. **Amazon now ships Fire TV sticks that do not run Android.** Vega OS is Amazon's own Linux-based
   system. Amazon's announcement (September 2025) calls the **Fire TV Stick 4K Select** the "first to run
   Vega OS", and its July 2026 developer guide still names that stick as the test device.
   Third-party reporting (AFTVnews, 9to5Google and others; not confirmed against an Amazon page here) adds
   the **Fire TV Stick HD (2026)** and the **Fire TV Stick 4K 3rd generation (2026)**, and says Amazon
   intends every future Fire TV *Stick* to run Vega.
2. **Fire OS (Android) devices stay on Fire OS.** No update moving an existing Fire OS device to Vega has
   been announced. Reported as still Fire OS: Fire TV Stick 4K Max (2nd gen), Fire TV Stick 4K Plus (the
   renamed 2nd-gen 4K), Fire TV Cube (3rd gen), and Fire TV Edition televisions. The APK built by this
   project targets these.
3. **A Vega device cannot run this APK.** Vega apps are built with the Vega SDK ("Vega Developer Tools",
   Vega Studio / `vega build`) and packaged as **`.vpkg`** files, one per CPU architecture (armv7 for the
   stick, aarch64, x86_64 for the virtual device). Amazon documents three ways to write one: React Native
   for Vega (React Native 0.72 at announcement), **a web app inside the Vega WebView component**
   (`@amazon-devices/webview`, with `injectJavaScript` / `onMessage` messaging), or native code. APK
   sideloading as on Fire OS does not exist; development builds are loaded with the Vega tools by a
   registered developer, and distribution is the Amazon Appstore.
4. **There is a bridge, but not one this project can count on.** Amazon's Cloud App Program streams
   selected Fire OS apps from Amazon's cloud to Vega devices. The app must already be published in the
   Amazon Appstore and Amazon decides eligibility.

## What it means here

- The Android project covers Android TV / Google TV and every Fire TV on Fire OS. It does **not** cover
  the Vega sticks, which are the cheapest sticks Amazon currently sells and, by the reporting above, the
  future of the stick line.
- The shortest path to Vega is the same one taken for Tizen, webOS and Android: host the web client's TV
  bundle in a WebView. On Vega that is a small React Native for Vega shell around `@amazon-devices/webview`.
  The existing shim contract (`window.EmeraldTV`, Back as a cancelable `keydown`) would carry over; the
  shell would implement `exit` and the server-address storage through `onMessage`.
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
- Build an app (`.vpkg` output per architecture, `vega build`): <https://developer.amazon.com/docs/vega/0.24/build-an-app.html>
- Amazon Cloud App Program: <https://developer.amazon.com/docs/cloud-app-program/amazon-cap>

Third-party (model list, sideloading, "all future sticks"):

- AFTVnews, 3rd-gen Fire TV Stick 4K runs Vega OS: <https://www.aftvnews.com/amazon-announces-new-3rd-gen-fire-tv-stick-4k-running-vega-os-with-an-all-new-remote/>
- 9to5Google, Amazon will ditch Android on all future Fire TV Sticks: <https://9to5google.com/2026/04/17/amazon-fire-tv-android-vega-switch/>
- Fire OS (Wikipedia): <https://en.wikipedia.org/wiki/Fire_OS>
- Per-model table: <https://www.marketcast.co/blog-fire-tv-vega-os-or-fire-os.html>

Points on which the third-party sources disagree with each other: whether any form of ADB sideloading
works on Vega for non-developers, and some model dates. Check the device's own About screen.
