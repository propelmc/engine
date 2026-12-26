# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-22 (server variants on Firecracker) and IT-14-fabric, sourced by tests/it/run.sh.
#
#   run.sh it22 PAYLOAD        # (a) folia, purpur, fabric, custom paper and velocity: build (lock
#                              #   written, --locked cached), the guard agent's sites=8, spawn →
#                              #   SLP → Play → exec, rollback, a +24h restore; (b) Paperclip builds
#                              #   with egress none (or no bake), a tampered Fabric library refused after the
#                              #   bake; (c) zero-kick reset with a player on each Minecraft type,
#                              #   a volume refused on Folia, a plugin without folia-supported refused
#   run.sh it22net             # (d) a network group: Velocity proxy → Paper backend (MODERN
#                              #   forwarding, so built without the warmup join), one-way, non-members kept out, a backend transfer
#                              #   through the proxy ≤ 500 ms, the proxy's reset a kick, the rules
#                              #   down on rm; then two backends that can't reach each other, one
#                              #   killed (its rules down, the other's up)
#   run.sh it14fabric [N]      # IT-14 on Fabric: N mutate → hibernate (save-all flush) → wake
#                              #   cycles, then kill → re-attach cold-boots every change
#
# PAYLOAD (it22 only) holds paper.jar (Paper 26.3 #273, the custom-jar variant) and
# PropelProbe.jar (a plugin without `folia-supported`); it22net's recipes need neither. Recipes
# and their locks land under $IT/it22.

V22=$IT/it22
# The Velocity ↔ Paper forwarding secret (both sides read the same file's content).
V22_SECRET=it22-forwarding-secret-0123456789
V22_VELOCITY=${V22_VELOCITY:-velocity@4.3.1}

# `v22_recipe KIND`: writes $V22/KIND/propel.toml (snapshot `v-KIND`).
v22_recipe() {
  local k=$1 d=$V22/$1 server
  mkdir -p "$d"
  case $k in
    folia | purpur | fabric) server="type = \"$k@26.3\"" ;;
    custom)
      cp "$PAYLOAD/paper.jar" "$d/paper.jar"
      server=$'type = "paper"\njar = "paper.jar"'
      ;;
    backend)
      server='type = "paper@26.3#273"'
      printf 'proxies:\n  velocity:\n    enabled: true\n    online-mode: false\n    secret: %s\n' "$V22_SECRET" > "$d/paper-global.yml"
      ;;
    folia-probe)
      server='type = "folia@26.3"'
      cp "$PAYLOAD/PropelProbe.jar" "$d/"
      ;;
    velocity)
      printf '%s' "$V22_SECRET" > "$d/secret.txt"
      cat > "$d/propel.toml" << EOF
name = "v-velocity"

[server]
type = "$V22_VELOCITY"

[server.velocity]
forwarding_secret_file = "secret.txt"

[server.velocity.servers]
lobby = "172.16.1.1:25565"
try = ["lobby"]

[vm]
memory_mib = 1024
EOF
      return 0
      ;;
    *) die "v22_recipe: $k" ;;
  esac
  {
    echo "name = \"v-$k\""
    [ "$k" = folia-probe ] && echo 'plugins = ["PropelProbe.jar"]'
    if [ "$k" = backend ]; then
      printf '\n[[files]]\nsrc = "paper-global.yml"\ndest = "config/paper-global.yml"\n'
    fi
    printf '\n[server]\n%s\neula = true\nproperties = { level-seed = "propel-it" }\n' "$server"
  } > "$d/propel.toml"
}

