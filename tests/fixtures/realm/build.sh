#!/usr/bin/env bash
# Builds realm.jar, the server software that Propel doesn't know (Realm.java), for tests/it/other.sh.
#
# usage: build.sh <out.jar>    JAVA_HOME must be a JDK of at least 21.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
jbin=${JAVA_HOME:?set JAVA_HOME to a JDK}/bin
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
"$jbin/javac" --release 21 -d "$work" "$here/Realm.java"
"$jbin/jar" --create --file "$1" --main-class Realm -C "$work" .
echo "built $1"
