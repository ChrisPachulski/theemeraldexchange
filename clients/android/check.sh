#!/bin/sh
# The phone app's checks, one at a time or all of them.
#
#   clients/android/check.sh core         unit tests, vectors, playback lifecycle (JVM)
#   clients/android/check.sh conformance  what the client sends, held against contract/openapi.json
#   clients/android/check.sh gateway      the same client against a real eex-gateway
#                                         (EEX_GATEWAY_BIN, default target/debug/eex-gateway)
#   clients/android/check.sh ui           UI journeys + real ExoPlayer, Robolectric; writes screenshots/
#   clients/android/check.sh apk          debug APK, lint, permissions and SDK levels
#   clients/android/check.sh all          everything but gateway
#
# Needs: a JDK 17+, ANDROID_HOME (platform 35, build-tools 35), and for
# conformance and gateway the repository's `npm ci`. GRADLE overrides the
# gradle to run (default: the wrapper); GRADLE_ARGS is added to every call.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
gradle=${GRADLE:-"$here/gradlew"}
g() { (cd "$here" && "$gradle" --max-workers=2 --console=plain -q ${GRADLE_ARGS:-} "$@"); }
sdk() { : "${ANDROID_HOME:?set ANDROID_HOME to an Android SDK with platform 35}"; }

# Totals from the JUnit files, so a pass says how many tests it was.
totals() {
  cat "$1"/*.xml | sed -n 's/.*<testsuite .*tests="\([0-9]*\)" skipped="\([0-9]*\)" failures="\([0-9]*\)" errors="\([0-9]*\)".*/\1 \2 \3 \4/p' |
    awk -v n="$2" '{t+=$1; s+=$2; f+=$3+$4} END {printf "%s: %d tests, %d failed, %d skipped\n", n, t, f, s}'
}
# npx finds tsx in this checkout or, from a worktree, in the one above it.
tsx() { (cd "$root" && npx --no-install tsx "$@"); }

core() {
  rm -rf "$here/core/build/test-results/test"
  g :core:test
  totals "$here/core/build/test-results/test" core
  grep -h -o 'vectors: .*' "$here"/core/build/test-results/test/*.xml
}
conformance() {
  [ -f "$here/core/build/conformance/android-phone.jsonl" ] || g :core:test
  tsx contract/tools/conformance.ts client "$here/core/build/conformance/android-phone.jsonl" android-phone
}
gateway() { EMERALD_GRADLE="$gradle ${GRADLE_ARGS:-}" tsx clients/android/gateway-check.ts; }
ui() {
  sdk
  rm -rf "$here/app/build/test-results/testDebugUnitTest"
  g :app:testDebugUnitTest
  totals "$here/app/build/test-results/testDebugUnitTest" "ui (Robolectric, not a device)"
}
apk() {
  sdk
  g :app:assembleDebug :app:lintDebug
  out="$here/app/build/outputs/apk/debug/app-debug.apk"
  echo "$out $(wc -c < "$out" | tr -d ' ') bytes"
  tail -n 1 "$here/app/build/reports/lint-results-debug.txt"
  "$(ls -d "$ANDROID_HOME"/build-tools/*/ | tail -n 1)aapt2" dump badging "$out" | grep -E "^package|^sdkVersion|^minSdk|^targetSdk|^uses-permission|^launchable"
}

case ${1:-all} in
  core|conformance|gateway|ui|apk) "$1" ;;
  all) core; conformance; ui; apk ;;
  *) sed -n '2,17p' "$0"; exit 2 ;;
esac