# `v22_build KIND`: builds $V22/KIND (written first) into $IT/it22-KIND-build.json; its lock is
# written, a `--locked` rebuild is the same snapshot (cached), and its boot log shows the guard
# agent's 8 sites.
v22_build() {
  local k=$1 d=$V22/$1 b=$IT/it22-$1-build.json id
  v22_recipe "$k"
  sudo "$P" --json build "$d" > "$b" 2> "$b.err" || { cat "$b.err" >&2; die "IT-22 $k: build"; }
  id=$(jq -r .id "$b")
  jq -e --arg n "v-$k" '.state == "ready" and .name == $n' "$b" > /dev/null || { jq . "$b" >&2; die "IT-22 $k: not ready"; }
  [ -s "$d/propel.lock" ] || die "IT-22 $k: no propel.lock next to the recipe"
  sudo "$P" --json build "$d" --locked > "$IT/it22-$k-locked.json" 2> "$IT/it22-$k-locked.err" \
    || { cat "$IT/it22-$k-locked.err" >&2; die "IT-22 $k: --locked rebuild"; }
  jq -e --arg id "$id" '.cached == true and .id == $id' "$IT/it22-$k-locked.json" > /dev/null \
    || die "IT-22 $k: the --locked rebuild isn't the same snapshot"
  sudo grep -F 'rewrote sites=8 {java/util/Timer=6, java/util/TimerTask=1, java/util/TimerThread=1}' \
    "/var/lib/propel/snapshots/$id/boot.log" > /dev/null || die "IT-22 $k: the guard agent's sites=8 isn't in the boot log"
  disk_ready "$id"
  log "IT-22 $k: built $id in $(jq .stats.critical_path_ms "$b") ms critical path (bake $(jq '.stats.bake_ms // 0' "$b") ms); $(grep -o 'baking ([^)]*)' "$b.err" | head -1)"
}

# `v22_spawn KIND FILE [ARGS…]`: spawns v-KIND into FILE, ready.
v22_spawn() {
  local k=$1 f=$2
  shift 2
  spawn_into "$f" "v-$k" "$@" || die "IT-22 $k: spawn"
  jq -e '.state == "ready" and .timings_ms.load_to_slp > 0' "$f" > /dev/null || { jq . "$f" >&2; die "IT-22 $k: not ready"; }
}

# `refusal CODE CMD…`: CMD (a propel-engine --json command) fails with error CODE; prints the error (the
# last line of its stderr, after any progress).
refusal() {
  local code=$1 out rc=0
  shift
  out=$(sudo "$P" --json "$@" 2>&1 > /dev/null | tail -n 1) || rc=$?
  [ "$rc" != 0 ] || die "propel $*: succeeded, $code expected"
  jq -e --arg c "$code" '.error.code == $c' <<< "$out" > /dev/null || { echo "$out" >&2; die "propel $*: not $code"; }
  echo "$out"
}

