# Android phone: on-device test script

The [JVM checks](README.md#build-and-check) cover logic, requests and screens.
Decoding, the Keystore, audio focus, picture-in-picture, media buttons and TalkBack still
need hardware. Record the model, Android version and a pass, failure or reason for skipping each row.

Use an Android 8 or newer phone with USB debugging, a gateway that accepts device pairing
and a browser signed in to that server. Prepare a movie, a show with **four consecutive
playable episodes**, two audio languages and text subtitles. Include HEVC, HDR and live TV
where available.

From the repository root with `ANDROID_HOME` set, build and install the standalone APK.

```sh
clients/android/check.sh apk &&
adb install -r clients/android/app/build/outputs/apk/debug/app-debug.apk
```

Launch the app, then check its crash log. Replace the default ID below if you changed
`emeraldPhoneApplicationId`. No token should appear in the log.

```sh
adb logcat --pid="$(adb shell pidof com.example.emerald.phone)"
```

## Sign-in

| # | Do | Expect |
|---|---|---|
| 1.1 | Enter `http://` and a public host name. | Refused, asks for https. |
| 1.2 | Enter your server without a scheme. | A code like `ABCD-EFGH` and the link page address. |
| 1.3 | Compare the code with the phone and approve it in the signed-in browser. | Home within a few seconds. |
| 1.4 | Force-stop and reopen; then reboot and reopen. | Home, no code (the Keystore key survived). |
| 1.5 | Remove this phone in the web's device list, then open a title. | "This phone was signed out", and a new code. |
| 1.6 | Approve the new code, return to Home, then choose Settings → Sign out and confirm. | The code screen returns. The phone disappears from the web device list after successful revocation. If offline, check the warning and remove the device on the web. |
| 1.7 | On the code screen, choose **Change server**. If the gateway serves HTTP on the LAN, enter its private address and port. | The phone can connect over HTTP on the private network. |

Approve the current code and return to Home before testing playback.

## Playback

| # | Do | Expect |
|---|---|---|
| 2.1 | Play a movie. | Picture and sound; note the seconds to first frame. |
| 2.2 | Leave after 2 minutes, play it on the web. | The web resumes at the same place, and the reverse. |
| 2.3 | Drag to 80%, then back to 10%. | Both land where asked; the clock stays in title time. |
| 2.4 | Play from the beginning a title with two languages; switch audio. | The language changes. |
| 2.5 | Turn on subtitles, then seek. | In sync before and after. |
| 2.6 | Play HEVC, then HDR if you have it. | Right colours; if only sound plays, note phone model and title. |
| 2.7 | Start the first of four episodes and leave playback untouched. | Episodes two and three start automatically. “Still watching?” appears before the fourth. If there is no next episode, playback ends. |
| 2.8 | Pause for 2 minutes, then play. | Continues. |
| 2.9 | Turn Wi-Fi off for 20 seconds. | Recovers, or offers Try again at the same place. |

## Leaving the app

| # | Do | Expect |
|---|---|---|
| 3.1 | Press Home while playing. | A small window keeps playing, no controls drawn over it. |
| 3.2 | Close that window; look at the server's sessions. | The session is gone within seconds. |
| 3.3 | Lock while playing, unlock. | Paused at the same place. |
| 3.4 | Play, then take a call or start music elsewhere. | Pauses. |
| 3.5 | Unplug headphones; use headset play, pause and next. | Pauses; the buttons work. |

## Live TV

| # | Do | Expect |
|---|---|---|
| 4.1 | Tune a channel. | Picture; note the seconds. |
| 4.2 | Next channel five times quickly. | Lands on the fifth; only one tuner in use. |
| 4.3 | Guide: scroll sideways and down. | Hours and rows move together, smoothly. |
| 4.4 | With live access and DVR enabled, use a phone already authorized for admin controls to record a later programme. Compare with a device paired without admin controls. | The admin device schedules the recording. The other device has no **Record** button, even if an admin approved its link. |

## Reach

| # | Do | Expect |
|---|---|---|
| 5.1 | Rotate on every screen, and during playback. | Nothing lost; video does not restart. |
| 5.2 | Largest font size and display size. | Everything readable and reachable by scrolling. |
| 5.3 | TalkBack: sign in, open a title, play, pause, seek with the slider, pick a subtitle. | All possible by ear; controls stay up. |
| 5.4 | Gesture and three-button navigation; a phone with a cutout. | Nothing under the bars or the cutout. |
