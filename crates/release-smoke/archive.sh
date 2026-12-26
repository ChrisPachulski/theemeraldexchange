#!/usr/bin/env bash
# Test the unpacked native archive, with no installed server or release env.
# Usage: archive.sh emerald-vX.Y.Z-<target>.tar.gz vX.Y.Z eex-release-smoke
set -euo pipefail
archive=$1 version=$2 helper=$3
if [[ "$helper" != /* ]]; then helper="$PWD/$helper"; fi
work=$(mktemp -d)
pid=
cleanup() {
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT
tar -xzf "$archive" -C "$work" --strip-components=1
bin="$work/emerald"
[[ "$(env -i PATH="$PATH" "$bin" --version)" == "emerald $version" ]] || {
  echo "[smoke] archive did not identify itself as $version" >&2
  exit 1
}
title='Emerald Smoke'
folder="$work/media/Movies/$title (2020)"
sample="$folder/$title (2020).mp4"
mkdir -p "$folder"
ffmpeg -nostdin -v error -f lavfi -i 'testsrc2=duration=2:size=320x240:rate=10' \
  -f lavfi -i 'sine=frequency=440:duration=2' -c:v libx264 -c:a aac -shortest "$sample"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
url="http://127.0.0.1:$port"
# The checkout may itself contain dist/ or a local configuration.
(
  cd "$work"
  exec env -i PATH="$PATH" HOME="$work" "$bin" --media "$work/media" --data "$work/data" \
    --bind 127.0.0.1 --port "$port" >"$work/server.log"
) &
pid=$!
args=(--gateway "$url" --expect-release "$version" --timeout 60)
"$helper" web "${args[@]}"

# A real browser must execute the module and reach the one-time claim form
# before the separate claim, scan and byte-for-byte stream check.
cd "$(dirname "$0")/../.."
node --input-type=module - "$url" "$version" <<'JS'
import assert from 'node:assert/strict'
import { chromium } from 'playwright'
const [, , url, version] = process.argv
const browser = await chromium.launch()
try {
  const page = await browser.newPage()
  await page.route('**/*', route =>
    new URL(route.request().url()).origin === url ? route.continue() : route.abort())
  await page.goto(url, { waitUntil: 'domcontentloaded' })
  assert.equal(await page.locator('meta[name="release"]').getAttribute('content'), version)
  await page.getByRole('heading', { name: 'Claim this server.' }).waitFor()
  await page.getByLabel('Claim code').waitFor()
  console.log('[smoke] archive     ok   claim screen opened in Chromium')
} finally {
  await browser.close()
}
JS
"$helper" check "${args[@]}" --claim-code "$(cat "$work/data/claim-code")" \
  --sample "$sample" --title "$title"