# `quiet_log ID TAG [MAX_BEHIND_MS]`: nothing in the log since the restore says the server lagged
# or hung. With MAX_BEHIND_MS, one `Can't keep up!` that far behind at most passes: a wake from
# the disk tier faults the world in from compressed chunks, and vanilla's tick loop reports a
# stall of 2 s or more, then skips those ticks (no catch-up burst). A clock step or a timer storm
# reads hours or days behind; a hang trips the watchdog.
quiet_log() {
  local out bad rc=0 max=${3:-}
  out=$(sp logs --raw "$1" | strip_ansi) || die "$2: propel-engine logs failed"
  bad=$(grep -E 'Watchdog|Can.t keep up|ticks behind|DO NOT REPORT' <<< "$out") || rc=$?
  [ "$rc" -le 1 ] || die "$2: the log scan failed (grep exit $rc)"
  if [ -n "$max" ] && [ -n "$bad" ]; then
    bad=$(awk -v max="$max" '
      /Can.t keep up!/ && match($0, /Running [0-9]+ms/) && n++ == 0 {
        if (substr($0, RSTART + 8, RLENGTH - 10) + 0 <= max) { print "tolerated: " $0 > "/dev/stderr"; next }
      }
      { print }' <<< "$bad")
  fi
  [ -z "$bad" ] || { printf '%s\n' "$bad" >&2; die "$2: lag or watchdog lines since the restore"; }
}

# `v22_variant KIND`: (a) and (c) for one variant (its snapshot built).
v22_variant() {
  local k=$1 f id id2 host c r slp title
  local -a pids=()
  f=$IT/it22-$k-1.json
  v22_spawn "$k" "$f"
  id=$(id_of "$f")
  host=$(game_host "$f")
  # SLP, as a client sees the server.
  slp=$(sp --json ping "$id") || die "IT-22 $k: ping"
  case $k in
    folia) title=Folia ;;
    purpur) title=Purpur ;;
    custom) title=Paper ;;
    velocity) title=Velocity ;;
    *) title=26.3 ;;
  esac
  # Velocity echoes the client's protocol; the servers speak 26.3's.
  jq -e --arg t "$title" --arg k "$k" '(.version | contains($t)) and ($k == "velocity" or .protocol == 777)' <<< "$slp" > /dev/null \
    || { echo "$slp" >&2; die "IT-22 $k: SLP isn't $title (26.3, protocol 777)"; }
  if [ "$k" = velocity ]; then
    sp exec "$id" "velocity info" --expect "Velocity Contributors" --timeout 10s > /dev/null || die "IT-22 velocity: exec"
  else
    # Play: a real offline login through configuration.
    c=$IT/it22-$k-join.client
    client "J22$k" "$c" --no-transfer
    client_event "$c" '.event == "play" and .n == 1' 90
    stop_clients "$c"
    log "IT-22 $k: SLP → Play $(since "$c" '.stage == "slp"' '.event == "play"') ms after the restore"
    sp exec "$id" "say it22-$k" --expect "it22-$k" --timeout 10s > /dev/null || die "IT-22 $k: exec"
  fi
  record "$f" it22 "{kind: \"$k\", slp_version: $(jq .version <<< "$slp")}"
  # Rollback: what the first instance wrote is not in the next.
  sp exec "$id" --shell -- sh -c 'echo it22 > /srv/server/it22-marker' > /dev/null || die "IT-22 $k: marker"
  # (c) a reset with a player: transferred to the new instance (a proxy has no transfer: its
  # reset is a plain one).
  r=$IT/it22-$k-reset.json
  if [ "$k" = velocity ]; then
    sp --json reset "$id" > "$r" 2> "$r.err" || { cat "$r.err" >&2; die "IT-22 velocity: reset"; }
    jq -e '.state == "ready" and (has("transferred") | not)' "$r" > /dev/null || { jq . "$r" >&2; die "IT-22 velocity: reset"; }
  else
    c=$IT/it22-$k-reset.client
    client "R22$k" "$c"
    client_event "$c" '.event == "play" and .n == 1' 90
    sp --json reset "$id" > "$r" 2> "$r.err" || { cat "$r.err" >&2; die "IT-22 $k: reset"; }
    jq -e --arg host "$host" '.state == "ready" and .transferred == 1 and .ports[0].host == $host' "$r" > /dev/null \
      || { jq . "$r" >&2; die "IT-22 $k: the reset didn't transfer the player"; }
    client_event "$c" '.event == "play" and .n == 2' 60
    stop_clients "$c"
    log "IT-22 $k: zero-kick reset: transfer → Play $(since "$c" '.event == "transfer"' '.event == "play" and .n == 2') ms (drain $(jq .timings_ms.drain "$r") ms)"
    record "$r" it22-reset "{kind: \"$k\", transferred: .transferred}"
  fi
  id2=$(id_of "$r")
  sp exec "$id2" --shell -- sh -c '! test -e /srv/server/it22-marker' > /dev/null || die "IT-22 $k: the marker survived the reset"
  kill_checked "$r"
  # A +24h restore: the clock steps a day, the guarded server doesn't catch up.
  f=$IT/it22-$k-24h.json
  v22_spawn "$k" "$f" --clock-offset +24h
  jq -e '.clock.offset_ms == 86400000' "$f" > /dev/null || die "IT-22 $k: no +24h clock"
  sleep 10
  sp ping "$(id_of "$f")" > /dev/null || die "IT-22 $k: no SLP 10 s after the +24h restore"
  quiet_log "$(id_of "$f")" "IT-22 $k +24h"
  record "$f" it22-24h "{kind: \"$k\"}"
  kill_checked "$f"
  log "IT-22 $k: ok (load→SLP $(jq .timings_ms.load_to_slp "$IT/it22-$k-1.json") ms)"
}

