# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-28: a host whose free memory is in small pieces (docs/v0.1-spec.md §6.2). Sourced by run.sh.
#
# The 2 MiB pool can't grow there, though gigabytes are free: tests/it/pin.c takes all free memory for a moment and
# keeps a page of each block. A server of the first snapshot runs all along, in 2 MiB pages: so its hot tier stays, and
# the pool has no pages left over from one that ended.
#
# (a) A server falls back to 4 KiB pages, and its answer says why; so do Health and doctor.
#     So does a layered build (layers.py), whose base takes no RAM and stays, and a server of it.
# (b) The host has large pieces again, but too little memory for a server in 2 MiB pages: another one is refused, a
#     reset of the one on small pages isn't. It stays on them. So does the layered snapshot's server.
# (c) So does the successor of its checkpoint, whose hot tier gets its 2 MiB pages.
# (d) The server in 2 MiB pages is checkpointed in pieces: the hot tier is in small pages, and the successor too. What
#     its predecessor had of the pool goes back.
# (e) That snapshot starts where there is room for a server, but not to copy its hot tier too: beside it, as it is.
# (f) With memory again, the next one is in 2 MiB pages, and Health has nothing more to say.
# (g) The host's setting for proactive compaction is what it was. A daemon that ends, and one that starts after another
#     was killed, sets it back to what the record of a pause says.
#
# Only for a machine that nobody else uses, as CI's are: set IT_ALONE=1 elsewhere.

PIN=$IT/propel-pin

# `pin_up`: free memory stays free, but in small pieces.
pin_up() {
  sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  sudo "$PIN" 0 > "$PIN.out" &
  local _
  for _ in $(seq 1 600); do
    [ -s "$PIN.out" ] && break
    sleep 0.1
  done
  [ -s "$PIN.out" ] || die "pin: not ready within 60 s"
  log "$(cat "$PIN.out"), $(pieces) free now: $(mem_line)"
}
pin_down() {
  sudo pkill -x propel-pin 2> /dev/null || true
  local _
  for _ in $(seq 1 100); do
    pgrep -x propel-pin > /dev/null || return 0
    sleep 0.1
  done
  die "pin: still there after 10 s"
}

# `tidy`: what is free is in large pieces again. It isn't by itself once `pin_down` let go: what was read and allocated
# meanwhile lies all over it, and the daemon moves memory together every 5 minutes at most.
tidy() {
  local was
  was=$(pieces)
  sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  echo 1 | sudo tee /proc/sys/vm/compact_memory > /dev/null
  log "tidied: $was free pieces of 2 MiB before, $(pieces) now: $(mem_line)"
}
# How many pieces of 2 MiB are free (the last two columns are those of 2 and of 4 MiB).
pieces() { awk '{ n += $(NF - 1) + 2 * $NF } END { print n + 0 }' /proc/buddyinfo; }

# `set_back TAG`: a daemon's end and its start set proactive compaction back from 0 to what the record says it was. The
# record is written here: only a guest that boots on small pages under nested KVM has a daemon write one.
set_back() {
  local now=/proc/sys/vm/compaction_proactiveness rec=/run/propel/compaction_proactiveness.was was what
  was=$(cat "$now")
  for what in stop start; do
    echo "$(cat /proc/sys/kernel/random/boot_id) 35" | sudo tee "$rec" > /dev/null
    echo 0 | sudo tee "$now" > /dev/null
    [ "$what" = start ] || sp doctor --json | jq -e '.checks[] | select(.id == "compaction") | .summary | contains("it was 35")' > /dev/null \
      || die "$1: doctor doesn't say what it was"
    sudo systemctl "$what" propel.service
    [ "$what" = stop ] || daemon_wait
    [ "$(cat "$now")" = 35 ] || die "$1: after the daemon's $what it is $(cat "$now"), not 35"
    ! sudo test -e "$rec" || die "$1: after the daemon's $what its record is still there"
  done
  echo "$was" | sudo tee "$now" > /dev/null
  log "$1: proactive compaction is set back by a daemon that ends, and by the next one"
}

# `left MIB`: the host has MIB left, whatever it was held to before (`all`: all it has), in large pieces. What a balloon
# had may come back seconds after its process is gone, and the next one is sized by what is there, as `pin_up` is.
left() {
  local pid had=0 back=0 _
  pid=$(cat "$BALLOON_PID" 2> /dev/null || true)
  [ -z "$pid" ] || had=$(awk '$1 == "VmLck:" { print int($2 / 1024) }' "/proc/$pid/status")
  [ "$had" -eq 0 ] || back=$(($(avail_mib) + had * 9 / 10))
  balloon_down
  for _ in $(seq 1 300); do
    [ "$(avail_mib)" -lt "$back" ] || break
    sleep 0.1
  done
  [ "$(avail_mib)" -ge "$back" ] || die "balloon: its $had MiB aren't back after 30 s: $(mem_line)"
  [ "$1" = all ] || balloon_up "$1"
  tidy
}

