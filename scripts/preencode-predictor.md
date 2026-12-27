# Pre-encode predictor: export, replay, and reading the score

The transcoder encodes on Play, cold. The pre-encode store encodes some titles
overnight so they are ready at Play. The predictor decides which titles, under
a disk budget; the replay grader says how often it would have been right.

Try a generated household first. From the repository root on a **development
machine** with Rust and Cargo, run the grader without any viewing history.

```sh
cargo run --release -p transcoder --bin preencode-replay -- summary --synthetic predictable
```

Check for `"synthetic": true`. This exercises the grader. Only a real export
can establish a hit rate for your household. For that, use the
[NAS grading script](#grading-it-on-the-nas-only-totals-leave) with the
prebuilt transcoder image.

<details>
<summary>What the replay can tell you before enabling a nightly plan</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  example["Synthetic household"] --> replay["preencode-replay"]
  history[("Household export")] --> replay
  replay --> budget{"Does the play need transcoding?"}
  budget -->|"No"| direct["Exclude direct plays from the hit rate"]
  budget -->|"Yes"| store{"Finished encode in store at play time?"}
  store -->|"Yes"| ready["Count a hit"]
  store -->|"No"| cold["Count a miss"]
  ready --> result["Compare plan results under the disk budget"]
  cold --> result
  classDef source fill:#3a2a4a,stroke:#ff00aa,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class history,example source
  class replay,result gateway
  class budget,store decision
  class ready,cold,direct service
```

</details>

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
the viewing watched. `added_at` comes from the movie's `added_at` or the
episode file's modification time. If missing, it falls back to the scan
time and then zero.

The export has three limits.

- **Client capabilities.** The databases do not identify the device for a
  play. For an unprofiled play, replay uses `--assume-profile` if supplied,
  then the member's paired platforms, then `web_h264`. Pairing an Apple
  device (tvOS, iOS, iPadOS, macOS or visionOS) implies `apple_native`.
  Other platforms imply `web_h264`. A browser play by someone with an
  Apple TV can therefore be scored as Apple.
- **A play log.** `media_watch_state` keeps one row per member and title, the
  latest state. A rewatch overwrites the first viewing, and a title watched
  over three evenings is one row. Plex's `metadata_item_views` is a real log of
  finished viewings; the export reads it for members listed in
  `plex-sync/members`.
- **Start time.** Replay subtracts the duration from the end time for a
  completed play, or the position for a partial play or missing duration.
  It clamps the inferred span to zero through six hours.

With the store enabled, the transcoder logs client capabilities to
`plays.jsonl` for successful session grants, including store hits. Direct
play, room requests and `force_reencode` requests bypass the log. The log
has no member ID, but it includes the file path. Keep it private.

Pass `--transcode-log plays.jsonl` to replay. A log entry matches the
unprofiled play of the same file with the closest start, from 12 hours
before the play starts to 12 hours after it ends. An unmatched entry becomes
a play by `unknown`. A recorded profile always wins when scoring that play.
For nightly predictions the member's most common earlier logged profile
overrides the assumed one. The three stand-ins (`web_h264`, `web_hevc`,
`apple_native`) model the web and Apple clients for replay only. They never
enter the queue.

## Grading it (on the NAS; only totals leave)

Keep viewing history on the NAS. From a writable directory on the host,
run the installed script with Bash, Docker, sqlite3 and read access to
`media.db`. Use a transcoder image that includes `preencode-replay`.

```sh
/mnt/user/appdata/exchange-backend/scripts/grade-preencode.sh --out preencode-results.json
```

It exports the history read-only into a private temp directory (mode 700,
removed on exit), then runs `preencode-replay summary` from the transcoder
image in a throwaway container: `docker run --rm --network none --read-only`,
no capabilities, the history mounted read-only, low CPU priority and idle
I/O priority when `ionice` is available. The default cap is two CPUs.
Nothing compiles on the NAS. The script inspects the transcoder container
for its image unless overridden and includes the store's `plays.jsonl`
when readable.

It tunes on all but the last 4 weeks, grades those 4 weeks once, sweeps 25, 50,
100, 200 and 400 GB, and writes and prints one small JSON file. That file is
the only thing meant to leave the NAS.

| Env | Default | |
| --- | --- | --- |
| `PREENCODE_GRADE_IMAGE` | the image the running `exchange-transcoder` uses | image with `preencode-replay` in it |
| `PREENCODE_GRADE_CPUS` | `2` | CPU cap for the replay |
| `TRANSCODER_CONTAINER` | `exchange-transcoder` | container to inspect for the image |
| `PREENCODE_DIR_HOST` | `/mnt/user/appdata/exchange-backend/transcoder-scratch/preencode` | where `plays.jsonl` is |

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
- `profile_bounds` compares held-out rates at the tuning budget across the
  three assumed profiles for plays without a recorded profile. It reports
  the lowest and highest qualifying rates. Logged profiles still take
  precedence. Use the range to see how sensitive the result is to missing data.
- `signals`: each signal's contribution, measured on the tuning weeks.
- `assumptions`: window, encode speed, seconds of waiting, session cap.

What it cannot hold: a member label (not even `m1`), a file or show id, a path,
a title, a per-title row, the time of any play. The output type has no field
for them. A test checks the field list in
[`summary.rs`](../crates/transcoder/src/preencode/summary.rs). Another runs
the binary on a history full of recognizable IDs, labels, paths and times,
then checks the output for each one. The script refuses to write a results
file that holds a `/` or a number of nine or more digits.

The summary withholds rates based on fewer than 10 transcoding plays. If
either side of a split has fewer than 10, it omits the whole split to keep
the smaller side private. History must span **K held-out weeks plus two
tuning weeks** (six total with the default `--holdout-weeks 4`), measured
from the first play's start to the last play's end. A shorter history or
fewer than 10 held-out transcoding plays yields `status: too_small`, a
`reason` and no rate.

`"synthetic": true` marks a generated household (`preencode-replay summary
--synthetic predictable`): those numbers exercise the code and are not a
result.

## The export on its own

On the NAS, run this from a private directory outside the checkout.

```sh
umask 077
/mnt/user/appdata/exchange-backend/scripts/export-watch-history.sh > watch-history.jsonl
```

The script requires `media.db`. It opens each database read-only and writes
JSONL to stdout. Override their paths with `MEDIA_DB`, `SERVER_DB`, `PLEX_DB`
and `PLEX_SYNC_DIR`. If `server.db` or `device_tokens` is unavailable, it
warns on stderr and omits platform data. Missing Plex data or an empty
member mapping can silently omit Plex views. Check `meta.sources` for
`plex_view`. A valid mapping with no `metadata_item_views` table triggers a
warning. The export is pseudonymous and contains individual plays. Keep
it on the NAS. Share only the totals from `grade-preencode.sh`.

## Exploring by hand

Use the `preencode-replay` binary in the transcoder image, or work locally
with generated data. For a local replay from the repository root, keep the
following commands in one shell. The temporary directory holds synthetic
history and the tuned settings.

```sh
preencode_replay() {
  cargo run --release -p transcoder --bin preencode-replay -- "$@"
}
replay_dir=$(mktemp -d /tmp/preencode.XXXXXX)
preencode_replay synth --household predictable --out "$replay_dir/watch-history.jsonl"
preencode_replay replay --history "$replay_dir/watch-history.jsonl" --holdout-weeks 4 --budget-gb 100
preencode_replay tune --history "$replay_dir/watch-history.jsonl" --holdout-weeks 4 --budget-gb 100 --out-config "$replay_dir/tuned.json"
preencode_replay grade --history "$replay_dir/watch-history.jsonl" --holdout-weeks 4 --budget-gb 100 --config "$replay_dir/tuned.json" --sweep
```

Both `replay` and `tune` load the dataset, then discard the held-out weeks
before analysis. They clip a play crossing the cutoff. Only `replay` prints
the per-member breakdown (`m1`, `m2`, ...). `tune` prints the settings it
tried and writes the chosen configuration. `grade` runs the earlier nights
to warm the store, then reports only the held-out aggregate and optional
budget sweep. Run `grade` once, at the end. Changing settings after looking
at the result tunes them on the held-out weeks. Keep manual reports private.

Other flags: `--window-hour` and `--window-hours` (when the overnight window
opens, local time, and how long it is), `--speed` (seconds of video encoded per
second), `--assume-profile web_h264|web_hevc|apple_native`, `--transcode-log`.

`preencode_replay demo` runs both synthetic households end to end.
`preencode_replay synth --household unpredictable --out x.jsonl` writes
one as an export.

## The nightly refresh (nothing to run by hand)

`scripts/deploy-nas.sh` installs the following cron line only when the NAS
`.env` sets `TRANSCODER_PREENCODE_DIR` to an absolute path (unquoted or
double-quoted). Otherwise it removes that cron entry. Grading stays manual.

```
40 0 * * * /mnt/user/appdata/exchange-backend/scripts/preencode-refresh.sh >> /var/log/exchange-preencode.log 2>&1
```

`preencode-refresh.sh` runs `export-watch-history.sh --grant-rows` on the host
(read-only on the databases). After a successful export, it feeds the private
temporary file to `preencode-plan` inside the transcoder container
(`docker exec -i exchange-transcoder preencode-plan` by default).
`preencode-plan` reads `plays.jsonl` and the stored entries in
`TRANSCODER_PREENCODE_DIR`, and replaces `queue.json` there with a temp file
and a rename. It opens no socket and writes nothing else. While
`TRANSCODER_PREENCODE_DIR` is unset, or the container is down, the script does
nothing.

It runs on the host because that is where `media.db` and `sqlite3` are; the
planner runs in the container because that is where the store is mounted and
the binary lives. The transcoder gets no database, no new mount and no new
port.

The [queue format](../crates/transcoder/src/preencode/types.rs) defines
what goes into `queue.json`.

- Every title the predictor wants in the store, the ones already encoded
  included. The store ranks an entry the queue does not list below everything
  else, so a wanted title must stay listed; a watched one drops out and is the
  first to go when room is needed. The store enforces the budget
  (`TRANSCODER_PREENCODE_MAX_GB`) and the worker the nightly limits.
- `profile`: caps a client really sent, copied from `plays.jsonl`. Each member
  gets the profile their logged plays mostly used; a member with no logged
  play gets the household's most used one. **The queue stays empty** until
  `plays.jsonl` provides a usable profile and the export supplies grant rows.
  The log explains empty queues. Step 1 of the rollout in
  [DEPLOY.md](../DEPLOY.md) (directory set, no window) starts collecting
  profiles for eligible session grants.
- `file`: the `media_files` row as media-core sends it at Play, from the
  export's `grant_row` lines. The worker fingerprints the encode from this row
  and the caps, so both must be what a grant carries.

`--grant-rows` output holds paths and track titles. It lives in a private temp
file for the length of the run. Keep it on the NAS.

An old queue is harmless: the worker skips a title whose file is gone and the
store never serves an entry whose source changed. If the export fails, the
queue is left as it is.

To use settings tuned on household history, place `tuned.json` in the
store directory as `predict.json`. Keep synthetic settings separate. From
`/mnt/user/appdata/exchange-backend` on the NAS, run
`scripts/preencode-refresh.sh --dry-run` to preview the queue without
replacing it.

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

The seconds of waiting saved (12 s for a re-encode, 2 s for a remux) and
encode speed are assumptions until measured on the NAS. With the store
enabled, the transcoder's `/health` reports the share of session starts
served pre-encoded and first-segment times for live and pre-encoded sessions
under `preencode.plays`.