cmd_it22() {
  PAYLOAD=$(realpath "${1:?usage: run.sh it22 PAYLOAD}")
  local k t out
  daemon_flags
  trap 'sp kill --all > /dev/null 2>&1; sp volumes rm --force it22-folia > /dev/null 2>&1; true' EXIT
  # One variant at a time, its snapshot (and hot tier) removed after it: five 2 GiB hot tiers
  # don't fit a runner. Fabric's stays for the tamper test and IT-14-fabric.
  for k in folia purpur fabric custom velocity; do
    v22_build "$k"
    # (b) Paperclip's vanilla jar is seeded: the bake needs no network, or there is no bake at all
    # (patched on the host, a single boot with the recipe's egress, none). Velocity needs none
    # either; Fabric's launcher downloads the game.
    case $k in
      folia | purpur | velocity)
        grep -qE '^\[bake\] (baking \(.*egress none|single boot: no bake)' "$IT/it22-$k-build.json.err" \
          || die "IT-22 $k: the bake had egress"
        ;;
      fabric) grep -F 'egress nat' "$IT/it22-fabric-build.json.err" > /dev/null || die "IT-22 fabric: the bake had no egress" ;;
    esac
    v22_variant "$k"
    # Folia's refusals need its snapshot.
    if [ "$k" = folia ]; then
      # (c) Folia: no volume (no flush to trust), no plugin it would silently skip.
      refusal durable_ineligible spawn v-folia --volume it22-folia > /dev/null
      sp --json volumes ls | jq -e 'all(.[]; .name != "it22-folia")' > /dev/null || die "IT-22: the refused volume exists"
    fi
    [ "$k" = fabric ] || sp snapshots rm "v-$k" > /dev/null
  done
  # (b) A Fabric library that isn't what the lock pins: the bake is refused after it ran.
  rm -rf "$V22/fabric-tampered"
  cp -R "$V22/fabric" "$V22/fabric-tampered"
  sed -i 's/^name = "v-fabric"/name = "v-fabric-tampered"/' "$V22/fabric-tampered/propel.toml"
  awk '/^\[\[server\.libraries\]\]/ { lib = 1 }
    lib && !done && /^sha256 = "/ { c = substr($0, length($0) - 1, 1); $0 = substr($0, 1, length($0) - 2) (c == "0" ? "1" : "0") "\""; done = 1 }
    { print }' "$V22/fabric/propel.lock" | sudo tee "$V22/fabric-tampered/propel.lock" > /dev/null
  ! sudo cmp -s "$V22/fabric/propel.lock" "$V22/fabric-tampered/propel.lock" || die "IT-22: the lock wasn't tampered"
  out=$(refusal download_failed build "$V22/fabric-tampered")
  jq -e '.error.message | contains("the lock pins")' <<< "$out" > /dev/null || { echo "$out" >&2; die "IT-22: the tampered library's refusal"; }
  log "IT-22 fabric: a tampered library refused after the bake: $(jq -r .error.message <<< "$out")"
  v22_recipe folia-probe
  out=$(refusal recipe_invalid build "$V22/folia-probe")
  jq -e '.error.message | contains("folia-supported")' <<< "$out" > /dev/null || { echo "$out" >&2; die "IT-22: the Folia plugin refusal"; }
  trap - EXIT
  for t in it22 it22-reset; do
    log "IT-22: $t load→SLP ms $(jq -r --arg t "$t" 'select(.it == $t) | .timings_ms.load_to_slp' "$IT/results.jsonl" | stats)"
  done
}

# `reach ID ADDR`: a TCP connection from the guest of instance ID to ADDR (host:port) opens
# within 3 s (0), or is refused, unreachable or timed out (1). Anything else — the exec itself
# failing, a guest without bash — dies, so a negative check never passes for the wrong reason.
reach() {
  local h=${2%:*} p=${2##*:} out st
  out=$(sp --json exec "$1" --shell -- timeout 3 bash -c "exec 3<> /dev/tcp/$h/$p" 2> /dev/null) || true
  st=$(jq -r '.status // empty' <<< "$out" 2> /dev/null) || st=
  case $st in
    0) return 0 ;;
    1 | 124) return 1 ;;
    *) die "reach $1 → $2: the guest's connect didn't run (${out:-no answer})" ;;
  esac
}

# `groups_chain`: PROPEL-GROUPS's rules, empty while the chain doesn't exist yet (the daemon makes
# it with the host's isolation chains, on the first `nat` lease or network); a failed read dies.
groups_chain() {
  local all
  all=$(sudo iptables -w -S) || die "iptables -S failed"
  grep -q -- '^-N PROPEL-GROUPS$' <<< "$all" || return 0
  sudo iptables -w -S PROPEL-GROUPS || die "iptables -S PROPEL-GROUPS failed"
}

