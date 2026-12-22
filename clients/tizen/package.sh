#!/bin/sh
# Package built web assets as an UNSIGNED Samsung Tizen TV widget (.wgt).
#
#   clients/tizen/package.sh [web-assets-dir] [out.wgt]
#
# Defaults: dist-tv/ and clients/build/emerald-tizen-unsigned.wgt.
# A .wgt is a zip with config.xml at its root. A TV only installs a signed
# one: see README.md in this directory for the certificate step.
#
# Env: TIZEN_REQUIRED_VERSION  platform floor written to config.xml (2.3)
#      TIZEN_PACKAGE_ID        10-character package id (EmrldExch0 placeholder)
#      EMERALD_SERVER_URL      optional default server baked into the package
#      EMERALD_CLIENTS_BUILD_DIR  where staging and default output go (clients/build)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
assets=${1:-"$root/dist-tv"}
build=${EMERALD_CLIENTS_BUILD_DIR:-"$root/clients/build"}
out=${2:-"$build/emerald-tizen-unsigned.wgt"}
required=${TIZEN_REQUIRED_VERSION:-2.3}
package_id=${TIZEN_PACKAGE_ID:-EmrldExch0}

case "$package_id" in
  *[!A-Za-z0-9]*) echo "[tizen] TIZEN_PACKAGE_ID must be alphanumeric" >&2; exit 2 ;;
esac
if [ "${#package_id}" -ne 10 ]; then
  echo "[tizen] TIZEN_PACKAGE_ID must be exactly 10 characters" >&2
  exit 2
fi

version=${EMERALD_APP_VERSION:-$(node -p "require('$root/package.json').version")}
stage="$build/stage/tizen"

node "$here/../shared/stage.mjs" tizen "$assets" "$stage" >/dev/null
sed -e "s/@VERSION@/$version/" -e "s/@REQUIRED_VERSION@/$required/" \
    -e "s/@PACKAGE_ID@/$package_id/g" "$here/config.xml" > "$stage/config.xml"
cp "$here/icon.png" "$stage/icon.png"

mkdir -p "$(dirname "$out")"
out_abs=$(cd "$(dirname "$out")" && pwd)/$(basename "$out")
rm -f "$out_abs"
if command -v zip >/dev/null 2>&1; then
  (cd "$stage" && zip -r -X -q "$out_abs" .)
else
  python3 - "$stage" "$out_abs" <<'PY'
import os, sys, zipfile
src, dst = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED) as z:
    for base, _dirs, files in os.walk(src):
        for f in sorted(files):
            p = os.path.join(base, f)
            z.write(p, os.path.relpath(p, src))
PY
fi
echo "$out_abs"
