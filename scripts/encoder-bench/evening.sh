#!/bin/bash
# One unattended evening of the encoder bench on the NAS.
#
# This script ships INSIDE the bench image and runs on the HOST, read from
# the image it then uses:
#
#   docker run --rm --entrypoint cat IMAGE@sha256:DIGEST \
#     /opt/encoder-bench/evening.sh | bash -s -- --until 23:30
#
# It never builds, never uses compose and never retags. It runs the image it
# came from (found by the revision label stamped at build), by digest, in
# `docker run --rm` containers with the transcoder service's device, limits
# and read-only library mount. Nothing running is restarted or changed.
#
# Parts, each independent (one failing is recorded and the rest go on):
#   titles     pick tuning + sealed titles from media.db (unless --titles)
#   predictor  grade the pre-encode predictor on the watch history, totals only
#   baseline   today's settings on every tuning title
#   sweep      the rate / codec arms, highest value first
#   sealed     the sealed titles, graded per class only
#
# At the end, or when interrupted, there is ONE results file (no titles, no
# paths). The work dir and the image are removed unless --keep-state. Exit 0 if a results file was
# written. No prompts, no tty.
#
# See scripts/encoder-bench/README.md.

set -u

BENCH_REV="@BENCH_REV@"          # stamped by the image build
APPDATA="${ENCODER_BENCH_APPDATA:-/mnt/user/appdata/exchange-backend}"
RESULTS="${ENCODER_BENCH_RESULTS:-}"
WORK="${ENCODER_BENCH_WORK:-}"
IMAGE="${ENCODER_BENCH_IMAGE:-}"
MEDIA="${ENCODER_BENCH_MEDIA:-}"
ENCODER="${ENCODER_BENCH_ENCODER:-}"
UNTIL=""
MAX_MINUTES=180
TITLES=""
SEALED=""
KEEP_STATE=0
DRY_RUN=0
SEED=1
RENDER_NODE=/dev/dri/renderD128

usage() {
  sed -n '2,27p' "${BASH_SOURCE[0]:-/dev/null}" 2>/dev/null | sed 's/^# \{0,1\}//'
  cat <<'USAGE'
Options (all optional):
  --until HH:MM       stop at this wall-clock time (default: --max-minutes 180)
  --max-minutes N     stop after N minutes
  --results PATH      the one results file (default: APPDATA/encoder-bench-results.json)
  --titles FILE       tuning titles (path<TAB>class, container paths under /media)
  --sealed FILE       sealed titles, same format
  --keep-state        keep the work dir and the image, so another evening resumes
  --dry-run           print what would run; start nothing, change nothing
  --image REF         bench image to use (default: the local image this script came from)
  --media DIR         host path of the library (default: MEDIA_LIBRARY_HOST_PATH in APPDATA/.env)
  --appdata DIR       default /mnt/user/appdata/exchange-backend
  --work-dir DIR      default APPDATA/encoder-bench-work
  --encoder FAMILY    vaapi | cpu (default: vaapi when the iGPU render node exists)
  --seed N            title-picking and scene-sampling seed (default 1)
The bench yields to any Plex session, direct play included, by asking the
local Plex server. The token is read from Plex's Preferences.xml (PLEX_PREFS),
as import-plex-watch.sh does, or from ENCODER_BENCH_PLEX_TOKEN; the server is
ENCODER_BENCH_PLEX_URL. Without a token only Plex transcodes are seen.
USAGE
}

die() { echo "evening.sh: $*" >&2; exit 2; }
say() { echo "[$(date +%H:%M:%S)] $*"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --until) UNTIL="${2:?}"; shift 2 ;;
    --max-minutes) MAX_MINUTES="${2:?}"; shift 2 ;;
    --results) RESULTS="${2:?}"; shift 2 ;;
    --titles) TITLES="${2:?}"; shift 2 ;;
    --sealed) SEALED="${2:?}"; shift 2 ;;
    --keep-state) KEEP_STATE=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --image) IMAGE="${2:?}"; shift 2 ;;
    --media) MEDIA="${2:?}"; shift 2 ;;
    --appdata) APPDATA="${2:?}"; shift 2 ;;
    --work-dir) WORK="${2:?}"; shift 2 ;;
    --encoder) ENCODER="${2:?}"; shift 2 ;;
    --seed) SEED="${2:?}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option $1 (try --help)" ;;
  esac
done

RESULTS="${RESULTS:-$APPDATA/encoder-bench-results.json}"
WORK="${WORK:-$APPDATA/encoder-bench-work}"