# `slot_rules N…`: what a network put in place for slots N…: the host chain's rules naming one
# of them (its veth or its address) and the group routes (proto 201) in their netns, one per
# line. A failed read dies, so "no rules" never means "couldn't look".
slot_rules() {
  local n host
  host=$(groups_chain) || die "PROPEL-GROUPS couldn't be read"
  for n in "$@"; do
    grep -E -- "(pvh$n|10\.201\.$n\.[0-9]+)([^0-9]|$)" <<< "$host" || true
    sudo ip -n "propel-s$n" route show proto 201 || die "ip route in propel-s$n failed"
  done
}

# `no_rules MSG N…` / `some_rules MSG N…`: `slot_rules N…` is empty / isn't, or MSG dies (as does
# a failed read: a check in `$(…)` alone would pass when its read died in the subshell).
no_rules() {
  local out
  out=$(slot_rules "${@:2}") || die "$1 (the rules couldn't be read)"
  [ -z "$out" ] || { printf '%s\n' "$out" >&2; die "$1"; }
}
some_rules() {
  local out
  out=$(slot_rules "${@:2}") || die "$1 (the rules couldn't be read)"
  [ -n "$out" ] || die "$1"
}

# `host_chain_empty`: PROPEL-GROUPS holds no rule (a failed read dies).
host_chain_empty() {
  local host
  host=$(groups_chain) || die "PROPEL-GROUPS couldn't be read"
  ! grep -qv '^-N' <<< "$host"
}

