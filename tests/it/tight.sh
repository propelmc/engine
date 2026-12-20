# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-tight: a 6 GiB Mac's VM on a KVM runner, sourced by tests/it/run.sh.
#
#   run.sh tight               # the runner held to ~5.6 GiB MemAvailable (an mlock balloon, swap
#                              #   off) and a 3 GiB /run/propel/shm, as `propel-engine setup` gives the
#                              #   smallest Mac: three snapshots (each build evicting an older hot
#                              #   tier), spawn → kill, a re-warm from disk, spawn --volume →
#                              #   kill → re-attach (a cold boot after lingering pages) →
#                              #   hibernate → wake (never refused: short of RAM it is staged on
#                              #   disk), a snap refused over a player who stays
#                              #   (the hot tier it took over goes back), a snap and a snap of
#                              #   its successor (both done, each on its parent's hot tier and
#                              #   staged on disk), snap --fork 1 (done or cleanly refused), the
#                              #   snapshot and the first checkpoint re-warmed (each at its own
#                              #   state), a spawn beside a concurrent zstd, a hibernate and a build
#                              #   beside a memory-only snapshot (whose hot tier nothing evicts:
#                              #   both staged on disk), a simulated VM reboot (/run and the pool gone; TIGHT_REBOOTS,
#                              #   3) and the cold re-warm after each (the daemon start's
#                              #   pre-warm, or the spawn's), two builds started together
#                              #   (--wait-capacity: one waits for the other's room, both
#                              #   finish). Throughout: MemAvailable ≥ 256 MiB (sampled
#                              #   every 100 ms), no OOM kill (/proc/vmstat); at the end the pool holds
#                              #   only what the hot files left need.
#
# Run it after `build` (its snapshot is the first of the three).

# What `propel-engine setup` gives the smallest Mac (6 GiB), as MemAvailable inside it.
TIGHT_AVAIL_MIB=5734
TIGHT_SHM=3g
BALLOON_PID=$IT/balloon.pid
BALLOON_SUDO=$IT/balloon.sudo.pid
RAMWATCH_PID=$IT/ramwatch.pid
RAMWATCH=$IT/ramwatch.min

