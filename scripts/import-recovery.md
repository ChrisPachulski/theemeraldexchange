# Import recovery

Run on the NAS with Python 3 and the existing Sonarr and Radarr containers.
Install import_recovery.py in the server scripts directory. Create the private
import-recovery directory beside scripts, preview with
`python3 scripts/import_recovery.py --state import-recovery`, then install
import-recovery.cron in /boot/config/plugins/dynamix and run update_cron.
To pause, move the cron file outside that directory and run update_cron again.

The worker checks both queues every five minutes. The first ten minutes are
reserved for normal imports. Each pass evaluates up to eight jobs. A lock
prevents overlapping runs. The worker retries temporary failures at most
three times using a scan scoped to the completed folder. A manual run with
`--service sonarr --only ID --apply` bypasses the grace period for that queue ID.
Preview never submits commands.

Only completed single-file SABnzbd jobs in the configured completion directory
qualify. Sonarr numbering conflicts require a unique episode title, a matching
series prefix, a single existing episode file and comparable runtimes. A lower
or equal resolution with no additional languages or channels keeps the library
copy. A jump from 720p or less to 1080p or higher requires English audio,
preserved language tags and channel count, a successful backup hard link and
a clean manual-import candidate. The command uses copy mode and the corrected
episode ID. Verify the replacement before ignoring the original queue entry.
Ignoring leaves the downloaded file in place. Audio tags do not verify speech.

A corruption report requires two invalid-data probe results and an unchanged
file over an hour old before moving the job to /data/quarantine/import-recovery
and asking the service to blocklist and replace it. Unknown or ambiguous cases
stay available for admin review. Check latest.log, activity.jsonl and state.json
in the private state directory. A submitted command records acceptance only.
For recovery, use the recorded paths and previous file ID to locate the saved
original in quarantine, then use the service's manual import for the verified
target. Retention of backups and alternate copies is manual.
