# Roku channel: on-device test script

Nothing in this channel has run on a Roku yet. The logic (URLs, JSON mapping,
pairing state machine, resume and seek maths, guide layout) is unit-tested off
the device, and every request is checked against the Rust routers, but the
screens, focus, playback, captions and audio switching are unproven until you
run this script on real hardware. Each step says what to expect and what to
write down.

## Development dependencies

Run `npm ci` and `npm test` in `clients/roku`. The test checks the saved
request list. If the channel intentionally changes a request, use
`npm run requests` and inspect the diff before committing it.

The BrightScript interpreter uses `nanomatch` and `snapdragon`. The scoped
`source-map-resolve` pin keeps their CommonJS interface without pulling in
the flagged URI decoder. Revisit it when the interpreter drops that chain.
Use `npm audit` in this directory to check the separate lockfile.

## Before you start

You need:

- A Roku in developer mode (on the remote: Home x3, Up x2, Right, Left, Right,
  Left, Right; set a password when asked). Note the IP address it shows.
- A computer on the same network with Node 20+.
- Your server running, with at least: one movie, one show with two or more
  episodes, one title with two audio tracks, one title with a text subtitle
  track, and (if you use it) live TV with guide data.
- A phone or browser already signed in to your server.

Side-load (the address and password stay in your shell or a gitignored
`clients/roku/.env`; they are never committed):

```sh
cd clients/roku
npm ci
ROKU_HOST=<the Roku's IP> ROKU_PASSWORD=<developer password> npm run deploy
```

Keep a debug console open while testing; crashes and `signalBeacon` lines
appear there:

```sh
telnet <the Roku's IP> 8085
```

Have a stopwatch (a phone is fine). Record results in the tables at the end.

## 1. First run and pairing

| # | Do | Expect |
|---|---|---|
| 1.1 | Launch the channel. | Splash (emerald on near-black), then "Enter server address". Console shows `AppDialogInitiate`. |
| 1.2 | Press OK, type a wrong address (for example `nope.invalid`), choose Connect. | A red line saying it couldn't be reached. No crash. |
| 1.3 | Enter your real server address without `https://`. | "Link this Roku" with an 8-character code shown as `XXXX-XXXX` and your server's link URL, both readable from the couch. |
| 1.4 | Wait and watch the countdown for 20 seconds. | It counts down from about 10:00. |
| 1.5 | On your phone open the URL, enter the code, approve. | Within about 2 seconds the Roku says "Linked" and shows Home. Console shows `AppDialogComplete` then `AppLaunchComplete`. |
| 1.6 | Press Home, relaunch the channel. | Goes straight to Home, no code. |
| 1.7 | (Optional, 10 minutes) Sign out (step 9), reach the code screen, and do not approve. | After the code expires a new code appears by itself, up to three times; then "The code expired" with Get a new code. |
| 1.8 | On the web, remove this Roku from your devices while the channel is on Home, then open any title. | "This device was signed out" and the code screen. |

## 2. Home

| # | Do | Expect |
|---|---|---|
| 2.1 | Look at Home after watching part of something. | Shelves in this order when they have content: Continue watching, Next up, Recently added movies, Recently added shows, Shows picked for you, Movies picked for you. Posters load. |
| 2.2 | Move Left from a shelf. | Focus moves to the menu (Home, Movies, TV Shows, Live TV, Search, Settings). Right returns to the shelves. |
| 2.3 | Select a "picked for you" title that is not in your library. | A note that it isn't in the library yet. Nothing plays. |
| 2.4 | Press Back on Home. | The channel exits to the Roku home screen. |

## 3. Browse

| # | Do | Expect |
|---|---|---|
| 3.1 | Movies. | Poster grid in title order with a count. Scroll to the end of a library larger than 200 titles: more titles keep arriving. |
| 3.2 | Open a movie. | Poster, title, year, rating, overview; Play (or Resume from mm:ss and Play from the beginning). |
| 3.3 | TV Shows, open a show, Seasons and episodes. | Seasons on the left, episodes on the right; watched and part-watched episodes are marked. Specials last. |
| 3.4 | Back from each screen. | One screen back each press, focus where you left it. |

## 4. Play, pause, resume

| # | Do | Expect / record |
|---|---|---|
| 4.1 | Play a movie from the beginning. Start the stopwatch when you press OK, stop at first picture. | **Record Play-to-picture seconds** and whether it was direct play (MP4 H.264) or a transcode. |
| 4.2 | Let it play 2 minutes. | Picture and sound in sync; the bar shows title time and time remaining. |
| 4.3 | Press OK. Wait 30 seconds. Press OK. | Pauses with "Paused"; resumes from the same spot. |
| 4.4 | Pause and leave it until the Roku screensaver starts (use the shortest screensaver wait in Roku settings). Press a key. | Screensaver appears while paused, never while playing. After dismissing it the title is still paused and resumes; if it was paused long enough for the server to drop the session, it restarts by itself at the same spot. |
| 4.5 | Press Back, reopen the same movie. | Offers Resume from the time you left (within about 10 seconds). Resume starts there. |
| 4.6 | Open the same title on the web. | The web shows the same resume position. |

## 5. Seek