# `balloon_up LEAVE_MIB`: locks all of RAM but LEAVE_MIB (once caches are dropped) in a root
# process, so the kernel can neither reclaim nor swap it: MemAvailable stays at about LEAVE_MIB.
balloon_up() {
  local leave=$1 avail hold
  sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  avail=$(awk '$1 == "MemAvailable:" { print int($2 / 1024) }' /proc/meminfo)
  hold=$((avail - leave))
  [ "$hold" -gt 0 ] || { log "balloon: only $avail MiB available, nothing to hold"; return 0; }
  rm -f "$IT/balloon.ready"
  # Recorded at once: a balloon that never reports ready (a slow mlock) is still taken down.
  sudo python3 -I - "$hold" "$IT/balloon.ready" <<'PY' &
import ctypes, mmap, os, sys, time
n = int(sys.argv[1]) << 20
m = mmap.mmap(-1, n, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
buf = (ctypes.c_char * n).from_buffer(m)
libc = ctypes.CDLL(None, use_errno=True)
# mlock faults every page in and keeps it: never reclaimed, never swapped.
if libc.mlock(ctypes.c_void_p(ctypes.addressof(buf)), ctypes.c_size_t(n)) != 0:
    sys.exit("balloon: mlock of %d MiB: errno %d" % (n >> 20, ctypes.get_errno()))
with open(sys.argv[2], "w") as f:
    f.write(str(os.getpid()))
while True:
    time.sleep(3600)
PY
  echo $! > "$BALLOON_SUDO"
  local _
  for _ in $(seq 1 600); do
    [ -s "$IT/balloon.ready" ] && break
    sleep 0.1
  done
  [ -s "$IT/balloon.ready" ] || die "balloon: $hold MiB not locked within 60 s"
  cp "$IT/balloon.ready" "$BALLOON_PID"
  log "balloon: $hold MiB locked ($avail MiB were available): $(mem_line)"
}
balloon_down() {
  local f
  # The locker (its pid, once it reported, or as it is writing it), then the sudo before it.
  for f in "$BALLOON_PID" "$IT/balloon.ready" "$BALLOON_SUDO"; do
    [ -s "$f" ] && sudo kill "$(cat "$f")" 2> /dev/null
  done
  rm -f "$BALLOON_PID" "$IT/balloon.ready" "$BALLOON_SUDO"
  true
}

mem_line() { grep -E '^(MemAvailable|HugePages_(Total|Free|Rsvd))' /proc/meminfo | awk '{ print $1 $2 }' | paste -sd' '; }
avail_mib() { awk '$1 == "MemAvailable:" { print int($2 / 1024) }' /proc/meminfo; }
hot_state() { sp --json snapshots inspect "$1" | jq -r '.hot_state // "none"'; }
# OOM kills since boot (the kernel's own counter: a rotated dmesg loses none).
oom_count() { awk '$1 == "oom_kill" { print $2 }' /proc/vmstat; }
# 2 MiB pages Propel's hot files hold.
hot_file_pages() {
  sudo find /run/propel/hugetlbfs -maxdepth 1 -type f -printf '%s\n' 2> /dev/null \
    | awk '{ n += int(($1 + 2097151) / 2097152) } END { print n + 0 }'
}

# `hot_files_known TAG`: the hugetlbfs hot files are exactly the hot tiers the manifests record.
hot_files_known() {
  local want have
  want=$(sp --json snapshots ls | jq -r '.[] | select(.hot_state == "present") | "\(.id).mem"' | sort)
  have=$(sudo find /run/propel/hugetlbfs -maxdepth 1 -type f -printf '%f\n' | sort)
  [ "$want" = "$have" ] \
    || die "$1: the hot files aren't the recorded hot tiers: recorded $(paste -sd' ' <<< "$want"), there $(paste -sd' ' <<< "$have")"
}

# `at_mem TAG FILE MEM`: the instance in FILE is at its snapshot's state: the next /bump counts MEM.
at_mem() {
  probe "$2" /bump | jq -e --argjson mem "$3" '.mem == $mem' > /dev/null || die "$1: not at its own state"
}

# `rewarmed TAG FILE SNAPSHOT MEM`: SNAPSHOT, its hot tier gone, spawns from its disk tier at its
# own state: the next /bump counts MEM.
rewarmed() {
  local tag=$1 f=$2
  spawn_into "$f" "$3" || die "$tag: the re-warm"
  jq -e '.timings_ms.warm > 0' "$f" > /dev/null || { jq . "$f" >&2; die "$tag: it wasn't re-warmed"; }
  at_mem "$tag" "$f" "$4"
  kill_checked "$f"
}

# `lean_snap TAG FILE INSTANCE PARENT`: snaps INSTANCE (of snapshot PARENT) into FILE where neither
# a second hot tier nor a copy in RAM fits: done on PARENT's hot tier, staged on disk, the
# successor ready, PARENT left with its disk tier.
lean_snap() {
  local tag=$1 f=$2 inst=$3 parent=$4
  sp --json snap "$inst" > "$f" 2> "$f.err" || { cat "$f.err" >&2; die "$tag: refused or failed"; }
  jq -e --arg id "$inst" --arg p "$parent" '.instance.state == "ready" and .instance.id != $id
    and .snapshot.lineage.parent_snapshot == $p and .snapshot.hot_state == "present"
    and .memory.hot == "parent" and .memory.staging == "disk" and .memory.changed_bytes > 0' "$f" > /dev/null \
    || { jq . "$f" >&2; die "$tag: not done on its parent's hot tier, staged on disk"; }
  sp --json snapshots inspect "$parent" \
    | jq -e '.hot_state != "present" and .artifacts.mem.tiers.disk.state == "ready"' > /dev/null \
    || { sp --json snapshots inspect "$parent" | jq '{hot_state, artifacts}' >&2; die "$tag: $parent isn't left with its disk tier alone"; }
  hot_files_known "$tag"
  log "$tag: done: $(jq -c '{memory, timings_ms}' "$f") ($(mem_line))"
}

# The lowest MemAvailable (MiB) seen every 100 ms from `ramwatch_up` until `ramwatch_down`.
ramwatch_up() {
  avail_mib > "$RAMWATCH"
  (
    while :; do
      a=$(avail_mib)
      if [ "$a" -lt "$(cat "$RAMWATCH")" ]; then
        echo "$a" > "$RAMWATCH"
        log "ramwatch: MemAvailable $a MiB"
      fi
      sleep 0.1
    done
  ) &
  echo $! > "$RAMWATCH_PID"
}
ramwatch_down() {
  [ -s "$RAMWATCH_PID" ] || return 0
  kill "$(cat "$RAMWATCH_PID")" 2> /dev/null || true
  rm -f "$RAMWATCH_PID"
}

# The daemon's tmpfs as small as a Mac VM's: remounted, or mounted first (after a reboot the
# daemon mounts it only once it needs it, at 50 % of RAM). `shm_back` gives it its own size.
shm_tight() {
  daemon_wait
  sudo mkdir -p /run/propel/shm
  if mountpoint -q /run/propel/shm; then
    sudo mount -o remount,size="$TIGHT_SHM" /run/propel/shm
  else
    sudo mount -t tmpfs -o size="$TIGHT_SHM",mode=0755 tmpfs /run/propel/shm
  fi || die "IT-tight: /run/propel/shm at $TIGHT_SHM"
}
shm_back() {
  mountpoint -q /run/propel/shm && sudo mount -o remount,size=50% /run/propel/shm
  true
}

# `tight_build N [ARGS…]`: another snapshot of the IT recipe (the bake cached) into
# $IT/itt-buildN.json; its disk tier, if it gets one, written before the next step (an idle hot
# tier can only go once it is).
tight_build() {
  local n=$1 id
  shift
  sp --json build "$(cat "$IT/recipe-dir")" --force "$@" > "$IT/itt-build$n.json" 2> "$IT/itt-build$n.err" \
    || { cat "$IT/itt-build$n.err" >&2; die "IT-tight: build $n refused or failed at ~$TIGHT_AVAIL_MIB MiB"; }
  id=$(jq -r .id "$IT/itt-build$n.json")
  [[ " $* " == *" --store memory "* ]] || disk_ready "$id"
  log "IT-tight: build $n → $id, staged on $(jq -r .stats.staging "$IT/itt-build$n.json") ($(mem_line))"
  echo "$id"
}

# `refused_or_done TAG FILE INSTANCE CMD…`: CMD succeeds (prints "ok"), or is refused with
# capacity_exhausted (exit 7) leaving INSTANCE ready (prints "refused"), or (a snap --fork) made
# its checkpoint and refused only its forks (prints "checkpoint-only"); anything else fails.
refused_or_done() {
  local tag=$1 f=$2 inst=$3 rc=0
  shift 3
  sudo "$P" --json "$@" > "$f" 2> "$f.err" || rc=$?
  case $rc in
    0) echo ok ;;
    7)
      jq -e '.error.code == "capacity_exhausted"' "$f.err" > /dev/null 2>&1 \
        || { cat "$f.err" >&2; die "$tag: exit 7 without capacity_exhausted"; }
      # A checkpoint made, its successor ready, only its forks refused: INSTANCE was replaced.
      if jq -e 'has("fork_error") and .instance.state == "ready"' "$f" > /dev/null 2>&1; then
        log "$tag: the checkpoint was made, its forks refused cleanly"
        echo checkpoint-only
        return 0
      fi
      inst_json "$inst" | jq -e '.state == "ready"' > /dev/null \
        || { inst_json "$inst" >&2; die "$tag: refused, but $inst isn't ready any more"; }
      log "$tag: refused cleanly: $(jq -r '.error.message // empty' "$f.err" 2> /dev/null | head -1)"
      echo refused
      ;;
    *)
      cat "$f.err" >&2
      die "$tag: exit $rc (neither done nor a clean capacity refusal)"
      ;;
  esac
}

