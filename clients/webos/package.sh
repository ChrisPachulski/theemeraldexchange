#!/bin/sh
# Package built web assets as an LG webOS TV app (.ipk).
#
#   clients/webos/package.sh [web-assets-dir] [out-dir]
#
# Defaults: dist-tv/ and clients/build/. Writes <id>_<version>_all.ipk.
#
# Two builders, same output layout:
#   ares    LG's own `ares-package` (@webos-tools/cli). Used when it is on
#           PATH, in clients/webos/node_modules/.bin, or named by ARES_PACKAGE.
#   direct  no LG tooling: the ar archive (debian-binary, control.tar.gz,
#           data.tar.gz) is assembled here with ar + tar.
# WEBOS_PACKAGER=ares|direct forces one; the default takes ares when present.
# The last line on stdout is the .ipk path; stderr says which builder ran.
#
# Env: WEBOS_APP_ID        application id (com.example.emerald.tv placeholder)
#      EMERALD_SERVER_URL  optional default server baked into the package
#      EMERALD_CLIENTS_BUILD_DIR  where staging and default output go (clients/build)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
assets=${1:-"$root/dist-tv"}
build=${EMERALD_CLIENTS_BUILD_DIR:-"$root/clients/build"}
outdir=${2:-"$build"}
app_id=${WEBOS_APP_ID:-com.example.emerald.tv}
packager=${WEBOS_PACKAGER:-auto}

# LG: lowercase letters, digits, minus and period; starts alphanumeric; the
# com.palm / com.webos / com.lge / com.palmdts prefixes are reserved.
if ! printf '%s' "$app_id" | grep -Eq '^[a-z0-9][a-z0-9.-]+$'; then
  echo "[webos] WEBOS_APP_ID \"$app_id\" is not a valid webOS app id" >&2
  exit 2
fi
case "$app_id" in
  com.palm.*|com.webos.*|com.lge.*|com.palmdts.*)
    echo "[webos] WEBOS_APP_ID uses a prefix reserved by LG" >&2; exit 2 ;;
esac

version=${EMERALD_APP_VERSION:-$(node -p "require('$root/package.json').version")}
stage="$build/stage/webos"

node "$here/../shared/stage.mjs" webos "$assets" "$stage" >/dev/null
cp "$here/icon.png" "$here/largeIcon.png" "$here/splash.png" "$stage/"
node -e '
  const fs = require("fs")
  const [src, dst, id, version] = process.argv.slice(1)
  const info = JSON.parse(fs.readFileSync(src, "utf8"))
  info.id = id
  info.version = version
  fs.writeFileSync(dst, JSON.stringify(info, null, 2) + "\n")
' "$here/appinfo.json" "$stage/appinfo.json" "$app_id" "$version"

mkdir -p "$outdir"
outdir=$(cd "$outdir" && pwd)
ipk="$outdir/${app_id}_${version}_all.ipk"
rm -f "$ipk"

ares=""
if [ "$packager" != direct ]; then
  if [ -n "${ARES_PACKAGE:-}" ] && [ -x "$ARES_PACKAGE" ]; then
    ares=$ARES_PACKAGE
  elif [ -x "$here/node_modules/.bin/ares-package" ]; then
    ares="$here/node_modules/.bin/ares-package"
  elif command -v ares-package >/dev/null 2>&1; then
    ares=$(command -v ares-package)
  fi
fi
if [ "$packager" = ares ] && [ -z "$ares" ]; then
  echo "[webos] WEBOS_PACKAGER=ares but ares-package was not found (npm i --prefix clients/webos @webos-tools/cli)" >&2
  exit 1
fi

if [ -n "$ares" ]; then
  # -n: do not minify. The bundle is already built, and the shim must stay ES5.
  "$ares" -n -o "$outdir" "$stage" >&2
  echo "[webos] built with ares-package ($ares)" >&2
else
  work="$build/stage/webos-ipk"
  rm -rf "$work"
  mkdir -p "$work/data/usr/palm/applications/$app_id" "$work/data/usr/palm/packages/$app_id" "$work/control"
  cp -R "$stage/." "$work/data/usr/palm/applications/$app_id/"
  printf '{\n  "id": "%s",\n  "version": "%s",\n  "app": "%s"\n}\n' "$app_id" "$version" "$app_id" \
    > "$work/data/usr/palm/packages/$app_id/packageinfo.json"
  size=$(find "$work/data" -type f -exec cat {} + | wc -c | tr -d ' ')
  cat > "$work/control/control" <<CONTROL
Package: $app_id
Version: $version
Section: misc
Priority: optional
Architecture: all
Installed-Size: $size
Maintainer: N/A <nobody@example.com>
Description: This is a webOS application.
webOS-Package-Format-Version: 2
webOS-Packager-Version: x.y.x
CONTROL
  printf '2.0\n' > "$work/debian-binary"
  (cd "$work/control" && tar --owner=0 --group=0 --numeric-owner -czf "$work/control.tar.gz" control)
  (cd "$work/data" && tar --owner=0 --group=0 --numeric-owner -czf "$work/data.tar.gz" usr)
  # Member order matters to the installer: debian-binary first.
  # Apple's ranlib discards non-object members. IPKs have no symbol table.
  (cd "$work" && ar -rcS "$ipk" debian-binary control.tar.gz data.tar.gz)
  if [ "$(ar -t "$ipk")" != "$(printf '%s\n' debian-binary control.tar.gz data.tar.gz)" ]; then
    echo "[webos] invalid archive member list in $ipk" >&2
    rm -f "$ipk"
    exit 1
  fi
  mkdir "$work/check"
  (cd "$work/check" && ar -x "$ipk")
  for member in debian-binary control.tar.gz data.tar.gz; do
    if ! cmp -s "$work/$member" "$work/check/$member"; then
      echo "[webos] invalid archive member $member in $ipk" >&2
      rm -f "$ipk"
      exit 1
    fi
  done
  echo "[webos] built directly with ar + tar (ares-package not found)" >&2
fi

if [ ! -f "$ipk" ]; then
  echo "[webos] expected $ipk was not produced" >&2
  exit 1
fi
echo "$ipk"
