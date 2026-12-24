#!/usr/bin/env bash
# Builds the plugins that tests/it/late.py loads into running servers: First.jar, Second.jar, Breaks.jar
# and Hangs.jar, each with a plugin.yml and the classes of src/.
#
# usage: build.sh <patched-paper-dir> <out-dir>
#   <patched-paper-dir> holds Paper's libraries/ and versions/ (`java -Dpaperclip.patchonly=true
#   -jar paper.jar` creates them); JAVA_HOME must be a JDK that can read them (25 for Paper 26).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
server=$(cd "$1" && pwd)
mkdir -p "$2"
out=$(cd "$2" && pwd)
jbin=${JAVA_HOME:?set JAVA_HOME to a JDK}/bin
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cp=$(find "$server/libraries" "$server/versions" -name '*.jar' | tr '\n' ':')
"$jbin/javac" --release 21 -nowarn -cp "$cp" -d "$work/classes" "$here/src/dev/propel/late/Late.java"

# plugin NAME [LINES]: NAME.jar, with LINES in its plugin.yml.
plugin() {
  {
    printf 'name: %s\nversion: "1"\nmain: dev.propel.late.Late$%s\napi-version: "1.21"\n' "$1" "$1"
    printf '%s\n' "${2:-}"
  } > "$work/classes/plugin.yml"
  "$jbin/jar" cf "$out/$1.jar" -C "$work/classes" .
}
plugin First 'load: STARTUP'
plugin Second 'depend: [First]
commands:
  second: {description: a command of its own, permission: second.use}
  help: {description: instead of the server'"'"'s}
permissions:
  second.use: {default: op}'
plugin Breaks
plugin Hangs
echo "built First, Second, Breaks and Hangs in $out"
