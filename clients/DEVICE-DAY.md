# Device day: one sitting, every screen

Everything here needs real hardware, so none of it has been run. The order puts slow account and
certificate steps first; do those the day before. Roku has its own longer script,
[roku/DEVICE-TEST.md](roku/DEVICE-TEST.md); the short pass below is enough for this sitting.

## The day before

- [ ] **Server.** Run a gateway that includes "auth: let the packaged TV apps pair". An older one refuses
      pairing from the Samsung, LG and Android TV apps with `bad_origin`. It must be reachable from the TVs.
- [ ] **Something to play:** a movie, a show with two or more episodes, one title with two audio tracks and a
      text subtitle, one 4K HDR title, and live TV with guide data.
- [ ] **A phone or laptop signed in to that server,** to approve link codes.
- [ ] **Computer** on the same network: Node 20 or later, `adb`, Tizen Studio with the TV and Samsung
      Certificate extensions, and LG's CLI (`npm i -g @webos-tools/cli`).
- [ ] **Samsung:** a developer account, and a *Samsung* certificate profile listing the TV's DUID
      ([tizen/README.md](tizen/README.md)).
- [ ] **LG:** a developer account, signed in to the Developer Mode app on the TV.
- [ ] **Chromecast:** steps 1 to 5 in [chromecast/README.md](chromecast/README.md): register the receiver
      address with Google, get the application id, register the Chromecast's serial number, wait for *Ready
      For Testing* and restart it, set `VITE_CAST_APP_ID` and rebuild the web client. Google's part can take
      a while, so do it first.
- [ ] **Build once:**
      ```sh
      npm ci && npm run build:tv
      ANDROID_HOME=<sdk> scripts/build-clients.sh dist-tv
      (cd clients/roku && npm ci && npm run package)
      ```
      Expect one PASS line per platform.

## Install

| Device | Prepare the device | Install and start |
|---|---|---|
| Samsung, 2022 or later | Apps, type `12345`, Developer Mode on, enter the computer's IP, restart the TV | `sdb connect <tv-ip>`<br>`tizen package -t wgt -s <profile> -- clients/build/emerald-tizen-unsigned.wgt`<br>`tizen install -n emerald-tizen-unsigned.wgt -t <tv-name>` (run it in `clients/build`) |
| LG, 2022 or later | Developer Mode app: Dev Mode on, Key Server on | `ares-setup-device`<br>`ares-novacom --device <tv> --getkey`<br>`ares-install --device <tv> clients/build/com.example.emerald.tv_<version>_all.ipk`<br>`ares-launch --device <tv> com.example.emerald.tv` |
| Android TV | Settings, About, press OK on Build seven times; Developer options, turn on USB or network debugging | `adb connect <tv-ip>`<br>`adb install -r clients/build/emerald-androidtv-debug.apk` |
| Fire TV on Fire OS | Settings, My Fire TV, About, press OK on the device name seven times; Developer options, ADB debugging on | Same as Android TV. Sticks that run Vega OS cannot install it ([androidtv/FIRE-TV.md](androidtv/FIRE-TV.md)) |
| Android phone (Android 8 or later) | Settings, About phone, tap Build number seven times; Developer options, USB debugging on | `adb install -r clients/android/app/build/outputs/apk/debug/app-debug.apk`<br>Touch, not a remote; the longer script is [android/DEVICE-TEST.md](android/DEVICE-TEST.md) |
| Roku | Home x3, Up x2, Right, Left, Right, Left, Right; set a password | `cd clients/roku && ROKU_HOST=<ip> ROKU_PASSWORD=<password> npm run deploy` |

Chromecast has nothing to install: it loads its page from the web client. Its steps are below the table.

## The same ten steps on every device

Use only the remote (on the phone, touch). Write P (pass), F (fail) or a number in the results table.

1. Enter the server address, note the code, approve it on the phone. Home appears by itself. The phone shows
   what is asking and may ask for the code from this screen: type it. Tick "Also allow admin controls on this
   device" only if you want recording and the other admin actions here.
2. Close the app fully and start it again. It is still signed in.
3. Walk through Home, Movies, TV, Live, Search and back. The highlight is always visible; posters load.
4. Play the movie. **Time it from OK to the first moving picture.** Do this three times; write the middle one.
5. Pause, play, skip forward and back twice. Sound stays in step with the picture.
6. Switch the audio track, then turn a subtitle on and off.
7. Stop part way. Open it again from Continue watching. It resumes within a few seconds of where you stopped.
8. Tune a channel from the guide, then change channel. Time OK to picture.
9. Press Back from inside the player until the app exits. It never exits early or gets stuck.
10. Play the 4K HDR title for 15 minutes. Count the pauses to buffer. Check whether the TV shows its HDR badge
    and what the sound system reports.

Watch LG 2022 sets closely at step 9: one forum thread reports Back not reaching apps on them.

## Chromecast

From a computer on the same network, in Chrome, signed in to the web client. Write the result next to each.

1. `https://<web client>/cast/index.html` opens a dark, empty page, not the web client.
2. Play the movie. A Cast button appears at the top right of the player within a few seconds.
3. Skip to the middle and cast. **Time it from picking the device to the first moving picture.** It starts
   where the browser was.
4. Pause, play, skip forward and back, volume. Drag the seek bar to near the end, then back to the start.
   Each lands where asked; write how long the two long jumps take.
5. Switch the audio track, then subtitles on and off, on the title that has them.
6. Close the panel and browse; the bar stays. Reload the page; the bar comes back and still controls the TV.
7. Stop casting. The browser goes on from the same point. Continue watching shows it too.
8. Cast an episode and seek to its last minute. The next episode starts on the TV by itself.
9. Cast a live channel; change channel from the panel. Time both.
10. While casting, unplug the Chromecast. The bar says so and "Play here" goes on in the browser.
11. Cast the 4K HDR title for 15 minutes. Count pauses; check the TV's HDR badge.
12. Leave a film paused on the TV for 10 minutes, then play.

If step 2 fails: is the id in the build (step 1), is the Chromecast *Ready For Testing* and restarted since,
and does Chrome's own Cast menu list it? If the TV shows the logo but no picture, add `?debug` to the
receiver address in Google's console and open `chrome://inspect` to read the receiver's log.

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

For any F, take a photo of the screen and write the last three keys you pressed.

For comparison, time steps 4 and 8 on the Apple TV app with the same titles.
