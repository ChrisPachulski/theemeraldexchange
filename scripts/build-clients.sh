#!/bin/sh
# Build every TV, phone and Cast client artifact that can be built on this machine.
#
#   scripts/build-clients.sh [web-assets-dir]      (default: dist-tv)
#
# <web-assets-dir> is a static web bundle with an index.html: the output of
# `npm run build:tv`, or of `npm run build` (dist/) for a smoke test.
# One line per platform:
#
#   PASS  <platform>  <artifact>  <bytes> bytes  [note]
#   SKIP  <platform>  <reason>      a prerequisite is not on this machine
#   FAIL  <platform>  <reason>      it should have built and did not
#
# Exit code 1 when any platform FAILed. Everything lands in clients/build/.
# The checks that load the results in a browser: clients/test/verify-packages.mjs.
#
# Env (all optional): EMERALD_SERVER_URL, TIZEN_REQUIRED_VERSION,
#   TIZEN_PACKAGE_ID, WEBOS_APP_ID, WEBOS_PACKAGER, ANDROID_HOME /
#   ANDROID_SDK_ROOT, ANDROID_APPLICATION_ID, ANDROID_PHONE_APPLICATION_ID,
#   GRADLE (path to gradle),
#   EMERALD_CLIENTS_BUILD_DIR (output directory, default clients/build).
set -u

root=$(cd "$(dirname "$0")/.." && pwd)
assets=${1:-"$root/dist-tv"}
build=${EMERALD_CLIENTS_BUILD_DIR:-"$root/clients/build"}
export EMERALD_CLIENTS_BUILD_DIR="$build"
logs="$build/logs"
failed=0

size() { wc -c < "$1" | tr -d ' '; }
pass() { printf 'PASS  %-10s %s  %s bytes%s\n' "$1" "$2" "$(size "$2")" "${3:+  [$3]}"; }
skip() { printf 'SKIP  %-10s %s\n' "$1" "$2"; }
fail() {
  printf 'FAIL  %-10s %s\n' "$1" "$2"; failed=1
  [ ! -s "$logs/$1.log" ] || tail -n 30 "$logs/$1.log" >&2
}

if [ ! -f "$assets/index.html" ]; then
  echo "build-clients: $assets has no index.html (build the web client first, or pass its output directory)" >&2
  exit 2
fi
assets=$(cd "$assets" && pwd)
mkdir -p "$logs"

# --- Samsung Tizen -----------------------------------------------------------
if out=$("$root/clients/tizen/package.sh" "$assets" "$build/emerald-tizen-unsigned.wgt" 2>"$logs/tizen.log"); then
  pass tizen "$out" "unsigned: needs a Samsung certificate to install"
else
  fail tizen "packaging failed, see $logs/tizen.log"
fi

# --- LG webOS ----------------------------------------------------------------
if out=$("$root/clients/webos/package.sh" "$assets" "$build" 2>"$logs/webos.log"); then
  ipk=$(printf '%s\n' "$out" | tail -n 1)
  how=$(grep -o 'built .*' "$logs/webos.log" | tail -n 1)
  pass webos "$ipk" "$how"
else
  fail webos "packaging failed, see $logs/webos.log"
fi

# --- Android TV / Fire TV ----------------------------------------------------
android_sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
gradle_bin=${GRADLE:-}
if [ -z "$gradle_bin" ]; then
  # An installed Gradle 8.13+ (what AGP 8.13 needs) saves the wrapper's
  # download; any other version, or none, goes through the pinned wrapper.
  for candidate in "$(command -v gradle 2>/dev/null || true)" /opt/gradle/bin/gradle; do
    if [ -n "$candidate" ] && [ -x "$candidate" ] \
       && "$candidate" --version 2>/dev/null | grep -Eq '^Gradle 8\.(1[3-9]|[2-9][0-9])'; then
      gradle_bin=$candidate
      break
    fi
  done
  if [ -z "$gradle_bin" ] && [ -f "$root/clients/androidtv/gradle/wrapper/gradle-wrapper.jar" ]; then
    gradle_bin="$root/clients/androidtv/gradlew"
  fi
fi
if [ -z "$android_sdk" ] || [ ! -d "$android_sdk/platforms" ]; then
  skip androidtv "no Android SDK (set ANDROID_HOME; see clients/androidtv/README.md). Not compiled."
elif [ -z "$gradle_bin" ]; then
  skip androidtv "no Gradle found (set GRADLE). Not compiled."
else
  web="$root/clients/androidtv/app/src/main/assets/web"
  # Gradle updates an existing APK in place and leaves the old files' space in it.
  rm -f "$root/clients/androidtv/app/build/outputs/apk/debug/app-debug.apk"
  if node "$root/clients/shared/stage.mjs" androidtv "$assets" "$web" >/dev/null 2>"$logs/androidtv.log" \
     && (cd "$root/clients/androidtv" && ANDROID_HOME="$android_sdk" "$gradle_bin" --no-daemon -q \
           ${ANDROID_APPLICATION_ID:+-PemeraldApplicationId="$ANDROID_APPLICATION_ID"} \
           ${EMERALD_SERVER_URL:+-PemeraldServerUrl="$EMERALD_SERVER_URL"} \
           :app:assembleDebug) >>"$logs/androidtv.log" 2>&1; then
    apk="$root/clients/androidtv/app/build/outputs/apk/debug/app-debug.apk"
    if [ -f "$apk" ]; then
      cp "$apk" "$build/emerald-androidtv-debug.apk"
      pass androidtv "$build/emerald-androidtv-debug.apk" "debug-signed"
    else
      fail androidtv "Gradle succeeded but $apk is missing"
    fi
  else
    fail androidtv "Gradle build failed, see $logs/androidtv.log"
  fi
fi

# --- Android phone (native, no web assets) ------------------------------------
if [ -z "$android_sdk" ] || [ ! -d "$android_sdk/platforms" ]; then
  skip android "no Android SDK (set ANDROID_HOME; see clients/android/README.md). Not compiled."
elif [ -z "$gradle_bin" ]; then
  skip android "no Gradle found (set GRADLE). Not compiled."
elif (cd "$root/clients/android" && ANDROID_HOME="$android_sdk" "$gradle_bin" --no-daemon --max-workers=2 -q \
       ${ANDROID_PHONE_APPLICATION_ID:+-PemeraldPhoneApplicationId="$ANDROID_PHONE_APPLICATION_ID"} \
       :app:assembleDebug) >"$logs/android.log" 2>&1 \
     && cp "$root/clients/android/app/build/outputs/apk/debug/app-debug.apk" "$build/emerald-android-debug.apk"; then
  pass android "$build/emerald-android-debug.apk" "phone, debug-signed"
else
  fail android "Gradle build failed, see $logs/android.log"
fi

# --- Chromecast receiver -----------------------------------------------------
# Static files; "building" is collecting them into one directory to host.
cast="$build/chromecast-receiver"
rm -rf "$cast"
if mkdir -p "$cast" && cp "$root/clients/chromecast/receiver/index.html" "$root/clients/chromecast/receiver/receiver.js" \
     "$root/clients/chromecast/receiver/receiver-core.js" "$root/clients/chromecast/receiver/logo.png" "$cast/" 2>"$logs/chromecast.log"; then
  (cd "$cast" && tar -czf "$build/emerald-chromecast-receiver.tar.gz" .)
  pass chromecast "$build/emerald-chromecast-receiver.tar.gz" "host over https, then register the URL with Google"
else
  fail chromecast "could not collect the receiver files, see $logs/chromecast.log"
fi

exit $failed
