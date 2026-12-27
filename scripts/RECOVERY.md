<div align="center">

# Off-Host Recovery Guide

<em>Know which files you can restore before the disk fails.</em>

</div>

The v0.11.0 source tree includes [recovery_bundle.py](recovery_bundle.py).
Run it from the repository root with Python 3, `age` and `age-keygen`
installed. Bundle one gateway generation with the original boot secrets
and the databases, recordings and media you need to recover off the host.

## Scope and Honest Omissions

First run `python3 scripts/verify_backup.py /path/to/gateway-generation`.
Check the included databases and omissions against `gateway-v1.json`.

**A database already in the generation needs no flag.** When `media` is
true, omit both `--media-db` and `--absent media-db`. When `exchange` is
true, omit both `--exchange-db` and `--absent exchange-db`. The bundle
marks each included database `in_gateway` and rejects a conflicting
argument. The separate `media` role covers the library files.

Give a path or explicitly mark each remaining role absent. Supply at
least one of the two sources of boot secrets.

- `secrets` for first-run `secrets.env` (`--secrets FILE` or `--absent secrets`)
- `env` for deployment `.env` (`--env FILE` or `--absent env`)
- `media-db` for an offline `media.db` snapshot when absent from the gateway generation (`--media-db FILE` or `--absent media-db`)
- `exchange-db` for an offline `exchange.db` snapshot when absent from the gateway generation (`--exchange-db FILE` or `--absent exchange-db`)
- `iptv-db` for an offline `iptv.db` snapshot (`--iptv-db FILE` or `--absent iptv-db`)
- `media` for explicit read-only media directories (`--media-dir DIR` repeatable or `--absent media`)
- `recordings` for explicit read-only DVR recording directories (`--recordings-dir DIR` repeatable or `--absent recordings`)

Use consistent offline database snapshots. For a running database, make a
standalone copy with SQLite's `.backup` command. Never delete a live WAL to
make a copy pass validation. The tool rejects SQLite sidecars
(`-wal`, `-shm` or `-journal`), symlinks, special files and media or recording
roots that are empty or contain only zero-byte files. Check the mounts
and expected contents yourself. Use disjoint source trees and a new
output file outside them.
Empty folders, host OS setup, service units, TLS certificates and roles
marked `--absent` stay outside the bundle.

<details>
<summary>Where does each database in the recovery bundle come from?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  verify["Verify gateway-v1.json"] --> db{"Database included?"}
  db -->|"Yes"| member["Use the copy in the generation"]
  db -->|"No"| external{"Separate copy available?"}
  external -->|"Yes"| path["Supply its database path"]
  external -->|"No"| gap["Record the missing role with --absent"]
  member --> checklist["Check boot secrets and remaining roles"]
  path --> checklist
  gap --> checklist
  checklist --> pack{{"Pack with age and verify offline"}}
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class verify request
  class db,external decision
  class checklist,pack gateway
  class member,path,gap service
```

</details>

## Boot Secrets and Key Custody

The standalone server can generate `<data-dir>/secrets.env` on first run.
Separate services use a shared `EMERALD_SECRETS_DIR` only when configured.
If the environment already supplies all five boot secrets, there may be
no file. Recover the original values for `SESSION_SECRET`,
`STREAM_TOKEN_SECRET`, `DEVICE_TOKEN_SECRET`, `INTERNAL_PRINCIPAL_SECRET`
and `RECOMMENDER_EVENT_SECRET`.

Use `--secrets FILE --absent env`, `--env FILE --absent secrets` or both
file arguments. Nonempty `.env` values override `secrets.env`. Packing,
verification and restoration require five distinct effective values of at
least 32 characters each. Duplicate essential assignments in one file or
unresolved placeholders for those keys fail validation. A valid bundle
cannot establish that the keys match the live deployment.

Keep both input files private (`0600` or `0400` on POSIX). Keep the `age`
private identity separate from the encrypted bundle, for example in an
offline vault or on separate recovery media. Pass the owner-only identity
file with `-i FILE` to decrypt.

## Offline Tradeoffs

Snapshots from separate services can reflect different moments. Stop writers
or coordinate the snapshots if they need to agree. Packing streams an
uncompressed tar archive into `age` without writing a plaintext archive.
Verification hashes media as it streams, decrypts the smaller files into
private temporary storage and checks the inventory, digests, boot secrets
and SQLite integrity. Use a trusted machine with space for those files.

## Create an age Key Pair

```sh
age-keygen -o /secure/eex-recovery.agekey &&
chmod 600 /secure/eex-recovery.agekey &&
RECIPIENT=$(age-keygen -y /secure/eex-recovery.agekey)
```

## Pack a Bundle

The dates and paths below are examples. Substitute the generation and
snapshot paths you verified, and choose a new name for each bundle.

**External databases.** This example assumes the gateway generation
contains neither `media.db` nor `exchange.db`. If the generation contains
only `media.db`, as a split gateway with the media mount can, drop the
`--media-db` line and keep the external `--exchange-db` snapshot.

```sh
RECIPIENT=$(age-keygen -y /secure/eex-recovery.agekey)
python3 scripts/recovery_bundle.py pack \
  --gateway /backups/gateway-2026-12-27T03-30-00-000Z \
  --secrets /srv/emerald/data/secrets.env \
  --env /srv/emerald/.env \
  --media-db /backups/media.db \
  --exchange-db /backups/exchange.db \
  --iptv-db /backups/iptv.db \
  --media-dir /srv/media/movies \
  --recordings-dir /srv/media/recordings \
  -r "$RECIPIENT" \
  -o /mnt/offhost/eex-recovery-2026-12-27.age
