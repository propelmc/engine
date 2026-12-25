# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-26: servers are counted with what they are expected to use (`serve --room`), and what happens when
# they use more than there is. Sourced by run.sh.
#
# It uses up a machine's memory, which must not be the runner's own. So the machine is a slice of systemd's
# with a limit and no swap: the daemon, its hot files, its helpers and every VM are in there, and the daemon
# sees that slice as the root of its cgroups and reads a /proc/meminfo that says what is left in it. The kernel
# ends what it has to by the rule it has for a whole machine (`oom_score_adj`), and nothing outside.

MACHINE=propelit.slice
MACHINE_MIB=7168
MACHINE_CG=/sys/fs/cgroup/$MACHINE
MACHINE_UNIT=/run/systemd/system/$MACHINE
MACHINE_DROPIN=/run/systemd/system/propel.service.d/it-machine.conf
MACHINE_PID=$IT/machine.pid
MEMINFO=$IT/machine.meminfo
MACHINE_LEAST=$IT/machine.least
# How long a start may take: in a VM on a VM each small page costs dearly.
IT26_WAIT=180s

# From its next start on, the daemon runs on a machine of MACHINE_MIB.
machine_up() {
  local _
  machine_down
  printf '[Slice]\nMemoryMax=%sM\nMemorySwapMax=0\n' "$MACHINE_MIB" | sudo tee "$MACHINE_UNIT" > /dev/null
  python3 -I - "$MACHINE_CG" "$MEMINFO" "$MACHINE_LEAST" "$MACHINE_MIB" <<'PY' &
import re, sys, time
cg, out, least_file, mib = sys.argv[1:]
def read(name):
    with open(f"{cg}/{name}") as f:
        return f.read()
def left():
    """The slice's limit and what it has left, in KiB: free, or in caches that the kernel can drop. None while its
    two counts don't agree: a file that was deleted is in memory.stat for a second or two longer."""
    try:
        limit, used = int(read("memory.max")), int(read("memory.current"))
        stat = {k: int(v) for k, v in map(str.split, read("memory.stat").splitlines())}
    except (OSError, ValueError):  # not there before the daemon's start
        return int(mib) << 10, int(mib) << 10
    if abs(used - sum(stat[k] for k in ("anon", "file", "kernel", "sock"))) > 32 << 20:
        return None
    caches = sum(stat[k] for k in ("active_file", "inactive_file", "slab_reclaimable"))
    return limit >> 10, max(limit - used + caches, 0) >> 10
least = None
with open(out, "w") as f:  # rewritten in place: it is bound over the daemon's /proc/meminfo
    while True:
        time.sleep(0.05)
        if (seen := left()) is None:
            continue
        total, avail = seen
        now = {"MemTotal": total, "MemFree": avail, "MemAvailable": avail, "SwapTotal": 0, "SwapFree": 0}
        with open("/proc/meminfo") as real:
            lines = (re.match(r"(\w[^:]*):\s*(\d+)(.*)", l).groups() for l in real)
            text = "".join(f"{k}:{now.get(k, int(v)):>16}{unit}\n" for k, v, unit in lines)
        f.seek(0)
        f.write(text)
        f.flush()
        if least is None or avail < least:
            least = avail
            with open(least_file, "w") as l:
                l.write(f"{avail >> 10}\n")
PY
  echo $! > "$MACHINE_PID"
  for _ in $(seq 1 100); do [ -s "$MEMINFO" ] && break; sleep 0.1; done
  [ -s "$MEMINFO" ] || die "IT-26: nothing says what the machine has left"
  sudo mkdir -p "$(dirname "$MACHINE_DROPIN")"
  printf '[Service]\nSlice=%s\nBindPaths=%s:/sys/fs/cgroup\nBindReadOnlyPaths=%s:/proc/meminfo\n' \
    "$MACHINE" "$MACHINE_CG" "$MEMINFO" | sudo tee "$MACHINE_DROPIN" > /dev/null
}

