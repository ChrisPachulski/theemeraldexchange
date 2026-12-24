# Android phone: on-device test script

Nothing here has run on a phone. Logic, requests and screens are tested on a JVM; decoding, the Keystore, audio
focus, picture-in-picture, media buttons and TalkBack are unproven until you run this. Record the phone, the
Android version and, for each row, pass or what happened instead.

You need: a phone with Android 8 or later and USB debugging; your server; a browser already signed in; a movie, a
show with three or more episodes, a title with two audio languages, one with text subtitles, one in HEVC or HDR
if you have it; live TV if you use it.

```sh
ANDROID_HOME=<sdk> clients/android/check.sh apk
adb install -r clients/android/app/build/outputs/apk/debug/app-debug.apk
adb logcat --pid=$(adb shell pidof com.example.emerald.phone)     # crashes; must never show a token
```

## Sign-in

| # | Do | Expect |
|---|---|---|
| 1.1 | Enter `http://` and a public host name. | Refused, asks for https. |
| 1.2 | Enter your server without a scheme. | A code like `ABCD-EFGH` and the link page address. |
| 1.3 | Approve it in the signed-in browser. | Home within a few seconds. |
| 1.4 | Force-stop and reopen; then reboot and reopen. | Home, no code (the Keystore key survived). |
| 1.5 | Remove this phone in the web's device list, then open a title. | "This phone was signed out", and a new code. |
| 1.6 | Settings, Sign out. | The code screen; the phone is gone from the web's device list. |
| 1.7 | If your server has a LAN address, use it as `192.168.x.x:port`. | Works over http, at home only. |

## Playback

| # | Do | Expect |
|---|---|---|
| 2.1 | Play a movie. | Picture and sound; note the seconds to first frame. |
| 2.2 | Leave after 2 minutes, play it on the web. | The web resumes at the same place, and the reverse. |
| 2.3 | Drag to 80%, then back to 10%. | Both land where asked; the clock stays in title time. |
| 2.4 | Play from the beginning a title with two languages; switch audio. | The language changes. |
| 2.5 | Turn on subtitles, then seek. | In sync before and after. |
| 2.6 | Play HEVC, then HDR if you have it. | Right colours; if only sound plays, note phone model and title. |
| 2.7 | Let an episode end. | The next starts; after the third in a row untouched, "Still watching?". |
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
| 4.4 | As an admin, record a later programme; as a plain member, look for Record. | Recording set; no button for the member. |

## Reach

| # | Do | Expect |
|---|---|---|
| 5.1 | Rotate on every screen, and during playback. | Nothing lost; video does not restart. |
| 5.2 | Largest font size and display size. | Everything readable and reachable by scrolling. |
| 5.3 | TalkBack: sign in, open a title, play, pause, seek with the slider, pick a subtitle. | All possible by ear; controls stay up. |
| 5.4 | Gesture and three-button navigation; a phone with a cutout. | Nothing under the bars or the cutout. |
