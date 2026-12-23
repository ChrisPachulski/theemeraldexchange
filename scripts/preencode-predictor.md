# Pre-encode predictor: export, replay, and reading the score

The transcoder encodes on Play, cold. The pre-encode store encodes some titles
overnight so they are ready at Play. The predictor decides which titles, under
a disk budget; the replay grader says how often it would have been right.

Until a real export has been graded, there is no hit rate. The only numbers
that exist come from synthetic households (`demo` below) and say that the code
works, not that pre-encoding pays off here.

## What the export contains

One JSON object a line (`type` tells them apart). No member names, no titles,
no paths.

| `type` | Fields |
| --- | --- |
| `meta` | `schema` (1), `exported_at`, `tz_offset_secs`, `sources` |
| `member` | `member` (`m1`, `m2`, ... in order of sub), `platforms` (platforms of the member's paired devices) |
| `file` | `file_id`, `kind` (`movie` or `episode`), `show_id`, `season`, `episode`, `added_at`, `container`, `video_codec`, `video_codec_tag`, `video_profile`, `video_height`, `hdr_format`, `duration_secs`, `size_bytes`, `audio` (list of `codec`, `channels`, `language`) |
| `play` | `member`, `file_id`, `at`, `position_secs`, `duration_secs`, `completed`, `source` (`emerald_state` or `plex_view`), `profile` (always null from the export) |

Times are Unix seconds. `file_id` and `show_id` are the row ids in `media.db`.
`at` is the end of a play: the last progress report, or the moment Plex marked
the viewing watched. `added_at` is the movie's `added_at`, or the episode
file's modification time (episodes have no added date).

What the databases do not record, and what stands in for it:

- **Which device or client capabilities a play used.** Nothing records this.
  The replay assumes one client profile per member: `apple_native` for a member
  with a paired Apple device, `web_h264` (the browser baseline) for everyone
  else. A member with an Apple TV who also watches in a browser is scored as
  Apple only. `--assume-profile` rescoring with each profile bounds the error.
- **A play log.** `media_watch_state` keeps one row per member and title, the
  latest state. A rewatch overwrites the first viewing, and a title watched
  over three evenings is one row. Plex's `metadata_item_views` is a real log of
  finished viewings; the export reads it for members listed in
  `plex-sync/members`.
- **When a play began.** Derived: a finished play is taken to have run the
  file's length, a part-watched one its position.

The transcoder records the caps each play really sent in `plays.jsonl` in the
store directory (no member id in it). Pass it to the replay as
`--transcode-log plays.jsonl`: a line beside a recorded play of the same file
gives that play its real profile, and a member is then scored with the profile
their plays mostly used. The named profiles (`web_h264`, `web_hevc`,
`apple_native`) are stand-ins for the replay only, modelled on what the web
client's probe and the Apple apps send. They are never written to a queue.

## Grading it (on the NAS; only totals leave)

Viewing history stays at home. The owner runs one command on the NAS:

```sh
/mnt/user/appdata/exchange-backend/scripts/grade-preencode.sh --out preencode-results.json
```

It exports the history read-only into a private temp directory (mode 700,
removed on exit), then runs `preencode-replay summary` from the transcoder
image in a throwaway container: `docker run --rm --network none --read-only`,
no capabilities, the history mounted read-only, lowest CPU and I/O priority,
two CPUs at most. Nothing is compiled on the NAS and the live transcoder
container is not touched. The store's `plays.jsonl` is fed in when it exists.

It tunes on all but the last 4 weeks, grades those 4 weeks once, sweeps 25, 50,
100, 200 and 400 GB, and writes and prints one small JSON file. That file is
the only thing meant to leave the NAS.

| Env | Default | |
| --- | --- | --- |
| `PREENCODE_GRADE_IMAGE` | the image the running `exchange-transcoder` uses | image with `preencode-replay` in it |
| `PREENCODE_GRADE_CPUS` | `2` | CPU cap for the replay |
| `PREENCODE_DIR_HOST` | `.../transcoder-scratch/preencode` | where `plays.jsonl` is |

Flags: `--out FILE`, `--holdout-weeks K`, `--budget-gb N` (the budget tuned at).

### What the results file holds

Totals and rates, nothing else:

- `history`: weeks covered, number of plays, video files and members, and how
  many plays had their client caps recorded.
- `tuned`: the settings the tuning weeks chose and the hit rate there.
- `held_out`: one row per budget for the held-out weeks: transcoding plays, how
  many were ready, hit rate, the episode/movie and re-encode/remux splits, GB
  in the store, GB encoded per night, wasted encodes and GB, cap pressure with
  and without pre-encoding, seconds of waiting saved.
- `profile_bounds`: the held-out hit rate if every member played with each of
  the three stand-in client profiles, and the lowest and highest of them. Which
  device a play used is not recorded; these bracket the answer.
- `signals`: each signal's contribution, measured on the tuning weeks.
- `assumptions`: window, encode speed, seconds of waiting, session cap.

What it cannot hold: a member label (not even `m1`), a file or show id, a path,
a title, a per-title row, the time of any play. The output type has no field
for them (`preencode/summary.rs`; a test fails if a field is added outside its
list), a test runs the binary on a history full of recognizable ids, labels,
paths and times and greps the output for every one, and the script refuses to
write a results file that holds a `/` or a number of nine or more digits.

A rate resting on fewer than 10 plays is not given. A split with a side under
10 plays is left out whole (the two sides are merged into the row's total), so
the small side cannot be worked out by subtraction. If the history covers
fewer than 6 weeks, or fewer than 10 held-out plays would have transcoded,
`status` is `too_small`, `reason` says which, and there is no rate at all.

`"synthetic": true` marks a generated household (`preencode-replay summary
--synthetic predictable`): those numbers exercise the code and are not a
result.

## The export on its own

```sh
scripts/export-watch-history.sh > watch-history.jsonl
```

It opens `media.db`, `server.db` and the Plex library read-only and writes
only to stdout. `MEDIA_DB`, `SERVER_DB`, `PLEX_DB` and `PLEX_SYNC_DIR` override
the default paths. Without Plex or `server.db` it exports what it can and says
so on stderr. The export is pseudonymous, not anonymous: it lists every play.
Keep it on the NAS; `grade-preencode.sh` is how results leave.

## Exploring by hand

`preencode-replay` is in the transcoder image, and builds anywhere with the
repository (`cargo run --release -p transcoder --bin preencode-replay --`):

```sh
run() { preencode-replay "$@"; }

run replay --history watch-history.jsonl --holdout-weeks 4 --budget-gb 100
run tune   --history watch-history.jsonl --holdout-weeks 4 --budget-gb 100 --out-config tuned.json
run grade  --history watch-history.jsonl --holdout-weeks 4 --budget-gb 100 --config tuned.json --sweep
```

These print per-member lines (`m1`, `m2`, ...) and are for use at home.

`replay` and `tune` drop the most recent K weeks as they load the file and
never see them. `grade` scores only those weeks (the earlier nights still run,
so the store is warm) and prints the aggregate and nothing else. Run `grade`
once, at the end; a setting changed after looking at it is tuned on the
held-out weeks.

Other flags: `--window-hour` and `--window-hours` (when the overnight window
opens, local time, and how long it is), `--speed` (seconds of video encoded per
second), `--assume-profile web_h264|web_hevc|apple_native`, `--transcode-log`.

`run demo` runs both synthetic households end to end. `run synth --household
unpredictable --out x.jsonl` writes one as an export.

## The nightly refresh (nothing to run by hand)

`scripts/deploy-nas.sh` installs one cron line on the NAS:

```
40 0 * * * /mnt/user/appdata/exchange-backend/scripts/preencode-refresh.sh >> /var/log/exchange-preencode.log 2>&1
```

`preencode-refresh.sh` runs `export-watch-history.sh --grant-rows` on the host
(read-only on the databases) and pipes it to `preencode-plan` inside the
transcoder container (`docker exec -i exchange-transcoder preencode-plan`).
`preencode-plan` reads `plays.jsonl` and the stored entries in
`TRANSCODER_PREENCODE_DIR`, and replaces `queue.json` there with a temp file
and a rename. It opens no socket and writes nothing else. While
`TRANSCODER_PREENCODE_DIR` is unset, or the container is down, the script does
nothing.

It runs on the host because that is where `media.db` and `sqlite3` are; the
planner runs in the container because that is where the store is mounted and
the binary lives. The transcoder gets no database, no new mount and no new
port.

What ends up in `queue.json` (the format is `preencode/types.rs`):

- Every title the predictor wants in the store, the ones already encoded
  included. The store ranks an entry the queue does not list below everything
  else, so a wanted title must stay listed; a watched one drops out and is the
  first to go when room is needed. The store enforces the budget
  (`TRANSCODER_PREENCODE_MAX_GB`) and the worker the nightly limits.
- `profile`: caps a client really sent, copied from `plays.jsonl`. Each member
  gets the profile their logged plays mostly used; a member with no logged
  play gets the household's most used one. Until `plays.jsonl` has its first
  line there is no known profile and **the queue is empty**; the log says so.
  Step 1 of the rollout in `DEPLOY.md` (directory set, no window) is what
  fills it.
- `file`: the `media_files` row as media-core sends it at Play, from the
  export's `grant_row` lines. The worker fingerprints the encode from this row
  and the caps, so both must be what a grant carries.

`--grant-rows` output holds paths and track titles. It lives in a private temp
file for the length of the run,
and is not the shareable export.

An old queue is harmless: the worker skips a title whose file is gone and the
store never serves an entry whose source changed. If the export fails, the
queue is left as it is.

Tuned settings: put the `tuned.json` from `tune` in the store directory as
`predict.json` and the refresh uses it. To see what a refresh would queue
without changing anything: `scripts/preencode-refresh.sh --dry-run`.

## Reading the output

- **HIT RATE**: of the plays that would have transcoded, the share whose
  encode was in the store and finished when the play began. Plays that
  direct-play are not counted, and are never encoded. `n/a` means there were no
  transcoding plays; it is not 0%.
- **by member / class / need**: the same, split. `need` is `reencode` (video
  re-encoded: the slow start) or `remux` (video copied: a fast start, so a hit
  saves little).
- **store**: peak and mean GB in use. **encoded**: GB written per night.
- **wasted**: encodes evicted or aged out without one play. High waste with a
  good hit rate means the budget is doing the work, not the prediction.
- **cap pressure**: plays that arrived with all four session slots taken, with
  and without pre-encoding (a play served from the store takes no slot). With
  only `media_watch_state` this is rough: play times are derived.
- **budget sweep**: hit rate at 25, 50, 100, 200 and 400 GB.
- **signal contribution**: hit rate with every signal, without each, and with
  each alone. A signal whose removal changes nothing is not earning its keep.

A low hit rate is a result. A household that picks at random scores a few
percent whatever the budget, and the right conclusion is not to pre-encode.

The seconds of waiting saved (12 s for a re-encode, 2 s for a remux) and the
encode speed are assumptions until measured on the NAS; both are settings.
`/health` on the transcoder reports the real share of plays served
pre-encoded and the time to first segment for both kinds.
