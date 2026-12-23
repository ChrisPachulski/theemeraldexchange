# Releasing

One command takes a version number to a tested, signed self-host bundle whose
compose file names every image by digest.

```sh
scripts/release.sh v1.2.3 --dry-run   # everything except pushing/publishing
git tag v1.2.3 && git push origin v1.2.3   # CI runs the same stages
```

Pushing a `v*` tag is the normal way to release: `.github/workflows/publish-images.yml`
runs the stages below across jobs, building each architecture on a native
runner. `scripts/release.sh v1.2.3` without `--dry-run` does the same on one
machine (the multi-arch build then runs under emulation and is slow).

## Cutting a release

1. Set `"version"` in `package.json` to `X.Y.Z` (the gate refuses a tag that disagrees).
2. Optionally rename the changelog's `[Unreleased]` section to `[X.Y.Z]`; notes are taken from either.
3. Commit, push to `main`, let CI finish.
4. `scripts/release.sh vX.Y.Z --dry-run`, then `git tag vX.Y.Z && git push origin vX.Y.Z`.

## Before the first release (once)

```sh
scripts/release/keygen.sh            # writes selfhost/release-signing.pub + release-signing.key
git add selfhost/release-signing.pub && git commit -m "release: signing key"
gh secret set RELEASE_SIGNING_KEY < release-signing.key   # then lock the file away
```

The private key is never committed (`release-signing.key` is gitignored). A
release refuses to sign unless the key matches the committed public key.

## Stages

| stage | what it does | fails the release when |
|---|---|---|
| `preflight` | `scripts/release/preflight.sh` (see below) | the tree is one that has broken a deploy before |
| `build` | every image the bundle references, `linux/amd64` + `linux/arm64`, pushed under the version tag only | an image does not build, or the bundle names one the build matrix lacks |
| `binaries` | per-target archives of the single `emerald` program | (skipped when `crates/emerald` is absent) |
| `bundle` | `selfhost/` template → `emerald-selfhost-vX.Y.Z` with first-party images rewritten to digests; `SHA256SUMS`; `release-manifest.json` | any image is left unpinned |
| `sign` | Ed25519 signature over `release-manifest.json` (`openssl`), verified against the public key | no key, wrong key |
| `smoke` | installs the bundle into a clean directory with its own `install.sh`, `docker compose up -d --wait`, then `/api/health`, `/api/version` equals the version, the web app is served, a sample title is scanned, its stream bytes equal the file; tears down | any of those fail |
| `verify` | asks the registry, without credentials, for every image in the bundle on both architectures | an image is missing, private or single-arch |
| `notes` | release notes from `CHANGELOG.md` (`[X.Y.Z]`, else `[Unreleased]`) and commits since the last tag | |
| `publish` | moves `latest`/`vX.Y`/`vX`, pushes the tag, creates the GitHub release with every artifact | smoke or verify did not pass for this exact bundle |

Nothing a user resolves (`latest`, the GitHub release `install.sh` downloads
from) is written before `smoke` and `verify` have passed.

`--dry-run` pushes and publishes nothing and reports every stage. On a
machine that cannot build or pull the images:

```sh
scripts/release.sh v1.2.3 --dry-run --pin-from-tag main        # bundle/sign/verify/notes against real registry digests
scripts/release.sh v1.2.3 --dry-run --pin-from-tag main --smoke-kinds one --smoke-image emerald=emerald:local   # rehearse the smoke with an image you built
```

A release is publishable only when both bundles, one container and five, passed the
smoke with their own pinned images on each architecture.

## The gate

`scripts/release/preflight.sh [--tree DIR]` runs against any checkout:

- **tree** — clean, version is a new `vX.Y.Z`, `package.json` agrees, the changelog has notes.
- **shell** — deploy/release/self-host scripts parse; no error-level shellcheck finding.
- **static** (`gate_checks.py`) — each compose file validates for every profile;
  a healthcheck's probe exists in its image; `cap_drop: ALL` keeps the
  capabilities the entrypoint's privilege drop needs; a tunnel sidecar can
  reach its origin and nothing is host-networked; image references are
  immutable; required env is supplied; every bundle image is in the publish matrix.
- **deploy-sim** (`deploy_sim.py`) — the real `deploy-nas.sh` against a simulated
  server, one fault per scenario; it must never report success over a broken deployment.
- **ci** — `scripts/ci-gate.sh`: every GitHub Actions check on the commit passed.

`scripts/release/boot_probe.py --compose FILE` boots a service's image under
the compose-declared capabilities/user and runs its healthcheck in it.

`tests/release-replay/run.sh [--matrix]` replays five recorded incidents: the
commit before each fix must be refused, the fix accepted.

## What a release contains

```
emerald-selfhost-vX.Y.Z.tar.gz    docker-compose.one.yml, docker-compose.yml (digests), .env.example, install.sh, tailscale-serve.json, VERSION
docker-compose.one.yml  docker-compose.yml  env.example  tailscale-serve.json  install.sh   loose copies (install.sh fetches these)
emerald-vX.Y.Z-<target>.tar.gz    emerald-<target>                     when crates/emerald exists
release-manifest.json             version, timestamp, sha256 + size of every file, image digests
release-manifest.json.sig         base64 Ed25519 signature of the manifest bytes
SHA256SUMS                        sha256sum -c SHA256SUMS
```

Verify by hand:

```sh
sha256sum -c SHA256SUMS
base64 -d release-manifest.json.sig > sig.bin
openssl pkeyutl -verify -pubin -inkey release-signing.pub -rawin -in release-manifest.json -sigfile sig.bin
```

## Installing a release

`selfhost/install.sh` downloads the bundle of a release, never the template on
`main`: the latest release by default, `EMERALD_VERSION=vX.Y.Z` for a specific one.

## Self-update (`crates/updater`)

A library plus the `emerald-updater` command (`check`, `apply`, `rollback`,
`status`, `run`). It reads `release-manifest.json`, verifies the signature and
checksums, stages the new version, switches, and waits for health. If health
does not come back within the deadline it restores the previous version and
never retries the bad one. A signed manifest older than one already seen is
refused (version and timestamp are both monotonic). Every step is journaled;
a process killed anywhere leaves a bootable install that the next run finishes
or undoes.

```json
{
  "manifest_url": "https://github.com/ChrisPachulski/theemeraldexchange/releases/latest/download/release-manifest.json",
  "public_key_file": "release-signing.pub",
  "state_dir": "/var/lib/emerald/updater",
  "current_version": "1.2.2",
  "driver": { "type": "compose", "dir": "/opt/emerald" },
  "health": { "url": "http://127.0.0.1:3001/api/health", "version_url": "http://127.0.0.1:3001/api/version", "deadline_secs": 180 }
}
```

```sh
emerald-updater --config updater.json status
emerald-updater --config updater.json apply      # exit 3: the new version was sent back
```

Drivers: `compose` (the pinned compose file in `dir`: `docker-compose.one.yml` or
`docker-compose.yml`, or the one named by `file` when both are there; `docker compose pull` before
the switch, `up -d` after; previous file kept) and `binary` (`install_path`,
`target`, optional `restart_cmd`; atomic rename, previous binary kept). To
call it from Rust, see the crate docs (`emerald_updater::Updater`).
