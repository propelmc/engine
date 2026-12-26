#!/usr/bin/env bash
# Builds the plugin that uses.py in tests/it loads into servers with real plugins: Uses.jar (README.md).
#
# usage: build.sh <patched-paper-dir> <out-dir>
#   <patched-paper-dir> as for ../late/build.sh. JAVA_HOME must be a JDK of version 25 or newer.
#
# It compiles against the plugins themselves, which it downloads from Modrinth, checks, and removes again: nothing of
# theirs is in the jar or in this repository.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
server=$(cd "$1" && pwd)
mkdir -p "$2"
out=$(cd "$2" && pwd)
jbin=${JAVA_HOME:?set JAVA_HOME to a JDK}/bin
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir "$work/plugins"
# The versions of uses.py. LuckPerms is MIT, WorldEdit GPL-3.0, VaultUnlocked LGPL-3.0.
while read -r sha256 path; do
  curl -fsSL --retry 5 --retry-all-errors -o "$work/plugins/${path##*/}" "https://cdn.modrinth.com/data/$path"
  echo "$sha256  $work/plugins/${path##*/}" | sha256sum -c --quiet -
done << 'EOF'
f559bad1effa0eaa00f44191d13512dcce962f271186043ed7ee1c10f39f36cf Vebnzrzj/versions/kDV5uNjT/LuckPerms-Bukkit-5.5.95.jar
e0ce67d870ad1fef8a40dd9d7926360caf3bb44722438545d6b20b55f82a0c91 1u6JkXh5/versions/YFnqiUlL/worldedit-bukkit-7.4.6.jar
df0c0199554bdc93d76aa957ae037f62c0f57584db205f81f0050b6f7b15961d ayRaM8J7/versions/PekMzpZA/VaultUnlocked-2.21.1.jar
EOF

cp=$(find "$server/libraries" "$server/versions" "$work/plugins" -name '*.jar' | tr '\n' ':')
find "$here/src" -name '*.java' -exec "$jbin/javac" --release 21 -nowarn -cp "$cp" -d "$work/classes" {} +
cat > "$work/classes/plugin.yml" << 'EOF'
name: Uses
version: "1"
main: dev.propel.uses.Uses
api-version: "1.21"
depend: [LuckPerms, Vault, WorldEdit]
softdepend: [Essentials]
commands:
  uses: {description: uses another plugin and says what came of it}
EOF
"$jbin/jar" cf "$out/Uses.jar" -C "$work/classes" .
echo "built Uses.jar in $out"