# The daemon's next start is on the runner again. Idempotent.
machine_down() {
  [ ! -s "$MACHINE_PID" ] || kill "$(cat "$MACHINE_PID")" 2> /dev/null || true
  sudo rm -f "$MACHINE_PID" "$MACHINE_DROPIN" "$MACHINE_UNIT" "$MEMINFO" "$MACHINE_LEAST"
}

# What the machine has left, in MiB.
machine_avail() { awk '$1 == "MemAvailable:" { print int($2 / 1024) }' "$MEMINFO"; }
# How often the kernel ended something in it for want of memory.
machine_ooms() { awk '$1 == "oom_kill" { print $2 }' "$MACHINE_CG/memory.events"; }

# What the daemon reads is what the machine has from here on: the kernel has counted what went before.
machine_counted() {
  local _
  touch "$IT/it26-asked"
  for _ in $(seq 1 100); do
    [ "$MEMINFO" -nt "$IT/it26-asked" ] && return 0
    sleep 0.1
  done
  die "IT-26: what the kernel counts for the machine doesn't add up"
}
# What of it is used, but for the caches, in bytes.
machine_used() {
  machine_counted
  awk '$1 == "MemTotal:" { t = $2 } $1 == "MemAvailable:" { a = $2 } END { printf "%d", (t - a) * 1024 }' "$MEMINFO"
}

# `machine_leaves MIB`: the machine shrinks until it has MIB left.
machine_leaves() {
  local max
  max=$(machine_used)
  max=$((max + ($1 << 20)))
  machine_has "$max"
  log "IT-26: a machine of $((max >> 20)) MiB, which leaves $1"
}
# It is as big as it was.
machine_back() { machine_has "$((MACHINE_MIB << 20))"; }

# `machine_has BYTES`: that is its memory from now on, and what the daemon reads.
machine_has() {
  local _
  echo "$1" | sudo tee "$MACHINE_CG/memory.max" > /dev/null
  for _ in $(seq 1 100); do
    [ "$(awk '$1 == "MemTotal:" { print $2 }' "$MEMINFO")" = "$(($(cat "$MACHINE_CG/memory.max") >> 10))" ] && return 0
    sleep 0.1
  done
  die "IT-26: the daemon doesn't read that the machine has $(($1 >> 20)) MiB"
}

# `machine_runs_out`: the machine shrinks to what is used, and is as big as it was once the kernel has ended
# somebody. At once: of a whole machine the kernel waits until who it ended has given its memory back. Of a
# cgroup it goes on and ends the next one, as it doesn't see a process there whose threads are gone. On a busy
# runner it may be faster ([`only_one`]).
# Sets `ended` to whose VMs it was, first to last: the kernel's log says so.
machine_runs_out() {
  local mark ids used
  mark="propel IT-26 $(date +%s%N)"
  echo "$mark" | sudo tee /dev/kmsg > /dev/null
  used=$(machine_used)
  sudo nice -n -20 python3 -I - "$MACHINE_CG" "$((used + (4 << 20)))" "$((MACHINE_MIB << 20))" <<'PY' || die "IT-26: the kernel ended nobody within 60 s"
import sys, threading, time
cg, small, back = sys.argv[1:]
def ended():
    with open(f"{cg}/memory.events") as f:
        return dict(l.split() for l in f)["oom_kill"]
def limit(n):
    with open(f"{cg}/memory.max", "w") as f:
        f.write(n)
before = ended()
# Aside: with more in use by now, the kernel stays in this write, and ends one after the other in there.
threading.Thread(target=limit, args=(small,), daemon=True).start()
end = time.monotonic() + 60
while (nobody := ended() == before) and time.monotonic() < end:
    pass
limit(back)
sys.exit(nobody)
PY
  machine_back # the daemon reads it by now, too
  ids=$(sudo dmesg | sed "1,/$mark/d" \
    | sed -nE "s/.*oom_memcg=\/$MACHINE,task_memcg=[^,]*\/([^,\/]+),task=.*/\1/p")
  mapfile -t ended <<< "$ids"
}

