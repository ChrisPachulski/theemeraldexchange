#!/usr/bin/env bash
# Tests scripts/ci-install-ffmpeg.sh with a stand-in for docker: the pin is
# read from the Dockerfile and must be the only one, the pair is copied out
# once and reused after that, and a pair of another version is refused.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
s="$here/ci-install-ffmpeg.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

d1="sha256:$(printf 'a%.0s' {1..64})"
d2="sha256:$(printf 'b%.0s' {1..64})"

mkdir -p "$work/bin"
# docker create <image> <cmd>   logs the image, prints an id
# docker cp <id>:/<tool> <dest> writes a program that answers -version with $STUB_VERSION
# docker rm -f <id>             logs it
cat > "$work/bin/docker" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$CALLS"
case "$1" in
  create) echo cid1 ;;
  cp)
    tool="${2##*/}"
    printf '#!/usr/bin/env bash\necho "%s version %s Copyright (c) the FFmpeg developers"\necho "built with gcc"\n' "$tool" "$STUB_VERSION" > "$3"
    chmod +x "$3"
    ;;
esac
STUB
chmod +x "$work/bin/docker"
export PATH="$work/bin:$PATH" CALLS="$work/calls" STUB_VERSION=7.1
: > "$CALLS"

# 1. The repository's own Dockerfile pins one image, and --digest is its hash.
ref="$("$s" --ref)" || fail "the repository's Dockerfile must pin one static-ffmpeg image"
[[ "$ref" =~ ^mwader/static-ffmpeg:[0-9.]+@sha256:[0-9a-f]{64}$ ]] || fail "unexpected reference: $ref"
[ "sha256:$("$s" --digest)" = "${ref##*@}" ] || fail "--digest must be the reference's digest"

# 2. The same pin twice is one pin; two different pins, or none, are refused.
export CI_FFMPEG_DOCKERFILE="$work/Dockerfile"
printf 'COPY --from=mwader/static-ffmpeg:7.1@%s /ffmpeg /ffprobe /usr/local/bin/\nCOPY --from=mwader/static-ffmpeg:7.1@%s /ffmpeg /ffprobe /usr/local/bin/\n' "$d1" "$d1" > "$CI_FFMPEG_DOCKERFILE"
[ "$("$s" --ref)" = "mwader/static-ffmpeg:7.1@$d1" ] || fail "the pin must be read from the Dockerfile"
[ "$("$s" --digest)" = "${d1#sha256:}" ] || fail "--digest must print the bare hash"
printf 'COPY --from=mwader/static-ffmpeg:7.1@%s /ffmpeg /usr/local/bin/\nCOPY --from=mwader/static-ffmpeg:7.1@%s /ffprobe /usr/local/bin/\n' "$d1" "$d2" > "$work/two"
if CI_FFMPEG_DOCKERFILE="$work/two" "$s" --ref > "$work/out" 2>&1; then fail "two different pins must be refused"; fi
printf 'FROM debian:bookworm-slim\nRUN apt-get install -y ffmpeg\nCOPY --from=mwader/static-ffmpeg:7.1 /ffmpeg /usr/local/bin/\n' > "$work/none"
if CI_FFMPEG_DOCKERFILE="$work/none" "$s" --ref > "$work/out" 2>&1; then fail "an image without a digest is not a pin"; fi
if CI_FFMPEG_DOCKERFILE="$work/none" "$s" "$work/never" > "$work/out" 2>&1; then fail "an install without a pin must fail"; fi
[ ! -s "$CALLS" ] || fail "nothing may be pulled without a pin"

# 3. An empty directory: the pair is copied out of the pinned image and put on PATH.
export GITHUB_PATH="$work/github_path"
: > "$GITHUB_PATH"
"$s" "$work/ff" > "$work/out" 2>&1 || fail "install failed: $(cat "$work/out")"
[ -x "$work/ff/ffmpeg" ] && [ -x "$work/ff/ffprobe" ] || fail "both programs must be installed"
[ "$(sed -n 1p "$CALLS")" = "create mwader/static-ffmpeg:7.1@$d1 /ffmpeg" ] || fail "the pinned image must be the one created, got: $(sed -n 1p "$CALLS")"
[ "$(grep -c '^cp cid1:/ff' "$CALLS")" = 2 ] || fail "ffmpeg and ffprobe must both be copied out"
grep -qx 'rm -f cid1' "$CALLS" || fail "the container must be removed"
[ "$(cat "$GITHUB_PATH")" = "$work/ff" ] || fail "the directory must be added to PATH"
grep -q 'ffprobe version 7.1' "$work/out" || fail "the installed version must be printed"

# 4. A directory that already holds the pair (the cache): docker is not called.
: > "$CALLS"
"$s" "$work/ff" > "$work/out" 2>&1 || fail "a restored pair must be accepted: $(cat "$work/out")"
[ ! -s "$CALLS" ] || fail "a restored pair must not pull the image again"
[ "$(wc -l < "$GITHUB_PATH" | tr -d ' ')" = 2 ] || fail "a restored pair must still be put on PATH"

# 5. A pair of another version is refused, pulled or restored.
if STUB_VERSION=8.0.1 "$s" "$work/ff8" > "$work/out" 2>&1; then fail "a pulled pair of another version must be refused"; fi
grep -q 'is not version 7.1' "$work/out" || fail "the refusal must name the pinned version"
printf 'COPY --from=mwader/static-ffmpeg:7.2@%s /ffmpeg /ffprobe /usr/local/bin/\n' "$d2" > "$CI_FFMPEG_DOCKERFILE"
if "$s" "$work/ff" > "$work/out" 2>&1; then fail "a restored 7.1 pair must be refused once the pin says 7.2"; fi

# 6. No argument, or an unknown flag, is a usage error.
if "$s" > "$work/out" 2>&1; then fail "no argument must be refused"; fi
if "$s" --nope > "$work/out" 2>&1; then fail "an unknown flag must be refused"; fi

echo "ok: ci-install-ffmpeg"
