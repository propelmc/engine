#!/usr/bin/env bash
# Builds PropelProbe.jar, the Gate A zero-cooperation probe plugin: SQLite-JNI on a connection
# opened at enable, a raw ServerSocket on :8123 (/state /bump /spark /mspt /bench /clock /rng /fonts
# /dns /tls), a 500 ms SES and a 500 ms java.util.Timer, and its own WatchService on plugins/LuckPerms.
#
# usage: build.sh <patched-paper-dir> <out.jar> [x86_64|aarch64]
#   <patched-paper-dir> holds Paper's libraries/ and versions/ (`java -Dpaperclip.patchonly=true
#   -jar paper.jar` creates them); JAVA_HOME must be a JDK 21+.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
server=$(cd "$1" && pwd)
out=$2
arch=${3:-$(uname -m)}
case "$arch" in arm64) arch=aarch64 ;; esac

SQLITE_VERSION=3.54.1.0
SQLITE_SHA256=f8dce420a6016278497f4f0560f65602b9db858de141b541cf91a4644ebe4639
SQLITE_URL="https://repo1.maven.org/maven2/org/xerial/sqlite-jdbc/$SQLITE_VERSION/sqlite-jdbc-$SQLITE_VERSION.jar"

jbin=${JAVA_HOME:?set JAVA_HOME to a JDK 21+}/bin
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

curl -fsSL --retry 10 --retry-all-errors --retry-max-time 600 -o "$work/sqlite-jdbc.jar" "$SQLITE_URL"
echo "$SQLITE_SHA256  $work/sqlite-jdbc.jar" | sha256sum -c --quiet - 2>/dev/null \
  || echo "$SQLITE_SHA256  $work/sqlite-jdbc.jar" | shasum -a 256 -c --quiet -

cp=$(find "$server/libraries" "$server/versions" -name '*.jar' | tr '\n' ':')
mkdir -p "$work/classes"
"$jbin/javac" --release 21 -nowarn -cp "$cp" -d "$work/classes" $(find "$here/src" -name '*.java')
cp "$here/src/plugin.yml" "$work/classes/"
(cd "$work/classes" && "$jbin/jar" xf "$work/sqlite-jdbc.jar" org META-INF/services META-INF/maven)
# Only the guest's native library: Linux (glibc) for the one architecture.
find "$work/classes/org/sqlite/native" -mindepth 1 -maxdepth 1 ! -name Linux -exec rm -rf {} +
find "$work/classes/org/sqlite/native/Linux" -mindepth 1 -maxdepth 1 ! -name "$arch" -exec rm -rf {} +
test -f "$work/classes/org/sqlite/native/Linux/$arch/libsqlitejdbc.so"
"$jbin/jar" cf "$out" -C "$work/classes" .
echo "built $out ($(wc -c < "$out") bytes, sqlite native Linux/$arch)"