# `promised_at_most MIB`: no more than that is promised to what runs, soon.
promised_at_most() {
  local _
  for _ in $(seq 1 50); do
    health | jq -e --argjson most "$1" '.memory.promised_mib <= $most' > /dev/null && return 0
    sleep 0.2
  done
  die "IT-26: more than $1 MiB are promised: $(health | jq -c .memory)"
}

# `no_room ERRFILE`: what was refused was refused for memory, and says so in numbers that add up.
no_room() {
  local new promised headroom need left
  jq -e '.error.code == "capacity_exhausted"' "$1" > /dev/null || { cat "$1" >&2; die "IT-26: not refused for its room"; }
  read -r new promised headroom need left < <(jq -r .error.message "$1" | sed -nE \
    's/.*\(([0-9]+) MiB for it \+ ([0-9]+) MiB promised.* \+ ([0-9]+) MiB kept free.* needs ([0-9]+) MiB, ([0-9]+) MiB available.*/\1 \2 \3 \4 \5/p') \
    || { cat "$1" >&2; die "IT-26: the refusal doesn't say its numbers"; }
  [ "$((new + promised + headroom))" = "$need" ] && [ "$need" -gt "$left" ] \
    || { cat "$1" >&2; die "IT-26: $new + $promised + $headroom isn't $need, or $left are enough for it"; }
}

# `promised_in ERRFILE`: how much of the machine a refusal says is promised to what runs, in MiB.
promised_in() { jq -r .error.message "$1" | sed -nE 's/.* \+ ([0-9]+) MiB promised.*/\1/p'; }

# `fill TAG`: starts servers until one has no room, into $IT/it26-TAG-<n>.json, and prints how many.
fill() {
  local n=0 f
  while :; do
    f=$IT/it26-$1-$n.json
    sp --json spawn "$SNAP" --timeout "$IT26_WAIT" > "$f" 2> "$f.err" || break
    n=$((n + 1))
    [ "$n" -lt 16 ] || die "IT-26: $1: 16 servers, and still room"
  done
  no_room "$f.err"
  log "IT-26: $1: $n servers, $(machine_avail) MiB left; then: $(jq -r .error.message "$f.err")"
  echo "$n"
}

# `answers FILE`: the server is up: its port, its database and its console.
answers() {
  local f=$1
  "$P" ping "$(game_host "$f")" --json --timeout 60s > /dev/null || die "IT-26: $(id_of "$f") doesn't answer a ping"
  curl -fsS --max-time 60 "$(probe_url "$f")/bump" | jq -e '.ok == true' > /dev/null || die "IT-26: $(id_of "$f"): /bump"
  sp exec "$(id_of "$f")" "say IT26-here" --expect "IT26-here" --timeout 60s > /dev/null || die "IT-26: $(id_of "$f"): exec"
}

# `grow FILE NAME MIB`: the server uses MIB more, for good.
grow() { sp exec "$(id_of "$1")" --shell --timeout "$IT26_WAIT" -- sh -c "head -c $3M /dev/zero > /run/$2" > /dev/null; }

# What the servers in FILE… have of their own, and the hot file they map, in MiB.
taken_mib() {
  local f all
  all=$(file_mib "$(hot_of "$SNAP")")
  for f in "$@"; do all=$((all + $(anon_mib "$f"))); done
  echo "$all"
}