cmd_it22net() {
  local fb fp fo b p o bs ps os n n2 host c c2 r t0 t1 dt dt_all np routes
  local -a pids=()
  daemon_flags
  trap 'sp network rm it22 > /dev/null 2>&1; sp kill --all > /dev/null 2>&1; true' EXIT
  v22_build backend
  # Modern forwarding refuses a direct login, the warmup join's too: built without it, and said.
  jq -e '(.warmup_join.problem | contains("Velocity") and contains("warmup_join = false"))
    and .warmup_join.reason == "failed" and (.warmup_join.detail | contains("Velocity"))
    and (.stats | has("warmup_join_ms") | not) and .stats.settle_ms >= 3000' "$IT/it22-backend-build.json" > /dev/null \
    || { jq '{warmup_join, stats}' "$IT/it22-backend-build.json" >&2; die "IT-22d: the backend isn't built without the warmup join"; }
  v22_build velocity
  fb=$IT/it22n-backend.json
  fp=$IT/it22n-proxy.json
  fo=$IT/it22n-other.json
  v22_spawn backend "$fb" --name lobby
  v22_spawn velocity "$fp" --name proxy
  v22_spawn backend "$fo" --name other
  b=$(id_of "$fb") p=$(id_of "$fp") o=$(id_of "$fo")
  bs=$(jq .slot "$fb") ps=$(jq .slot "$fp") os=$(jq .slot "$fo")
  # Nothing is left of the player that was turned away.
  sp exec "$b" --shell -- sh -c "! find /srv/server -name 'eb5abcb6-ece6-3229-9839-f210e856f29f*' | grep . && ! grep -q PropelWarmup /srv/server/usercache.json" \
    > /dev/null || die "IT-22d: the backend has PropelWarmup's files or usercache entry"
  # Positive controls: every guest's own server answers its connect, so a refusal below is the
  # network's.
  for c in "$b" "$p" "$o"; do reach "$c" 127.0.0.1:25565 || die "IT-22d: $c can't reach its own game port"; done
  # No group: isolated as ever.
  ! reach "$p" 172.16.1.1:25565 || die "IT-22d: the proxy reached a service address without a network"
  ! reach "$p" "10.201.$bs.2:25565" || die "IT-22d: the proxy reached the backend without a network"
  no_rules "IT-22d: group rules before any network" "$ps" "$bs" "$os"
  n=$IT/it22n-net.json
  sp --json network create it22 --proxy proxy --backend lobby=lobby > "$n" 2> "$n.err" || { cat "$n.err" >&2; die "IT-22d: network create"; }
  jq -e --arg b "$b" --argjson bs "$bs" '.members[1] | .instance == $b and .address == "172.16.1.1:25565" and .slot == $bs' "$n" > /dev/null \
    || { jq . "$n" >&2; die "IT-22d: the network's backend member"; }
  some_rules "IT-22d: no rules for the proxy's slot after create" "$ps"
  some_rules "IT-22d: no rules for the backend's slot after create" "$bs"
  no_rules "IT-22d: rules for the non-member's slot" "$os"
  log "IT-22d: network up: proxy slot $ps → lobby 172.16.1.1 (slot $bs); rules: $(slot_rules "$ps" "$bs" | paste -sd'|')"
  # One way, the game port, through the service address only.
  reach "$p" 172.16.1.1:25565 || die "IT-22d: the proxy can't reach its backend's service address"
  ! reach "$p" "10.201.$bs.2:25565" || die "IT-22d: the proxy reached the backend's slot address directly"
  ! reach "$p" 172.16.1.1:25575 || die "IT-22d: the proxy reached another port of the backend"
  ! reach "$p" "10.201.$os.2:25565" || die "IT-22d: the proxy reached a non-member"
  ! reach "$b" "10.201.$ps.2:25565" || die "IT-22d: the backend opened a connection to the proxy"
  ! reach "$b" 172.16.1.1:25565 || die "IT-22d: the backend reached a service address"
  ! reach "$b" "10.201.$os.2:25565" || die "IT-22d: the backend reached another slot"
  ! reach "$o" "10.201.$bs.2:25565" || die "IT-22d: a non-member reached the backend"
  ! reach "$o" "10.201.$ps.2:25565" || die "IT-22d: a non-member reached the proxy"
  ! reach "$o" 172.16.1.1:25565 || die "IT-22d: a non-member reached a service address"
  # A client joins through the proxy into the backend, which sees its address (MODERN forwarding):
  # the forwarder's, the host end of the proxy's slot.
  host=$(game_host "$fp")
  c=$IT/it22n-via.client
  client It22Via "$c"
  client_event "$c" '.event == "play" and .n == 1' 90
  sp exec "$b" "list" --expect "It22Via" --timeout 10s > /dev/null || die "IT-22d: the backend doesn't list the player"
  sp logs --raw "$b" | strip_ansi | grep -F "It22Via[/10.201.$ps.1:" > /dev/null \
    || { sp logs --raw "$b" | tail -20 >&2; die "IT-22d: the backend didn't log the client's forwarded address"; }
  log "IT-22d: joined through the proxy: SLP → Play $(since "$c" '.stage == "slp"' '.event == "play"') ms"
  # A backend's transfer reaches the client through the proxy at once (no reverse-DNS stall: the
  # proxy's resolv.conf has no nameserver to wait for). The budget counts from `exec`'s return
  # (the console line is written by then), so sudo and the CLI's start don't eat it; a stall is
  # seconds, not milliseconds.
  t0=$(python3 -c 'import time; print(time.monotonic())')
  sp exec "$b" "transfer 127.0.0.1 ${host##*:} It22Via" > /dev/null || die "IT-22d: transfer"
  t1=$(python3 -c 'import time; print(time.monotonic())')
  client_event "$c" '.event == "transfer"' 30
  dt=$(jq -s --argjson t "$t1" 'map(select(.event == "transfer"))[0].t - $t | . * 1000 | round' "$c")
  dt_all=$(jq -s --argjson t "$t0" 'map(select(.event == "transfer"))[0].t - $t | . * 1000 | round' "$c")
  log "IT-22d: backend transfer → client packet ${dt} ms after exec returned (${dt_all} ms from before it)"
  [ "$dt" -le 500 ] || die "IT-22d: the transfer took ${dt} ms through the proxy (> 500 ms)"
  client_event "$c" '.event == "play" and .n == 2' 60
  record "$fp" it22-net "{transfer_ms: $dt}"
  # The proxy's reset: no transfer to send, the player is kicked; the successor is the member.
  r=$IT/it22n-reset.json
  sp --json reset "$p" > "$r" 2> "$r.err" || { cat "$r.err" >&2; die "IT-22d: the proxy's reset"; }
  jq -e '.state == "ready" and (has("transferred") | not) and .cut_off.players == 1' "$r" > /dev/null \
    || { jq . "$r" >&2; die "IT-22d: the proxy's reset"; }
  wait "${pids[0]}" && die "IT-22d: the client stayed connected through the proxy's reset"
  pids=()
  jq -e -s 'any(.[]; .event == "error" or .event == "kicked")' "$c" > /dev/null || die "IT-22d: the client wasn't kicked"
  np=$(id_of "$r")
  sp --json network inspect it22 | jq -e --arg p "$np" --argjson ps "$ps" '.members[0] | .instance == $p and .slot == $ps' > /dev/null \
    || die "IT-22d: the proxy's successor isn't the member"
  c2=$IT/it22n-again.client
  client It22Again "$c2" --no-transfer
  client_event "$c2" '.event == "play" and .n == 1' 90
  stop_clients "$c2"
  # rm takes every rule down; then two backends: the proxy reaches both, neither the other.
  sp network rm it22 > /dev/null
  no_rules "IT-22d: rules left after rm" "$ps" "$bs" "$os"
  host_chain_empty || die "IT-22d: the host chain isn't empty after rm"
  n2=$IT/it22n-net2.json
  sp --json network create it22 --proxy "$np" --backend "lobby=$b" --backend "other=$o" > "$n2" 2> "$n2.err" \
    || { cat "$n2.err" >&2; die "IT-22d: network create (two backends)"; }
  jq -e --arg o "$o" --argjson os "$os" '.members[2] | .instance == $o and .address == "172.16.1.2:25565" and .slot == $os' "$n2" > /dev/null \
    || { jq . "$n2" >&2; die "IT-22d: the second backend member"; }
  reach "$np" 172.16.1.1:25565 || die "IT-22d: the proxy can't reach lobby"
  reach "$np" 172.16.1.2:25565 || die "IT-22d: the proxy can't reach other"
  ! reach "$b" 172.16.1.2:25565 || die "IT-22d: a backend reached the other's service address"
  ! reach "$b" "10.201.$os.2:25565" || die "IT-22d: a backend reached the other directly"
  ! reach "$o" 172.16.1.1:25565 || die "IT-22d: a backend reached the other's service address"
  ! reach "$o" "10.201.$bs.2:25565" || die "IT-22d: a backend reached the other directly"
  ! reach "$o" "10.201.$ps.2:25565" || die "IT-22d: a backend opened a connection to the proxy"
  # Kill one backend: its rules come down, the other's stay.
  kill_inst "$fb"
  no_rules "IT-22d: rules left for the killed backend's slot" "$bs"
  routes=$(sudo ip -n "propel-s$ps" route show proto 201) || die "IT-22d: ip route in the proxy's netns failed"
  # Group routes lead to a backend's slot address (its service address is DNATed to it).
  ! grep -Eq "^10\\.201\\.$bs\\.2( |\$)" <<< "$routes" || die "IT-22d: the proxy still routes to the killed backend's slot"
  grep -Eq "^10\\.201\\.$os\\.2( |\$)" <<< "$routes" || die "IT-22d: the proxy lost the remaining backend's route"
  some_rules "IT-22d: the remaining backend's rules went too" "$os"
  # The killed backend left the network; the other keeps its service address.
  sp --json network inspect it22 | jq -e --arg o "$o" '.members | length == 2 and .[1].instance == $o and .[1].address == "172.16.1.2:25565"' > /dev/null \
    || { sp --json network inspect it22 >&2; die "IT-22d: the killed backend is still a member, or the other moved"; }
  ! reach "$np" 172.16.1.1:25565 || die "IT-22d: the service address answers with its backend gone"
  reach "$np" 172.16.1.2:25565 || die "IT-22d: the remaining backend's service address went with the kill"
  sp network rm it22 > /dev/null
  sp --json network ls | jq -e 'length == 0' > /dev/null || die "IT-22d: the network is still listed"
  no_rules "IT-22d: rules left after the last rm" "$ps" "$os"
  sp kill --all > /dev/null
  host_chain_empty || die "IT-22d: the host chain isn't empty"
  trap - EXIT
}

