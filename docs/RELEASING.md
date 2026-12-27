<div align="center">

# Releasing

<em>The last check starts where a new household starts, with the public download.</em>

</div>

For an installation, start with the [quick start](../README.md#quick-start-run-your-own-emerald-server).
For a manual download, [verify the signed files](#what-a-release-contains).
This guide covers how maintainers build, test and publish them.

**A pushed version tag starts publication.** Run the preflight first.
The [release workflow](../.github/workflows/publish-images.yml) builds
on native Linux amd64 and arm64 runners, checks both Docker layouts and
both native archives, and tests the public downloads after publication.

## Quick start for maintainers

| Goal | How to run it | What changes |
|---|---|---|
| Check a candidate locally | `scripts/release.sh v1.2.3 --dry-run --stages preflight` | Reports setup, deployment and CI checks. No image or release is published. |
| Also compile for this computer | Use `--stages preflight,binaries` with the same dry run | Reinstalls web dependencies and builds the host binary. |
| Rehearse the complete release build | Run `publish-images` manually with the candidate version | Pushes rehearsal images under `rehearsal-<sha>`. Leaves release tags and the public download unchanged. |
| Publish | Push the reviewed `vX.Y.Z` tag as described below | Creates a signed release after the checks pass. |

<details>
<summary>When does a tag become an installable release?</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  tag["Push a version tag"] --> gate{"Preflight passes?"}
  gate -->|"Yes"| builds{{"Native amd64 and arm64 builds"}}
  builds --> bundle["Pin images and sign the manifest"]
  bundle --> smoke{"Both platforms and layouts pass?"}
  smoke -->|"Yes"| verify["Verify public image pulls"]
  verify --> publish["Publish aliases and release files"]
  publish --> install["Run the public installer"]
  gate -->|"No"| halt["Stop before publication"]
  smoke -->|"No"| halt
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class tag request
  class gate,smoke decision
  class verify,publish,install gateway
  class bundle,builds,halt service
```

</details>

## Cutting a release

Use a development machine or a disposable runner. Run the examples from
the repository root and replace `v1.2.3` with the intended tag. For a local
build and archive check, install Node.js 26, Rust with Cargo, Python 3,
Docker with Compose v2 and Buildx, FFmpeg 6 or later with ffprobe, and Chromium
(`npm ci --ignore-scripts` followed by `npx playwright install chromium`).
The static check also recognizes the standalone Compose v2 executable.
The bundle and smoke stages call `docker compose` directly. They also
use OpenSSL, `sha256sum` and `timeout`. Run Docker smoke tests away from
an existing installation because the container names are fixed.
The deployment simulator runs against local stand-ins. It never contacts
the NAS.

Run `rig/run.sh` on the candidate with the codecs and subtitle tools
described in [the playback guide](../rig/README.md). Review failed and
blocked cases separately. Run `node rig/tools/repair.mjs` to exercise
interactive recovery through the built web client.

1. Set `version` in `package.json` and both root version fields in
   `package-lock.json` to `X.Y.Z`. The release gate compares the tag
   with `package.json`. Keep the lockfile in sync too.
2. Check the notes in `CHANGELOG.md`. The generator reads `[X.Y.Z]`
   first and falls back to `[Unreleased]`.
3. Land the candidate on `main`. Wait for CI and verify that your local
   `HEAD` is the commit you intend to release.
4. Run `scripts/release.sh v1.2.3 --dry-run --stages preflight`. Check
   warnings as well as the exit status. A dry run can warn about a package
   or changelog mismatch that would block a real tag.
5. When ready to publish, create and push that tag.

```sh
git tag v1.2.3 && git push origin v1.2.3
```

A direct `scripts/release.sh v1.2.3` **can publish**. It builds the native
binary for the host unless supplied with `--emerald-bin TARGET=PATH` for
each target. Its image builds may need emulation. If the local resolver
binary is absent, the script stages a stub for the trailer fallback.
The local publish stage accepts one matching real smoke mark. The tag
workflow additionally requires both architecture marks and runs the
public-download checks. Use the tag workflow for the complete release.

## Before the first release (once)

Skip this on the existing project. It already has a [public key](../selfhost/release-signing.pub).
The key generator refuses to overwrite either file. For key rotation, follow
the staged transition in [keygen.sh](../scripts/release/keygen.sh).

```sh
scripts/release/keygen.sh            # writes selfhost/release-signing.pub + release-signing.key
git add -- selfhost/release-signing.pub
git commit -m "release: signing key"
gh secret set RELEASE_SIGNING_KEY < release-signing.key   # then lock the file away
```

The private key is never committed (`release-signing.key` is gitignored). A
release refuses to sign unless the key matches the committed public key.

## Stages

| stage | what it does | fails the release when |
|---|---|---|
| `preflight` | `scripts/release/preflight.sh` (see below) | the tree is one that has broken a deploy before |
| `build` | CI pushes each platform image by digest, then assembles a multi-architecture index for the version or rehearsal tag | an image does not build, or the bundle names one the build matrix lacks |
| `binaries` | embed the versioned SPA in the single `emerald` program and package each target | missing web build or failed compile |
| `bundle` | `selfhost/` template → `emerald-selfhost-vX.Y.Z` with first-party images rewritten to digests; `SHA256SUMS`; `release-manifest.json` | any image is left unpinned |
| `sign` | Ed25519 signature over `release-manifest.json` (`openssl`), verified against the public key | no key, wrong key |
| `smoke` | installs the bundle into a clean directory with its own `install.sh`, `docker compose up -d --wait`, then `/api/health`, `/api/version` equals the version, the web app is served, a sample title is scanned, its stream bytes equal the file; tears down | any of those fail |
| `verify` | asks the registry, without credentials, for every image in the bundle on both architectures | an image is missing, private or single-arch |
| `notes` | release notes from `CHANGELOG.md` (`[X.Y.Z]`, else `[Unreleased]`) and commits since the last tag | |
| `publish` | verifies the upload list, checksums, release notes, manifest expiry, and Ed25519 signature with `scripts/release/publish_check.py`, then moves the stable aliases `latest`/`vX.Y`/`vX` for a stable release, pushes the tag if missing, and creates the GitHub release with those verified files | any required asset is missing or mismatched, the manifest is expired, signature verification fails, or smoke/verify did not pass for this bundle |

Each Linux runner also unpacks its native archive, starts it in an empty
directory and checks the release label, entry module, Chromium claim
screen, scan and streamed bytes. The smoke mark is written only after the
archive and both bundles pass. Publication checks for both architecture
marks. After publication two clean runners download the signed files and
exercise both public installer layouts. A failure there means a published
release needs attention.

### Local rehearsals

A bare `--dry-run` requests every stage. The default build writes only to the
build cache, so it has no registry digests for the bundle and **returns an
error**. The script continues to report later stages but skips `publish`
after a failure. The preflight-only command above avoids this.

For a packaging check without building or starting containers, resolve an
existing complete image set. This exercises bundle assembly, signing,
registry verification, release notes and the publication file checks.
It still needs the Compose plugin. It does not prove the candidate boots.

```sh
scripts/release.sh v1.2.3 --dry-run --pin-from-tag latest \
  --stages build,bundle,sign,verify,notes,publish
```

Use a full published version tag in place of `latest` for repeatable inputs,
or provide `--images-from FILE` with the pinned image map. The NAS `:main`
build covers five services. A release also needs `emerald` and `updater`.
Old images report their own version, so a different candidate version will
fail the smoke test's release check.

For a **partial** local run on a Linux build host, build the single-container
image with the same release label. The smoke stage also tests the host's native
archive, so include `binaries`. The image override skips proof of the pinned
images and may skip the updater self-test.

```sh
docker build --target emerald --build-arg EEX_RELEASE=v1.2.3 -t emerald:local . &&
scripts/release.sh v1.2.3 --dry-run --pin-from-tag latest \
  --smoke-kinds one --smoke-image emerald=emerald:local
```

When the publish stage runs, `scripts/release/publish_check.py` validates the
files before either dry run, rehearsal or publication can succeed. With no
release signing key, a local dry run signs with a throwaway key and verifies
against `signed-with.pub`. Only this mode accepts `DRY-RUN-SIGNATURE`.
Rehearsal and publication require a signature from a key in
`selfhost/release-signing.pub`. Publication also checks smoke marks against
the exact bundle hash and registry verification against the exact commit.

## The gate

Run `scripts/release/preflight.sh --version v1.2.3` to enforce version
checks. Add `--tree DIR` to select a checkout. Without `--version`, the
tree check skips the tag, package and changelog comparisons.

- **tree** checks tracked changes, version ordering and the package and
  release-note headings. An existing tag must point at this commit.
- **shell** parses deploy, release and self-host scripts. With ShellCheck
  installed, error-level findings block the release.
- **static** (`gate_checks.py`) — each compose file validates for every profile;
  a healthcheck's probe exists in its image; `cap_drop: ALL` keeps the
  capabilities the entrypoint's privilege drop needs; a tunnel sidecar can
  reach its origin and nothing is host-networked; image references are
  immutable; required env is supplied; every bundle image is in the publish matrix.
- **deploy-sim** (`deploy_sim.py`) — the real `deploy-nas.sh` against a simulated
  server, one fault per scenario; it must never report success over a broken deployment.
- **ci** runs [ci-gate.sh](../scripts/ci-gate.sh) for the commit. It counts
  push checks and manual runs of `ci.yml`, excludes its own workflow run and
  ignores unrelated scheduled jobs.

`scripts/release/boot_probe.py --compose FILE` boots a service's image under
the compose-declared capabilities/user and runs its healthcheck in it.

[Release replay](../tests/release-replay/run.sh) checks five recorded
incidents. It requires the gate to reject each broken revision and accept
its fix.

<details>
<summary>Which test proves a fresh installation can play a film?</summary>

- [Installer matrix](../tests/install-matrix/run.sh) exercises different
  Docker versions and shells. A successful case claims a disposable server
  and reads the first 64 KiB of a film. Expected refusals count separately.
- [First film](../tests/first-film/run.sh) follows the printed instructions
  in a browser, opens Movies and waits for the picture to move. It can catch
  a missing navigation button even if the API returns the requested bytes.

Use a disposable development host with the test image already present.
The matrix uses Docker-in-Docker. The browser test also needs Docker Compose,
FFmpeg, the repository’s Node dependencies and a browser that decodes H.264.
See the scripts for arguments and prerequisites.

</details>

## What a release contains

| Download | Contents |
|---|---|
| `emerald-selfhost-vX.Y.Z.tar.gz` | `docker-compose.one.yml`, `docker-compose.yml`, `docker-compose.updater.yml`, `.env.example`, `tailscale-serve.json`, `install.sh`, `release-signing.pub` and `VERSION` under a versioned folder |
| Loose installer files | The three pinned Compose files, `env.example` (no leading dot), `tailscale-serve.json`, `install.sh` and `release-signing.pub` |
| `emerald-vX.Y.Z-<target>.tar.gz` | The `emerald` program with its embedded web client, `LICENSE` and `THIRD-PARTY-LICENSES.md`. CI also provides each bare `emerald-<target>` binary. |
| `release-manifest.json` and `release-manifest.json.sig` | Version, Git commit, issue and expiry times, file sizes and SHA-256 digests, image digests and a detached base64 Ed25519 signature over the manifest |
| `SHA256SUMS` | Checksums for the artifacts and the manifest |

### Verify a download

Place the archive, manifest, signature and `SHA256SUMS` together in a new
directory. Use the release public key from a checkout you already trust.
Change `key`, `version` and `archive` to match your download. This example
checks one Linux archive against the **signed** artifact list before extraction.

```sh
key="/path/to/trusted/checkout/selfhost/release-signing.pub"
version=0.11.0
archive="emerald-v$version-x86_64-unknown-linux-gnu.tar.gz"
base64 -d < release-manifest.json.sig > sig.bin &&
openssl pkeyutl -verify -pubin -inkey "$key" -rawin \
  -in release-manifest.json -sigfile sig.bin &&
python3 - "$version" "$archive" <<'PYTHON'
import hashlib, json, pathlib, sys, time
version, name = sys.argv[1:]
manifest = json.loads(pathlib.Path("release-manifest.json").read_text())
if manifest["product"] != "emerald" or manifest["version"] != version:
    sys.exit("Wrong product or release")
if manifest["expires_at"] <= time.time():
    sys.exit("Expired release manifest")
entry, = [item for item in manifest["artifacts"] if item["name"] == name]
path = pathlib.Path(name)
if path.stat().st_size != entry["size"] or hashlib.sha256(path.read_bytes()).hexdigest() != entry["sha256"]:
    sys.exit("Archive does not match the signed manifest")
print(name, "OK")
PYTHON
```

Stop on any error. When you have **all** the files, run `sha256sum -c SHA256SUMS`
as an additional check. With a partial download, `sha256sum -c --ignore-missing SHA256SUMS`
checks only the files present. Confirm the selected archive appears in the output.

## Installing a release

The [installer](../selfhost/install.sh) from `main` fetches missing files
from the latest release by default. Set `EMERALD_VERSION=vX.Y.Z` to select
a version on a fresh install. A bundled `install.sh` defaults to its own
release. Re-running in an existing directory keeps files already present.
The installer fetches individual assets. The updater verifies the signed
manifest for subsequent updates.

## Self-update (`crates/updater`)

The installer enables the [updater container](../selfhost/docker-compose.updater.yml)
by default on new installations with a local Docker socket, signed release
support and no custom image overrides. Existing installations can opt in with
`EMERALD_UPDATES=on sh install.sh` from their original directory.
The updater checks every six hours by default. An image built without the
public key cannot enable updates.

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

An automatic rollback restores the saved databases. Writes made after
that snapshot are lost. The default health deadline and settling interval
are 180 and 15 seconds. They do not bound the whole operation. It has to restore the data:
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

With a manual Compose or binary driver, start with
`emerald-updater --config updater.json status`. Use `check` to look for an
update, `apply` to install it now, or `run` for periodic checks. Manual
commands do not use the resident container's quiet hours.
**Compose rollback restores the previous database snapshot and discards
later writes.** Only use `rollback --yes` after checking the saved version
and backing up the current data.

Example `updater.json` for a Compose installation with a single release key
beside the configuration file:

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
