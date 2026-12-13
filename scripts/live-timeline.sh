#!/usr/bin/env bash
# Usage: scripts/live-timeline.sh [1h|90m|2026-12-13T00:00:00Z]
# UTC gateway requests, current IPTV worker events and anonymous summaries
# of exited launches. Raw log lines and credentials never leave the NAS.
set -euo pipefail

since="${1:-1h}"
nas="${NAS_USER:-root}@${NAS_HOST:-theemeraldexchange}"
gateway="${CONTAINER:-exchange-backend}"
iptv="${IPTV_CONTAINER:-exchange-iptv}"
# SSH passes its arguments to a remote shell. Pass only safe single words.
if [[ ! "$since" =~ ^[0-9][0-9A-Za-z.+:-]*$ || ! "$gateway" =~ ^[a-zA-Z0-9][a-zA-Z0-9_.-]*$ || ! "$iptv" =~ ^[a-zA-Z0-9][a-zA-Z0-9_.-]*$ ]]; then
  echo "Invalid time window or container name" >&2
  exit 2
fi
ssh "$nas" python3 -B - "$since" "$gateway" "$iptv" < "$(dirname "$0")/live_timeline.py"
