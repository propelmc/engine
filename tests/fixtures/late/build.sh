#!/usr/bin/env bash
# Builds the plugins that late.py and layers.py in tests/it load into running servers: First.jar,
# Second.jar, Mine.jar, Leans.jar and so on (README.md), each with a plugin.yml and the classes of src/.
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
# A Paper plugin as well, the same one.
printf 'name: First\nversion: "1"\nmain: dev.propel.late.Late$First\napi-version: "1.21"\nload: STARTUP\n' \
  > "$work/classes/paper-plugin.yml"
plugin First 'load: STARTUP'
rm "$work/classes/paper-plugin.yml"
plugin Second 'depend: [First]
commands:
  second: {description: a command of its own, permission: second.use}
  help: {description: instead of the server'"'"'s}
permissions:
  second.use: {default: op}'
plugin Mine 'commands:
  mine: {description: says which one it is}'
plugin Leans 'commands:
  leans: {description: says that it runs}'
for name in Starts Plants Offers Breaks Halts Hangs; do plugin "$name"; done
echo "built $(cd "$out" && echo *.jar) in $out"
