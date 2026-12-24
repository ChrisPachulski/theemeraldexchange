#!/bin/sh
# Compile and run the SDK-free part of the Android host with the JDK alone.
# Covers ServerUrl (address validation); everything that imports android.*
# needs the Android SDK and is only compiled by Gradle.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
javac -Xlint:all -Werror -d "$out" \
  "$here/app/src/main/java/exchange/emerald/tv/ServerUrl.java" \
  "$here/app/src/test/java/exchange/emerald/tv/ServerUrlCheck.java"
java -cp "$out" exchange.emerald.tv.ServerUrlCheck
