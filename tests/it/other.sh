# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-29: a server software that Propel doesn't know (tests/fixtures/realm). Sourced by run.sh.
#
# (a) It never logs `Done (`. The build goes by its answers to status pings, and says so once; a server of it
#     starts.
# (b) It answers no pings either: the build goes by the line that the recipe names.
#
# REALM is its jar. The recipes land under $IT/it29.

# `realm NAME READY OPTION…`: writes the recipe of snapshot NAME, ready by READY, with OPTIONs in realm.properties.
realm() {
  local name=$1 ready=$2 d=$IT/it29/$1
  shift 2
  mkdir -p "$d"
  cp "$REALM" "$d/realm.jar"
  printf '%s\n' "$@" > "$d/realm.properties"
  cat > "$d/propel.toml" << EOF
name = "$name"

[server]
type = "vanilla"
jar = "realm.jar"
eula = true

[[files]]
src = "realm.properties"
dest = "realm.properties"

[vm]
memory_mib = 1024

[snapshot]
ready = "$ready"
warmup_join = false
EOF
}

# `realm_build NAME SIGN`: builds it, which has to say once that it went by SIGN.
realm_build() {
  local b=$IT/it29-$1.json t0
  t0=$(mono_ms)
  sp --json build "$IT/it29/$1" > "$b" 2> "$b.err" || { cat "$b.err" >&2; die "IT-29 $1: build"; }
  # shellcheck disable=SC2016 # the log's own backticks
  [ "$(grep -cF 'this server logs no `Done (` line' "$b.err")" = 1 ] || { cat "$b.err" >&2; die "IT-29 $1: not told once by what it is up"; }
  grep -qF "$2" "$b.err" || { cat "$b.err" >&2; die "IT-29 $1: not by \"$2\""; }
  log "IT-29 $1: built in $(($(mono_ms) - t0)) ms by \"$2\""
}

cmd_it29() {
  local REALM=${1:?usage: run.sh it29 REALM_JAR} f=$IT/it29-server.json s
  daemon_flags
  trap 'sp kill --all > /dev/null 2>&1; true' EXIT
  realm it29-words slp
  realm_build it29-words 'it answered status pings for'
  spawn_into "$f" it29-words --name it29 || die "IT-29: spawn"
  sp exec "$(id_of "$f")" hello --expect 'Nobody here knows hello' --timeout 10s > /dev/null || die "IT-29: its console"
  kill_checked "$f"

  realm it29-mute 'log:The realm is open' status=off
  # shellcheck disable=SC2016 # the log's own backticks
  realm_build it29-mute 'it logged the line of `ready`'
  for s in it29-words it29-mute; do sp snapshots rm "$s" > /dev/null || die "IT-29: snapshots rm $s"; done
  trap - EXIT
}
