#!/bin/sh
# sim/run.sh --seed N | --seeds A..B [--jobs J] [--twice] | --replay N | --minimize N
here=$(cd "$(dirname "$0")" && pwd)
exec node "$here/sim.js" "$@"
