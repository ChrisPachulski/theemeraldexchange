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

For a local build and archive check, install Node.js 26, Rust with Cargo,
Python 3, Docker Compose v2, FFmpeg 6 or later with ffprobe, and Chromium
(`npm ci --ignore-scripts` followed by `npx playwright install chromium`).
The static check also recognizes the standalone Compose v2 executable.
The deployment simulator runs against local stand-ins. It never contacts
the NAS.

Run `rig/run.sh` on the candidate with the codecs and subtitle tools
described in [the playback guide](../rig/README.md). Review failed and
blocked cases separately. Run `node rig/tools/repair.mjs` to exercise
interactive recovery through the built web client.

1. Set `"version"` in `package.json` and the matching root fields in `package-lock.json` to `X.Y.Z` (the gate refuses a tag that disagrees).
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
| `binaries` | embed the versioned SPA in the single `emerald` program and package each target | missing web build or failed compile |
| `bundle` | `selfhost/` template → `emerald-selfhost-vX.Y.Z` with first-party images rewritten to digests; `SHA256SUMS`; `release-manifest.json` | any image is left unpinned |
| `sign` | Ed25519 signature over `release-manifest.json` (`openssl`), verified against the public key | no key, wrong key |
| `smoke` | installs the bundle into a clean directory with its own `install.sh`, `docker compose up -d --wait`, then `/api/health`, `/api/version` equals the version, the web app is served, a sample title is scanned, its stream bytes equal the file; tears down | any of those fail |
| `verify` | asks the registry, without credentials, for every image in the bundle on both architectures | an image is missing, private or single-arch |
| `notes` | release notes from `CHANGELOG.md` (`[X.Y.Z]`, else `[Unreleased]`) and commits since the last tag | |
| `publish` | verifies the upload list, checksums, release notes, manifest expiry, and Ed25519 signature with `scripts/release/publish_check.py`, then moves `latest`/`vX.Y`/`vX`, pushes the tag, and creates the GitHub release with those verified files | any required asset is missing or mismatched, the manifest is expired, signature verification fails, or smoke/verify did not pass for this bundle |

Each Linux runner also unpacks its native archive, starts it in an empty
directory and checks the release label, entry module, Chromium claim
screen, scan and streamed bytes. The smoke mark is written only after the
archive and both bundles pass. Publication checks for both architecture
marks. After publication two clean runners download the signed files and
exercise both public installer layouts. A failure there means a published
release needs attention.

Nothing a user resolves (`latest`, the GitHub release `install.sh` downloads
from) is written before `smoke` and `verify` have passed.

`--dry-run` pushes and publishes nothing and reports every stage. Both
`--dry-run` and `--rehearsal` run `scripts/release/publish_check.py` in
`publish`, failing on missing, expired, or mismatched files. Local `--dry-run`
without a signing key creates a throwaway signature and verifies it against
`signed-with.pub`. Only `--dry-run` accepts `DRY-RUN-SIGNATURE`. Both
`--rehearsal` and real publication reject `DRY-RUN-SIGNATURE` and require a
signature from a key in `selfhost/release-signing.pub`. On a machine that
cannot build or pull the images:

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
docker-compose.one.yml  docker-compose.yml  docker-compose.updater.yml
env.example  tailscale-serve.json  install.sh  release-signing.pub   loose copies (install.sh fetches these)
emerald-vX.Y.Z-<target>.tar.gz    emerald-<target>                     when crates/emerald exists
release-manifest.json             version, dates (made, valid until), sha256 + size of every file, image digests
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

A household installs once. After that a small second container
(`selfhost/docker-compose.updater.yml`, image `theemeraldexchange-updater`)
looks for a release every six hours. After seven days it can interrupt
playback or recording during a quiet hour. It rolls back a failed update. `install.sh` sets it up. **Until
`selfhost/release-signing.pub` is committed it is off**: `install.sh` does not
start it, and an updater image built without the key looks for nothing.

| step | what happens | when it fails |
|---|---|---|
| look | manifest + signature, fetched by a throwaway container with no rights | nothing changes; the admin is told |
| believe | Ed25519 signature by the key in the updater's image; not older than anything seen; not past `expires_at` | refused |
| wait | nobody watching or recording, 02:00 to 06:00 (`EMERALD_UPDATE_HOURS`); after 3 days any idle hour; after 7 days in the quiet hours regardless | |
| stage | compose file checked and pinned by digest, images pulled, then the wait is asked again | nothing changes; tried again later |
| switch | stop, copy the databases, rename the compose file, start | started again as it was |
| judge | every container healthy, on the new image, within 180 s, and still so 15 s later | sent back, never retried |
| go back | stop, put the databases back, previous compose file, start | retried until done |
| renew itself | the new updater passes its self-test, then takes the old one's place | the old one stays |

Going back loses what was written while the new version was on trial, about
three and a half minutes at most, and nothing else. It has to restore the data:
an older server does not check for a newer schema. It runs on one that only
added things and refuses to start on one that renamed a table it needs.

Off: `EMERALD_UPDATES=off` in `.env`. It also stays out of the way when `.env`
names other images, when the compose file was edited by hand, and while the
server is stopped. The admin sees the running version and how the last update
ended under the account menu, *Server version*.

Why a container holding the Docker socket, what was weighed against it and what
keeps it closed: the head of `crates/updater/src/resident.rs`. The release gate
(`docker-socket`) refuses a bundle in which it has a network.

The bare program (`emerald-<target>`) does not update itself: the `binary`
driver switches and goes back, but nothing runs it and it does not save the data.

### Keeping the manifest believable

A manifest is valid for 60 days, so that a taken-over download host cannot hide
a newer release behind an old one for good. `.github/workflows/renew-manifest.yml`
signs the latest one again twice a month (`scripts/release/renew-manifest.sh`;
only its dates change). If that stops, households keep what they run and their
admin is told that the release list is out of date.

### Testing it

```sh
docker build --target emerald -t emerald-current:local .
tests/self-update/run.sh               # real installer, updater and Docker; a local registry and a throwaway key
tests/self-update/run.sh --power-cut   # the same on a Docker of its own, which is killed in mid-switch
```

### By hand

`emerald-updater --config updater.json check|apply|rollback --yes|status|run`
works on any compose or binary install, with the same rules but no waiting for
a quiet moment:

```json
{
  "manifest_url": "https://github.com/ChrisPachulski/theemeraldexchange/releases/latest/download/release-manifest.json",
  "public_key_file": "release-signing.pub",
  "state_dir": "/var/lib/emerald/updater",
  "driver": { "type": "compose", "dir": "/opt/emerald" },
  "health": { "url": "http://127.0.0.1:3001/api/health", "version_url": "http://127.0.0.1:3001/api/version", "deadline_secs": 180 }
}
```

Exit 3: the new version was sent back.