# `saved_with MIB FILE MARKER`: the server in FILE woke from its snapshot, and so has only what it asked for of its
# memory since. On a machine with MIB left it is saved all the same: that takes no more memory, and not much longer.
# Then it wakes with all it had, what it never asked for too, which only its next sleep and wake show.
saved_with() {
  local f=$2 id own ooms ms t room
  id=$(id_of "$f")
  restored "$f" || { jq -c . "$f" >&2; die "IT-26: $id didn't wake from its snapshot"; }
  own=$(anon_mib "$f")
  [ "$own" -le 1500 ] || die "IT-26: $id has $own MiB already, so saving it loads next to nothing"
  marker "$id" "$3"
  ooms=$(machine_ooms)
  machine_leaves "$1"
  t=$(date +%s)
  hibernate_into "$IT/it26-h.json" "$id" --timeout "$IT26_WAIT"
  ms=$(jq '.timings_ms.hibernate | round' "$IT/it26-h.json")
  [ "$(machine_ooms)" = "$ooms" ] || die "IT-26: the kernel ended something as $id was saved with $1 MiB left"
  [ "$ms" -le 60000 ] || die "IT-26: with $1 MiB left it took $ms ms to save $id"
  # The garbage collection before would go through all of its memory, for which there is no room.
  [ "$(log_says "$t" "$id: saved without a garbage collection")" = 1 ] || die "IT-26: with $1 MiB left $id wasn't saved as it is"
  room=$(health | jq -r .memory.room)
  log "IT-26: with $1 MiB left, a woken server that had $own MiB was saved in $ms ms (--room $room)"
  jq -nc --arg runner "${RUNNER_LABEL:-local}" --arg room "$room" --argjson left "$1" --argjson own "$own" --argjson ms "$ms" \
    '{it: "it26", runner: $runner, room: $room, hibernate_with_mib_left: $left, own_mib: $own, hibernate_ms: $ms}' >> "$IT/results.jsonl"
  machine_back
  wake_into "$f" "$id" --timeout "$IT26_WAIT"
  restored "$f" || { jq -c . "$f" >&2; die "IT-26: $id came back by a cold boot"; }
}

# `whole_house_sleeps`: as many woken servers as the machine takes, four at least, are saved all at once. (Their
# dumps go to the disk: there is no room for a copy.)
whole_house_sleeps() {
  local n f id ooms i
  local -a worlds=() saving=()
  # A first boot takes all of its memory, so two at a time.
  for n in 1 3; do
    for i in "$n" $((n + 1)); do
      spawn_into "$IT/it26-w$i.json" "$SNAP" --volume "it26-world$i" --timeout "$IT26_WAIT" &
      saving+=($!)
    done
    for i in "${saving[@]}"; do wait "$i" || die "IT-26: a world's first boot"; done
    saving=()
    for i in "$n" $((n + 1)); do
      f=$IT/it26-w$i.json
      worlds+=("$f")
      marker "$(id_of "$f")" "world$i"
      hibernate_into "$f.h" "$(id_of "$f")" --timeout "$IT26_WAIT"
    done
  done
  for f in "${worlds[@]}"; do wake_into "$f" "$(id_of "$f")" --timeout "$IT26_WAIT"; done
  # Only a fifth has no room any more: it would start on what it loads.
  if sp --json spawn "$SNAP" --volume it26-world5 > "$IT/it26-w5.json" 2> "$IT/it26-no.err"; then
    die "IT-26: a first boot beside four woken servers, with $(machine_avail) MiB left"
  fi
  no_room "$IT/it26-no.err"
  ooms=$(machine_ooms)
  log "IT-26: four woken servers, $(machine_avail) MiB left; all are saved at once"
  for f in "${worlds[@]}"; do
    hibernate_into "$f.h" "$(id_of "$f")" --timeout "$IT26_WAIT" &
    saving+=($!)
  done
  for i in "${saving[@]}"; do wait "$i" || die "IT-26: one of four wasn't saved"; done
  [ "$(machine_ooms)" = "$ooms" ] || die "IT-26: the kernel ended something as four servers were saved"
  for n in 1 2 3 4; do
    f=$IT/it26-w$n.json
    id=$(id_of "$f")
    wake_into "$f" "$id" --timeout "$IT26_WAIT"
    restored "$f" || { jq -c . "$f" >&2; die "IT-26: $id came back by a cold boot"; }
    [ "$(markers "$id")" = "world$n" ] || die "IT-26: $id lost its marker"
    log "IT-26: world $n: saved in $(jq '.timings_ms.hibernate | round' "$f.h") ms with three others, $(jq '.timings_ms.snapshot | round' "$f.h") of it for the dump"
  done
  # A server that is counted whole is saved with as little left. (The probe's result is the test's own.)
  f=$IT/it26-w1.json
  id=$(id_of "$f")
  hibernate_into "$f.h" "$id" --timeout "$IT26_WAIT"
  for n in 2 3 4; do kill_inst "$IT/it26-w$n.json"; done
  DAEMON_ENV="PROPEL_FAKE_PROBE=$IT/it26-probe.json" daemon_flags --slots 16 --max-instances 16 --room full
  wake_into "$f" "$id" --timeout "$IT26_WAIT"
  saved_with 100 "$f" whole
  [ "$(markers "$id")" = "world1 whole" ] || die "IT-26: with --room full $id lost a marker: $(markers "$id")"
  sp kill --all > /dev/null
  for n in 1 2 3 4 5; do sp volumes rm --force "it26-world$n" > /dev/null 2>&1 || true; done
}