# `backed TAG FILE FILTER BACKING [REASON]`: the instance at FILTER in FILE is ready, on BACKING, and says REASON (how
# it starts; none: nothing).
backed() {
  jq -e --arg on "$4" --arg why "${5:-}" "$3"' | .state == "ready" and .memory_backing == $on
    and (if $why == "" then has("memory_backing_reason") | not else .memory_backing_reason | startswith($why) end)' "$2" > /dev/null \
    || { jq . "$2" >&2; die "$1: not on $4 (${5:-no reason})"; }
}

# `hot_kind SNAPSHOT`: what its hot tier is on.
hot_kind() { sp --json snapshots inspect "$1" | jq -r '.artifacts.mem.tiers.hot.kind // "none"'; }

# `it28 DIR`: DIR has the plugins that tests/fixtures/late/build.sh made.
cmd_it28() {
  local why='the host could make only ' its='the host could make too few 2 MiB pages for its snapshot'
  local a b c first=$IT/it28-first.json f=$IT/it28-small.json r=$IT/it28-reset.json s=$IT/it28-snap.json oom0 pool compaction
  local l=$IT/it28-layered.json
  if [ "${GITHUB_ACTIONS:-}" != true ] && [ "${IT_ALONE:-}" != 1 ]; then
    die "IT-28 takes all of the machine's memory for a moment: only on one that nobody else uses (IT_ALONE=1)"
  fi
  daemon_flags
  trap 'pin_down; balloon_down; swaps_on; sp kill --all > /dev/null 2>&1; true' EXIT
  gcc -O2 -Wall -o "$PIN" tests/it/pin.c
  swaps_off
  oom0=$(oom_count)
  compaction=$(cat /proc/sys/vm/compaction_proactiveness)
  a=$(jq -r .id "$IT/build.json")
  disk_ready "$a"
  health | jq -e '.memory_backing | .mode == "hugetlb-2m" and (has("instead") | not)' > /dev/null \
    || { health | jq .memory_backing >&2; die "IT-28: this host isn't on 2 MiB pages to begin with"; }
  spawn_into "$first" "$a" || die "IT-28: the first server"
  backed "IT-28: the first server" "$first" . hugetlb-2m
  at_mem "IT-28: the first server" "$first" 1

  # (a)
  pin_up
  spawn_into "$f" "$a" || die "IT-28 (a): refused, though there are gigabytes in small pages"
  backed "IT-28 (a)" "$f" . uffd-4k "$why"
  at_mem "IT-28 (a)" "$f" 1
  health | jq -e '.memory_backing.instead == "uffd-4k"' > /dev/null || die "IT-28 (a): Health doesn't say so"
  sp doctor --json | jq -e '.checks[] | select(.id == "huge_page_pool") | .status == "warn"' > /dev/null || die "IT-28 (a): doctor doesn't say so"
  log "IT-28 (a): on small pages: $(jq -c '{memory_backing_reason, timings_ms}' "$f")"

  # shellcheck disable=SC2154 # run.sh sets `here`
  sudo python3 -B "$here/layers.py" "$P" "$IT/layers" "$1" pieces | tee "$IT/it28-layers.txt" >&2

  # (b)
  pin_down
  left 1400
  refused_code "IT-28 (b): another server in 2 MiB pages" 7 capacity_exhausted "$IT/it28-other" sp --json spawn "$a"
  sp --json reset "$(id_of "$f")" > "$r" 2> "$r.err" || { cat "$r.err" >&2; die "IT-28 (b): the reset was refused"; }
  backed "IT-28 (b)" "$r" . uffd-4k "$why"
  at_mem "IT-28 (b)" "$r" 1
  log "IT-28 (b): reset with 1400 MiB left: $(jq -c .timings_ms "$r")"
  sp --json reset layers-shared-it > "$l" 2> "$l.err" || { cat "$l.err" >&2; die "IT-28 (b): the reset of a layered snapshot's server was refused"; }
  backed "IT-28 (b), layered" "$l" . uffd-4k "$why"
  log "IT-28 (b): and of a layered snapshot's server: $(jq -c .timings_ms "$l")"
  sp kill layers-shared-it > /dev/null
  # The daemon may be about to remove the base itself.
  for b in $(tail -n 1 "$IT/it28-layers.txt" | jq -r '.snapshots[]'); do
    sp snapshots rm "$b" > /dev/null 2>&1 || true
  done

  # (c)
  # The checkpoint takes 3100 MiB beside the servers there. What is left is up to 500 off: it is measured while memory
  # of what just ended still comes back.
  left 4000
  sp --json snap "$(id_of "$r")" > "$s" 2> "$s.err" || { cat "$s.err" >&2; die "IT-28 (c): the checkpoint was refused"; }
  backed "IT-28 (c)" "$s" .instance uffd-4k "$why"
  b=$(jq -r .snapshot.id "$s")
  [ "$(hot_kind "$b")" = hugetlbfs ] || die "IT-28 (c): the checkpoint's hot tier is on $(hot_kind "$b")"
  jq .instance "$s" > "$f"
  at_mem "IT-28 (c)" "$f" 2
  left all
  # Idle, its hot tier would go for the pages that (d) lacks.
  sp kill "$(id_of "$f")" > /dev/null
  sp snapshots rm "$b" > /dev/null || die "IT-28 (c): snapshots rm"
  log "IT-28 (c): snap with 4000 MiB left: $(jq -c '{memory, timings_ms}' "$s")"

  # (d) A second one of the first snapshot: its hot tier can't be handed over.
  spawn_into "$f" "$a" || die "IT-28 (d): a second server"
  backed "IT-28 (d): with memory again" "$f" . hugetlb-2m
  pool=$(hp Total)
  pin_up
  sp --json snap "$(id_of "$first")" > "$s" 2> "$s.err" || { cat "$s.err" >&2; die "IT-28 (d): the checkpoint was refused"; }
  backed "IT-28 (d)" "$s" .instance uffd-4k "$its"
  c=$(jq -r .snapshot.id "$s")
  [ "$(hot_kind "$c")" = tmpfs ] || die "IT-28 (d): the checkpoint's hot tier is on $(hot_kind "$c")"
  jq .instance "$s" > "$first"
  at_mem "IT-28 (d)" "$first" 2
  [ "$(hp Total)" -le $((pool - 1024)) ] || die "IT-28 (d): of $pool pages the predecessor's 1024 are still in the pool ($(mem_line))"
  pin_down
  disk_ready "$c"
  log "IT-28 (d): snap in pieces: $(jq -c '{memory, timings_ms}' "$s") ($(mem_line))"

  # (e)
  sp kill "$(id_of "$first")" > /dev/null
  left 3000
  spawn_into "$first" "$c" || die "IT-28 (e): refused, though there is room beside its hot tier"
  backed "IT-28 (e)" "$first" . uffd-4k "$its"
  at_mem "IT-28 (e)" "$first" 2
  [ "$(hot_kind "$c")" = tmpfs ] || die "IT-28 (e): its hot tier is on $(hot_kind "$c")"
  left all

  # (f)
  sp kill --all > /dev/null
  spawn_into "$first" "$c" || die "IT-28 (f): with memory again"
  backed "IT-28 (f)" "$first" . hugetlb-2m
  [ "$(hot_kind "$c")" = hugetlbfs ] || die "IT-28 (f): its hot tier is on $(hot_kind "$c")"
  health | jq -e '.memory_backing | has("instead") | not' > /dev/null || die "IT-28 (f): Health still has an \`instead\`"
  kill_checked "$first"
  sp snapshots rm "$c" > /dev/null || die "IT-28: snapshots rm"
  [ "$(oom_count)" -eq "$oom0" ] || { sudo dmesg | grep -iE 'out of memory|oom-kill' | tail -5 >&2; die "IT-28: the kernel OOM-killed"; }

  # (g)
  [ "$(cat /proc/sys/vm/compaction_proactiveness)" = "$compaction" ] || die "IT-28 (g): proactive compaction was $compaction before the servers, and is $(cat /proc/sys/vm/compaction_proactiveness)"
  set_back "IT-28 (g)"
  swaps_on
  trap - EXIT
  jq -nc --arg runner "${RUNNER_LABEL:-local}" --slurpfile r "$r" --slurpfile s "$s" \
    '{it: "it28", runner: $runner, small_reset_ms: $r[0].timings_ms.api_to_ready, small_snap_blink_ms: $s[0].timings_ms.blink}' >> "$IT/results.jsonl"
}
