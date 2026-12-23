#!/bin/bash
# Offline test of scripts/encoder-bench/evening.sh with `docker` stubbed.
# No docker daemon, no NAS, no media: the stub records every call and plays
# the bench container's part (writing the files the script expects).
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
SCRIPT="$HERE/encoder-bench/evening.sh"
T="$(mktemp -d)"
trap 'rm -rf "${T:?}"' EXIT
fail=0
check() {  # description, command...
  local what="$1"; shift
  if "$@" >/dev/null 2>&1; then echo "ok   $what"; else echo "FAIL $what"; fail=1; fi
}

DIGEST_REF="ghcr.io/example/app-transcoder@sha256:$(printf 'a%.0s' $(seq 64))"
mkdir -p "$T/bin"
cat > "$T/bin/docker" <<STUB
#!/bin/bash
echo "\$*" >> "$T/docker.log"
[ -t 0 ] && echo "stdin is a tty" >> "$T/docker.log"
case "\$1 \$2" in
  "image ls") [ -e "$T/no-image" ] || echo "sha256:1111"; exit 0 ;;
  "image inspect") echo "$DIGEST_REF"; exit 0 ;;
esac
case "\$1" in
  rmi) exit 0 ;;
  pull) exit 1 ;;
  run)
    cat > /dev/null   # a container that reads stdin must find it empty
    work=""; prev=""
    for a in "\$@"; do
      [ "\$prev" = "-v" ] && case "\$a" in *:/bench) work="\${a%:/bench}" ;; esac
      prev="\$a"
    done
    case " \$* " in
      *" pick-titles "*) printf '/media/x.mkv\thdr\n' > "\$work/titles.tsv"
                         printf '/media/y.mkv\thdr\n' > "\$work/sealed.tsv" ;;
      *" --arms baseline-* "*) [ -e "$T/baseline-fails" ] && exit 1; [ -e "$T/hang" ] && sleep 2 ;;
      *"/host/grade-preencode.sh "*)
        printf '#!/bin/bash\n[ -e "%s" ] && exit 7\n[ -x "\$(dirname "\$0")/export-watch-history.sh" ] || exit 8\necho "\$PREENCODE_GRADE_IMAGE \$*" > "%s"\necho "{}" > "\$2"\n' "$T/hook-fails" "$T/hook" ;;
      *" bundle "*) [ -e "\$work/out/predictor.json" ] && touch "$T/graded"
        echo "\$*" | grep -o -- '--part [a-z]*=[a-z0-9-]*' > "\$work/results.json" ;;
    esac
    exit 0 ;;
esac
exit 0
STUB
chmod +x "$T/bin/docker"
export PATH="$T/bin:$PATH"

setup() {
  rm -rf "${T:?}/appdata" "${T:?}/library" "${T:?}/docker.log" "${T:?}/no-image" \
    "${T:?}/baseline-fails" "${T:?}/out.json" "${T:?}/hook" "${T:?}/hook-fails" "${T:?}/graded" "${T:?}/hang"
  mkdir -p "$T/appdata/media-core-db" "$T/library"
  echo db > "$T/appdata/media-core-db/media.db"
  : > "$T/docker.log"
}
# The way it is really run: the script arrives on stdin.
evening() {
  bash -s -- --appdata "$T/appdata" --media "$T/library" --results "$T/out.json" "$@" < "$SCRIPT"
}

echo "== a full unattended evening"
setup
evening --max-minutes 60 > "$T/log" 2>&1; rc=$?
check "exits 0" [ "$rc" = 0 ]
check "results file is at the requested path" [ -s "$T/out.json" ]
check "all five parts are recorded" [ "$(grep -c -- '--part' "$T/out.json")" = 5 ]
check "titles picked from media.db, read-only mount" \
  grep -q -- "encoder-bench-work/db:/db:ro .* pick-titles --db /db/media.db" "$T/docker.log"
check "the live database is never mounted" bash -c "! grep -q media-core-db '$T/docker.log'"
check "baseline runs before the sweep" \
  bash -c "grep ' run --titles-file' '$T/docker.log' | head -n 1 | grep -q -- '--arms baseline-\*'"
