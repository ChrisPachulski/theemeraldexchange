#!/usr/bin/env bash
# ci-install-ffmpeg.sh — CI's tests run the ffmpeg the images ship.
#
# The gateway, media-core and emerald images copy ffmpeg and ffprobe out of
# one pinned image (Dockerfile: COPY --from=mwader/static-ffmpeg:<tag>@sha256:
# <digest>). ci.yml's rust-test job and e2e-integration.yml used to install
# the runner's apt ffmpeg instead, which is whatever Ubuntu ships that month:
# 6.x when those steps were written, 8.0.1 on 2026-12-25, at no point the 7.1
# the images ran. An argument that only one of the two accepts would pass CI
# and fail in the image, or the other way round.
#
# This script reads the pin from the Dockerfile, so a bump there moves CI
# with it, and puts that pair of programs in a directory and on PATH. The
# workflows keep the directory in the Actions cache under the pin's digest,
# so a runner pulls the image only when the pin changes.
#
# The transcoder and iptv images use Debian's own ffmpeg; transcoder-ffmpeg.yml
# tests against that one.
#
# Usage: ci-install-ffmpeg.sh --ref      the pinned image reference
#        ci-install-ffmpeg.sh --digest   its sha256 digest, for a cache key
#        ci-install-ffmpeg.sh <dir>      put ffmpeg and ffprobe in <dir>;
#                                        appends <dir> to $GITHUB_PATH when set
# Env:   CI_FFMPEG_DOCKERFILE  the Dockerfile to read (default: the repo's)
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
dockerfile="${CI_FFMPEG_DOCKERFILE:-$root/Dockerfile}"

ref() {
  local refs
  refs="$(grep -oE 'mwader/static-ffmpeg:[0-9][0-9.]*@sha256:[0-9a-f]{64}' "$dockerfile" | sort -u || true)"
  if [[ -z "$refs" || "$(wc -l <<<"$refs" | tr -d ' ')" != 1 ]]; then
    echo "[ffmpeg] ERROR: $dockerfile must pin exactly one mwader/static-ffmpeg:<tag>@sha256:<digest>; found: ${refs:-none}" >&2
    exit 1
  fi
  echo "$refs"
}

case "${1:-}" in
  --ref) ref; exit 0 ;;
  --digest) image="$(ref)"; echo "${image##*@sha256:}"; exit 0 ;;
  "" | -*) echo "usage: ci-install-ffmpeg.sh --ref | --digest | <dir>" >&2; exit 2 ;;
esac

dir="$1"
image="$(ref)"
tag="${image#*:}"
tag="${tag%%@*}"
mkdir -p "$dir"

if [[ -x "$dir/ffmpeg" && -x "$dir/ffprobe" ]]; then
  echo "[ffmpeg] $dir already holds the pair (restored from the cache)"
else
  echo "[ffmpeg] copying ffmpeg and ffprobe out of $image"
  # The image holds the two programs and nothing to run them with: create a
  # container, never start it, copy the files out.
  id="$(docker create "$image" /ffmpeg)"
  trap 'docker rm -f "$id" >/dev/null 2>&1 || true' EXIT
  docker cp "$id:/ffmpeg" "$dir/ffmpeg"
  docker cp "$id:/ffprobe" "$dir/ffprobe"
fi

# Whatever filled the directory, it must be the pinned version.
for tool in ffmpeg ffprobe; do
  # Not "| head -n 1": with pipefail, head closing the pipe early would fail it.
  line="$("$dir/$tool" -version)"
  line="${line%%$'\n'*}"
  echo "[ffmpeg] $line"
  if [[ "$line" != "$tool version $tag"* ]]; then
    echo "[ffmpeg] ERROR: $dir/$tool is not version $tag (pinned in $dockerfile)" >&2
    exit 1
  fi
done

if [[ -n "${GITHUB_PATH:-}" ]]; then echo "$dir" >> "$GITHUB_PATH"; fi
