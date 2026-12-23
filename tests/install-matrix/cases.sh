# The machines. Each function changes what is special about it; the defaults are
# at the top of run_case in run.sh. "own" is the compose that shipped with that
# Docker, "none" is a Docker without the compose plugin.
# shellcheck shell=bash disable=SC2034

# ── whole systems, as near as a container gets ──
case_ubuntu() { what="Docker 29, dash, curl"; }
case_debian12() { what="Docker 27.5.1, dash, wget only"; engine=27.5.1; uargs=(-v /dev/null:/usr/bin/curl:ro); media=/home/kim/Films; }
case_synology72() {
  what="Synology DSM 7.2: Docker 24.0.2, compose 2.20.1, BusyBox"
  engine=24.0.2; compose=v2.20.1; land=busybox:1.36; media=/volume1/video; dir=/volume1/docker/emerald
}
case_synology72old() {
  what="Synology DSM 7.2.0: Docker 20.10.23, compose 2.5.1, BusyBox"
  engine=20.10.23; compose=v2.5.1; land=busybox:1.36; media=/volume1/video; dir=/volume1/docker/emerald
}
case_synology71() {
  what="Synology DSM 7.0/7.1: Docker 20.10.3, no compose plugin, BusyBox"
  engine=20.10.3; compose=none; land=busybox:1.36; media=/volume1/video; dir=/volume1/docker/emerald
}
case_docker1903() { what="Docker 19.03, no compose plugin"; engine=19.03; compose=none; }
case_synologyclosed() {
  what="Synology, shared folder closed to all but its owner (1026:100)"
  engine=24.0.2; compose=v2.20.1; land=busybox:1.36; media=/volume1/video; dir=/volume1/docker/emerald
  prep='chown -R 1026:100 "$M"; chmod -R go-rwx "$M"'
}
case_qnap() {
  what="QNAP: docker not on PATH, bash 3.2 as sh"
  engine=20.10.23; land=bash:3.2; shell="bash --posix"; media=/share/Multimedia; dir=/share/Container/emerald
  docker_at=/share/CACHEDEV1_DATA/.qpkg/container-station/bin/docker
}
case_unraid() {
  what="Unraid: Docker 27.5.1, no compose, bash as sh, share 99:100 0770"
  engine=27.5.1; compose=none; land=bash:5.2; shell="bash --posix"; media=/mnt/user/Media; dir=/mnt/user/appdata/emerald
  prep='chown -R 99:100 "$M"; chmod -R 0770 "$M"'
}
case_truenas() {
  what="TrueNAS: dataset owned by a group (3000:3000 0750)"
  engine=27.5.1; media=/mnt/pool/media; dir=/mnt/pool/apps/emerald
  prep='chown -R 3000:3000 "$M"; chmod -R 0750 "$M"'
}
case_raspberrypi() {
  what="Raspberry Pi OS: kernel without the memory and pids controllers"
  boot='umount /sys/fs/cgroup/memory /sys/fs/cgroup/pids'
  after=no_limits
}
case_macos() {
  what="macOS: BSD sed/grep/date, /Users"
  land=chimeralinux/chimera:latest; media="/Users/kim/My Movies"; uargs=(-v "$work/cli/wget:/usr/bin/wget:ro")
}
case_macosbash() { what="macOS: bash 3.2 in sh mode"; land=bash:3.2; shell="bash --posix"; media=/Users/kim/Movies; }
case_wsl() { what="Windows, WSL2: /mnt/c path"; media="/mnt/c/Users/Kim Lee/Videos"; dir=/mnt/c/emerald; }

# ── shells and tools ──
case_alpine() { what="Alpine ash"; land=alpine:3.20; }
case_bash() { what="bash as sh"; shell="bash --posix"; }
case_nofetch() { what="neither curl nor wget"; land=debian:bookworm; want="need curl or wget"; }
case_umask077() { what="umask 077"; um=077; }
case_umask000() { what="umask 000"; um=000; }
case_prompt() {
  what="no argument: asked on the terminal, first answer mistyped"
  tty=1; media="/srv/My Films"; input=$'/srv/Flims\n/srv/My\\ Films'
}

