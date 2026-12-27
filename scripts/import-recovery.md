# Import recovery

Use [import_recovery.py](import_recovery.py) on the NAS for completed
SABnzbd jobs stuck in Sonarr or Radarr. It expects containers named
`sonarr` and `radarr` with `curl`, their configured APIs at `/tv` and
`/movies` and the bundled `ffprobe`. Check that their `/data` maps to
`/mnt/user/data` on the host. The worker reads each API key inside its
container.

**Preview first.** Install the script in
`/mnt/user/appdata/exchange-backend/scripts/`. Run from the appdata root
with Python 3. Keep the state directory private because it holds titles,
paths and download IDs.

```sh
cd /mnt/user/appdata/exchange-backend &&
mkdir -p -m 700 import-recovery &&
python3 scripts/import_recovery.py --state import-recovery
```

Preview can create the directory and lock. It reads the queues and reports
proposed actions without submitting commands or saving attempts. To enable
automatic changes, verify the Python and timeout paths in
[import-recovery.cron](import-recovery.cron), install it under
`/boot/config/plugins/dynamix/` and run `update_cron`. The cron entry
uses `--apply` and redirects output to `import-recovery/latest.log`,
so the directory must already exist. To pause future runs, move the cron
file outside that directory and run `update_cron` again.

<details>
<summary>What is the difference between preview and an automatic attempt?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  job["Queue item with a download ID"] --> state{"Completed importPending or importBlocked?"}
  state -->|"No"| skip["Skip it"]
  state -->|"Yes"| mode{"Running with --apply?"}
  mode -->|"No"| preview["Report a proposed action"]
  mode -->|"Yes"| checks{"Eligible after timing and attempt checks?"}
  checks -->|"No"| wait["Wait or review the job"]
  checks -->|"Yes"| inspect["Check the queue and files again before acting"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class job request
  class state,mode,checks decision
  class preview,inspect gateway
  class skip,wait service
```

</details>

**Timing and limits.** Cron runs every five minutes with a 270-second
timeout. A lock prevents overlap for the same state directory. The first
automatic pass records a ten-minute grace period for newly seen jobs.
Each pass evaluates up to eight jobs across both queues by default.
`--limit` accepts 1 through 100. The worker records an attempt before
acting. After three attempts, including failures, further attempts require
review. Jobs already marked done are skipped on apply.

Set `QUEUE_ID` to the job's numeric queue ID. Preview that job in
Sonarr, substituting `radarr` for a movie. Every invocation needs
`--state`. Targeting a job with `--only` also needs `--service`.

```sh
python3 scripts/import_recovery.py --state import-recovery --service sonarr \
  --only "${QUEUE_ID:?set the queue ID}"
```

After reviewing the decision, append `--apply` to that command to act
immediately. A targeted run bypasses both the grace period and the retry
delay. The attempt cap and completed-job guard still apply.

**What can change.** The worker considers completed `importPending` and
`importBlocked` rows with a download ID. Before acting it rechecks the
queue and requires a single video matching the job name in a direct child
of `/data/usenet/complete`. The file must be at least five minutes old.

- **Retry** — A pending job with no error message, or a job reporting only
  temporary availability or lock errors, can trigger a scan of its completed
  folder. The worker polls for command completion. Check the actual library
  result after a successful scan.
- **Keep or upgrade** — For Sonarr numbering conflicts, require a matching
  series prefix, a unique episode title, a file serving only that episode
  and comparable runtimes. Both files must have English audio tags and
  no unknown language tags. Tags alone cannot verify spoken language.
  Lower or equal resolution with no extra languages or channels keeps the
  library copy. A jump from 720p or less to at least 1080p must preserve
  languages and channel count. Other combinations go to review.
- **Upgrade sequence** — The worker checks a single clean manual-import
  candidate, hard-links the original under
  `/data/quarantine/import-recovery/<previous-file-id>/` and requests a
  copy-mode import with the corrected episode ID. It waits for completion,
  checks that the file ID changed and compares the replacement's probe
  with the incoming file. If the queue row still matches, it automatically
  ignores that entry. A keep decision also ignores the entry. Neither asks
  SABnzbd to remove the download.
- **Quarantine** — For a corruption report, the worker requires a nonempty
  file older than an hour, unchanged size and modification time and two
  invalid-data probe results. It moves the entire job under
  `/data/quarantine/import-recovery/<service>-<queue-id>/` **before**
  asking the service to blocklist and replace it. A failed or timed-out
  request can leave the folder in quarantine.

**Recover after an interruption.** Pause cron and wait for any active
worker to exit. Check `import-recovery/latest.log` for the latest cron run,
`activity.jsonl` for applied runs and `state.json` for attempts and due
times. A `submitted` entry follows the action. Its absence
does not rule out a completed import or file move. Compare the queue,
service history, library and quarantine before retrying. A replacement
request still needs verification in the download client. To restore an
original, use the logged paths and previous file ID to locate the saved
copy. Verify the target and use the service's manual import. Backup and
alternate-copy retention is manual.
