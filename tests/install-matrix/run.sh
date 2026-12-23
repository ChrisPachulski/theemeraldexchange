#!/usr/bin/env bash
# install-matrix — the shipped installer on machines unlike this one.
#
# Each case is a Docker-in-Docker "machine" (a real dockerd of a given version,
# with its own disk) and a "shell" container that holds the tools that system
# has: BusyBox, dash, bash 3.2, FreeBSD's sed/grep/date, with or without curl,
# sudo or a compose plugin. selfhost/install.sh is piped into the shell exactly
# as from curl, with the media folder as its only input. Then a client claims
# the server with the code the installer printed and asks for a film.
#
#   EMERALD_IMAGE=emerald:local tests/install-matrix/run.sh [case ...]
#
#   passed   the film's first 64 KiB came back after a real owner claim
#   refused  the installer stopped with the one sentence the case expects, on a
#            machine where nothing it does could work. Not counted as passed.
#   FAILED   anything else
#
# "seconds" runs from the install command to those bytes: fetching the bundle,
# pulling the image (from a registry on this machine, so NOT a download over a
# household's line), starting, claiming, scanning. A person's typing is not in
# it. Folders and Docker versions are those of real systems; their kernels,
# file systems, ACLs and CPUs are not: see README.md here.
#
# Env: EMERALD_IMAGE (required), IMX_JOBS (cases at once, default 1: more
# distorts the seconds), IMX_SELFHOST (another selfhost/ folder to test, e.g. an
# older installer), IMX_LOGS (keep each case's output there).
# Needs docker (privileged containers), python3, curl. About 30 s per case.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
image="${EMERALD_IMAGE:?set EMERALD_IMAGE to a one-container image}"
selfhost="${IMX_SELFHOST:-$repo/selfhost}"
p="imx-$$"
work="$(mktemp -d "${TMPDIR:-/tmp}/$p.XXXXXX")"
chmod 755 "$work"
logs="${IMX_LOGS:-$work/logs}"
mkdir -p "$logs" "$work/res" "$work/cli" "$work/www/releases/latest/download"
helper="docker/compose-bin:$(sed -n 's/.*docker\/compose-bin:\([^ ]*\).*/\1/p' "$repo/selfhost/install.sh" | head -n1)"

source "$here/cases.sh"
if (($#)); then names=("$@"); else names=("${all_cases[@]}"); fi

cleanup() {
  jobs -p | xargs -r kill 2>/dev/null || true
  docker ps -aq --filter "name=^$p-" | xargs -r docker rm -f -v >/dev/null 2>&1 || true
  docker volume ls -q --filter "name=^$p-" | xargs -r docker volume rm >/dev/null 2>&1 || true
  docker network rm "$p" >/dev/null 2>&1 || true
  docker rmi "localhost:${reg_port:-0}/emerald:test" "localhost:${reg_port:-0}/$helper" >/dev/null 2>&1 || true
  rm -rf "${work:?}"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ── what every case shares: a registry, the "release" to fetch, the films ──
echo "Preparing (registry, films, tools)" >&2
docker network create "$p" >/dev/null
docker run -d --name "$p-reg" --network "$p" -p 127.0.0.1::5000 registry:2 >/dev/null
reg_port="$(docker port "$p-reg" 5000/tcp | sed 's/.*://')"
for pair in "$image emerald:test" "$helper $helper"; do
  set -- $pair
  docker image inspect "$1" >/dev/null 2>&1 || docker pull -q "$1" >/dev/null
  docker tag "$1" "localhost:$reg_port/$2"
  docker push -q "localhost:$reg_port/$2" >/dev/null
done
docker create --name "$p-bb" busybox:1.36-musl >/dev/null
docker cp -q "$p-bb:/bin/busybox" "$work/cli/wget"
cp "$selfhost"/docker-compose*.yml "$selfhost/tailscale-serve.json" "$work/www/releases/latest/download/"
cp "$selfhost/.env.example" "$work/www/releases/latest/download/env.example"
docker run -d --name "$p-www" --network "$p" -v "$work/www:/www:ro" busybox:1.36 httpd -f -p 80 -h /www >/dev/null
# The one change to the installer: where the release is fetched from.
sed "s|^REPO_URL=.*|REPO_URL=http://$p-www|" "$selfhost/install.sh" > "$work/install.sh"
grep -q "http://$p-www" "$work/install.sh"
film="$work/media/Movies/Night Harbor (2019)"
mkdir -p "$film"; chmod 777 "$film"
docker run --rm --network none --name "$p-ff" -v "$film:/m" --entrypoint ffmpeg "$image" -v error \
  -f lavfi -i "testsrc2=size=640x360:rate=24:duration=12" -f lavfi -i "sine=duration=12" \
  -c:v libx264 -preset veryfast -pix_fmt yuv420p -c:a aac -movflags +faststart "/m/Night Harbor (2019).mp4"

# cli <engine> <compose>: a folder with that docker client and compose plugin.
cli() {
  local dir="$work/cli/$1-$2" id
  [[ -d "$dir" ]] && { echo "$dir"; return; }
  mkdir -p "$dir/bin" "$dir/plugins"
  id="$(docker create --name "$p-cli-$RANDOM" "docker:$1-dind")"
  docker cp -q "$id:/usr/local/bin/docker" "$dir/bin/docker"
  case "$2" in
    none) ;;
    own) docker cp -q "$id:/usr/local/libexec/docker/cli-plugins/docker-compose" "$dir/plugins/docker-compose" 2>/dev/null ||
           docker cp -q "$id:/usr/libexec/docker/cli-plugins/docker-compose" "$dir/plugins/docker-compose" ;;
    *) curl -fsSL -o "$dir/plugins/docker-compose" \
         "https://github.com/docker/compose/releases/download/$2/docker-compose-linux-$(uname -m)" ;;
  esac
  docker rm -v "$id" >/dev/null
  chmod -R a+rx "$dir"
  echo "$dir"
}