# `memory_is SHORT`: the daemon says, within 5 s, whether (`true`) the machine is nearly out of memory.
memory_is() {
  local _
  for _ in $(seq 1 50); do
    health | jq -e --argjson s "$1" '.memory.short == $s' > /dev/null && return 0
    sleep 0.1
  done
  die "IT-26: $(machine_avail) MiB left, and the daemon says $(health | jq -c .memory)"
}

# `log_says SINCE TEXT`: how many lines of the daemon's log since then have TEXT.
log_says() { sudo journalctl -u propel.service --since "@$1" --no-pager -o cat | grep -cF -- "$2" || true; }

# `ended_for_memory ID`: the server crashed, and it is said why.
ended_for_memory() {
  local i _
  for _ in $(seq 1 100); do
    i=$(sp --json ls --all | jq -c --arg id "$1" '.[] | select(.id == $id)')
    jq -e '.state == "crashed"' <<< "$i" > /dev/null && break
    sleep 0.1
  done
  jq -e '.state == "crashed" and .error.code == "guest_crashed" and (.error.message | contains("the machine ran out of memory"))' \
    <<< "$i" > /dev/null || die "IT-26: the kernel ended $1, and it is told as $(jq -c '{state, error}' <<< "$i")"
  log "IT-26: $(jq -r .error.message <<< "$i" | head -n 1)"
}

# `build_goes_first LINE`: a build that has said LINE, and whose VM has some memory, is what the kernel ends of
# a machine that is too small. It says why, whatever it was at.
build_goes_first() {
  local build vm="" i _
  # Until then it fits, with 2 GiB for its VM beside what is promised to three servers.
  machine_leaves 5120
  sp --json build "$(cat "$IT/recipe-dir")" --force > "$IT/it26-build.json" 2> "$IT/it26-build.err" &
  build=$!
  for _ in $(seq 1 1200); do
    for i in $(pgrep -x firecracker); do
      [ "$(cat "/proc/$i/oom_score_adj" 2> /dev/null)" = 1000 ] \
        && [ "$(sudo awk '$1 == "RssAnon:" { print int($2 / 1024) }' "/proc/$i/status")" -ge 300 ] && vm=$i
    done
    [ -n "$vm" ] && grep -qF "$1" "$IT/it26-build.err" && break
    kill -0 "$build" 2> /dev/null || break
    sleep 0.1
  done
  [ -n "$vm" ] || { tail -n 20 "$IT/it26-build.err" >&2; die "IT-26: no build's VM with 300 MiB"; }
  machine_runs_out
  if wait "$build"; then die "IT-26: the build outlived it"; fi
  [[ ${ended[0]} == bld-* ]] || die "IT-26: the kernel ended ${ended[0]} first, beside a build"
  jq -e '.error.code == "boot_failed" and (.error.message | contains("the machine ran out of memory"))' \
    <<< "$(tail -n 1 "$IT/it26-build.err")" > /dev/null \
    || { tail -n 20 "$IT/it26-build.err" >&2; die "IT-26: the build doesn't say why it ended"; }
  log "IT-26: a build ended at \"$1\": $(tail -n 1 "$IT/it26-build.err" | jq -r .error.message)"
}