# ── the image: the one this script came from, by digest ─────────────────────
if [ -z "$IMAGE" ]; then
  image_id="$(docker image ls --no-trunc --filter "label=eex.encoder-bench.rev=$BENCH_REV" \
    --format '{{.ID}}' </dev/null 2>/dev/null | head -n 1)"
  if [ -z "$image_id" ]; then
    echo "evening.sh: bench image for revision $BENCH_REV is not on this machine." >&2
    echo "  This script never builds or guesses a tag. Run it from the image itself:" >&2
    echo "    docker run --rm --entrypoint cat IMAGE@sha256:DIGEST /opt/encoder-bench/evening.sh | bash -s -- ..." >&2
    echo "  or pass --image IMAGE@sha256:DIGEST." >&2
    exit 3
  fi
  IMAGE="$(docker image inspect --format '{{range .RepoDigests}}{{println .}}{{end}}' \
    "$image_id" </dev/null 2>/dev/null | head -n 1)"
  IMAGE="${IMAGE:-$image_id}"
elif ! docker image inspect "$IMAGE" >/dev/null 2>&1 </dev/null; then
  if [ "$DRY_RUN" = 1 ]; then
    say "dry-run: image $IMAGE is not local; a real run would pull it"
  elif ! docker pull -q "$IMAGE" >/dev/null </dev/null; then
    echo "evening.sh: image $IMAGE does not exist locally and cannot be pulled." >&2
    echo "  It is built by CI (.github/workflows/encoder-bench-image.yml); check the digest." >&2
    exit 3
  fi
fi

# ── host facts ──────────────────────────────────────────────────────────────
if [ -z "$MEDIA" ] && [ -r "$APPDATA/.env" ]; then
  MEDIA="$(sed -n 's/^MEDIA_LIBRARY_HOST_PATH=//p' "$APPDATA/.env" | tail -n 1 | tr -d '"'"'")"
fi
[ -n "$MEDIA" ] || die "library path unknown: pass --media DIR (or set MEDIA_LIBRARY_HOST_PATH in $APPDATA/.env)"
[ -d "$MEDIA" ] || die "library path is not a directory"
DB_DIR="$APPDATA/media-core-db"
db_args=(-v "$WORK/db:/db:ro")
case "$WORK" in
  ""|/|"$APPDATA"|"$APPDATA/"|"$MEDIA"|"$MEDIA"/*) die "refusing work dir '$WORK' (it is removed at the end)" ;;
esac
# It is removed at the end, so it must be ours: new, empty, or marked by an
# earlier run. Anything else is somebody's data.
MARK="$WORK/.encoder-bench-work"
if [ -e "$WORK" ] && [ ! -e "$MARK" ] && [ -n "$(ls -A "$WORK" 2>/dev/null)" ]; then
  die "'$WORK' exists and was not made by this script; it would be removed at the end"
fi

device_args=()
if [ -e "$RENDER_NODE" ]; then
  device_args=(--device "$RENDER_NODE" --group-add "$(stat -c %g "$RENDER_NODE")")
  ENCODER="${ENCODER:-vaapi}"
else
  ENCODER="${ENCODER:-cpu}"
fi

now="$(date +%s)"
if [ -n "$UNTIL" ]; then
  end="$(date -d "$UNTIL" +%s 2>/dev/null)" || die "--until wants HH:MM"
  [ "$end" -gt "$now" ] || end=$((end + 86400))
else
  end=$((now + MAX_MINUTES * 60))
fi
window=$((end - now))
[ "$window" -le $((8 * 3600)) ] || die "window is $((window / 3600)) h; more than 8 h is refused as a probable typo"
# Shares of the window: baseline by 25 %, sweep by 70 %, sealed to the end.
baseline_end=$((now + window * 25 / 100))
sweep_end=$((now + window * 70 / 100))

minutes_until() {  # whole minutes from now to epoch $1, 0 if past
  local left=$(( ($1 - $(date +%s)) / 60 ))
  [ "$left" -gt 0 ] && echo "$left" || echo 0
}

plex_env=()
prefs="${PLEX_PREFS:-$(dirname "$APPDATA")/Plex-Media-Server/Library/Application Support/Plex Media Server/Preferences.xml}"
if [ -z "${ENCODER_BENCH_PLEX_TOKEN:-}" ] && [ -r "$prefs" ]; then
  ENCODER_BENCH_PLEX_TOKEN="$(sed -n 's/.*PlexOnlineToken="\([^"]*\)".*/\1/p' "$prefs" | head -n 1)"
  export ENCODER_BENCH_PLEX_TOKEN
