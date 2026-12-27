# Device day: one sitting, every screen

Use this checklist on real hardware. The [lab checks](README.md#what-the-lab-checks-cover)
cover builds and simulations. No device results are recorded here. Start the slow account and
certificate steps the day before. For a longer pass, use the [Roku](roku/DEVICE-TEST.md)
and [Android phone](android/DEVICE-TEST.md) scripts.

## The day before

- [ ] **Server.** Use a gateway with [packaged pairing](README.md#packaged-tv-pairing-and-cors)
      reachable from the devices. Check `/api/version` from a computer on that network for
      `accepting_device_pairs: true`. This confirms configuration only. Older gateways can
      reject packaged TV requests with `bad_origin`. Android TV requires HTTPS.
- [ ] **Media.** Pick a movie, a show with at least two episodes (four for the full phone test),
      a title with two audio tracks and a text subtitle, a 4K HDR title and live TV with guide data.
- [ ] **Approval.** Sign in to the web client on a phone or laptop. Use a profile with access to the test media.
- [ ] **Computer.** On the same network, prepare Node 26 or newer, `adb`, JDK 17–24,
      `ANDROID_HOME` pointing to an SDK with platform 35 and build-tools 35, Tizen Studio with
      the TV and Samsung Certificate extensions, and LG's CLI (`npm i -g @webos-tools/cli`).
- [ ] **Samsung.** Prepare a developer account and a [Samsung certificate profile](tizen/README.md)
      listing the TV's DUID.
- [ ] **LG.** Sign in to Developer Mode on the TV with an LG developer account.
- [ ] **Chromecast.** Start [steps 1–5](chromecast/README.md#owner-steps) early.
      Register the receiver address and Chromecast serial number with Google, wait for
      *Ready For Testing*, then restart the device. Set `VITE_CAST_APP_ID` to the registered
      ID and rebuild the web client.
- [ ] **Build the apps from the repository root.**

  ```sh
  npm ci &&
  npm run build:tv &&
  scripts/build-clients.sh dist-tv &&
  (cd clients/roku && npm ci && npm test && npm run package)
  ```

  Check each `PASS` path from the [build script](../scripts/build-clients.sh).
  `SKIP` means the APK was not built. `FAIL` points to a build error.
  Roku prints its own ZIP path. The Cast archive alone does not enable casting.

## Install

| Device | Prepare the device | Install and start |
|---|---|---|
| Samsung, 2022 or later | Apps, type `12345`, Developer Mode on, enter the computer's IP, restart the TV | From the repository root, follow [signing and installation](tizen/README.md#signing-and-installing-needs-the-owners-samsung-account) with the TV's IP, name and certificate profile. |
| LG, 2022 or later | Turn on Dev Mode and Key Server in the Developer Mode app | Use the [LG install commands](webos/README.md#installing-on-a-tv-needs-the-owners-lg-developer-account) with the `.ipk` path from this build. |
| Android TV | In Settings → About, press OK on Build seven times. Enable USB or network debugging in Developer options. | For network debugging set `TV_IP` and run `adb connect "$TV_IP"`. Then run `adb install -r clients/build/emerald-androidtv-debug.apk`. |
| Fire TV on Fire OS | In Settings → My Fire TV → About, press OK on the device name seven times. Enable ADB debugging in Developer options. | Same as Android TV. Sticks that run Vega OS cannot install it ([androidtv/FIRE-TV.md](androidtv/FIRE-TV.md)) |
| Android phone (Android 8 or later) | In Settings → About phone, tap Build number seven times. Enable USB debugging in Developer options. | `adb install -r clients/build/emerald-android-debug.apk`. Use touch for the [phone tests](android/DEVICE-TEST.md). |
| Roku | Home x3, Up x2, Right, Left, Right, Left, Right. Set a password. | [Set `ROKU_HOST` and `ROKU_PASSWORD`](roku/DEVICE-TEST.md#before-you-start). Run `(cd clients/roku && npm run deploy)`. |

If several Android devices are connected, use `adb devices` and specify the target
with `adb -s <serial> install -r <apk>`.
Chromecast loads the [hosted receiver](#chromecast) directly.

## The same ten steps on every device

Use the remote, or touch on the phone. Enter **P** for pass, **F** for fail or the
requested measurement. For unsupported or untested steps, enter **SKIP** and the reason.

1. Enter the gateway address if prompted. If **Connect** reports an error on a packaged TV,
   check the address independently. A second press saves it without verification.
   Match the code on the device with the signed-in browser, choose **Link device** and check
   that Home opens by itself.
2. Close the app fully and start it again. It is still signed in.
3. Visit Home, Movies, TV, Live and Search where available, then return. Check focus on TVs and poster loading on every device.
4. Play the movie. **Time it from OK or Play to the first moving picture.** Do this three times and record the middle value.
5. Pause, play, skip forward and back twice. Sound stays in step with the picture.
6. Switch the audio track, then turn a subtitle on and off.
7. Stop part way. Open it again from Continue watching. It resumes within a few seconds of where you stopped.
8. Tune a channel from the guide, then change channel. Time each selection to first picture.
9. Press Back from inside the player until the app exits. It never exits early or gets stuck.
10. Play the 4K HDR title for 15 minutes. Count the pauses to buffer. Check whether the TV shows its HDR badge
    and what the sound system reports.

At step 9 pay special attention to LG 2022 sets. [One forum report](webos/README.md#sources)
describes Back failing to reach the app.

## Chromecast

Use Chrome on the same network. Sign in to the web client outside TV mode.
Record each result separately from the installed apps.

1. Open `/cast/index.html` on the web site. Check for the dark receiver page with
   `<cast-media-player>` in its source. This confirms only that the receiver was published.
2. Verify the [eight-digit hexadecimal application ID](chromecast/README.md#owner-steps)
   against the registered receiver. Play a library movie with no family filters active and no
   review in progress. Look for **Cast to a TV** in the player header after discovery.
3. Skip to the middle and cast. **Time it from picking the device to the first moving picture.** It starts
   where the browser was.
4. Pause, play, skip forward and back, volume. Drag the seek bar to near the end, then back to the start.
   Each lands where asked; write how long the two long jumps take.
5. Switch the audio track, then subtitles on and off, on the title that has them.
6. Close the panel and browse; the bar stays. Reload the page; the bar comes back and still controls the TV.
7. Stop casting. The browser goes on from the same point. Continue watching shows it too.
8. With autoplay enabled and the sender page open, cast an episode that has a successor.
   Seek to its last minute. The next episode starts on the TV by itself.
9. Cast a live channel; change channel from the panel. Time both.
10. While casting, unplug the Chromecast. The bar says so and "Play here" goes on in the browser.
11. Cast the 4K HDR title for 15 minutes. Count pauses; check the TV's HDR badge.
12. Leave a film paused on the TV for 10 minutes, then play.

If step 2 fails, check the sender's build and runtime IDs, the player's eligibility and
Chrome's own Cast device list. For an unpublished receiver, confirm *Ready For Testing*
and restart the Chromecast. If the TV shows the logo without a picture, add `?debug` to
the receiver address in Google's console and open `chrome://inspect` to read its log.
Keep link codes and stream URLs out of shared reports.

## Results

| Step | Samsung | LG | Android TV | Fire TV | Roku | Android phone |
|---|---|---|---|---|---|---|
| Model, year, software version | | | | | | |
| 1 Pair | | | | | | |
| 2 Still signed in | | | | | | |
| 3 Browse | | | | | | |
| 4 Movie, seconds to picture | | | | | | |
| 5 Pause and skip | | | | | | |
| 6 Audio and subtitles | | | | | | |
| 7 Resume | | | | | | |
| 8 Live, seconds to picture | | | | | | |
| 9 Back and exit | | | | | | |
| 10 Stalls in 15 min, HDR, sound | | | | | | |

For any **F**, record the last three keys or taps and photograph the screen.
Redact addresses, link codes and credentials before sharing.

For comparison, time steps 4 and 8 on the Apple TV app with the same titles.