# `biggest_goes_first`: the second server has the most, and takes more. The kernel ends that one.
biggest_goes_first() {
  local id
  id=$(id_of "${up[1]}")
  grow "${up[1]}" two 200
  grow "${up[1]}" three 100 2> /dev/null &
  machine_runs_out
  wait $! || true
  [ "${ended[0]}" = "$id" ] || die "IT-26: the kernel ended ${ended[0]} first, not the biggest server, $id"
}

# `only_one STEP ARG…`: STEP, which has the kernel end somebody, until it ended nobody else: the other servers
# live on. (Of a cgroup it may end more: see `machine_runs_out`.) A server that it ended says so each time, and
# another one starts for it.
only_one() {
  local f _
  for _ in 1 2 3 4 5; do
    "$@"
    for f in "${up[@]:0:3}"; do
      if [[ " ${ended[*]} " == *" $(id_of "$f") "* ]]; then
        ended_for_memory "$(id_of "$f")"
        spawn_into "$f" "$SNAP" --timeout "$IT26_WAIT" || die "IT-26: nothing starts after it"
      fi
      answers "$f"
    done
    [ "${#ended[@]}" -gt 1 ] || return 0
    log "IT-26: the kernel ended ${#ended[@]}: ${ended[*]}. Once more"
  done
  die "IT-26: each time the kernel ended more than one"
}

