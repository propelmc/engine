# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-24: the servers of a snapshot share its memory (`file-4k`: a file on tmpfs in 2 MiB pages that they
# all map), which `auto` takes on bare metal. Sourced by run.sh.
#
# No CI runner is bare metal. The daemon is told that this one is, by the switch tests have for the host's
# facts (`PROPEL_FAKE_PROBE`): the runner's own, but for the hypervisor. So `auto` itself takes it, and
# nothing gives a user a way around the refusal. In a VM on a VM each small page costs dearly, so a start
# takes seconds here: what is checked is that it works, no time.

# How long anything may take to be ready.
IT24_WAIT=180s

# `metal_probe FILE`: this host's facts into FILE, as those of a host with no hypervisor under it.
metal_probe() {
  sp --json doctor > "$IT/it24-host.json" 2> "$IT/it24-host.err" || true
  jq -e '{linux: (.facts | .cpuid.hypervisor_bit = false | .cpuid.signature = null
    | .cpuid.hyperv_recommendations_eax = null | .detect_virt = "none")}' "$IT/it24-host.json" > "$1" \
    || { cat "$IT/it24-host.err" >&2; die "IT-24: doctor didn't say this host's facts"; }
  jq -e '.linux.thp_shmem // "" | test("\\[(always|within_size|advise|never|force)\\]")' "$1" > /dev/null \
    || die "IT-24: this kernel puts no tmpfs file into 2 MiB pages: $(jq -c .linux.thp_shmem "$1")"
}

shm_options() { findmnt -n -o OPTIONS /run/propel/shm; }

# `backed_by MODE`: the daemon runs on MODE.
backed_by() {
  health | jq -e --arg m "$1" '.memory_backing.mode == $m' > /dev/null \
    || { health | jq -c .memory_backing >&2; die "the daemon isn't on $1"; }
  log "$(health | jq -r '"\(.memory_backing.mode): \(.memory_backing.reason)"')"
}

# `up24 TAG FILE BUMP MODE`: the instance in FILE runs on MODE and is the server it should be: its game port
# answers, its database is at BUMP after one more bump, and a command runs.
up24() {
  local tag=$1 f=$2 bump=$3 mode=$4 got
  jq -e --arg m "$mode" '.state == "ready" and .memory_backing == $m' "$f" > /dev/null \
    || { jq . "$f" >&2; die "IT-24 $tag: not ready on $mode"; }
  "$P" ping "$(game_host "$f")" --json --timeout 60s > /dev/null || die "IT-24 $tag: no answer to a ping"
  got=$(curl -fsS --max-time 60 "$(probe_url "$f")/bump") || die "IT-24 $tag: /bump"
  jq -e --argjson b "$bump" '.ok == true and .dbBump == $b' <<< "$got" > /dev/null || die "IT-24 $tag: not at bump $bump: $got"
  sp exec "$(id_of "$f")" "say IT24-$tag" --expect "IT24-$tag" --timeout 60s > /dev/null || die "IT-24 $tag: exec"
  log "IT-24 $tag: ready in $(jq '.timings_ms.total // .timings_ms.load_to_slp' "$f") ms, $(anon_mib "$f") MiB of its own"
}

# What the VM in FILE has of its own, in MiB.
anon_mib() { sudo awk '$1 == "RssAnon:" { print int($2 / 1024) }' "/proc/$(jq .pid "$1")/status"; }

# The RAM that file takes, in MiB.
file_mib() { echo $(($(sudo stat -c %b "$1") / 2048)); }

# `snap24 FILE ID [ARGS…]`: a checkpoint of ID into FILE. A guest that stalls is refused before anyone is
# touched, and asked again.
snap24() {
  local f=$1 _
  shift
  for _ in 1 2 3 4 5; do
    sp --json snap "$@" --timeout "$IT24_WAIT" > "$f" 2> "$f.err" && return 0
    jq -e '.error.code == "server_busy"' "$f.err" > /dev/null || break
    sleep 5
  done
  cat "$f.err" >&2
  die "IT-24: snap $*"
}

# `says_pages ID SINCE`: the daemon's log since then says that nearly all the memory of snapshot ID is in 2 MiB
# pages, and that the zeros among its 2 GiB take none.
says_pages() {
  local line huge all
  line=$(sudo journalctl -u propel.service --since "@$2" --no-pager -o cat | grep -F "$1: its memory has" | tail -1) \
    || die "IT-24: the daemon doesn't say which pages the memory of $1 is in"
  log "IT-24: $line"
  read -r huge all < <(sed -E 's/.*its memory has ([0-9]+) of ([0-9]+) MiB.*/\1 \2/' <<< "$line")
  [ "$((huge * 10))" -ge "$((all * 9))" ] || die "IT-24: only $huge of $all MiB of $1 are in 2 MiB pages"
  [ "$all" -gt 0 ] && [ "$all" -lt 1900 ] || die "IT-24: the memory of $1 takes $all MiB"
}