| # | Do | Expect / record |
|---|---|---|
| 5.1 | During a transcoded title press Right three times, then OK. | Bar shows "Seek to ..." 30 seconds ahead; playback jumps there. **Record seconds until picture.** |
| 5.2 | Hold Right until the target is about 30 minutes ahead, release, wait 2 seconds. | It seeks without pressing OK. "Preparing ..." may show while the server starts a new session. **Record seconds until picture.** |
| 5.3 | Seek back to near the start. | Same; picture returns. |
| 5.4 | Press Instant Replay. | Jumps back 10 seconds. |
| 5.5 | Repeat 5.1 to 5.3 on a direct-play MP4. | Seeks are quick and never show "Preparing ...". |
| 5.6 | After a seek, check the time shown against a known scene. | Title time is right (not reset to 0:00). |

## 6. Subtitles

| # | Do | Expect |
|---|---|---|
| 6.1 | Play a title with a text subtitle track. Down, Subtitles. | "Off" plus at least one language. |
| 6.2 | Choose the language. | Captions appear within a few seconds and match the speech. |
| 6.3 | Seek 20 minutes ahead (a new session), check captions again. | Still shown and still in sync. If they are missing or early/late here, note it: this is the least certain path. |
| 6.4 | Choose Off. | Captions stop. |

## 7. Audio tracks

| # | Do | Expect |
|---|---|---|
| 7.1 | Play a title with two audio tracks. Down, Audio. | Both tracks listed by language. |
| 7.2 | Choose the other track. | Audio switches within a few seconds; picture continues. |
| 7.3 | If the title is silent or fails to start: Settings, set "Audio track switching" to Off, play again. | Plays with its main track. Note that you had to do this. |

## 8. Next episode

| # | Do | Expect |
|---|---|---|
| 8.1 | Play an episode, seek to the last minute, let it end. | "Next: S.. E.." and the next episode starts from 0:00. |
| 8.2 | During an episode: Down, Next episode. | Same. |
| 8.3 | Back to the show. | The finished episode is marked watched; the show's button now offers the next one. |

## 9. Live TV, guide, DVR

| # | Do | Expect / record |
|---|---|---|
| 9.1 | Live TV. | Categories on the left; a guide with channels down the side and half-hour columns from the current half hour. |
| 9.2 | Move around the guide. | The line under the guide shows the focused programme's time, title and description. |
| 9.3 | OK on a programme, Watch. Stopwatch from OK to picture. | **Record tune seconds.** Picture and sound; bar shows LIVE. |
| 9.4 | Watch 10 minutes. | **Record stalls** (count of "Buffering ..." after the first picture). |
| 9.5 | Back, tune a second channel. | Plays; the first stream is released (your server's sessions view shows one live stream for this Roku). |
| 9.6 | As an admin with DVR enabled: OK on a programme that has not ended, Record this programme. | "Recording scheduled." It appears in the web's recordings list. A member who is not an admin does not see Record. |

## 10. Search, deep links, settings

| # | Do | Expect |
|---|---|---|
| 10.1 | Search, type part of a title, Search. | Rows for Movies, TV Shows, Episodes that match. Up returns to New search. |
| 10.2 | Search, hold the remote's microphone button and say a title. | The text fills in. |
| 10.3 | From your computer: `curl -d '' 'http://<Roku IP>:8060/launch/dev?contentId=movie:<id>&mediaType=movie'` | Channel launches straight into that movie. Back goes to its detail page, Back again to Home. |
| 10.4 | With the channel open: `curl -d '' 'http://<Roku IP>:8060/input?contentId=show:<id>&mediaType=series'` | Jumps to that show's page without relaunching. |
| 10.5 | Same with `contentId=episode:<id>&mediaType=episode` and `contentId=live:<streamId>&mediaType=live`. | Plays the episode / tunes the channel. |
| 10.6 | Settings, Sign out of this Roku, Continue. | Code screen; the web's device list no longer shows this Roku. |
| 10.7 | Settings, Change server. | Asks for a server address again. |

Find ids for 10.3 to 10.5 in the web app's address bar or the server's API.

## What to record

Play-to-picture (seconds, stopwatch from OK to first frame):

| Title | Direct or transcode | Network (LAN / remote) | Run 1 | Run 2 | Run 3 |
|---|---|---|---|---|---|
| | | | | | |

Seek-to-picture (seconds):

| Title | Seek | Run 1 | Run 2 | Run 3 |
|---|---|---|---|---|
| | +30 s (5.1) | | | |
| | +30 min (5.2) | | | |

Stalls per hour: play one title for a full hour without touching the remote
and count every "Buffering ..." after the first picture. Do it once on your
home network and once from outside it.

| Title | Direct or transcode | Network | Stalls in 60 min | Longest stall (s) |
|---|---|---|---|---|
| | | | | |

Live: tune seconds for three channels, and stalls in 10 minutes for each.

Also note, for anything that went wrong: the step number, the Roku model and
OS version (Settings, System, About), and the last 30 lines of the debug
console.

## Before a store submission

Not needed for side-loading, needed to publish: a Roku developer account,
final artwork replacing the generated placeholders in `images/` (the manifest
sizes are 540x405 and 290x218 for the icons, 1920x1080 and 1280x720 for the
splash), and a pass of Roku's own certification tools (Static Analysis and
Channel Behavior Analysis in the developer dashboard) against the packaged
channel.