check "sealed set is only ever graded" \
  bash -c "grep -q ' grade --sealed-titles-file /bench/sealed.tsv' '$T/docker.log' && ! grep -q 'run --titles-file /bench/sealed' '$T/docker.log'"
check "every container: that digest, --rm, capped, low weight" \
  bash -c "! grep '^run ' '$T/docker.log' | grep -v -- '--entrypoint cat' | grep -v -- '--rm .*--cpus 3 --cpu-shares 64 --memory 3g .*$DIGEST_REF'"
check "library is mounted read-only" \
  bash -c "! grep '^run ' '$T/docker.log' | grep -v -- '--entrypoint cat' | grep -v -- '/library:/media:ro'"
check "yields to Plex transcodes" grep -q -- "--yield-on-process Plex Transcoder" "$T/docker.log"
check "never builds, composes, tags or pulls" \
  bash -c "! grep -E '^(build|compose|tag|pull|buildx)' '$T/docker.log'"
check "the script on stdin was not swallowed by a container" \
  bash -c "! grep -q 'stdin is a tty' '$T/docker.log' && grep -q ' bundle ' '$T/docker.log'"
check "work dir is gone" [ ! -e "$T/appdata/encoder-bench-work" ]
check "only that image digest is removed" grep -qx "rmi $DIGEST_REF" "$T/docker.log"
check "says a rerun pulls again" grep -q "will pull it again" "$T/log"
check "prints the results path" grep -q "results: $T/out.json" "$T/log"

echo "== one part failing does not stop the rest"
setup; touch "$T/baseline-fails"
evening --max-minutes 60 > "$T/log" 2>&1; rc=$?
check "still exits 0 with a results file" bash -c "[ $rc = 0 ] && [ -s '$T/out.json' ]"
check "baseline recorded as failed" grep -q -- "--part baseline=failed-1" "$T/out.json"
check "sweep and sealed still ran" \
  bash -c "grep -q -- '--part sweep=ok' '$T/out.json' && grep -q -- '--part sealed=ok' '$T/out.json'"

echo "== the predictor grading"
setup
evening --max-minutes 60 > "$T/log" 2>&1
check "ran the image's own scripts, on that digest, and its totals reach the bundle" \
  bash -c "grep -q '^$DIGEST_REF --out ' '$T/hook' && [ -e '$T/graded' ] && grep -q -- '--part predictor=ok' '$T/out.json'"
setup; touch "$T/hook-fails"
evening --max-minutes 60 > "$T/log" 2>&1
check "its failure is recorded and the encodes go on" \
  bash -c "grep -q -- '--part predictor=failed-7' '$T/out.json' && grep -q -- '--part baseline=ok' '$T/out.json'"

echo "== interrupted"
setup; touch "$T/hang"
bash "$SCRIPT" --appdata "$T/appdata" --media "$T/library" --results "$T/out.json" --max-minutes 60 > "$T/log" 2>&1 &
pid=$!
for _ in $(seq 100); do grep -q -- '--arms baseline' "$T/docker.log" && break; sleep 0.1; done
kill -TERM "$pid"; wait "$pid"; rc=$?
check "still writes a results file, says so, exits 0" \
  bash -c "[ $rc = 0 ] && grep -q -- '--part evening=interrupted' '$T/out.json'"
check "stops its container; work dir and image are gone" \
  bash -c "grep -q '^rm -f encoder-bench-' '$T/docker.log' && [ ! -e '$T/appdata/encoder-bench-work' ] && grep -q '^rmi' '$T/docker.log'"

echo "== Plex token"
setup
ENCODER_BENCH_PLEX_TOKEN=s3cret evening --max-minutes 60 > "$T/log" 2>&1
check "token is passed by name, never on a command line" \
  bash -c "grep -q -- '-e ENCODER_BENCH_PLEX_TOKEN -e ENCODER_BENCH_PLEX_URL' '$T/docker.log' && ! grep -q s3cret '$T/docker.log' '$T/log'"