fi
if [ -n "${ENCODER_BENCH_PLEX_TOKEN:-}" ]; then
  # By name only: the token never appears on a command line.
  export ENCODER_BENCH_PLEX_URL="${ENCODER_BENCH_PLEX_URL:-http://127.0.0.1:32400}"
  plex_env=(-e ENCODER_BENCH_PLEX_TOKEN -e ENCODER_BENCH_PLEX_URL)
else
  say "no Plex token: Plex direct play will not be noticed, only transcodes"
fi

# Every container: removed on exit, lowest CPU weight, the service's own caps.
# stdin is /dev/null everywhere: this script may itself be arriving on stdin.
bench() {
  local cmd=(docker run --rm --name "encoder-bench-$$"
    --network host --pid host
    --cpus 3 --cpu-shares 64 --memory 3g
    --cap-drop ALL --security-opt no-new-privileges:true
    --read-only --tmpfs /tmp
    ${device_args[@]+"${device_args[@]}"}
    -v "$MEDIA:/media:ro" -v "$WORK:/bench" ${db_args[@]+"${db_args[@]}"}
    -v /etc/localtime:/etc/localtime:ro
    -e "TRANSCODER_HW_ENCODER=$ENCODER" -e XDG_CACHE_HOME=/bench/tmp
    ${plex_env[@]+"${plex_env[@]}"}
    "$IMAGE" "$@")
  if [ "$DRY_RUN" = 1 ]; then
    printf 'dry-run:'; printf ' %q' "${cmd[@]}"; printf '\n'
    return 0
  fi
  "${cmd[@]}" </dev/null
}

parts=()
record() {  # name, exit code
  local status
  case "$2" in
    0) status=ok ;;
    3) status=no-results-in-time ;;
    4) status=stopped-early ;;
    skip) status=skipped ;;
    none) status=not-configured ;;
    *) status="failed-$2" ;;
  esac
  parts+=(--part "$1=$status")
  say "part $1: $status"
}

wrote=1
finished=0
# Write the one results file, then leave nothing else behind. Runs once, at
# the end or on a signal, so an evening cut short still reports what it has.
finish() {
  [ "$finished" = 0 ] || return 0
  finished=1
  if [ "$DRY_RUN" = 1 ]; then
    bench bundle --out-dir /bench/out --file /bench/results.json ${parts[@]+"${parts[@]}"}
    say "dry-run: results would be written to $RESULTS"
    return 0
  fi
  if bench bundle --out-dir /bench/out --file /bench/results.json ${parts[@]+"${parts[@]}"} \
      && mv -f "$WORK/results.json" "$RESULTS"; then
    wrote=0
    say "results: $RESULTS"
  else
    say "no results file was written"
  fi
  if [ "$KEEP_STATE" = 1 ]; then
    rm -rf "${WORK:?}/db" "${WORK:?}/host"
    say "kept $WORK and the image; the same command resumes another evening"
    return 0
  fi
  rm -rf "${WORK:?}" || say "could not remove $WORK"
  if docker rmi "$IMAGE" >/dev/null 2>&1 </dev/null; then
    say "removed the bench image; running again will pull it again"
  else
    say "could not remove image $IMAGE (in use or already gone); remove it by hand"
  fi
}
interrupted() {
  trap '' INT TERM HUP
  say "interrupted; writing what is done and cleaning up"
  docker rm -f "encoder-bench-$$" >/dev/null 2>&1 </dev/null
  parts+=(--part "evening=interrupted")
  finish
  exit "$wrote"
}

run_opts=(--out-dir /bench/out --tmp-dir /bench/tmp --seed "$SEED"
  --yield-on-process "Plex Transcoder" --scenes 4
  # 6 threads on the NAS; the bench's own scoring is about 3 of this. Viewers
  # are noticed directly (above), not through load.
  --max-load 5
  --label "NAS, encoder $ENCODER, bench rev $BENCH_REV")

