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

The pre-encode store logs `(file_id, caps profile, timestamp)` for each
transcode session from now on. Pass that log with `--transcode-log` (lines of
`{"type":"transcode","file_id":7,"profile":"web_h264","at":1766000000}`): a
line beside a recorded play gives that play its real profile, and the member's
assumed profile follows what their plays mostly used.

## Producing the export (on the NAS)

```sh
scripts/export-watch-history.sh > watch-history.jsonl
```

It opens `media.db`, `server.db` and the Plex library read-only and writes
only to stdout. `MEDIA_DB`, `SERVER_DB`, `PLEX_DB` and `PLEX_SYNC_DIR` override
the default paths. Without Plex or `server.db` it exports what it can and says
so on stderr.

## Running the replay

Anywhere with the repository and the export:

```sh
run() { cargo run --release -p transcoder --example preencode-replay -- "$@"; }

run replay --history watch-history.jsonl --holdout-weeks 4 --budget-gb 100
run tune   --history watch-history.jsonl --holdout-weeks 4 --budget-gb 100 --out-config tuned.json
run grade  --history watch-history.jsonl --holdout-weeks 4 --budget-gb 100 --config tuned.json --sweep
```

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

### Tonight's queue

```sh
scripts/export-watch-history.sh --paths paths.tsv > watch-history.jsonl
run plan --history watch-history.jsonl --paths paths.tsv --config tuned.json \
  --store store.json --budget-gb 100 --out queue.json
```

`paths.tsv` holds real paths and is not part of the export; keep it on the NAS.
`store.json` is the store's entries (`file_id`, `profile`, `bytes`,
`created_at`). The queue:

```json
{"schema": 1, "generated_at": 1766361600, "budget_bytes": 100000000000,
 "jobs":  [{"file_id": 7, "source_path": "/media/...", "profile": "web_h264", "priority": 9.4}],
 "keep":  [{"file_id": 5, "profile": "web_h264", "bytes": 700000000, "priority": 3.1}],
 "evict": [{"file_id": 2, "profile": "web_h264", "reason": "cold", "priority": 0.0}]}
```

`jobs` are in encode order and fit both the budget and the window. `priority`
is the probability of a transcoding play in the next few days times the seconds
of waiting it saves, per GB; the store evicts lowest first. `evict` reasons:
`cold` (watched, or interest decayed), `aged_out`, `displaced` (room needed for
a better job), `gone` (file left the library).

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
