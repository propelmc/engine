# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-27: small servers. Sourced by run.sh.
#
# (a) A server of 1 GiB gets through its first start: Paper 1.21.11, which rewrites its own jar for old
#     plugins while it makes its world, the most any start needs; and Paper 26.3, from which a server then
#     starts and keeps a player.
# (b) One of 512 MiB can't: the build fails soon and says that the memory is what it lacks.
#
# PAYLOAD holds paper.jar (Paper 26.3 #273). The recipes land under $IT/it27.

# `small NAME MIB SERVER_LINE…`: writes the recipe of snapshot NAME with MIB of memory.
small() {
  local d=$IT/it27/$1 mib=$2 name=$1
  shift 2
  mkdir -p "$d"
  {
    printf 'name = "%s"\n\n[server]\n' "$name"
    printf '%s\n' "$@"
    printf 'eula = true\nproperties = { level-seed = "propel-it" }\n\n[vm]\nmemory_mib = %s\n' "$mib"
  } > "$d/propel.toml"
}

# `small_build NAME`: builds it into $IT/it27-NAME.json. No step of the build may have been given up.
small_build() {
  local b=$IT/it27-$1.json t0
  t0=$(mono_ms)
  sp --json build "$IT/it27/$1" > "$b" 2> "$b.err" || { cat "$b.err" >&2; die "IT-27 $1: build"; }
  jq -e '.state == "ready"' "$b" > /dev/null || { jq . "$b" >&2; die "IT-27 $1: not ready"; }
  if grep -E 'may still|may not|ran out of memory|may run out' "$b.err" >&2; then die "IT-27 $1: the build gave up a step"; fi
  log "IT-27 $1: built in $(($(mono_ms) - t0)) ms, $(jq -c '.stats | {boot_to_ready_ms, warmup_join_ms, prep_gc_ms}' "$b")"
}

# `short_of FILE`: the server in FILE: what its guest has left (MiB), and the file pages it had to read again.
short_of() {
  # shellcheck disable=SC2016 # awk's fields
  gsh "$1" 'awk '\''$1 == "MemAvailable:" { print int($2 / 1024) } $1 == "workingset_refault_file" { print $2 }'\'' /proc/meminfo /proc/vmstat' \
    | paste -sd' '
}

cmd_it27() {
  local payload=${1:?usage: run.sh it27 PAYLOAD} f=$IT/it27-server.json c=$IT/it27.client b t0 ms free again s
  daemon_flags
  trap 'sp kill --all > /dev/null 2>&1; true' EXIT
  small it27-old 1024 'type = "paper@1.21.11"'
  small_build it27-old
  # In a heap that is too small this ends without a word, and the server starts all the same.
  sudo grep -F '[ReobfServer] Done remapping server' "/var/lib/propel/snapshots/$(jq -r .id "$IT/it27-it27-old.json")/boot.log" > /dev/null \
    || die "IT-27: Paper 1.21.11 has not finished rewriting its jar"
  small it27-new 1024 'type = "paper"' 'jar = "paper.jar"'
  cp "$payload/paper.jar" "$IT/it27/it27-new/"
  small_build it27-new

  spawn_into "$f" it27-new --name it27 --timeout 180s || die "IT-27: spawn"
  # shellcheck disable=SC2034 # read by run.sh's `client`
  host=$(game_host "$f") pids=()
  client Small "$c" --no-transfer
  client_event "$c" '.event == "play"' 60
  sleep 20
  jq -e -s 'any(.[]; .event == "kicked" or .event == "error")' "$c" > /dev/null && { cat "$c" >&2; die "IT-27: the player was thrown out"; }
  sp exec "$(id_of "$f")" list --expect Small --timeout 20s > /dev/null || die "IT-27: the player isn't there any more"
  read -r free again < <(short_of "$f")
  stop_clients "$c"
  log "IT-27: with a player for 20 s: $free MiB available, $again file pages read again"
  [ "$free" -ge 50 ] || die "IT-27: only $free MiB are left in a server of 1 GiB"
  kill_checked "$f"

  small it27-tiny 512 'type = "paper"' 'jar = "paper.jar"'
  cp "$payload/paper.jar" "$IT/it27/it27-tiny/"
  b=$IT/it27-it27-tiny.json
  t0=$(mono_ms)
  if sp --json build "$IT/it27/it27-tiny" > "$b" 2> "$b.err"; then die "IT-27: 512 MiB are enough for Paper now?"; fi
  ms=$(($(mono_ms) - t0))
  tail -n 1 "$b.err" | jq -e '.error.code == "boot_failed" and (.error.message | contains("ran out of memory: ") and contains("`memory_mib` under [vm] in propel.toml")) and .error.details.lacked_memory' \
    > /dev/null || { cat "$b.err" >&2; die "IT-27: 512 MiB: not told that the memory is what it lacks"; }
  log "IT-27: 512 MiB: refused after $ms ms: $(tail -n 1 "$b.err" | jq -r .error.message)"
  # It takes 100 to 250 s, depending on the runner: what counts is that it says why.
  [ "$ms" -le 400000 ] || die "IT-27: 512 MiB: told only after $ms ms"
  jq -nc --arg runner "${RUNNER_LABEL:-local}" --argjson ms "$ms" --argjson free "$free" \
    '{it: "it27", runner: $runner, available_mib: $free, told_after_ms: $ms}' >> "$IT/results.jsonl"
  for s in it27-old it27-new; do sp snapshots rm "$s" > /dev/null || die "IT-27: snapshots rm $s"; done
  trap - EXIT
}