cmd_it26() {
  local probe=$IT/it26-probe.json whole many least ooms f id t pid i vol=it26-world left taken sum
  local -a up=() growing=() ended=()
  daemon_flags
  trap '(machine_back) 2> /dev/null; sp kill --all > /dev/null 2>&1; for i in "" 1 2 3 4 5; do sp volumes rm --force "it26-world$i" > /dev/null 2>&1; done; machine_down; true' EXIT
  metal_probe "$probe"
  disk_ready "$(jq -r .id "$IT/build.json")"

  # 1. Servers of 2 GiB on a machine of 7: counted whole, and with what they are expected to use.
  machine_up
  DAEMON_ENV="PROPEL_FAKE_PROBE=$probe" daemon_flags --slots 16 --max-instances 16 --room full
  backed_by file-4k
  health | jq -e '.memory.room == "full"' > /dev/null || die "IT-26: --room full: $(health | jq -c .memory)"
  whole=$(fill full)
  # 4 GiB, what is empty in their hot file and what stays free, and no third.
  [ "$whole" = 2 ] || die "IT-26: $whole servers fit when counted whole, not 2"
  sp kill --all > /dev/null
  DAEMON_ENV="PROPEL_FAKE_PROBE=$probe" daemon_flags --slots 16 --max-instances 16
  health | jq -e '.memory.room == "expected"' > /dev/null || die "IT-26: by default: $(health | jq -c .memory)"
  t=$(date +%s)
  ooms=$(machine_ooms)
  many=$(fill expected)
  [ "$many" -ge $((3 * whole)) ] || die "IT-26: only $many servers fit, $whole when counted whole"
  for i in $(seq 0 $((many - 1))); do up+=("$IT/it26-expected-$i.json"); done
  # Each is promised 512 MiB to grow, and all of them what is still empty in the file they map.
  i=$(promised_in "$IT/it26-expected-$many.json.err")
  [ "$i" -gt $((512 * many)) ] || die "IT-26: $i MiB are promised to $many servers: nothing for the holes of their hot file"

  # 2. All of them take what they were counted with, at once. All are still there, and the machine never came
  # close to its end.
  machine_counted
  left=$(machine_avail)
  taken=$(taken_mib "${up[@]}")
  for f in "${up[@]}"; do
    grow "$f" one 470 &
    growing+=($!)
  done
  for i in "${growing[@]}"; do wait "$i" || die "IT-26: a server couldn't use its room"; done
  for f in "${up[@]}"; do
    answers "$f"
    [ "$(anon_mib "$f")" -ge 470 ] || die "IT-26: $(id_of "$f") only has $(anon_mib "$f") MiB of its own"
  done
  least=$(cat "$MACHINE_LEAST")
  [ "$(machine_ooms)" = "$ooms" ] || die "IT-26: the kernel ended $(($(machine_ooms) - ooms)) of what runs there"
  [ "$least" -ge 256 ] || die "IT-26: only $least MiB were left"
  [ "$(log_says "$t" "nearly out of memory")" = 0 ] || die "IT-26: the daemon warned with $least MiB left"
  # What went is what they took: nothing else grows with them that nobody counts.
  machine_counted
  left=$((left - $(machine_avail)))
  taken=$(($(taken_mib "${up[@]}") - taken))
  [ "$left" -le $((taken + 40 * many)) ] || die "IT-26: $left MiB went, and the servers and their hot file took $taken"
  log "IT-26: $many servers grew by 470 MiB each at once; $left MiB went, $taken of that to them; at least $least MiB were left"

  # 3. Two go on, and one with a world (whose first boot takes all of its memory), on a machine that has next
  # to nothing left. The daemon says so, once, wherever one looks.
  for f in "${up[@]:2}"; do kill_inst "$f"; done
  machine_counted
  spawn_into "$IT/it26-w.json" "$SNAP" --volume "$vol" --name it26 --timeout "$IT26_WAIT" || die "IT-26: spawn --volume"
  id=$(id_of "$IT/it26-w.json")
  marker "$id" kept
  sum=$(noise "$id" 200)
  t=$(date +%s)
  machine_leaves 100
  memory_is true
  sleep 3
  [ "$(log_says "$t" "nearly out of memory")" = 1 ] || die "IT-26: the log says it $(log_says "$t" "nearly out of memory") times"
  sp ls | grep -F "warning: this machine is nearly out of memory" > /dev/null || die "IT-26: ls doesn't say it: $(sp ls)"
  # Nothing new starts, and a server that would need more is left as it was.
  if sp --json spawn "$SNAP" > /dev/null 2> "$IT/it26-no.err"; then die "IT-26: a server started"; fi
  no_room "$IT/it26-no.err"
  if sp --json snap "$(id_of "${up[0]}")" > /dev/null 2> "$IT/it26-no.err"; then die "IT-26: a checkpoint was made"; fi
  jq -e '.error.code == "capacity_exhausted"' "$IT/it26-no.err" > /dev/null || { cat "$IT/it26-no.err" >&2; die "IT-26: the checkpoint's refusal"; }
  answers "${up[0]}"
  # A world is saved, which is what helps, and stays asleep for as long as there is no room for it. After its
  # first boot it has all of its memory, so tidying up first takes no more.
  i=$(anon_mib "$IT/it26-w.json")
  hibernate_into "$IT/it26-h.json" "$id" --timeout "$IT26_WAIT"
  [ "$(log_says "$t" "$id: saved without a garbage collection")" = 0 ] \
    || die "IT-26: a world that had $i MiB after its first boot was saved without a garbage collection"
  machine_leaves 100
  if sp --json wake "$id" > /dev/null 2> "$IT/it26-no.err"; then die "IT-26: a server woke"; fi
  no_room "$IT/it26-no.err"
  # A wake counts with what it loads, a world's first boot with all of its memory.
  grep -qE 'counts with the [0-9]{3,4} MiB its start loads and 512 MiB to grow' "$IT/it26-no.err" \
    || { cat "$IT/it26-no.err" >&2; die "IT-26: the wake isn't counted with what it loads"; }
  machine_leaves 1500
  if sp --json spawn "$SNAP" --volume it26-world5 > /dev/null 2> "$IT/it26-no.err"; then die "IT-26: a first boot with 1500 MiB left"; fi
  no_room "$IT/it26-no.err"
  grep -qF '(2048 MiB for it' "$IT/it26-no.err" || { cat "$IT/it26-no.err" >&2; die "IT-26: a first boot isn't counted whole"; }
  machine_leaves 100
  sp --json ls --all | jq -e --arg id "$id" 'any(.[]; .id == $id and .state == "asleep")' > /dev/null \
    || die "IT-26: the world isn't asleep after a wake that was refused"
  # What starts over has its place.
  sp --json reset "$(id_of "${up[0]}")" --timeout "$IT26_WAIT" > "$IT/it26-r.json" || die "IT-26: a reset was refused"
  answers "$IT/it26-r.json"
  up[0]=$IT/it26-r.json
  [ "$(machine_ooms)" = "$ooms" ] || die "IT-26: the kernel ended something of a machine that had 100 MiB left"
  machine_back
  memory_is false
  [ "$(log_says "$t" "has memory again")" -ge 1 ] || die "IT-26: the log doesn't say that it is over"
  wake_into "$IT/it26-w.json" "$id" --timeout "$IT26_WAIT"
  [ "$(markers "$id")" = kept ] || die "IT-26: the world lost its marker"
  promised_at_most 2560 # 512 MiB to grow for each of three servers, and for each of the two on it in their hot file
  # Now it has only part of its memory, unlike after its first boot. Saving it takes no more than it has.
  saved_with 100 "$IT/it26-w.json" with100
  saved_with 600 "$IT/it26-w.json" with600
  [ "$(markers "$id")" = "kept with100 with600" ] || die "IT-26: the world lost a marker: $(markers "$id")"
  # No dump has read this since it was written.
  [ "$(noise_sum "$id")" = "$sum" ] || die "IT-26: the world lost memory that it hadn't asked for in two of its lives"
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null

  # 4. The kernel has to end something. A build goes first.
  up[2]=$IT/it26-third.json
  spawn_into "${up[2]}" "$SNAP" --timeout "$IT26_WAIT" || die "IT-26: a third server"
  pid=$(daemon_pid)
  [ "$(cat "/proc/$pid/oom_score_adj")" = -1000 ] || die "IT-26: the kernel may end the daemon"
  [ "$(cat "/proc/$(jq .pid "${up[2]}")/oom_score_adj")" = 200 ] || die "IT-26: a server isn't marked as one"
  only_one build_goes_first "[boot] booting the snapshot VM"
  only_one build_goes_first "[warmup]"
  # Then the server that has the most.
  only_one biggest_goes_first
  [ "$(daemon_pid)" = "$pid" ] || die "IT-26: the daemon started over"

  sp kill --all > /dev/null
  # 5. As many woken servers as there is room for go to sleep at once.
  whole_house_sleeps
  jq -nc --arg runner "${RUNNER_LABEL:-local}" --argjson whole "$whole" --argjson many "$many" --argjson least "$least" \
    '{it: "it26", runner: $runner, servers_whole: $whole, servers: $many, least_left_mib: $least}' >> "$IT/results.jsonl"
  machine_down
  trap - EXIT
  daemon_flags
  log "IT-26: $many servers of 2 GiB in $MACHINE_MIB MiB ($whole counted whole); with too little the kernel ended a build, then the biggest server"
}