cmd_it14fabric() {
  local n=${1:-10} vol=it14f-world f id h snap prev="" gen w i t rss
  daemon_flags
  trap 'sp kill --all > /dev/null 2>&1; sp volumes rm --force it14f-world > /dev/null 2>&1; true' EXIT
  sp --json snapshots inspect v-fabric > /dev/null 2>&1 || { PAYLOAD=/nonexistent v22_build fabric; }
  f=$IT/it14f-0.json
  spawn_into "$f" v-fabric --volume "$vol" --name it14f || die "IT-14-fabric: spawn --volume"
  id=$(id_of "$f")
  cold_booted "$f" || { jq . "$f" >&2; die "IT-14-fabric: a new volume didn't cold-boot"; }
  mounted_rw "IT-14-fabric" "$id"
  sp exec "$id" "forceload add 0 0" --expect "force loaded" --timeout 10s > /dev/null || die "IT-14-fabric: forceload"
  for i in $(seq 1 "$n"); do
    gen=$(vol_json "$vol" | jq .generation)
    marker "$id" "m$i"
    sp exec "$id" "setblock 0 $((100 + i)) 0 minecraft:diamond_block" --expect "Changed the block" --timeout 10s > /dev/null \
      || die "IT-14-fabric #$i: setblock"
    h=$IT/it14f-h$i.json
    hibernate_into "$h" "$id"
    snap=$(jq -r .snapshot "$h")
    rss=$(asleep_ok "IT-14-fabric #$i" "$id" "$vol" "$snap" "$gen")
    [ "$rss" = 0 ] || die "IT-14-fabric #$i: ${rss} MiB of guest RAM while asleep"
    if [ -n "$prev" ] && sp --json snapshots inspect "$prev" > /dev/null 2>&1; then die "IT-14-fabric #$i: superseded $prev is left"; fi
    w=$IT/it14f-w$i.json
    t=$(mono_ms)
    wake_into "$w" "$id"
    t=$(($(mono_ms) - t))
    restored "$w" || { jq . "$w" >&2; die "IT-14-fabric #$i: the wake didn't restore $snap"; }
    vol_json "$vol" | jq -e --argjson g $((gen + 1)) '.generation == $g' > /dev/null || die "IT-14-fabric #$i: generation not +1"
    stale_ok "IT-14-fabric #$i" "$snap"
    [[ "$(markers "$id")" == *"m$i" ]] || die "IT-14-fabric #$i: markers $(markers "$id")"
    sp exec "$id" "execute if block 0 $((100 + i)) 0 minecraft:diamond_block run say it14f-$i" --expect "it14f-$i" --timeout 10s > /dev/null \
      || die "IT-14-fabric #$i: the block isn't there after the wake"
    quiet_log "$id" "IT-14-fabric #$i" 10000
    record "$w" it14f "{cycle: $i, wake_wall_ms: $t, generation: $((gen + 1)), hibernate_ms: $(jq -c .timings_ms "$h")}"
    log "IT-14-fabric #$i: hibernate $(jq .timings_ms.hibernate "$h") ms (flush $(jq .timings_ms.flush "$h") ms); wake ${t} ms wall"
    prev=$snap
  done
  # Kill (flushed first) → re-attach: a cold boot finds every block and marker on disk.
  sp kill "$id" > /dev/null
  f=$IT/it14f-final.json
  spawn_into "$f" --volume "$vol" || die "IT-14-fabric: the final re-attach"
  cold_booted "$f" || { jq . "$f" >&2; die "IT-14-fabric: the final re-attach didn't cold-boot"; }
  id=$(id_of "$f")
  [ "$(markers "$id")" = "$(seq -f 'm%g' 1 "$n" | paste -sd' ')" ] || die "IT-14-fabric: markers after the cold boot: $(markers "$id")"
  for i in $(seq 1 "$n"); do
    sp exec "$id" "execute if block 0 $((100 + i)) 0 minecraft:diamond_block run say it14f-c$i" --expect "it14f-c$i" --timeout 20s > /dev/null \
      || die "IT-14-fabric: block $i lost by the cold boot"
  done
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null
  trap - EXIT
  log "IT-14-fabric: hibernate ms $(jq -r 'select(.it == "it14f") | .hibernate_ms.hibernate' "$IT/results.jsonl" | stats)"
  log "IT-14-fabric: flush ms $(jq -r 'select(.it == "it14f") | .hibernate_ms.flush' "$IT/results.jsonl" | stats)"
  log "IT-14-fabric: wake api→ready ms $(jq -r 'select(.it == "it14f") | .timings_ms.api_to_ready' "$IT/results.jsonl" | stats)"
}