run_case() {
  local name="$1" m="$p-$1" log="$logs/$1.log" t0 t1 rc code port base top
  # The machine's defaults; the case changes what is special about it.
  local engine=29 compose=own land=buildpack-deps:bookworm-curl media=/srv/media dir="" as=root shell="sh"
  local what="" want=pass boot=: prep=: after=: dargs=() uargs=() uenv=() tty=0 input="" um=022 empty=0
  local docker_at=/usr/local/bin/docker
  "case_$name"
  top="/$(cut -d/ -f2 <<<"$media")"
  [[ -n "$dir" ]] || dir="$top/docker/emerald"
  local tools; tools="$(cli "$engine" "$compose")"
  docker volume create "$m-fs" >/dev/null; docker volume create "$m-run" >/dev/null
  docker run -d --privileged --name "$m" --hostname machine --network "$p" -v "$m-fs:$top" -v "$m-run:/var/run" \
    -v "$work/media:/films:ro" ${dargs[@]+"${dargs[@]}"} --entrypoint sh "docker:$engine-dind" -c "$boot"'
      rm -f /var/run/docker.pid
      exec dockerd-entrypoint.sh dockerd -H unix:///var/run/docker.sock --insecure-registry "$0:5000" --registry-mirror "http://$0:5000"' "$p-reg" >/dev/null
  machine() { docker exec -i -e M="$media" -e D="$dir" "$m" sh -euc "$1"; }
  shell() { # <script piped to the shell, or the command with tty=1>
    local flags=(--rm -i --name "$m-sh-$RANDOM" --network "container:$m" -v "$m-fs:$top" -v "$m-run:/var/run"
      -v "$tools/bin/docker:$docker_at:ro" -v "$tools/plugins:/usr/local/lib/docker/cli-plugins:ro" -v "$work/install.sh:/tmp/install.sh:ro" -w "$dir"
      -e EMERALD_IMAGE="$p-reg:5000/emerald:test")
    case "$as" in
      root) flags+=(--user 0:0) ;;
      group) flags+=(--user "1000:$(docker exec "$m" stat -c %g /var/run/docker.sock)" -e HOME=/tmp) ;;
      *) flags+=(--user "$as") ;;
    esac
    if [[ "$tty" == 1 ]]; then
      timeout 240 python3 "$here/typist.py" "$input" docker run -t "${flags[@]}" ${uargs[@]+"${uargs[@]}"} "$land" "$@"
    else
      timeout 240 docker run "${flags[@]}" ${uargs[@]+"${uargs[@]}"} "$land" "$@" < "$work/install.sh"
    fi
  }
  install() { # one run of the install command; its output goes to $1
    local cmd=(sh -c 'umask $0; exec "$@"' "$um" ${uenv[@]+env "${uenv[@]}"} $shell -s -- "$media")
    [[ "$tty" == 1 ]] && cmd=(sh -c "cat /tmp/install.sh | $shell")
    rc=0; shell "${cmd[@]}" > "$1" 2>&1 || rc=$?
  }
  play() { # <output of the installer> [-]: claim and play; sets t1
    port="$(sed -n 's|.*http://localhost:\([0-9]*\).*|\1|p' "$1" | head -n1)"
    code="${2:-$(tr -d '\r' < "$1" | sed -n 's/^    \([A-Z0-9-]*\)$/\1/p' | head -n1)}"
    base="http://$(docker inspect -f "{{(index .NetworkSettings.Networks \"$p\").IPAddress}}" "$m"):$port"
    t1="$(python3 "$here/client.py" "$base" "$code" "$work/res/$name.jar" 60 $([[ $empty == 0 ]] || echo --look-again) 2>> "$log")"
  }
  verdict() { printf '%s\t%s\t%s\t%s\t%s\n' "$name" "$1" "$2" "$3" "$what" > "$work/res/$name"; echo "  $name: $1 $2 $3" >&2; }

  local i=0
  until docker exec "$m" docker -H unix:///var/run/docker.sock version >/dev/null 2>&1; do
    ((i++ < 100)) || { docker logs "$m" > "$log" 2>&1; verdict FAILED - "dockerd did not start"; return; }
    sleep 0.3
  done
  machine 'mkdir -p "$D"; case "$M" in /*) mkdir -p "$M"; cp -r /films/. "$M/";; esac; chmod 777 "$D"'
  machine "$prep"

  t0="$(date +%s.%N)"
  install "$log"
  if [[ "$want" == pass ]]; then
    if [[ $rc != 0 ]]; then verdict FAILED - "installer: $(grep -v '^ *$' "$log" | tail -n1 | cut -c1-90)"
    elif [[ "$empty" == 1 ]] && ! { grep -q 'there are no films in' "$log" && machine 'cp -r /films/. "$M/"'; }; then
      verdict FAILED - "an empty folder was not mentioned"
    elif ! play "$log"; then verdict FAILED - "$(tail -n1 "$log" | cut -c1-90)"
    elif ! $after; then verdict FAILED - "afterwards: $(tail -n1 "$log" | cut -c1-90)"
    else verdict passed "$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", b - a }')" 0
    fi
  elif [[ $rc != 0 ]] && grep -qE "$want" "$log"; then verdict refused - "$(grep -E "$want" "$log" | head -n1 | cut -c1-90)"
  else verdict FAILED - "expected: $want (exit $rc)"
  fi
  { echo "--- server"; machine 'docker logs --tail 40 emerald 2>&1' || true; } >> "$log" 2>&1
  docker rm -f -v "$m" >/dev/null 2>&1
  docker volume rm "$m-fs" "$m-run" >/dev/null 2>&1 || true
}

