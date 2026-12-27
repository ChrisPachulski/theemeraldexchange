#!/usr/bin/env bash
# CI only. The public-check artifact puts this script next to a smoke client
# and the exact files already signed and smoke-tested before publication.
set -euo pipefail
version=$1 bundle=$2
expected=$(cd "$(dirname "$0")" && pwd)
[[ -x "$expected/eex-release-smoke" && -s "$expected/release-manifest.json.sig" ]] || {
  echo "Run from the public-check artifact on a fresh runner" >&2
  exit 1
}
base=https://github.com/ChrisPachulski/theemeraldexchange/releases
if [[ "$version" == *-* ]]; then
  # A prerelease must never become latest.
  export EMERALD_VERSION="$version"
  url="$base/download/$version"
else
  url="$base/latest/download"
fi
case "$bundle" in
  one) file=docker-compose.one.yml ;;
  services) file=docker-compose.yml; export EMERALD_BUNDLE=services ;;
  *) exit 2 ;;
esac

work=$(mktemp -d)
export HOME="$work/home" DOCKER_CONFIG="$work/docker"
mkdir "$HOME" "$DOCKER_CONFIG" "$work/media" "$work/emerald"
cd "$work/emerald"
# Keep cleanup isolated even if another project uses the same Compose filenames.
export COMPOSE_PROJECT_NAME="emerald-public-$$" EMERALD_UPDATER_PROJECT="emerald-public-updater-$$"
cleanup() {
  if [[ -f docker-compose.updater.yml ]]; then
    docker compose -f docker-compose.updater.yml -p "$EMERALD_UPDATER_PROJECT" down -v || true
  fi
  if [[ -f "$file" ]]; then docker compose -f "$file" down -v || true; fi
  rm -rf "$work"
}
trap cleanup EXIT
matches() {
  cmp -s "$expected/$1" "$2" || {
    echo "Public $1 is missing or differs from the signed $version release" >&2
    exit 1
  }
}

# Check the public signature and manifest against the verified originals.
# Allow a short delay while the new GitHub Release becomes visible.
for f in release-manifest.json release-manifest.json.sig install.sh; do
  curl -fsSL --retry 4 --retry-all-errors --max-time 60 "$url/$f" -o "$work/$f"
  matches "$f" "$work/$f"
done

# Same public bootstrap as the README, downloaded completely to a private file
# before running once. No EMERALD_SOURCE, pre-seeded files or image overrides.
# Keep the disposable server's claim code out of the workflow log.
bootstrap=$(mktemp "$work/main-install.XXXXXX")
curl -fsSL --retry 4 --retry-all-errors --max-time 60 \
  https://raw.githubusercontent.com/ChrisPachulski/theemeraldexchange/main/selfhost/install.sh \
  -o "$bootstrap"
[[ -s "$bootstrap" ]] || {
  echo "Public main bootstrap script download was empty" >&2
  exit 1
}
sh -s -- "$work/media" <"$bootstrap" >"$work/install.log"
matches env.example .env.example
for f in "$file" docker-compose.updater.yml release-signing.pub; do matches "$f" "$f"; done
if [[ "$bundle" == services ]]; then matches tailscale-serve.json tailscale-serve.json; fi
grep -q 'Automatic updates are on' "$work/install.log" || {
  echo "The signed updater did not start with the public $bundle bundle" >&2
  exit 1
}
port=$(sed -n 's/^EMERALD_PORT=//p' .env)
"$expected/eex-release-smoke" web --gateway "http://127.0.0.1:${port:-3001}" --expect-release "$version"