cmd_tight() {
  local a b c m f id vol=itt-world hp_boot oom0 ev fork min hot_left total grown since host
  local i t0 line rewarm pre waited
  local p=
  local -a pids=()
  daemon_flags
  trap 'for p in "${pids[@]}"; do kill "$p" 2> /dev/null; done; ramwatch_down; balloon_down; swaps_on; sp kill --all > /dev/null 2>&1; sp volumes rm --force itt-world > /dev/null 2>&1; shm_back; true' EXIT
  a=$(jq -r .id "$IT/build.json")
  disk_ready "$a"
  command -v zstd > /dev/null || die "IT-tight: zstd is missing"

  # The host at rest: the daemon stopped (its pool back to what its hot files hold), the pool's
  # size at boot, the OOM kills so far.
  sudo systemctl stop propel.service
  since=$(date '+%Y-%m-%d %H:%M:%S')
  hp_boot=$(($(hp Total) - $(hot_file_pages)))
  oom0=$(oom_count)
  log "IT-tight: at rest: $(mem_line); boot pool $hp_boot pages, $(hot_file_pages) in hot files"

  # 0. A 6 GiB Mac: what Propel's hot files hold counts as its own, the rest is ~5.6 GiB.
  swaps_off
  balloon_up $((TIGHT_AVAIL_MIB - $(hot_file_pages) * 2))
  shm_tight
  ramwatch_up
  health | jq -c '.memory_backing' >&2

  # 1. Three snapshots: each build needs its VM and staging copy, so it evicts an older idle
  # hot tier (whose disk tier is ready) rather than refuse.
  b=$(tight_build 2)
  c=$(tight_build 3)
  ev=0
  for id in "$a" "$b"; do
    [ "$(hot_state "$id")" = present ] || ev=$((ev + 1))
  done
  [ "$(hot_state "$c")" = present ] || die "IT-tight: the newest snapshot $c has no hot tier"
  [ "$ev" -gt 0 ] || die "IT-tight: three 2 GiB hot tiers at ~$TIGHT_AVAIL_MIB MiB, none evicted"
  sudo journalctl -u propel.service --since "$since" --no-pager -o cat | grep -E '(evicted|dropped) the idle hot tier' >&2 \
    || die "IT-tight: an eviction the daemon didn't log"
  log "IT-tight: three snapshots ($a $b $c), $ev hot tier(s) evicted"

  # 2. spawn → kill of the newest; then the oldest re-warms from disk, evicting what is idle.
  f=$IT/itt-1.json
  spawn_into "$f" "$c" || die "IT-tight: a lone instance of $c doesn't fit"
  kill_checked "$f"
  f=$IT/itt-2.json
  spawn_into "$f" "$a" || die "IT-tight: the re-warm of $a doesn't fit"
  jq -e '.timings_ms.warm > 0' "$f" > /dev/null || { jq . "$f" >&2; die "IT-tight: $a wasn't re-warmed"; }
  record "$f" itt
  kill_checked "$f"

  # 3. A volume: spawn → kill (the world flushed, the instance forgotten, its pages lingering)
  # → re-attached (a cold boot, admitted once the lingering pages are handed back) → hibernate
  # (never refused: its VM is there already, and its memory stages on disk if RAM is short) → wake.
  f=$IT/itt-vol.json
  spawn_into "$f" "$c" --volume "$vol" --name itt || die "IT-tight: spawn --volume"
  sp kill "$(id_of "$f")" > /dev/null || die "IT-tight: kill of the volume's instance"
  spawn_into "$f" --volume "$vol" --name itt || die "IT-tight: the volume's re-attach (a cold boot)"
  id=$(id_of "$f")
  hibernate_into "$IT/itt-hib.json" "$id"
  wake_into "$IT/itt-wake.json" "$id"
  restored "$IT/itt-wake.json" || { jq . "$IT/itt-wake.json" >&2; die "IT-tight: the wake was a cold boot"; }
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null || die "IT-tight: volumes rm"

  # 4. snap: neither a second hot tier nor a copy of the memory in RAM fits beside the instance.
  f=$IT/itt-snap.json
  spawn_into "$f" "$c" || die "IT-tight: the instance to snap"
  id=$(id_of "$f")
  probe "$f" /bump > /dev/null
  # Refused before the pause (a player past the forwarder, whom no drain moves): the instance
  # plays on and the hot tier the snap took over is its snapshot's again.
  t0=$(date '+%Y-%m-%d %H:%M:%S')
  # shellcheck disable=SC2034 # what `client` connects to
  host=$(jq -r '.ports[] | select(.guest == 25565) | .direct' "$f")
  client Stays "$IT/itt-stays.client" --no-transfer
  client_event "$IT/itt-stays.client" '.event == "play"' 60
  refused_code "IT-tight snap with a player left" 2 in_use "$IT/itt-snap0" sp --json snap "$id"
  inst_json "$id" | jq -e '.state == "ready"' > /dev/null || die "IT-tight: the refused snap left $id not ready"
  stop_clients "$IT/itt-stays.client"
  sudo journalctl -u propel.service --since "$t0" --no-pager -o cat \
    | grep "didn't use the hot tier of $c: it went back to it" >&2 || die "IT-tight: the refused snap never took $c's hot tier"
  [ "$(hot_state "$c")" = present ] || die "IT-tight: the refused snap kept $c's hot tier"
  hot_files_known "IT-tight refused snap"
  at_mem "IT-tight: $id after the refused snap" "$f" 2
  # Done; then the successor's, whose parent's disk tier is only just being written.
  lean_snap "IT-tight snap" "$IT/itt-snap1.json" "$id" "$c"
  jq .instance "$IT/itt-snap1.json" > "$f"
  at_mem "IT-tight: the successor" "$f" 3
  lean_snap "IT-tight second snap" "$IT/itt-snap2.json" "$(id_of "$f")" "$(jq -r .snapshot.id "$IT/itt-snap1.json")"
  jq .instance "$IT/itt-snap2.json" > "$f"
  at_mem "IT-tight: the second successor" "$f" 4
  disk_ready "$(jq -r .snapshot.id "$IT/itt-snap2.json")"
  # With a fork: whatever fits; a refusal never touches the instance.
  id=$(id_of "$f")
  fork=$(refused_or_done "IT-tight snap --fork 1" "$IT/itt-snap3.json" "$id" snap "$id" --fork 1)
  if [ "$fork" = ok ]; then
    jq -e '.instance.state == "ready" and (.forks | length) == 1 and .forks[0].state == "ready"' \
      "$IT/itt-snap3.json" > /dev/null || { jq . "$IT/itt-snap3.json" >&2; die "IT-tight: snap --fork 1's answer"; }
  fi
  hot_files_known "IT-tight snap --fork 1"
  sp kill --all > /dev/null
  # The first snapshot and the first checkpoint, both hot tiers handed on, restore what they were.
  rewarmed "IT-tight: $c after its snap" "$f" "$c" 1
  rewarmed "IT-tight: the first checkpoint" "$f" "$(jq -r .snapshot.id "$IT/itt-snap1.json")" 3

  # 5. A spawn while zstd compresses beside it (memory and CPU taken outside Propel).
  head -c 1536M /dev/urandom | zstd -T0 -3 -q -o "$IT/itt.zst" -f &
  local zp=$!
  f=$IT/itt-zstd.json
  spawn_into "$f" "$c" || die "IT-tight: the spawn beside zstd"
  wait "$zp" || die "IT-tight: zstd failed"
  rm -f "$IT/itt.zst"
  kill_checked "$f"

  # 5b. A memory-only snapshot's hot tier is its only copy, so nothing evicts it: beside it a VM
  # fits, a copy of that VM's memory in RAM doesn't. A hibernate's and a build's are staged on disk.
  m=$(tight_build m --store memory)
  f=$IT/itt-vol2.json
  spawn_into "$f" "$m" --volume "$vol" --name itt || die "IT-tight: spawn --volume beside a memory-only snapshot"
  id=$(id_of "$f")
  hibernate_into "$IT/itt-hib2.json" "$id"
  sp --json snapshots inspect "$(jq -r .snapshot "$IT/itt-hib2.json")" > "$IT/itt-hib2-snap.json"
  jq -e '.stats.staging == "disk"' "$IT/itt-hib2-snap.json" > /dev/null \
    || { jq .stats "$IT/itt-hib2-snap.json" >&2; die "IT-tight: the hibernate beside a memory-only snapshot wasn't staged on disk"; }
  wake_into "$IT/itt-wake2.json" "$id"
  restored "$IT/itt-wake2.json" || { jq . "$IT/itt-wake2.json" >&2; die "IT-tight: the wake from a disk-staged hibernate was a cold boot"; }
  probe "$IT/itt-wake2.json" /bump > /dev/null || die "IT-tight: the woken server doesn't answer"
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null || die "IT-tight: volumes rm"
  log "IT-tight: hibernate staged on disk: $(jq -c .timings_ms "$IT/itt-hib2.json") ($(mem_line))"
  id=$(tight_build d)
  jq -e '.stats.staging == "disk"' "$IT/itt-buildd.json" > /dev/null \
    || { jq .stats "$IT/itt-buildd.json" >&2; die "IT-tight: the build beside a memory-only snapshot wasn't staged on disk"; }
  [ "$(hot_state "$m")" = present ] || die "IT-tight: the memory-only $m lost its hot tier"
  hot_files_known "IT-tight build beside a memory-only snapshot"
  # Both restore what was built, the memory-only one from the only copy it has.
  f=$IT/itt-lean.json
  for i in "$m" "$id"; do
    spawn_into "$f" "$i" || die "IT-tight: the spawn of $i"
    at_mem "IT-tight: $i as built" "$f" 1
    kill_checked "$f"
    sp snapshots rm "$i" > /dev/null || die "IT-tight: snapshots rm $i"
  done

  # 6. The VM reboots ($TIGHT_REBOOTS times): /run (the hot files, Propel's record of its pool)
  # and the pool are gone. The daemon's start pre-warms $c (the last used) when it fits beside
  # nothing else, or the spawn re-warms it: either way one cold re-warm, timed.
  for i in $(seq 1 "${TIGHT_REBOOTS:-3}"); do
    sudo systemctl stop propel.service
    sudo umount /run/propel/hugetlbfs /run/propel/shm /run/propel/dump 2> /dev/null || true
    echo "$hp_boot" | sudo tee "$NR_HUGEPAGES" > /dev/null
    sudo rm -f /run/propel/hugepages.grown
    t0=$(date '+%Y-%m-%d %H:%M:%S')
    shm_tight
    f=$IT/itt-reboot$i.json
    spawn_into "$f" "$c" || die "IT-tight: the spawn after reboot $i"
    pre=false
    if jq -e '.timings_ms.warm > 0' "$f" > /dev/null; then
      rewarm=$(jq .timings_ms.warm "$f")
    elif line=$(sudo journalctl -u propel.service --since "$t0" --no-pager -o cat \
      | grep -o "pre-warmed $c from its disk tier in [0-9.]* ms" | tail -1) && [ -n "$line" ]; then
      rewarm=${line##* in }
      rewarm=${rewarm% ms}
      pre=true
    else
      jq . "$f" >&2
      die "IT-tight: no cold re-warm (at the spawn or the daemon's start) after reboot $i"
    fi
    record "$f" itt-reboot "{cold_rewarm_ms: $rewarm, prewarmed: $pre}"
    log "IT-tight: reboot $i: cold re-warm $rewarm ms ($([ "$pre" = true ] && echo "pre-warmed at start" || echo "at the spawn")), api→ready $(jq .timings_ms.api_to_ready "$f") ms"
    kill_checked "$f"
  done

  # 6b. Two builds started together (a 6 GiB Mac once refused all but one of them at once): both
  # VMs' RAM doesn't fit twice, so one waits in the capacity queue, says so once, and goes on
  # when the other's room (and then its new hot tier, its disk tier finished) is freed.
  pids=()
  for i in 4 5; do
    sp --json build "$(cat "$IT/recipe-dir")" --force --wait-capacity 10m > "$IT/itt-build$i.json" \
      2> "$IT/itt-build$i.err" < /dev/null &
    pids+=($!)
  done
  for i in 0 1; do
    # A failed one takes the other with it: its client gone, the daemon cancels that build too.
    wait "${pids[$i]}" || {
      kill "${pids[@]}" 2> /dev/null
      cat "$IT/itt-build$((i + 4)).err" >&2
      die "IT-tight: build $((i + 4)) of two at once failed"
    }
  done
  waited=$(cat "$IT/itt-build4.err" "$IT/itt-build5.err" | grep -c 'waiting for room: ' || true)
  [ "$waited" -ge 1 ] || { cat "$IT/itt-build4.err" "$IT/itt-build5.err" >&2; die "IT-tight: neither build waited for room"; }
  for i in 4 5; do
    disk_ready "$(jq -r .id "$IT/itt-build$i.json")"
  done
  log "IT-tight: two builds at once both finished ($waited wait(s) for room): $(grep -h 'waiting for room: ' "$IT"/itt-build[45].err | head -1)"

  # 7. Clean up; the pool holds what the hot files left need, and nothing Propel forgot.
  # Every snapshot but the build's (the four builds', the checkpoints').
  for id in $(sp --json snapshots ls | jq -r --arg a "$a" '.[] | select(.id != $a) | .id'); do
    sp snapshots rm "$id" > /dev/null || die "IT-tight: snapshots rm $id"
  done
  ramwatch_down
  sudo systemctl stop propel.service
  hot_left=$(hot_file_pages)
  total=$(hp Total)
  grown=$(sudo cat /run/propel/hugepages.grown 2> /dev/null || echo 0)
  # All Propel grew beyond what its hot files hold went back; what it records is what it grew.
  [ "$grown" -le "$hot_left" ] || die "IT-tight: Propel keeps $grown grown pages, its hot files hold $hot_left"
  [ "$total" -eq $((hp_boot + grown)) ] \
    || die "IT-tight: the pool holds $total pages, not the boot's $hp_boot + $grown Propel grew ($(mem_line))"
  min=$(cat "$RAMWATCH")
  [ "$min" -ge 256 ] || die "IT-tight: MemAvailable fell to $min MiB"
  [ "$(oom_count)" -eq "$oom0" ] || { sudo dmesg | grep -iE 'out of memory|oom-kill' | tail -5 >&2; die "IT-tight: the kernel OOM-killed"; }
  balloon_down
  swaps_on
  shm_back
  trap - EXIT
  jq -nc --arg runner "${RUNNER_LABEL:-local}" --argjson min "$min" --argjson ev "$ev" \
    --slurpfile s1 "$IT/itt-snap1.json" --slurpfile s2 "$IT/itt-snap2.json" --arg fork "$fork" \
    --slurpfile bd "$IT/itt-buildd.json" --argjson hib "$(jq .timings_ms.hibernate "$IT/itt-hib.json")" \
    --argjson hib2 "$(jq .timings_ms.hibernate "$IT/itt-hib2.json")" \
    --argjson waited "$waited" \
    '{it: "tight", runner: $runner, min_mem_available_mib: $min, build_evictions: $ev,
      snap_blink_ms: $s1[0].timings_ms.blink, snap_total_ms: $s1[0].timings_ms.total,
      snap2_blink_ms: $s2[0].timings_ms.blink, snap2_total_ms: $s2[0].timings_ms.total,
      fork: $fork, hibernate_ms: $hib, disk_staged_hibernate_ms: $hib2, disk_staged_build_ms: $bd[0].stats.critical_path_ms, concurrent_build_waits: $waited}' >> "$IT/results.jsonl"
  log "IT-tight: MemAvailable ≥ $min MiB throughout, no OOM kill; snap blinks $(jq .timings_ms.blink "$IT/itt-snap1.json") and $(jq .timings_ms.blink "$IT/itt-snap2.json") ms, --fork 1 $fork, $waited wait(s) for room by 2 builds at once"
}