for n in "${names[@]}"; do declare -F "case_$n" >/dev/null || { echo "no case $n" >&2; exit 2; }; done
# Fetch every image and tool first, so that no case waits for them.
for n in "${names[@]}"; do
  ( engine=29; compose=own; land=buildpack-deps:bookworm-curl; "case_$n"; echo "$engine $compose $land" )
done | sort -u | while read -r e c l; do
  for i in "docker:$e-dind" "$l"; do docker image inspect "$i" >/dev/null 2>&1 || docker pull -q "$i" >/dev/null; done
  cli "$e" "$c" >/dev/null
done
for n in "${names[@]}"; do
  while (($(jobs -rp | wc -l) >= ${IMX_JOBS:-1})); do wait -n || true; done
  run_case "$n" &
done
wait

echo
printf '%-18s %-8s %7s %6s  %s\n' case result seconds edits "machine / reason"
passed=0; refused=0; failed=0
for n in "${names[@]}"; do
  IFS=$'\t' read -r name verdict secs note what < "$work/res/$n" || { verdict=FAILED; secs=-; note="no result"; what=""; }
  if [[ "$verdict" == passed ]]; then passed=$((passed + 1)); printf '%-18s %-8s %7s %6s  %s\n' "$n" "$verdict" "$secs" "$note" "$what"
  else
    if [[ "$verdict" == refused ]]; then refused=$((refused + 1)); else failed=$((failed + 1)); fi
    printf '%-18s %-8s %7s %6s  %s\n%51s%s\n' "$n" "$verdict" - - "$what" "" "$note"
  fi
done
echo
echo "$passed passed, $refused refused as expected, $failed failed, of ${#names[@]}"
((failed == 0))