# ── who runs it ──
case_dockergroup() { what="not root, in the docker group"; as=group; }
case_sudo() { what="not root, docker only with sudo"; land=cimg/base:current; as=1001:1002; }
case_nopermission() {
  what="not root, no sudo, no docker group"; as=1000:1000; want="may not use Docker as this user"
}
case_nodaemon() { what="Docker installed but not running"; uenv=(DOCKER_HOST=unix:///nowhere.sock); want="not answering"; }

# ── media folders ──
case_spaces() { what="spaces, #, quotes, \$ and non-ASCII in the folder name"; media="/srv/Kim's \"Films\" \$HOME # 映画 é"; }
case_colon() { what="a colon in the folder name"; media="/srv/Films: Kim"; }
case_rootonly() { what="media closed: root:root 0700"; prep='chown -R 0:0 "$M"; chmod -R go-rwx "$M"'; }
case_someclosed() {
  what="folder open, the films inside 0600"; prep='chown -R 1000:1000 "$M"; find "$M" -type f -exec chmod 600 {} +'
}
case_missing() { what="folder misspelt"; prep='rm -rf "$M"'; want="there is no folder"; }
case_empty() { what="folder empty at first, a film arrives later"; prep='rm -rf "$M"/*'; after=:; empty=1; }

# ── things in the way ──
case_portbusy() { what="port 3001 used by another program"; prep='nohup nc -lk -p 3001 >/dev/null 2>&1 & sleep 0.3'; }
case_portasked() {
  what="the port asked for is used"; uenv=(EMERALD_PORT=3001)
  prep='nohup nc -lk -p 3001 >/dev/null 2>&1 & sleep 0.3'; want="port 3001 is used by another program"
}
case_secondrun() { what="run twice"; after=again; }
case_secondfolder() { what="run again from another folder"; after=elsewhere; }
case_offline() { what="no internet at all"; prep="$cut_off"; want="could not get"; }
case_offlineagain() { what="run again without internet"; after=again_offline; }
case_diskfull() { what="Docker's disk too small for the image"; dargs=(--tmpfs /var/lib/docker:size=300m); want="disk Docker uses is full"; }
case_folderfull() {
  what="the install folder's disk is full"; uargs=(--tmpfs /full:size=8k -w /full); want="could not (get|write)"
}

# Neither the registry nor the release server can be reached any more.
cut_off='for h in '"$p"'-reg '"$p"'-www; do ip route add blackhole "$(getent hosts $h | cut -d" " -f1)" 2>/dev/null || ip route add blackhole "$(nslookup $h 2>/dev/null | sed -n "s/^Address: *\([0-9.]*\)$/\1/p" | tail -n1)"; done'

# The machine really was one: Docker says it cannot limit, and the server has no limit.
no_limits() {
  machine 'docker info 2>&1' > "$log.info"; cat "$log.info" >> "$log"
  grep -qi 'no memory limit support' "$log.info"
}
again() {
  install "$log.2"; cat "$log.2" >> "$log"
  [[ $rc == 0 ]] && grep -q 'already has an owner' "$log.2" && play "$log.2" -
}
again_offline() { machine "$cut_off" && again && grep -q 'could not download the newest' "$log.2"; }
elsewhere() {
  machine 'mkdir -p "$D-2"'; dir="$dir-2"
  install "$log.2"; cat "$log.2" >> "$log"
  [[ $rc != 0 ]] && grep -q 'already has an Emerald server' "$log.2" && dir="${dir%-2}" && play "$log" -
}

all_cases=(ubuntu debian12 synology72 synology72old synology71 docker1903 synologyclosed qnap unraid truenas raspberrypi
  macos macosbash wsl alpine bash nofetch umask077 umask000 prompt dockergroup sudo nopermission nodaemon
  spaces colon rootonly someclosed missing empty portbusy portasked secondrun secondfolder offline
  offlineagain diskfull folderfull)