setup
mkdir -p "$T/plex"; echo '<Preferences PlexOnlineToken="s3cret" />' > "$T/plex/p.xml"
PLEX_PREFS="$T/plex/p.xml" evening --max-minutes 60 > "$T/log" 2>&1
check "token is found in Plex's own settings, and still never shown" \
  bash -c "grep -q -- '-e ENCODER_BENCH_PLEX_TOKEN' '$T/docker.log' && ! grep -rq s3cret '$T/docker.log' '$T/log' '$T/out.json'"
setup
evening --max-minutes 60 > "$T/log" 2>&1
check "says so when there is no token" grep -q "no Plex token" "$T/log"

echo "== --keep-state"
setup
evening --max-minutes 60 --keep-state > "$T/log" 2>&1
check "work dir and image are kept" \
  bash -c "[ -d '$T/appdata/encoder-bench-work' ] && ! grep -q '^rmi' '$T/docker.log'"
evening --max-minutes 60 --keep-state > "$T/log" 2>&1
check "second evening reuses the picked titles" \
  [ "$(grep -c pick-titles "$T/docker.log")" = 1 ]

echo "== own titles file"
setup; printf '/media/z.mkv\tdark\n' > "$T/mine.tsv"
evening --max-minutes 60 --titles "$T/mine.tsv" > "$T/log" 2>&1
check "no pick from the database, no sealed part" \
  bash -c "! grep -q pick-titles '$T/docker.log' && grep -q -- '--part sealed=skipped' '$T/out.json'"

echo "== --dry-run"
setup
evening --dry-run --max-minutes 120 > "$T/log" 2>&1; rc=$?
check "exits 0 and starts no container" \
  bash -c "[ $rc = 0 ] && ! grep -q '^run' '$T/docker.log' && ! grep -q '^rmi' '$T/docker.log'"
check "prints the commands it would run" \
  grep -q "dry-run: docker run --rm .* run --titles-file" "$T/log"
check "changes nothing" \
  bash -c "[ ! -e '$T/appdata/encoder-bench-work' ] && [ ! -e '$T/out.json' ]"

echo "== image missing"
setup; touch "$T/no-image"
evening --max-minutes 60 > "$T/log" 2>&1; rc=$?
check "clear error, exit 3, nothing run" \
  bash -c "[ $rc = 3 ] && grep -q 'is not on this machine' '$T/log' && ! grep -q '^run' '$T/docker.log'"

echo "== refusals"
setup
evening --max-minutes 1 --work-dir / > "$T/log" 2>&1; rc=$?
check "will not use / as the work dir" bash -c "[ $rc = 2 ] && ! grep -q '^run' '$T/docker.log'"
mkdir -p "$T/precious"; echo keep > "$T/precious/file"
evening --max-minutes 1 --work-dir "$T/precious" > "$T/log" 2>&1; rc=$?
check "will not use (and later delete) a folder it did not make" \
  bash -c "[ $rc = 2 ] && [ -s '$T/precious/file' ] && ! grep -q '^run' '$T/docker.log'"
evening --max-minutes 900 > "$T/log" 2>&1; rc=$?
check "a window over 8 h is refused" bash -c "[ $rc = 2 ] && ! grep -q '^run' '$T/docker.log'"
bash -s -- --appdata "$T/appdata" --results "$T/out.json" < "$SCRIPT" > "$T/log" 2>&1; rc=$?
check "library path is required when .env has none" \
  bash -c "[ $rc = 2 ] && grep -q 'library path unknown' '$T/log'"
echo "MEDIA_LIBRARY_HOST_PATH=\"$T/library\"" > "$T/appdata/.env"
bash -s -- --appdata "$T/appdata" --results "$T/out.json" --dry-run < "$SCRIPT" > "$T/log" 2>&1
check "library path is read from the deploy .env" grep -q -- "$T/library:/media:ro" "$T/log"

[ "$fail" = 0 ] && echo "all evening.sh checks passed"
exit "$fail"
