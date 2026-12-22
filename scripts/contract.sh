#!/bin/sh
# The machine-checked API contract (contract/openapi.json).
#
#   scripts/contract.sh update   regenerate every committed contract file
#   scripts/contract.sh check    fail if any is stale or a route lacks an entry
#
# Order matters for `update`: the sidecar and auth parts first (the gateway's
# auth probes read them), then the gateway, then the assembly. `check` has no
# order. The service crates' tests walk their real routers, so a route added
# without a contract entry fails `check` in that crate.
set -eu
cd "$(dirname "$0")/.."
mode="${1:-check}"
sidecars="-p auth -p media-core -p iptv -p transcoder -p recommender"
case "$mode" in
  update)
    UPDATE_CONTRACT=1 cargo test $sidecars --lib contract
    UPDATE_CONTRACT=1 cargo test -p gateway --lib contract::
    cargo run -q -p api-contract --bin eex-contract >/dev/null
    node contract/tools/drift.mjs
    ;;
  check)
    cargo test $sidecars -p gateway --lib contract
    cargo test -p api-contract
    cargo run -q -p api-contract --bin eex-contract -- --check >/dev/null
    node contract/tools/drift.mjs --check
    ;;
  *)
    echo "usage: scripts/contract.sh update|check" >&2
    exit 2
    ;;
esac
echo "contract: $mode ok"
