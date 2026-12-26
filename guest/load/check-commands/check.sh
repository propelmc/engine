#!/usr/bin/env bash
# Checks what `Commands` says of a server's commands (CommandsCheck.java), with Paper's own classes and no server: a
# few seconds, where tests/it needs a server for each case.
#
# usage: check.sh <patched-paper-dir>
#   <patched-paper-dir> holds Paper's libraries/ and versions/ (`java -Dpaperclip.patchonly=true
#   -jar paper.jar` creates them); JAVA_HOME must be a JDK that can run them (25 for Paper 26).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
server=$(cd "$1" && pwd)
jbin=${JAVA_HOME:?set JAVA_HOME to a JDK}/bin
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The server's own jar first: it has another Brigadier than the one in libraries/.
cp=$(find "$server/versions" -name '*.jar' | tr '\n' ':')$(find "$server/libraries" -name '*.jar' | tr '\n' ':')
src=$here/../src/dev/propel/load
# Each plugin has this one of its own, so it isn't on the class path.
"$jbin/javac" -XDsuppressNotes -Xlint:none -cp "$cp" -d "$work/plugin" "$here/OfAPlugin.java"
"$jbin/javac" -XDsuppressNotes -Xlint:none -cp "$cp" -d "$work/check" "$src/Commands.java" "$src/Answer.java" \
  "$here/Internals.java" "$here/CommandsCheck.java"
# Paper's log goes where it runs.
cd "$work"
"$jbin/java" -Xmx512m --enable-native-access=ALL-UNNAMED -cp "$work/check:$cp" dev.propel.load.CommandsCheck "$work/plugin/"