# `cmd_it24 DIR`: DIR is what tests/fixtures/late/build.sh made.
cmd_it24() {
  local a b c hot_a hot_b f g id vol=it24-world snap t took probe=$IT/it24-probe.json row
  daemon_flags
  trap 'sp kill --all > /dev/null 2>&1; sp volumes rm --force it24-world > /dev/null 2>&1; true' EXIT
  metal_probe "$probe"
  a=$(jq -r .id "$IT/build.json")
  disk_ready "$a"
  f=$IT/it24-0.json
  spawn_into "$f" "$a" || die "IT-24: a spawn as this host has it"
  up24 before "$f" 1 hugetlb-2m
  kill_checked "$f"
  hot_a=$(hot_of "$a")
  sudo test -f "$hot_a" || die "IT-24: $a has no hot file"
  [ "$(hp Total)" -gt 0 ] || die "IT-24: no 2 MiB pages in the pool"

  # 1. The daemon dies, and the next one shares memory: what the first left in the pool goes, and the
  # pool with it. The tmpfs was mounted for small pages.
  daemon_crash
  sudo test -f "$hot_a" || die "IT-24: the crash took the hot file along"
  t=$(date +%s)
  DAEMON_ENV="PROPEL_FAKE_PROBE=$probe" daemon_flags
  backed_by file-4k
  sudo test ! -e "$hot_a" || die "IT-24: $hot_a stays, and nothing maps it"
  [ "$(hp Total)" = 0 ] || die "IT-24: $(hp Total) pages stay in the pool"
  [[ "$(shm_options)" == *huge=within_size* ]] || die "IT-24: /run/propel/shm is mounted $(shm_options)"

  # 2. Two servers at once on one file in RAM.
  f=$IT/it24-1.json
  g=$IT/it24-2.json
  spawn_into "$f" "$a" --timeout "$IT24_WAIT" || die "IT-24: the first spawn"
  spawn_into "$g" "$a" --timeout "$IT24_WAIT" || die "IT-24: the second spawn"
  up24 first "$f" 1 file-4k
  up24 second "$g" 1 file-4k
  hot_a=$(hot_of "$a")
  [[ $hot_a == /run/propel/shm/hot/* ]] || die "IT-24: $a's hot file is $hot_a"
  [ "$(hp Total)" = 0 ] || die "IT-24: servers that share memory took $(hp Total) pages of the pool"
  # Their own is a part of the 2 GiB each has.
  [ "$(anon_mib "$f")" -lt 1536 ] || die "IT-24: a server copied $(anon_mib "$f") MiB"
  says_pages "$a" "$t"
  sudo env PROPEL_FAKE_PROBE="$probe" "$P" --json doctor > "$IT/it24-doctor.json" || die "IT-24: doctor"
  row=$(jq -c '.checks[] | select(.id == "hot_files")' "$IT/it24-doctor.json")
  jq -e '.status == "pass" and (.summary | test("^[1-9][0-9]* of [0-9]+ MiB in 2 MiB pages"))' <<< "$row" > /dev/null \
    || die "IT-24: doctor says of the hot files: ${row:-nothing}"
  jq -e '.checks[] | select(.id == "hugepages") | .status == "pass" and (.summary | startswith("not needed"))' \
    "$IT/it24-doctor.json" > /dev/null || die "IT-24: doctor asks for a pool nobody takes from"

  # 3. A reset goes back to the snapshot, whatever the other server did.
  sp --json reset "$(id_of "$g")" --timeout "$IT24_WAIT" > "$IT/it24-3.json" || die "IT-24: reset"
  up24 reset "$IT/it24-3.json" 1 file-4k
  kill_inst "$IT/it24-3.json"

  # 4. A checkpoint goes on where the server was, and a second one starts from there.
  # (The dump reads the whole file: what is zero there takes no RAM for it.)
  took=$(file_mib "$hot_a")
  snap24 "$IT/it24-snap.json" "$(id_of "$f")" --fork 1
  [ "$(file_mib "$hot_a")" -le $((took + 64)) ] \
    || die "IT-24: the checkpoint made $a's hot file take $(file_mib "$hot_a") MiB, not $took"
  jq -e '.memory.hot == "fresh" and .memory.staging == "ram"' "$IT/it24-snap.json" > /dev/null \
    || { jq -c .memory "$IT/it24-snap.json" >&2; die "IT-24: the checkpoint's memory"; }
  jq .instance "$IT/it24-snap.json" > "$IT/it24-4.json"
  jq '.forks[0]' "$IT/it24-snap.json" > "$IT/it24-5.json"
  up24 successor "$IT/it24-4.json" 2 file-4k
  up24 fork "$IT/it24-5.json" 2 file-4k
  c=$(jq -r .snapshot.id "$IT/it24-snap.json")
  [[ "$(hot_of "$c")" == /run/propel/shm/hot/* ]] || die "IT-24: the checkpoint's hot file is $(hot_of "$c")"
  says_pages "$c" "$t"
  disk_ready "$c"
  kill_inst "$IT/it24-4.json"
  kill_inst "$IT/it24-5.json"

  # 5. A world sleeps and wakes.
  f=$IT/it24-6.json
  spawn_into "$f" "$a" --volume "$vol" --name it24 --timeout "$IT24_WAIT" || die "IT-24: spawn --volume"
  id=$(id_of "$f")
  marker "$id" slept
  hibernate_into "$IT/it24-h.json" "$id" --timeout "$IT24_WAIT"
  snap=$(jq -r .snapshot "$IT/it24-h.json")
  asleep_ok "IT-24" "$id" "$vol" "$snap" "$(vol_json "$vol" | jq .generation)" > /dev/null
  wake_into "$IT/it24-7.json" "$id" --timeout "$IT24_WAIT"
  restored "$IT/it24-7.json" || { jq . "$IT/it24-7.json" >&2; die "IT-24: the wake didn't restore"; }
  [ "$(markers "$id")" = slept ] || die "IT-24: the world lost its marker"
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null

  # 6. A layered build: its base takes no RAM, and what is made of that is shared like any other.
  # shellcheck disable=SC2154 # run.sh sets `here`
  sudo python3 -B "$here/layers.py" "$P" "$IT/layers" "$1" shared | tee "$IT/it24-layers.txt" >&2
  says_pages "$(tail -n 1 "$IT/it24-layers.txt" | jq -r .snapshot)" "$t"

  # 7. A build's memory becomes the hot file. The daemon dies before (or just as) its disk tier is written,
  # and the next one is on the pool again: it finishes that tier, then the file on the tmpfs goes.
  sp --json build "$(cat "$IT/recipe-dir")" --force > "$IT/it24-build.json" 2> "$IT/it24-build.err" \
    || { cat "$IT/it24-build.err" >&2; die "IT-24: a build"; }
  b=$(jq -r .id "$IT/it24-build.json")
  hot_b=$(hot_of "$b")
  [[ $hot_b == /run/propel/shm/hot/* ]] || die "IT-24: the build's hot file is $hot_b"
  says_pages "$b" "$t"
  daemon_crash
  sudo test -f "$hot_b" || die "IT-24: the crash took the build's hot file along"
  daemon_flags
  backed_by hugetlb-2m
  sudo test ! -e "$hot_a" || die "IT-24: $hot_a stays, and nothing maps it"
  disk_ready "$b"
  hot_gone "$hot_b" || die "IT-24: $hot_b stays with its disk tier written"
  f=$IT/it24-8.json
  spawn_into "$f" "$b" || die "IT-24: the spawn after the way back"
  up24 after "$f" 1 hugetlb-2m
  # Its end would give back nothing that is missing when the machine runs out of memory.
  [ "$(cat "/proc/$(jq .pid "$f")/oom_score_adj")" = 0 ] || die "IT-24: a server in 2 MiB pages goes as early as others"
  [[ "$(hot_of "$b")" == /run/propel/hugetlbfs/* ]] || die "IT-24: $b's hot file is $(hot_of "$b")"
  [ -z "$(sudo find /run/propel/shm/hot -type f)" ] || { sudo ls -la /run/propel/shm/hot >&2; die "IT-24: hot files stay on the tmpfs"; }
  [[ "$(shm_options)" != *huge=* ]] || die "IT-24: /run/propel/shm stays mounted $(shm_options)"
  kill_checked "$f"
  trap - EXIT
  log "IT-24: 2 servers on one snapshot, a reset, a checkpoint with a fork, a sleep and a wake, a layered build, a build; there and back"
}
