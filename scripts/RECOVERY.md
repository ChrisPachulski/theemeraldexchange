# Off-Host Recovery Guide

`scripts/recovery_bundle.py` packs, verifies, and restores encrypted offline recovery bundles for The Emerald Exchange using the installed `age` and `age-keygen` CLIs.

## Scope and Honest Omissions

Each bundle packs one `scripts/verify_backup.py`-validated gateway v1 generation together with private boot secrets (`secrets.env`, deployment `.env`, or both). Every optional role requires an explicit path or `--absent ROLE` so nothing is silently skipped.

- `secrets` for first-run `secrets.env` (`--secrets FILE` or `--absent secrets`)
- `env` for deployment `.env` (`--env FILE` or `--absent env`)
- `media-db` for an offline `media.db` snapshot when absent from the gateway generation (`--media-db FILE` or `--absent media-db`)
- `exchange-db` for an offline `exchange.db` snapshot when absent from the gateway generation (`--exchange-db FILE` or `--absent exchange-db`)
- `iptv-db` for an offline `iptv.db` snapshot (`--iptv-db FILE` or `--absent iptv-db`)
- `media` for explicit read-only media directories (`--media-dir DIR` repeatable or `--absent media`)
- `recordings` for explicit read-only DVR recording directories (`--recordings-dir DIR` repeatable or `--absent recordings`)

Empty folders are not saved, and live databases with `-wal`, `-shm`, or `-journal` sidecars, symlinks, special files, and empty or all-zero media and recording directories are rejected so unmounted shares cannot pass as valid backups. Host OS setup, service units, TLS certificates, and any role marked `--absent` are outside the bundle.

## Boot Secrets and Key Custody

First-run startup writes five random boot secrets into `<data-dir>/secrets.env` with mode `0600` on POSIX (`SESSION_SECRET`, `STREAM_TOKEN_SECRET`, `DEVICE_TOKEN_SECRET`, `INTERNAL_PRINCIPAL_SECRET`, `RECOMMENDER_EVENT_SECRET`). Deployments that provide all five keys through an explicit private `.env` file may have no `secrets.env` at all.

`pack` accepts `--secrets` alone, `--env` alone, or both (with non-empty `.env` values overriding `secrets.env`). Both `pack` and `verify`/`restore` enforce owner-only permissions (`0600` or `0400` on POSIX), reject duplicate critical assignments within one file and unresolved variable placeholders, and require all five effective keys to be distinct and at least 32 characters long. Bundle verification checks presence, format, length, distinctness, and archive integrity only. It does not record or verify key provenance from the original live deployment.

Keep the `age` private identity file separate from the encrypted `.age` bundle (for example in an offline vault or separate recovery medium). Decryption supports only a private identity file passed with `-i FILE` (`0600` or `0400` on POSIX).

## Offline Tradeoffs

Snapshots taken from separate services can drift slightly in time unless services are stopped briefly or captured together. Media and recordings stream through an uncompressed tar pipe directly into `age` so no unencrypted archive is written to disk and CPU is not wasted recompressing video. `verify` checks encryption, all digests, secrets, and SQLite integrity while hashing media in memory.

## Create an age Key Pair

```sh
age-keygen -o /secure/eex-recovery.agekey
chmod 600 /secure/eex-recovery.agekey
RECIPIENT=$(age-keygen -y /secure/eex-recovery.agekey)
```

## Pack a Bundle

Full bundle with external DBs, secrets, `.env`, media, and recordings.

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

Standalone first-run install (`--secrets` alone) or deployment with `.env` only (`--env` alone with `--absent secrets`).

```sh
RECIPIENT=$(age-keygen -y /secure/eex-recovery.agekey)
python3 scripts/recovery_bundle.py pack \
  --gateway /backups/gateway-2026-12-27T03-30-00-000Z \
  --secrets /srv/emerald/data/secrets.env \
  --absent env --absent iptv-db --absent media --absent recordings \
  -r "$RECIPIENT" \
  -o /mnt/offhost/eex-state-2026-12-27.age
```

## Verify Before Restoring

```sh
python3 scripts/recovery_bundle.py verify \
  /mnt/offhost/eex-recovery-2026-12-27.age \
  -i /secure/eex-recovery.agekey \
  --require-media-db --require-exchange-db --require-iptv-db
```

## Restore Safely Into Fresh Locations

Always run `verify` first, then pass a destination path with `-o` that does not yet exist. The restore command creates it as a private directory (`0700` dirs, `0600` files) before you touch any existing install.

```sh
python3 scripts/recovery_bundle.py restore \
  /mnt/offhost/eex-recovery-2026-12-27.age \
  -i /secure/eex-recovery.agekey \
  -o /srv/emerald-restore-2026-12-27
```

1. Inspect `bundle-manifest.json` inside `/srv/emerald-restore-2026-12-27` to confirm generation UUID, included roles, `media_roots`, and `recordings_roots`.
2. Stop all Emerald Exchange services before cutover.
3. Keep the existing install directories intact by renaming the old top-level data directory aside (for example `mv /srv/emerald/data /srv/emerald/data-original-2026-12-27`) and creating fresh empty target directories (`mkdir -m 700 /srv/emerald/data`) so stale `-wal`, `-shm`, or `-journal` files stay isolated with the originals.
4. Copy verified files from the restored tree into the fresh target paths with `cp -p` to preserve `0600` permissions.

- `gateway/server.db`, `gateway/user-policies.json`, `gateway/user-watchlist.json`, `gateway/user-feedback.json`, `gateway/rejections.json` (plus `gateway/media.db` and `gateway/exchange.db` when carried in gateway) -> gateway data directory
- `secrets/secrets.env` -> shared secrets directory (`EMERALD_SECRETS_DIR` or gateway data directory)
- `config/.env` -> deployment environment file path
- `databases/media.db`, `databases/exchange.db`, `databases/iptv.db` -> respective external service database paths
- `media/000`, `media/001` -> fresh media library paths matching `media_roots` in `bundle-manifest.json`
- `recordings/000` -> fresh DVR recording paths matching `recordings_roots` in `bundle-manifest.json`

5. Start services, confirm sign-in, policies, watchlists, IPTV channels, and playback, then remove temporary staged copies once healthy.
