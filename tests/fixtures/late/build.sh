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
find "$here/src" -name '*.java' -exec "$jbin/javac" --release 21 -nowarn -cp "$cp" -d "$work/classes" {} +

# plugin NAME [LINES [FILE]]: NAME.jar, with LINES in its plugin.yml, and in FILE too if it is another kind
# of plugin as well. It has its own classes alone: whom a plugin's code asks for is read in them.
plugin() {
  local own="dev/propel/late/${1,,}" file
  rm -rf "$work/jar"
  mkdir -p "$work/jar/$own"
  cp "$work/classes/dev/propel/late/Late.class" "$work/jar/dev/propel/late/"
  cp "$work/classes/$own"/*.class "$work/jar/$own/"
  for file in plugin.yml ${3:-}; do
    printf 'name: %s\nversion: "1"\nmain: %s\napi-version: "1.21"\n%s\n' "$1" "${own//\//.}.$1" "${2:-}" \
      > "$work/jar/$file"
  done
  "$jbin/jar" cf "$out/$1.jar" -C "$work/jar" .
}
plugin First 'load: STARTUP' paper-plugin.yml
plugin Both '' paper-plugin.yml
plugin Second 'depend: [First]
commands:
  second: {description: a command of its own, permission: second.use}
  help: {description: instead of the server'"'"'s}
permissions:
  second.use: {default: op}'
plugin Mine 'softdepend: [LuckPerms]
commands:
  mine: {description: says which one it is}
permissions:
  mine.use: {default: op, children: {mine.look: true}}
  mine.look: {default: op}'
plugin Lists 'commands:
  lists: {description: writes down what is registered}'
plugin Leans 'commands:
  leans: {description: says that it runs}'
plugin Whispers 'commands:
  whispers: {description: says that it runs}'
plugin Later 'commands:
  later: {description: says what came}'
plugin Takes 'commands:
  brig: {description: another one}'
plugin Works 'commands:
  works: {description: says whether its work is done}'
plugin Borrows 'depend: [Lends]'
plugin Begs 'depend: [Lends]'
plugin Grabs 'depend: [Lends]'
for name in Lends Grafts Rids Quits Starts Plants Offers Drops Hunts Misses Breaks Halts Hangs Fills; do plugin "$name"; done
echo "built $(cd "$out" && echo *.jar) in $out"