```

**Both databases in the gateway generation.** This smaller example uses
the standalone `secrets.env` and omits IPTV, media files and recordings.
For a deployment with only a private `.env`, replace the `--secrets` and
`--absent env` arguments with `--env /srv/emerald/.env --absent secrets`.

```sh
RECIPIENT=$(age-keygen -y /secure/eex-recovery.agekey)
python3 scripts/recovery_bundle.py pack \
  --gateway /backups/gateway-2026-12-26T03-30-00-000Z \
  --secrets /srv/emerald/data/secrets.env \
  --absent env --absent iptv-db --absent media --absent recordings \
  -r "$RECIPIENT" \
  -o /mnt/offhost/eex-state-2026-12-26.age
```

## Verify Before Restoring

For the full bundle require all three databases. For the smaller example
use `eex-state-2026-12-26.age` and omit `--require-iptv-db` in both
commands. Check the reported generation, included roles and omissions.
A required database can come from the gateway or an external snapshot.

```sh
python3 scripts/recovery_bundle.py verify \
  /mnt/offhost/eex-recovery-2026-12-27.age \
  -i /secure/eex-recovery.agekey \
  --require-media-db --require-exchange-db --require-iptv-db
```

## Restore Safely Into Fresh Locations

Verify first. Use an existing private parent directory and a destination
that does not exist. The restore command stages and rechecks the files
before exposing the directory (POSIX `0700` directories and `0600` files).

```sh
python3 scripts/recovery_bundle.py restore \
  /mnt/offhost/eex-recovery-2026-12-27.age \
  -i /secure/eex-recovery.agekey \
  --require-media-db --require-exchange-db --require-iptv-db \
  -o /srv/emerald-restore-2026-12-27
```

Inspect `bundle-manifest.json` for the generation UUID, roles and root order.
Stop services and isolate the target before cutover. Preserve every original
volume and its SQLite sidecars. For a directory install, rename the stopped
data directory to a new name such as `/srv/emerald/data-original-2026-12-27`
and create an empty target with `mkdir -m 700 /srv/emerald/data`. Use fresh
volumes for a container restore.

**Map by service, even when the archive stores a database under `gateway/`.**
Use `cp -p` to preserve file modes, then set ownership for the target.
The paths below are relative to `/mnt/user/appdata/exchange-backend` for
the NAS. The separate self-host services use named volumes.

| Restored source | NAS destination | Split self-host volume | Default UID:GID |
|---|---|---|---|
| `gateway/server.db`, `user-policies.json`, `user-watchlist.json`, `user-feedback.json` and `rejections.json` from the same folder | `data/` | `backend-data` | `10001:10001` |
| `gateway/media.db` or `databases/media.db` | `media-core-db/media.db` | `media-core-db` | `10002:10002` |
| `gateway/exchange.db` or `databases/exchange.db` | `recommender-db/exchange.db` | `recommender-db` | `10001:10001` |
| `databases/iptv.db` and DVR recordings | `iptv/iptv.db` and `iptv/recordings/` | `iptv-data` | `10004:10004` |

- **Standalone and one container** — By default the four databases, gateway
  JSON files, `secrets.env` and `recordings/` share the data directory.
  One-container Compose mounts `emerald-data` at `/data`. Use the actual
  runtime owner (`EMERALD_USER` defaults to `10001:10001`).
- **Boot settings** — Restore `secrets/secrets.env` to the original data
  directory or shared `EMERALD_SECRETS_DIR` and `config/.env` to the
  deployment's private environment path, as applicable. Do this before
  any service starts. Keep secrets owner-only.
- **Media and DVR roots** — Match `media/000`, `media/001` and
  `recordings/000` to `media_roots` and `recordings_roots` in order.
  Restore the configured mount paths and read access for media services.
  Give IPTV write access to its recordings.
- **Shared database access** — Services need write access to their own
  database directories. In split layouts the gateway also reads
  `/media-core-db/media.db`. Restore its directory traversal, database
  read and SQLite WAL access using the original group or ACLs. Preserving
  private staging modes alone can lock the gateway out. If the generation
  also includes `exchange.db`, the gateway must see that exact database at
  its configured `RECOMMENDER_DB_PATH` to validate the generation marker.
  The standard split gateway mounts only the shared media database.

Follow the [restore drill](../DEPLOY.md#restore-drill) in isolation.
Confirm sign-in, policies, watchlists, resume positions, IPTV channels and
playback before admitting clients. If verification fails, stop services
and switch back to the preserved volumes and matching configuration.
Retire temporary plaintext copies after a successful check.
