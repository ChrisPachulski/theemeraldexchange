#!/usr/bin/env bash
# ci-prune-caches.sh — keep one Actions cache of a kind on main: the newest.
#
# ci.yml's rust-lint and docker-build jobs each keep a rolling cache: restore
# the newest, save one under this commit's key, delete the one the run started
# from. That last step left caches behind in two cases. A run that started
# from nothing (its cache had been evicted) matched no key, so it deleted
# nothing. Two main runs that overlapped both started from the same cache;
# each saved its own and only their shared parent was deleted.
#
# On 2026-12-25 four merges in four minutes left four release caches and two
# dev caches: 7.7 GB of the repository's 10 GB where 3.1 GB was wanted. GitHub evicts when the total
# passes 10 GB, and what it evicted was what the next runs needed:
# docker-build compiled from nothing, 15 to 19 minutes, on four main pushes
# in a row.
#
# So after a save: list main's caches whose key starts with the prefix, newest
# first, keep the first, delete the others. Whichever run saved last wins,
# whatever order overlapping runs finish in. A cache the listing does not show
# yet is left alone. This never fails the job: a cache is only a speed-up.
#
# Usage: ci-prune-caches.sh <key-prefix>
# Env:   GITHUB_REPOSITORY  owner/repo
#        GH_TOKEN           a token that may delete caches (actions: write)
set -euo pipefail

prefix="${1:?usage: ci-prune-caches.sh <key-prefix>}"
repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}"

if ! listed="$(gh api "repos/$repo/actions/caches?key=$prefix&ref=refs/heads/main&sort=created_at&direction=desc&per_page=100" \
  --jq '.actions_caches[] | "\(.id) \(.key)"')"; then
  echo "[prune] could not list the caches; nothing deleted."
  exit 0
fi

seen=0
while read -r id key; do
  # The API matches the key loosely; only an exact prefix counts here.
  [[ -n "$id" && "$key" == "$prefix"* ]] || continue
  seen=$((seen + 1))
  if (( seen == 1 )); then
    echo "[prune] kept $key"
  elif gh api -X DELETE "repos/$repo/actions/caches/$id" >/dev/null 2>&1; then
    echo "[prune] deleted $key"
  else
    echo "[prune] could not delete $key (another run may have)"
  fi
done <<<"$listed"
(( seen > 0 )) || echo "[prune] no cache on main starts with $prefix"
