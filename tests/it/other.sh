# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-29: a server software that Propel doesn't know (tests/fixtures/realm). Sourced by run.sh.
#
# (a) It never logs `Done (`. The build goes by its answers to status pings, and says so once; a server of it
#     starts.
# (b) It answers no pings either: the build goes by the line that the recipe names, and so does a world's start;
#     a restore, by its open port. It isn't put to sleep, as nobody can count its players.
# (c) A world of it: it never says `Saved the game`. It sleeps, and what it was given is on the volume.
# (d) It can't save any more: neither a sleep nor a stop calls the world saved, and it goes on running.
#
# And a player on it when it is reset: it knows no `transfer`, so they are cut off, and the answer says so.
#
# And for IT-14, `without_flush_plugin`: Paper without Propel's flush plugin; `full_volume`: with no room left on its volume.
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

# `fill_volume ID FILE`: leaves no room on the volume of ID. All but the last few MiB takes none on the runner. No more
# than fits is taken at once: the file needs blocks of its own.
fill_volume() {
  # shellcheck disable=SC2016 # the guest's shell expands it
  sp exec "$1" --shell -- sh -c 'cd /srv/server || exit 1
    free() { df -k --output=avail . | tail -n 1; }
    n=$(free)
    until fallocate -l "${n}K" filler; do n=$((n - 2048)); [ "$n" -gt 0 ] || break; done
    dd if=/dev/zero of=filler2 bs=64k; dd if=/dev/zero of=filler3 bs=4k
    [ "$(free)" -lt 1024 ]' > "$2.fill" 2>&1 || { cat "$2.fill" >&2; die "IT-14: the volume can't be filled"; }
}

# `full_volume FILE ID`: IT-14's live server ID (in FILE), its volume full. Neither a sleep nor a stop calls its
# world saved, though the flush plugin does. Nor does one with room again: Paper doesn't write a scoreboard or a command
# storage again that it failed to write.
#
# Full for a moment before that, with nothing to write, costs nothing: refused, and with room again it sleeps.
full_volume() {
  local id=$2 vol e=$IT/it14-full name what n
  name=$(jq -r '.name // .id' "$1")
  vol=$(jq -r .volume_name "$1")
  # shellcheck disable=SC2016 # the guest's shell expands it
  sp exec "$id" --shell -- sh -c 'grep "Max open files" "/proc/$(pidof java)/limits"' | grep -qE ' 65536 +65536 ' || die "IT-14: the server's open files"
  fill_volume "$id" "$e"
  refused_code "IT-14 full before a save" 9 flush_failed "$e" sudo "$P" --json hibernate "$id"
  jq -r .error.message "$e.err" | grep -qF 'Make room on it and try again' || die "IT-14: it doesn't say what to do"
  sp exec "$id" --shell -- sh -c 'rm /srv/server/filler*' > /dev/null || die "IT-14: no room again"
  hibernate_into "$e.asleep" "$id"
  wake_into "$e.awake" "$id"
  fill_volume "$id" "$e"
  # As an autosave does it: that it lost something is only in the log.
  sp exec "$id" "scoreboard objectives add it14full dummy" --expect "Created new objective" --timeout 20s > /dev/null || die "IT-14: scoreboard"
  sp exec "$id" "data modify storage it14:full kept set value 1b" --expect "Modified storage" --timeout 20s > /dev/null || die "IT-14: storage"
  sp exec "$id" "save-all flush" --expect "No space left on device" --timeout 30s > /dev/null || die "IT-14: it saved on a full volume"
  refused_code "IT-14 full, hibernate" 9 flush_failed "$e" sudo "$P" --json hibernate "$id"
  jq -r .error.message "$e.err" | grep -F "$name's world could not be saved: " | grep -F 'still running' | grep -qF 'Make room on it' \
    || die "IT-14: it doesn't say whose world, or that there is no room"
  sp exec "$id" --shell -- sh -c 'rm /srv/server/filler*' > /dev/null || die "IT-14: no room again"
  # Refused before the server is told to save anything.
  saves() { sp logs --raw "$id" | grep -cF "[PropelFlush] " || true; }
  n=$(saves)
  for what in hibernate kill; do
    refused_code "IT-14 room again, $what" 9 flush_failed "$e" sudo "$P" --json "$what" "$id"
    jq -r .error.message "$e.err" | grep -F 'No space left on device' | grep -F "trying again doesn't help. " | grep -qF 'kill --force' \
      || die "IT-14: the $what doesn't say what is lost, or what to do"
  done
  [ "$(saves)" = "$n" ] || die "IT-14: it was told to save, though that can't be all"
  sp exec "$id" "setblock 5 201 5 minecraft:gold_block" --expect "Changed the block" --timeout 20s > /dev/null || die "IT-14: it doesn't run on"
  # It saves what it can: only what was lost before is missing.
  sp kill --force "$id" > /dev/null || die "IT-14: kill --force"
  spawn_into "$e.new" --volume "$vol" || die "IT-14: the start after kill --force"
  id=$(id_of "$e.new")
  sp exec "$id" "execute if block 5 201 5 minecraft:gold_block" --expect "Test passed" --timeout 20s > /dev/null || die "IT-14: kill --force lost the block set just before"
  sp kill "$id" > /dev/null || die "IT-14: a new start on the volume can't be stopped"
}

cmd_it29() {
  local REALM=${1:?usage: run.sh it29 REALM_JAR} f=$IT/it29-server.json s
  daemon_flags
  trap 'sp kill --all --force > /dev/null 2>&1; sp volumes rm --force it29-world > /dev/null 2>&1; sp volumes rm --force it29-mute > /dev/null 2>&1; true' EXIT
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
  spawn_into "$f" it29-mute --name it29-mute || die "IT-29 (b): spawn"
  told "$(id_of "$f")" who "This is nameless"
  log "IT-29 (b): ready in $(jq .timings_ms.api_to_ready "$f") ms without an answer to a ping"
  kill_checked "$f"
  spawn_into "$f" it29-mute --name it29-mute --volume it29-mute || die "IT-29 (b): spawn --volume"
  s=$(id_of "$f")
  told "$s" "name Quay" "So be it"
  refused_code "IT-29 (b) hibernate" 2 in_use "$IT/it29-hibernate" sudo "$P" --json hibernate "$s"
  kill_checked "$f"
  spawn_into "$f" --volume it29-mute || die "IT-29 (b): the world again"
  told "$(id_of "$f")" who "This is Quay"
  kill_checked "$f"
  sp volumes rm it29-mute > /dev/null || die "IT-29 (b): volumes rm"
  for s in it29-words it29-mute; do sp snapshots rm "$s" > /dev/null || die "IT-29: snapshots rm $s"; done
  trap - EXIT
}
