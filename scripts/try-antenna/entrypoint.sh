#!/bin/bash
# The container's start: make the broadcasts in the volume once, then run.
set -euo pipefail
MAKE_BROADCASTS=/demo/make-broadcasts.sh /demo/broadcasts.sh /data/streams
exec node /demo/demo.mjs --container --data /data/run --bin /usr/local/bin --web /demo/web --streams /data/streams "$@"
