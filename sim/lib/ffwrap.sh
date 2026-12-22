#!/bin/sh
# Fault wrapper in front of the REAL ffmpeg. The service is pointed here through
# its own ffmpeg-binary env var. Every mode ends in `exec` of the real binary
# (or never reaches it, for die/hang), so media is always produced by real ffmpeg.
# Control: $SIM_FF_CTL/mode holds one line: ok | slow:<secs> | die | hang | dieafter:<secs>
real="${SIM_REAL_FFMPEG:-/usr/bin/ffmpeg}"
mode=ok
[ -n "$SIM_FF_CTL" ] && [ -r "$SIM_FF_CTL/mode" ] && mode=$(cat "$SIM_FF_CTL/mode" 2>/dev/null)
[ -n "$SIM_FF_CTL" ] && echo "$$ $mode" >> "$SIM_FF_CTL/spawns" 2>/dev/null
case "$mode" in
  slow:*) sleep "${mode#slow:}" ;;
  die) echo "sim-ffwrap: injected immediate death" >&2; exit 1 ;;
  hang) exec sleep 3600 ;;
  dieafter:*) ( sleep "${mode#dieafter:}"; kill -9 $$ 2>/dev/null ) >/dev/null 2>&1 & ;;
esac
exec "$real" "$@"