say "image $IMAGE, encoder $ENCODER, window $((window / 60)) min, results -> $RESULTS"
if [ "$DRY_RUN" = 0 ]; then
  mkdir -p "$WORK" && : > "$MARK" || die "cannot create $WORK"
  trap interrupted INT TERM HUP
  chown 10003:10003 "$WORK" 2>/dev/null || chmod 1777 "$WORK"
  [ -z "$TITLES" ] || cp "$TITLES" "$WORK/titles.tsv" || die "cannot read --titles"
  [ -z "$SEALED" ] || cp "$SEALED" "$WORK/sealed.tsv" || die "cannot read --sealed"
  chmod a+r "$WORK"/*.tsv 2>/dev/null
  # A private copy of the library database: the container runs as another
  # user and must not hold the live file open. Only the copy is mounted.
  mkdir -p "$WORK/db"
  if [ -r "$DB_DIR/media.db" ]; then
    { command -v sqlite3 >/dev/null 2>&1 \
        && sqlite3 -readonly "$DB_DIR/media.db" ".backup '$WORK/db/media.db'" </dev/null 2>/dev/null; } \
      || cp "$DB_DIR/media.db" "$WORK/db/media.db" 2>/dev/null
    chmod a+r "$WORK/db/media.db" 2>/dev/null
  fi
fi

# ── part: titles ────────────────────────────────────────────────────────────
if [ -n "$TITLES" ] || [ -s "$WORK/titles.tsv" ]; then
  record titles skip
elif [ ! -s "$WORK/db/media.db" ] && [ "$DRY_RUN" = 0 ]; then
  say "no --titles and no $DB_DIR/media.db to pick from"
  record titles 1
else
  bench pick-titles --db /db/media.db --seed "$SEED" \
    --titles-out /bench/titles.tsv --sealed-out /bench/sealed.tsv \
    --max-titles 6 --max-sealed 3
  record titles $?
fi

# ── part: predictor ─────────────────────────────────────────────────────────
# Runs first: it is short, and history never leaves this machine. The two
# scripts it needs come from this image, so nothing depends on what is
# deployed. It gets at most a fifth of the window and never stops the encodes.
grade_secs=$((window / 5))
if [ "$DRY_RUN" = 1 ]; then
  say "dry-run: grade-preencode.sh from the image, at most $((grade_secs / 60)) min"
  record predictor skip
else
  mkdir -p "$WORK/host" "$WORK/out"
  chown 10003:10003 "$WORK/out" 2>/dev/null || chmod 1777 "$WORK/out"
  rc=0
  for f in grade-preencode.sh export-watch-history.sh; do
    docker run --rm --network none --entrypoint cat "$IMAGE" "/opt/encoder-bench/host/$f" \
      </dev/null > "$WORK/host/$f" || rc=1
    chmod 0755 "$WORK/host/$f"
  done
  if [ "$rc" = 0 ]; then
    MEDIA_DB="$DB_DIR/media.db" SERVER_DB="${SERVER_DB:-$APPDATA/data/server.db}" \
      PLEX_SYNC_DIR="${PLEX_SYNC_DIR:-$APPDATA/plex-sync}" PREENCODE_GRADE_IMAGE="$IMAGE" \
      timeout -k 30 "$grade_secs" "$WORK/host/grade-preencode.sh" --out "$WORK/out/predictor.json" \
      </dev/null >/dev/null
    rc=$?
  fi
  [ "$rc" != 124 ] || rc=4   # out of time
  record predictor "$rc"
fi

# ── parts: baseline, sweep ──────────────────────────────────────────────────
if [ -s "$WORK/titles.tsv" ] || [ "$DRY_RUN" = 1 ]; then
  left="$(minutes_until "$baseline_end")"
  if [ "$left" -gt 0 ] || [ "$DRY_RUN" = 1 ]; then  # 0 would mean "no limit"
    bench run --titles-file /bench/titles.tsv "${run_opts[@]}" \
      --arms 'baseline-*' --max-minutes "$left"
    record baseline $?
  else
    record baseline skip
  fi
  left="$(minutes_until "$sweep_end")"
  if [ "$left" -gt 0 ] || [ "$DRY_RUN" = 1 ]; then
    # Every arm; what the baseline part finished is skipped from the journal.
    bench run --titles-file /bench/titles.tsv "${run_opts[@]}" --max-minutes "$left"
    record sweep $?
  else
    record sweep skip
  fi
else
  record baseline skip
  record sweep skip
fi

# ── part: sealed ────────────────────────────────────────────────────────────
left="$(minutes_until "$end")"
if { [ -s "$WORK/sealed.tsv" ] && [ "$left" -gt 0 ]; } || [ "$DRY_RUN" = 1 ]; then
  bench grade --sealed-titles-file /bench/sealed.tsv --round evening --force \
    --allow-partial "${run_opts[@]}" --max-minutes "$left"
  record sealed $?
else
  record sealed skip
fi

finish
if [ "$DRY_RUN" = 1 ]; then exit 0; fi
exit "$wrote"
