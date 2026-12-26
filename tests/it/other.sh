# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-29: a server software that Propel doesn't know (tests/fixtures/realm). Sourced by run.sh.
#
# (a) It never logs `Done (`. The build goes by its answers to status pings, and says so once; a server of it
#     starts.
# (b) It answers no pings either: the build goes by the line that the recipe names.
# (c) A world of it: it never says `Saved the game`. It sleeps, and what it was given is on the volume.
# (d) It can't save any more: neither a sleep nor a stop calls the world saved, and it goes on running.
#
# And a player on it when it is reset: it knows no `transfer`, so they are cut off, and the answer says so.
#
# And for IT-14, `without_flush_plugin`: Paper without Propel's flush plugin.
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

# `visitor ADDR`: a player's connection: a login (Minecraft 26.3, by the name of Visitor), held until it is closed.
visitor() {
  python3 - "$1" << 'EOF'
import socket, sys
host, port = sys.argv[1].rsplit(":", 1)
text = lambda s: bytes([len(s)]) + s.encode()
frame = lambda b: bytes([len(b)]) + b
s = socket.create_connection((host, int(port)), 10)
s.sendall(frame(b"\0\x89\x06" + text(host) + int(port).to_bytes(2, "big") + b"\2") + frame(b"\0" + text("Visitor") + bytes(16)))
n = 0
while b := s.recv(65536):
    n += len(b)
    if n >= 32 << 10:
        print("in", flush=True)
EOF
}

realm_visitor() {
  local f=$IT/it29-visited.json r=$IT/it29-reset.json out=$IT/it29-visitor.client
  spawn_into "$f" it29-words --name it29-visited || die "IT-29 reset: spawn"
  visitor "$(game_host "$f")" > "$out" &
  # shellcheck disable=SC2016 # the inner shell's own $1
  timeout 10 sh -c 'until grep -q in "$1"; do sleep 0.1; done' _ "$out" || die "IT-29 reset: the player didn't get in"
  sp --json reset "$(id_of "$f")" > "$r" || die "IT-29 reset: reset"
  jq -e '.state == "ready" and (.transferred // 0) == 0 and .cut_off.players == 1 and (.cut_off.why | contains("which this server may not know"))' "$r" > /dev/null \
    || { jq . "$r" >&2; die "IT-29 reset: not told that a player was cut off"; }
  log "IT-29 reset: reset in $(jq .timings_ms.api_to_ready "$r") ms, 1 player cut off: $(jq -r .cut_off.why "$r")"
  wait
  kill_checked "$r"
}

# `told ID LINE WORDS`: the server's answer to LINE on its console has WORDS.
told() { sp exec "$1" "$2" --expect "$3" --timeout 10s > /dev/null || die "$1: \"$2\" isn't answered with \"$3\""; }

# `cold_from_disk FILE ID SNAPSHOT`: wakes ID without its saved memory, into FILE: it has what is on the volume.
cold_from_disk() {
  sp snapshots rm --force "$3" > /dev/null || die "$2: snapshots rm $3"
  wake_into "$1" "$2"
  woke_cold "$1" || { jq . "$1" >&2; die "$2: not cold-booted from its volume"; }
}

realm_world() {
  local f=$IT/it29-world.json h=$IT/it29-h.json id t0
  spawn_into "$f" it29-words --name it29-world --volume it29-world || die "IT-29 (c): spawn --volume"
  id=$(id_of "$f")
  told "$id" "name Harbour" "So be it"
  hibernate_into "$h" "$id"
  daemon_said "$id" "the server never said \`Saved the game\`; saved by \`save-all flush\`"
  log "IT-29 (c): asleep in $(jq .timings_ms.hibernate "$h") ms (flush $(jq .timings_ms.flush "$h"))"
  cold_from_disk "$f" "$id" "$(jq -r .snapshot "$h")"
  told "$id" who "This is Harbour"

  told "$id" "name Island" "So be it"
  told "$id" "lose the pen" "It is gone"
  t0=$(mono_ms)
  refused_code "IT-29 (d) hibernate" 9 flush_failed "$IT/it29-hibernate" sudo "$P" --json hibernate "$id"
  told "$id" who "This is Island"
  refused_code "IT-29 (d) kill" 9 flush_failed "$IT/it29-kill" sudo "$P" --json kill "$id"
  told "$id" who "This is Island"
  log "IT-29 (d): two refusals in $(($(mono_ms) - t0)) ms, and it runs on"
  sp kill --force "$id" > /dev/null || die "IT-29 (d): kill --force"
  sp volumes rm it29-world > /dev/null || die "IT-29: volumes rm"
}

# `daemon_said ID WORDS`: the daemon's log has WORDS about ID.
daemon_said() {
  sudo journalctl -u propel.service --no-pager | grep -F "$1" | grep -qF "$2" || die "$1: the daemon's log doesn't say \"$2\""
}

# `without_flush_plugin FILE ID`: IT-14's live server ID (its API object in FILE) sleeps without the flush
# plugin's command. A block set just before is on the volume.
without_flush_plugin() {
  local f=$1 id=$2 h=$IT/it14-noflush.json at="3 100 3"
  sp exec "$id" "forceload add 0 0" --expect "to be force loaded" --timeout 20s > /dev/null || die "IT-14: forceload"
  told "$id" "setblock $at minecraft:diamond_block" "Changed the block"
  probe "$f" /noflush | jq -e .gone > /dev/null || die "IT-14: the flush plugin's command is still there"
  hibernate_into "$h" "$id"
  daemon_said "$id" "the flush plugin isn't there (the server doesn't know \`propel:flush\`); saved by \`save-all flush\`"
  log "IT-14: asleep without the flush plugin in $(jq .timings_ms.hibernate "$h") ms (flush $(jq .timings_ms.flush "$h"))"
  cold_from_disk "$f" "$id" "$(jq -r .snapshot "$h")"
  sp exec "$id" "execute if block $at minecraft:diamond_block run list" --expect "players online" --timeout 20s > /dev/null \
    || die "IT-14: the block isn't on the volume"
}

cmd_it29() {
  local REALM=${1:?usage: run.sh it29 REALM_JAR} f=$IT/it29-server.json s
  daemon_flags
  trap 'sp kill --all --force > /dev/null 2>&1; sp volumes rm --force it29-world > /dev/null 2>&1; true' EXIT
  realm it29-words slp
  realm_build it29-words 'it answered status pings for'
  spawn_into "$f" it29-words --name it29 || die "IT-29: spawn"
  sp exec "$(id_of "$f")" hello --expect 'Nobody here knows hello' --timeout 10s > /dev/null || die "IT-29: its console"
  kill_checked "$f"
  realm_visitor
  realm_world

  realm it29-mute 'log:The realm is open' status=off
  # shellcheck disable=SC2016 # the log's own backticks
  realm_build it29-mute 'it logged the line of `ready`'
  for s in it29-words it29-mute; do sp snapshots rm "$s" > /dev/null || die "IT-29: snapshots rm $s"; done
  trap - EXIT
}
