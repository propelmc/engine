#!/usr/bin/env bash
# shellcheck disable=SC2024 # outputs belong to the runner user, not root
# The integration tests of spec §7.2, one per subcommand, run by kvm-it.yml's `restore` and
# `daemon` jobs from the repo root after `build`. Every command talks to systemd's
# `propel.service` (socket-activated, as `propel-engine setup` installs it); an IT that needs other
# `propel-engine serve` flags restarts it with them (lib.sh `daemon_flags`).
#
#   run.sh build RECIPE_DIR      # propel-engine build of the IT snapshot (mock network up first)
#   run.sh rebuild RECIPE_DIR    # after build: a plugin rebuild (PropelProbe.jar changed), timed,
#                                #   its snapshot removed again
#   run.sh it1 RECIPE_DIR        # prepare: a cold build (bake uncached) ≤ 120 s, the second one
#                                #   cached, a forced one's critical path on the cached bake ≤ 45 s;
#                                #   its snapshots are removed again (kvm-acceptance.yml)
#   run.sh it2 [N]               # spawn → ladder → kill, N times (CI gate: load→SLP median
#                                #   ≤ 200 ms, p95 ≤ 270 ms; API→ready median ≤ 230 ms; median ≤ 1.3 ×
#                                #   that of restores without the renewal, in turns)
#   run.sh it3 [N]               # rollback: nothing of the previous instance survives; files
#                                #   intact; Java draws text
#   run.sh it4 OFFSET N WATCH_S  # clock step: timers, nanoTime, wall, DNS, TLS over a watch
#   run.sh it4snap               # --clock-from snapshot: no jump, after a reset either
#   run.sh it7-native SERVER_DIR # native Paper on as many CPUs and chunk workers as a server gets: the
#                                #   bench baseline
#   run.sh it7 [BACKING]         # a restored instance running the same bench (daemon forced to
#                                #   BACKING unless auto)
#   run.sh it8 [N]               # forced-uffd daemon: IT-2 N times (CI gate: median ≤ 450 ms, and
#                                #   IT-2's ≤ 1.3 ×)
#   run.sh it9 [N]               # 2 clones' random numbers: all differ with injection on but a
#                                #   seeded Random's; with it off the plugin's own repeat
#   run.sh it10                  # tampered fingerprint/expiry → snapshot_stale; --rebuild-stale
#   run.sh it11                  # evicted hot tier rehydrates on spawn; a bad chunk fails it
#   run.sh it12                  # backing guards (env_unsupported, exit 8) on faked hosts
#   run.sh it5                   # spawn --count 4: ladders, concurrent chunk-gen, a 5th → exit 7
#   run.sh it13 [N]              # zero-kick reset: a joined player is transferred, held and spliced
#                                #   into the new instance, N times; then N 0-player resets; then
#                                #   IT13_JOINS (20) restores' first joins (SLP → Play median
#                                #   ≤ 250 ms, p95 < 1 s)
#   run.sh it13into              # a reset into another snapshot and back: other plugins, more memory,
#                                #   one more port, the same address; what it refuses touches nobody
#   run.sh it6 RECIPE_DIR        # daemon crash & cleanup (a)–(e); RECIPE_DIR is the IT recipe's
#   run.sh it14 [N]              # volumes: a cold boot and a restore in another instance dir write
#                                #   the volume (G-DRV); N mutate → hibernate → wake cycles (+7d
#                                #   from the 3rd), generation +1 per wake, the superseded snapshot
#                                #   stale; a final kill → re-attach cold-boots the flushed world
#                                #   and so does a sleep without the flush plugin
#   run.sh it15                  # 3 concurrent wakes → 1 restore; kill keeps the volume; volumes
#                                #   rm in_use while attached; a deleted hibernate snapshot and a
#                                #   daemon SIGKILL both cold-boot (no stale RAM)
#   run.sh it15w                 # world safety: a disposable --replace over a live volume
#                                #   instance saves its world first; a kill whose save fails is
#                                #   refused (exit 9) until --force; a player past the forwarder
#                                #   refuses a hibernate; a JVM killed in the guest ends the
#                                #   instance (volume: stopped; disposable: crashed, its tail);
#                                #   a re-attach restoring a hibernate snapshot pushes past its
#                                #   metadata version; a daemon restart saves the world first; one
#                                #   that hangs isn't put to sleep and runs on; a wake and a kill
#                                #   call a hibernate off
#   run.sh it16                  # wake on join: 30 SLPs asleep (no VM, p99 ≤ 5 ms), 4 logins → 1
#                                #   wake, the cold-boot Disconnect and Starting…, the allowlist, a
#                                #   daemon restart keeping the gateway
#   run.sh it17                  # snap with 2 players: transferred, the successor/a reset/a fork/a
#                                #   fresh spawn at the checkpoint, a volume refused; IT17_SNAPS (8)
#                                #   snaps with no player (blink and the post-snap spawn's
#                                #   p50/p95/p99); no warmup trace
#                                #   on a restore, no warmup player file after a stop; 2 clones'
#                                #   metadata, a long poll woken < 200 ms
#   run.sh it18                  # online mode against a mock session server: Play on a spawn, a
#                                #   zero-kick reset, a wake on join and a +24h restore
#   run.sh it22 PAYLOAD          # server variants (tests/it/variants.sh): folia, purpur, fabric,
#                                #   custom paper, velocity built, joined, reset, rolled back, +24h
#   run.sh it22net               # a network group: Velocity → Paper, one way (variants.sh)
#   run.sh it14fabric [N]        # IT-14 on Fabric (save-all flush) (variants.sh)
#   run.sh it19a [N]             # remote paging (tests/it/remote.sh): wake → Play from a local disk
#                                #   tier, lazily from an S3 store (4 Gbit, 1.5 ms) and after a whole
#                                #   download, N rounds; lazy's median ≤ 0.9 × the download's
#   run.sh it19b                 # remote failures: a corrupt chunk crashes (ephemeral) or stops (a
#                                #   volume, then a cold boot), an outage mid-session or while its
#                                #   memory is saved, a pre-fork failure keeps it asleep; leases;
#                                #   prune --remote
#   run.sh it19c [N]             # wakes from a far store (50 and 120 ms per request, and 120 ms away)
#                                #   and over a slow link (100 Mbit), N of each
#   run.sh it21 [N] [RB]         # the gVisor backend (tests/it/gvisor.sh): N restores with the
#                                #   ladder (load→SLP gated), a Play join, exec, logs, metadata and
#                                #   control, a zero-kick reset with a player, RB rollbacks, the
#                                #   refusals, RAM admission N+1; no runsc, null-netns, propel-g left
#   run.sh it23 DIR [SERVER …]   # plugins loaded into running servers (late.py), Paper 26.3,
#                                #   1.21.11 and 1.21.4: four real ones and those that
#                                #   tests/fixtures/late/build.sh made in DIR; refusals, a snap, a reset,
#                                #   failures
#   run.sh it24 DIR              # servers that share their snapshot's memory (tests/it/shared.sh), as
#                                #   on bare metal: 2 at once, a reset, a checkpoint and its fork, a
#                                #   world's sleep and wake, a layered build with a plugin from DIR and 2
#                                #   servers of it, a build; the hot files of the backing before go at
#                                #   the daemon's start, there and back
#   run.sh it25 DIR [SERVER]     # layered builds (layers.py): one server built over and over as its plugins,
#                                #   from DIR, change; what each build has to have, a world made of one;
#                                #   plugins that a running server may not do right by; two recipes in
#                                #   turn; one of 1 GiB, also with its heap full; a server with four real
#                                #   ones; what is registered in layered servers and in ones built whole;
#                                #   the build times. `it25 DIR PART …` for only some of it
#   run.sh it26                  # servers counted with what they are expected to use (tests/it/room.sh), on
#                                #   a machine of 7 GiB (a cgroup): how many start, whole and expected; all
#                                #   use their room at once; next to nothing left (said once; no start, no
#                                #   checkpoint, no wake; a hibernate and a reset go through); the kernel
#                                #   ends a build, then the biggest server, never the daemon
#   run.sh it27 PAYLOAD          # small servers (tests/it/small.sh): 1 GiB gets Paper 1.21.11 and 26.3
#                                #   through their first start, and a player onto it; 512 MiB is told
#                                #   that the memory is what it lacks
#   run.sh it28 DIR              # free memory in small pieces (tests/it/pieces.sh): a server falls back to 4 KiB
#                                #   pages, and so does a layered build (layers.py, with the plugins that
#                                #   tests/fixtures/late/build.sh wrote to DIR); their resets and a
#                                #   checkpoint's successor stay on them where there is too little memory
#                                #   for others; a checkpoint, and a start beside its hot tier, in small
#                                #   pages; 2 MiB pages again
#   run.sh it29 REALM            # a server software that Propel doesn't know (tests/it/other.sh; REALM is its
#                                #   jar, of tests/fixtures/realm): it never logs `Done (`, and is built by its
#                                #   answers to status pings, or by the line that the recipe names; a world
#                                #   of it sleeps and stops only if it is seen to be saved
#   run.sh upgrade               # IT-upgrade: the upgrade sequence starts the daemon over a killed
#                                #   one's hot snapshot (counted as Propel's; a spawn at once); with
#                                #   memory held outside Propel it evicts the older of two hot tiers
#                                #   to start, and the other once unused; a cooled one
#                                #   goes at once, unless it is in use; a stop leaves none, the
#                                #   next start pre-warms one; a plain prune removes expired, stale and leftovers but
#                                #   never what a live or an asleep instance uses
#   run.sh tight                 # IT-tight (tests/it/tight.sh): a VM of 6 GiB (~5.6 GiB
#                                #   MemAvailable, a 3 GiB shm): 3 snapshots, re-warms, a volume's
#                                #   wake and hibernate, snaps on their parent's hot tier, --fork
#                                #   (done or refused cleanly), a hibernate and a build staged on disk beside a
#                                #   memory-only snapshot, a VM reboot, 2 builds at once (one waits for room);
#                                #   MemAvailable ≥ 256 MiB, no OOM kill, the pool back
#   run.sh leftovers             # nothing of any instance is left
#   run.sh summary               # markdown metrics from results.jsonl
#   run.sh percentiles [FILE…]   # the p50/p95/p99 table of the headline latencies (a markdown
#                                #   table) over results.jsonl, or over FILE… (kvm-it's summary job)
#   run.sh acceptance            # every metric of this run as one JSON object (acceptance.json)
#   run.sh strays                # what a run left running (instances, VMs, native Paper)
#   run.sh cleanup               # stop all of that and the mock network, for a rerun
#
# `build` and every `it*` refuse to start over a previous run's leftovers (`strays`); after a
# failed or interrupted run, `cleanup` clears them. Nothing cleans up on exit: a failed run's
# state is what CI's diagnostics step reports.
#
# Env: PROPEL (binary), IT (scratch dir), RUNNER_LABEL (summary tag).

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=tests/it/lib.sh
. "$here/lib.sh"
# shellcheck source=tests/it/variants.sh
. "$here/variants.sh"
# shellcheck source=tests/it/remote.sh
. "$here/remote.sh"
# shellcheck source=tests/it/gvisor.sh
. "$here/gvisor.sh"
# shellcheck source=tests/it/tight.sh
. "$here/tight.sh"
# shellcheck source=tests/it/shared.sh
. "$here/shared.sh"
# shellcheck source=tests/it/room.sh
. "$here/room.sh"
# shellcheck source=tests/it/small.sh
. "$here/small.sh"
# shellcheck source=tests/it/pieces.sh
. "$here/pieces.sh"
# shellcheck source=tests/it/other.sh
. "$here/other.sh"

SNAP=it
FAKE_PROBE=crates/propel-core/tests/golden/fake-probe
MOCK=$IT/mocknet

hp() { awk -v k="HugePages_$1:" '$1 == k { print $2 }' /proc/meminfo; }

# Host counters that may explain a restore-latency drift (recorded per IT-2 cycle).
host_state() {
  local vm
  vm=$(awk '$1 ~ /^(compact_stall|compact_fail|htlb_buddy_alloc_success|thp_fault_alloc|pgmajfault|nr_free_pages)$/ { printf "%s\"%s\":%s", (n++ ? "," : ""), $1, $2 }' /proc/vmstat)
  jq -n --argjson vm "{$vm}" \
    --arg hp "$(grep -E '^HugePages_(Total|Free|Rsvd|Surp)' /proc/meminfo | awk '{print $2}' | paste -sd' ')" \
    --arg cg "$(paste -sd' ' /sys/fs/cgroup/cgroup.stat)" \
    --arg ct "$(sudo conntrack -C 2> /dev/null || echo -)" \
    --arg la "$(cut -d' ' -f1-3 /proc/loadavg)" \
    --arg procs "$(pgrep -c -x firecracker || true)" \
    --arg kvm "$(sudo find /sys/kernel/debug/kvm -mindepth 1 -maxdepth 1 -type d 2> /dev/null | wc -l)" \
    --arg threads "$(ps -eLf --no-headers | wc -l)" \
    --arg netns "$(sudo lsns -t net -n 2> /dev/null | wc -l)" \
    '{hp: $hp, cgroup: $cg, conntrack: $ct, load: $la, firecrackers: $procs, kvm_vms: $kvm, threads: $threads, netns: $netns, vmstat: $vm}'
}

# `spawn_it TAG FILE [ARGS…]`: spawns from the IT snapshot into FILE, checking the instance JSON.
spawn_it() {
  local tag=$1 f=$2
  shift 2
  local t0
  t0=$(mono_ms)
  spawn_into "$f" "$SNAP" "$@" || die "$tag: spawn failed"
  jq -e '.state == "ready" and .timings_ms.load_to_slp > 0' "$f" > /dev/null \
    || { jq . "$f" >&2; die "$tag: the instance isn't ready"; }
  echo $(($(mono_ms) - t0)) > "$f.wall"
}

# Kills the instance in FILE and checks it's gone with everything it held.
kill_checked() {
  local f=$1 id d
  id=$(id_of "$f")
  d=$(idir "$f")
  sp kill "$id" > /dev/null || die "$id: kill failed"
  sudo test ! -e "$d" || die "$id: $d is left"
  local ls
  ls=$(sudo "$P" --json ls --all) || die "$id: propel-engine ls --all failed"
  jq -e --arg id "$id" 'all(.[]; .id != $id)' <<< "$ls" > /dev/null || die "$id: still listed"
  # Restores run one at a time: none is left.
  if pgrep -x firecracker > /dev/null; then die "$id: firecracker survived"; fi
}

cmd_build() {
  local dir=$1 t0 wall
  mocknet_up
  cp "$MOCK/ca.pem" "$dir/ca.pem"
  # IT-13 builds the same recipe without the warmup join.
  realpath "$dir" > "$IT/recipe-dir"
  t0=$(mono_ms)
  sudo "$P" --json build "$dir" > "$IT/build.json" 2> "$IT/build.err" || { cat "$IT/build.err"; die "build"; }
  wall=$(($(mono_ms) - t0))
  cat "$IT/build.err"
  build_record "$IT/build.json" cold "$wall"
  jq -c '{id, name, stats}' "$IT/build.json"
  jq -e '.state == "ready" and .name == "it"' "$IT/build.json" > /dev/null
  # The daemon compresses the disk tier after the build returns; IT-11 needs it.
  disk_ready "$(jq -r .id "$IT/build.json")"
  jq -e '.stats.snapshot_log_offset > 0 and .stats.snapshot_guest_uptime_ms > 0' "$IT/build.json" > /dev/null \
    || die "the snapshot doesn't record its log offset and guest uptime"
  local boot
  boot=/var/lib/propel/snapshots/$(jq -r .id "$IT/build.json")/boot.log
  sudo grep -F '[PROBE] dns done' "$boot" > /dev/null || die "the DNS warmup didn't run"
  sudo grep -F '[PROBE] dns pos.it.test' "$boot" | grep -F 198.18.0.10 > /dev/null \
    || die "pos.it.test didn't resolve through the mock DNS at build time"
}

# A plugin rebuild of RECIPE_DIR after `build` (kvm-it's restore job): its wall time for the
# percentiles.
cmd_rebuild() {
  build_rebuild "$1"
}

# `build_record FILE KIND WALL_MS`: a build's wall time and how it made its image, in results. A
# build that made no image (cached, or its image reused) is recorded as such, never as KIND.
build_record() {
  jq -c --arg runner "${RUNNER_LABEL:-local}" --arg kind "$2" --argjson wall "$3" \
    '{it: "build", runner: $runner, wall_ms: $wall, image: .stats.image, direct_launch: .stats.direct_launch,
      kind: (if (.cached // false) then "cached" elif (.stats | has("bake_ms") or has("image_ms")) then $kind else "image_cached" end),
      critical_path_ms: .stats.critical_path_ms, timings_ms: (.stats | with_entries(select(.key | endswith("_ms"))))}' "$1" >> "$IT/results.jsonl"
  log "build ($2): ${3} ms wall, $(jq -r '"image \(.stats.image // "?"), direct launch \(.stats.direct_launch // "?"), critical path \(.stats.critical_path_ms) ms"' "$1")"
}

# A plugin rebuild, whole (IT-25 has the layered ones, and no base is made after this one): the IT
# recipe with PropelProbe.jar changed (one more entry, still the same plugin), its lock kept. Its
# snapshot goes again at once.
build_rebuild() {
  local re=$IT/rebuild t0 wall
  sudo rm -rf "$re"
  cp -R "$1" "$re"
  sed -i 's/^name = "it"$/name = "it-rebuild"/' "$re/propel.toml"
  python3 -I - "$re/PropelProbe.jar" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "a") as z:
    z.writestr("propel-it-rebuild.txt", "a plugin rebuild\n")
PY
  t0=$(mono_ms)
  sudo "$P" --json build "$re" --no-layers > "$IT/build-rebuild.json" 2> "$IT/build-rebuild.err" \
    || { cat "$IT/build-rebuild.err"; die "the plugin rebuild"; }
  wall=$(($(mono_ms) - t0))
  jq -e '.state == "ready" and .name == "it-rebuild" and (.cached // false) == false' "$IT/build-rebuild.json" > /dev/null \
    || die "the plugin rebuild didn't make a new snapshot"
  build_record "$IT/build-rebuild.json" plugin_rebuild "$wall"
  sp snapshots rm --force it-rebuild > /dev/null
}

# Spec §7.2 IT-1 and the §7.3 "Prepare" bars, on RECIPE_DIR (a copy: the lock is written next to
# it). The ladder at boot is kvm-it.yml's `boot` job; here the snapshot's own boot log must show
# the guard agent's 8 rewritten sites and the warmup.
cmd_it1() {
  local dir=$1 t0 cold forced id fid
  daemon_flags
  [ -z "$(sudo ls -A /var/lib/propel/images)" ] || die "IT-1: a baked image exists already: the bake wouldn't be cold"
  t0=$(mono_ms)
  sudo "$P" --json build "$dir" > "$IT/it1-cold.json" 2> "$IT/it1-cold.err" || { cat "$IT/it1-cold.err"; die "IT-1: the cold build"; }
  cold=$(($(mono_ms) - t0))
  cat "$IT/it1-cold.err"
  id=$(jq -r .id "$IT/it1-cold.json")
  jq -c '{id, name, stats}' "$IT/it1-cold.json"
  # A single-boot build has no bake: its image is first started by the snapshot boot.
  jq -e '(.cached // false) == false and .state == "ready" and (.stats.bake_ms > 0 or (.stats.image == "first_start" and .stats.image_ms > 0))' "$IT/it1-cold.json" > /dev/null \
    || die "IT-1: the cold build made no image"
  sudo cp "/var/lib/propel/snapshots/$id/boot.log" "$IT/it1-boot.log"
  grep -F 'rewrote sites=8 {java/util/Timer=6, java/util/TimerTask=1, java/util/TimerThread=1}' "$IT/it1-boot.log" > /dev/null \
    || die "IT-1: the guard agent's sites=8 isn't in the snapshot's boot log"
  grep -F 'base was successfully created' "$IT/it1-boot.log" > /dev/null || die "IT-1: the warmup didn't run"
  # The second build of the same recipe is the same snapshot.
  sudo "$P" --json build "$dir" --locked > "$IT/it1-cached.json" 2> "$IT/it1-cached.err" \
    || { cat "$IT/it1-cached.err"; die "IT-1: the second build"; }
  jq -e --arg id "$id" '.cached == true and .id == $id' "$IT/it1-cached.json" > /dev/null || die "IT-1: the second build isn't cached"
  # A forced build re-snapshots on the cached bake: the snapshot critical path alone.
  t0=$(mono_ms)
  sudo "$P" --json build "$dir" --force --store memory > "$IT/it1-forced.json" 2> "$IT/it1-forced.err" \
    || { cat "$IT/it1-forced.err"; die "IT-1: the forced build"; }
  forced=$(($(mono_ms) - t0))
  fid=$(jq -r .id "$IT/it1-forced.json")
  jq -e --arg id "$id" '(.cached // false) == false and .id != $id and (.stats | has("bake_ms") or has("image_ms") | not)' "$IT/it1-forced.json" > /dev/null \
    || die "IT-1: the forced build made its image again"
  jq -n --argjson cold "$cold" --argjson forced "$forced" --slurpfile c "$IT/it1-cold.json" --slurpfile f "$IT/it1-forced.json" '{
    cold_build_wall_ms: $cold, cold_stats: $c[0].stats, forced_build_wall_ms: $forced, forced_stats: $f[0].stats,
    cold_ok: ($cold <= 120000), critical_path_ok: ($f[0].stats.critical_path_ms <= 45000)}' | tee "$IT/it1.json"
  log "IT-1: cold build ${cold} ms (bake $(jq '.stats.bake_ms // .stats.image_ms' "$IT/it1-cold.json") ms, image $(jq -r '.stats.image // "baked"' "$IT/it1-cold.json")); critical path on the cached bake $(jq .stats.critical_path_ms "$IT/it1-forced.json") ms"
  # Its snapshots go again: the ITs after it need their hugepages.
  disk_ready "$id"
  sp snapshots rm "$fid" > /dev/null
  sp snapshots rm "$id" > /dev/null
  sp --json snapshots prune --grace 0s > "$IT/it1-prune.json"
  jq -e '.cold_ok' "$IT/it1.json" > /dev/null || die "IT-1: the cold build took ${cold} ms > 120000 ms"
  jq -e '.critical_path_ok' "$IT/it1.json" > /dev/null || die "IT-1: the snapshot critical path on a cached bake > 45000 ms"
}

cmd_it2() {
  local n=${1:-10} i f pool="" since
  daemon_flags
  since=$(date +%s)
  for i in $(seq 1 "$n"); do
    f=$IT/it2-$i.json
    spawn_it "IT-2 #$i" "$f"
    jq -e '.memory_backing == "hugetlb-2m"' "$f" > /dev/null || die "IT-2: auto didn't pick hugetlb-2m"
    ladder "$f" "r$i"
    local fc
    fc=$(sudo jq -r .pid "$(idir "$f")/state.json")
    local anon2m
    anon2m=$(sudo awk '/huge/ && /kernelpagesize_kB=2048/ { for (i = 1; i <= NF; i++) if ($i ~ /^anon=/) { sub("anon=", "", $i); n += $i } } END { print n + 0 }' "/proc/$fc/numa_maps")
    kill_checked "$f"
    # The kill hands the reservation back, and the pool keeps one instance's worth for the next
    # spawn: after the first, no cycle grows or shrinks it.
    [ "$(hp Free)" -ge 1024 ] || die "IT-2 #$i: the instance's pages aren't usable after its kill"
    if [ -z "$pool" ]; then
      pool=$(hp Total)
    elif [ "$(hp Total)" != "$pool" ]; then
      die "IT-2 #$i: the pool went from $pool to $(hp Total) pages"
    fi
    record "$f" it2 "{wall_ms: $(cat "$f.wall"), fc_anon_2m: $anon2m, host: $(host_state)}"
    without_renewal it2 "$i"
    log "IT-2 #$i ok: load→SLP $(jq .timings_ms.load_to_slp "$f") ms"
  done
  # Each restore is recorded on the snapshot (`last_restored_at`).
  restored_since IT-2 "$SNAP" "$since"
  sudo dmesg -T > "$IT/dmesg-it2.log" 2>&1 || true
  # `setup --ci` silences KVM's ignored-MSR reports: on a nested runner each restore logs two,
  # and a full framebuffer console turns every line into a screen scroll that slows restores.
  if grep -F 'Unhandled WRMSR' "$IT/dmesg-it2.log"; then die "IT-2: KVM still reports ignored MSRs"; fi
  # Spec §7.3 warm restore: median ≤ 200 ms, p95 ≤ 270 ms. Typical GitHub runners measure
  # 60–90 ms and the slowest up to ~130 ms, so this only catches a restore that became much slower.
  local files=()
  for i in $(seq 1 "$n"); do files+=("$IT/it2-$i.json"); done
  slp_gate IT-2 200 270 "${files[@]}"
  renewal_gate it2 "$n"
  # Spec §7.3 API→ready: median ≤ 230 ms (the daemon's slots and cgroups are pre-built).
  local a
  a=$(jq -r .timings_ms.api_to_ready "${files[@]}" | stats)
  log "IT-2: api→ready $a"
  [[ $a =~ median=([0-9.]+) ]] || die "IT-2: no api→ready samples"
  awk -v v="${BASH_REMATCH[1]}" 'BEGIN { exit !(v <= 230) }' || die "IT-2: api→ready median ${BASH_REMATCH[1]} ms > 230 ms"
}

# `without_renewal IT N`: one more restore, without new random numbers for the JVM, for
# `renewal_gate`. It follows each measured one, so that both see the same runner.
without_renewal() {
  local it=$1 i=$2 f=$IT/$1-without-$2.json
  spawn_it "$it without renewal #$i" "$f" --no-inject-entropy
  kill_checked "$f"
  record "$f" "$it-without"
}

# `renewal_gate IT N`: what the renewal adds to a restore. Runners differ too much for a fixed bar
# that would notice it.
renewal_gate() {
  local it=$1 n=$2 i with=() without=() a b
  for i in $(seq 1 "$n"); do
    with+=("$IT/$it-$i.json")
    without+=("$IT/$it-without-$i.json")
  done
  a=$(jq -r .timings_ms.load_to_slp "${with[@]}" | stats)
  b=$(jq -r .timings_ms.load_to_slp "${without[@]}" | stats)
  log "$it: load→SLP with the renewal $a, without $b"
  [[ $a =~ median=([0-9.]+) ]] || die "$it: no samples with the renewal"
  a=${BASH_REMATCH[1]}
  [[ $b =~ median=([0-9.]+) ]] || die "$it: no samples without the renewal"
  b=${BASH_REMATCH[1]}
  awk -v a="$a" -v b="$b" 'BEGIN { exit !(a <= 1.3 * b) }' \
    || die "$it: the renewal makes a restore slower: median $a ms, without it $b ms"
}

# `slp_gate TAG MEDIAN_MAX P95_MAX FILE…`: load→SLP over this run's restores (their instance
# JSON FILEs, not results.jsonl, which keeps earlier runs') against the spec's bars. An empty
# P95_MAX gates the median only.
slp_gate() {
  local tag=$1 med_max=$2 p95_max=$3 s
  shift 3
  s=$(jq -r .timings_ms.load_to_slp "$@" | stats)
  log "$tag: $# restores, load→SLP $s"
  [[ $s =~ median=([0-9.]+)\ p95=([0-9.]+) ]] || die "$tag: no load→SLP samples"
  local med=${BASH_REMATCH[1]} p95=${BASH_REMATCH[2]}
  awk -v v="$med" -v b="$med_max" 'BEGIN { exit !(v <= b) }' || die "$tag: load→SLP median $med ms > $med_max ms"
  if [ -n "$p95_max" ]; then
    awk -v v="$p95" -v b="$p95_max" 'BEGIN { exit !(v <= b) }' || die "$tag: load→SLP p95 $p95 ms > $p95_max ms"
  fi
}

# Sha256 of every file a restore must not change.
snapshot_files() {
  local id
  id=$(jq -r .id "$IT/build.json")
  {
    echo "/var/lib/propel/snapshots/$id/vmstate"
    jq -r '.artifacts.images[].path, .artifacts.mem.tiers.hot.path' "$IT/build.json"
  } | while read -r p; do sudo sha256sum "$p"; done
}

cmd_it3() {
  local n=${1:-10} i f before
  daemon_flags
  before=$(snapshot_files)
  for i in $(seq 1 "$n"); do
    f=$IT/it3-$i.json
    spawn_it "IT-3 #$i" "$f"
    local id
    id=$(id_of "$f")
    # Nothing of the previous instance: in-memory and SQLite state, a file, a LuckPerms group,
    # a log line.
    probe "$f" /bump | jq -e '.ok and .mem == 1 and .dbBump == 1' > /dev/null || die "IT-3 #$i: /bump isn't the snapshot's + 1"
    sp exec "$id" --shell -- test ! -e /srv/server/it3-marker || die "IT-3 #$i: the marker file survived"
    sp exec "$id" "lp listgroups" --idle 2s > "$f.groups"
    grep -q base "$f.groups" || { cat "$f.groups"; die "IT-3 #$i: lp listgroups shows no groups"; }
    if grep -q it3m "$f.groups"; then die "IT-3 #$i: the previous instance's group survived"; fi
    # Java draws text in the guest: in a plugin's own TTF, a logical font and an unknown one.
    [ "$i" != 1 ] || probe "$f" /fonts | tee "$f.fonts" | jq -e '[.own, .sans, .mono, .arial] | all(. > 100)' > /dev/null \
      || { cat "$f.fonts" >&2; die "IT-3: no text drawn"; }
    # A directory of the image can be renamed (not copied), as Paper does with a world's DIM-1.
    # shellcheck disable=SC2016 # perl's own variables
    [ "$i" != 1 ] || sp exec "$id" --shell -- perl -e 'rename($_, "$_-moved") && -d "$_-moved" or die "$_: $!" for "/srv/server/cache"' \
      || die "IT-3: a directory of the image can't be renamed"
    # This instance's own changes, for the next one to not see. Re-creating the previous
    # instance's group succeeds (spec IT-3), and its line is the log read's positive control.
    sp exec "$id" --shell -- touch /srv/server/it3-marker
    sp exec "$id" "lp creategroup it3m" --expect "it3m was successfully created" > /dev/null
    local log
    log=$(restored_log "$f" "it3m was successfully created") || exit 1
    if grep -qF IT3-MARKER <<< "$log"; then die "IT-3 #$i: the previous instance's log line survived"; fi
    sp exec "$id" "say IT3-MARKER" --expect "IT3-MARKER" > /dev/null
    probe "$f" /bump | jq -e '.mem == 2 and .dbBump == 2' > /dev/null || die "IT-3 #$i: a second /bump"
    kill_checked "$f"
    record "$f" it3
  done
  [ "$(snapshot_files)" = "$before" ] || { echo "$before"; snapshot_files; die "IT-3: a snapshot file changed"; }
  log "IT-3: $n/$n rolled back; vmstate, images and hot memory unchanged"
  echo "$before"
}

# `client_event FILE JQ SECS`: waits until a JSON line of mcjoin.py's output in FILE matches the
# jq filter, failing at once when the client reports an error or a kick.
client_event() {
  local f=$1 want=$2 secs=$3 _
  for _ in $(seq 1 $((secs * 20))); do
    if [ -s "$f" ]; then
      jq -e -s "any(.[]; $want)" "$f" > /dev/null && return 0
      if jq -e -s 'any(.[]; .event == "error" or .event == "kicked")' "$f" > /dev/null; then
        cat "$f" "$f.err" >&2
        die "the protocol client failed"
      fi
    fi
    sleep 0.05
  done
  cat "$f" "$f.err" >&2
  die "the protocol client never reported $want"
}

# `client NAME FILE [ARGS…]`: starts mcjoin.py as NAME against $host in the background, its
# events in FILE (stop it with `touch FILE.stop`); its pid is appended to `pids`.
client() {
  local name=$1 c=$2
  shift 2
  rm -f "$c.stop"
  python3 -I "$here/mcjoin.py" --addr "$host" --name "$name" --stop "$c.stop" "$@" > "$c" 2> "$c.err" &
  pids+=($!)
}

# `stop_clients FILE…`: stops the clients writing FILE… and waits for every pid in `pids`.
stop_clients() {
  local c p
  for c in "$@"; do touch "$c.stop"; done
  for p in "${pids[@]}"; do
    wait "$p" || { pids=(); cat "$@" >&2; die "a protocol client failed"; }
  done
  pids=()
}

# `since FILE FROM TO`: ms in client FILE from the first event matching jq FROM to the first
# matching TO (one decimal).
since() {
  jq -s "(map(select($3))[0].t - map(select($2))[0].t) * 1000 | . * 10 | round / 10" "$1"
}

# `first_join TAG`: the current instance's first join (a fresh restore), logged; sets
# `join_slp` (SLP → Play ms) and `join_con` (connected → Play ms).
first_join() {
  local tag=$1 c=$IT/it13-$1.client
  client "First$tag" "$c" --no-transfer
  client_event "$c" '.event == "play" and .n == 1' 60
  stop_clients "$c"
  join_slp=$(since "$c" '.stage == "slp"' '.event == "play"') || { cat "$c" >&2; die "IT-13 $tag: no SLP → Play in the client log"; }
  join_con=$(since "$c" '.stage == "connected"' '.event == "play"') || { cat "$c" >&2; die "IT-13 $tag: no connected → Play in the client log"; }
  log "IT-13 $tag: first join after a restore: SLP → Play ${join_slp} ms; $(jq -r -s '(map(select(.stage == "connected"))[0].t) as $t0
    | map(select(.n == 1 and (.event == "stage" or .event == "play"))) | map("\(.stage // "play") +\((.t - $t0) * 1000 | round) ms") | join(", ")' "$c")"
}

# Spec §4.3 zero-kick reset (§7.2 IT-13), with the build's warmup join. Two protocol clients
# (mcjoin.py: Paper 26.3, protocol 777, offline mode), Alice and Bob, join the instance's host
# address into Play. `propel-engine reset` must send each `ClientboundTransferPacket` naming that same
# address, hold their reconnects (intent 3 — the snapshot keeps Paper's `accepts-transfers=false`,
# so the forwarder's rewrite to 2 is what lets them in) while the old VM is killed and the new
# one restored, and splice both into the new one: Play again, listed by the new instance, whose
# state is the snapshot's (PropelProbe's /bump). Two logins from the forwarder's one address
# within Bukkit's 4 s throttle pass only because the bake's `bukkit.yml` turns it off. Then N
# resets with nobody connected take the fast path (no drain).
#
# The warmup join: the restored instance has no trace of PropelWarmup (files, usercache), and a
# first join and a reconnect are within their limits and faster than on `it-virgin`, the same recipe built with
# `warmup_join = false` (built here, removed at the end).
cmd_it13() {
  local n=${1:-3} i f r c a b id nid t0 wall drain ms ga gb warm virgin dir join_slp join_con wmed host=
  local -a pids=()
  # A failure (`die` exits) must not leave a protocol client behind, nor (once built) it-virgin
  # and its instances holding hugepages for the ITs after this one.
  virgin_built=
  trap 'for p in "${pids[@]}"; do kill "$p" 2> /dev/null; done
    if [ -n "$virgin_built" ]; then sp snapshots rm --force it-virgin > /dev/null 2>&1; fi; true' EXIT
  daemon_flags
  f=$IT/it13-0.json
  spawn_it "IT-13" "$f"
  host=$(game_host "$f")
  id=$(id_of "$f")
  # Before anyone joins: no PropelWarmup on disk, and the bake's bukkit.yml.
  local uuid=eb5abcb6-ece6-3229-9839-f210e856f29f
  sp exec "$id" --shell -- sh -c "! find /srv/server -name '$uuid*' | grep . && ! grep -q PropelWarmup /srv/server/usercache.json" \
    || die "IT-13: the restored instance has PropelWarmup's files or usercache entry"
  sp exec "$id" --shell -- grep -q '^  connection-throttle: -1$' /srv/server/bukkit.yml \
    || die "IT-13: bukkit.yml doesn't turn the connection throttle off"
  sp exec "$id" --shell -- grep -q '^spawn-limits:' /srv/server/bukkit.yml \
    || die "IT-13: Paper didn't merge its defaults into bukkit.yml"
  probe "$f" /bump | jq -e '.ok and .mem == 1' > /dev/null || die "IT-13: /bump isn't the snapshot's + 1"
  for i in $(seq 1 "$n"); do
    id=$(id_of "$f")
    a=$IT/it13-$i-alice.client
    b=$IT/it13-$i-bob.client
    client Alice "$a"
    client Bob "$b"
    client_event "$a" '.event == "play" and .n == 1' 60
    client_event "$b" '.event == "play" and .n == 1' 60
    if [ "$i" = 1 ]; then
      # The instance's first joins: both into Play from a fresh restore.
      log "IT-13: Alice's first join after a restore: SLP → Play $(since "$a" '.stage == "slp"' '.event == "play"') ms, Bob's $(since "$b" '.stage == "slp"' '.event == "play"') ms"
    fi
    sp exec "$id" "list" --expect "Alice.*Bob|Bob.*Alice" > /dev/null || die "IT-13 #$i: $id doesn't list both players"
    r=$IT/it13-$i.json
    t0=$(mono_ms)
    sp --json reset "$id" > "$r" 2> "$r.err" || { cat "$r.err"; die "IT-13 #$i: reset failed"; }
    wall=$(($(mono_ms) - t0))
    nid=$(id_of "$r")
    jq -e --arg id "$id" --arg host "$host" '.state == "ready" and .id != $id and .ports[0].host == $host
      and .transferred == 2 and .timings_ms.drain > 0' "$r" > /dev/null \
      || { jq . "$r" >&2; die "IT-13 #$i: the reset didn't transfer both players"; }
    for c in "$a" "$b"; do
      client_event "$c" '.event == "play" and .n == 2' 60
      jq -e -s --arg host "$host" 'any(.[]; .event == "transfer" and "\(.host):\(.port)" == $host)' "$c" > /dev/null \
        || { cat "$c" >&2; die "IT-13 #$i: the transfer doesn't name $host"; }
    done
    sp exec "$nid" "list" --expect "Alice.*Bob|Bob.*Alice" > /dev/null || die "IT-13 #$i: the new instance doesn't list both players"
    if sp logs "$nid" --raw 2> /dev/null | grep -F 'Connection throttled'; then
      die "IT-13 #$i: a reconnect was throttled"
    fi
    probe "$r" /bump | jq -e '.mem == 1 and .dbBump == 1' > /dev/null || die "IT-13 #$i: the new instance isn't rolled back"
    stop_clients "$a" "$b"
    ga=$(since "$a" '.event == "transfer"' '.event == "play" and .n == 2') || { cat "$a" >&2; die "IT-13 #$i: Alice's transfer → Play"; }
    gb=$(since "$b" '.event == "transfer"' '.event == "play" and .n == 2') || { cat "$b" >&2; die "IT-13 #$i: Bob's transfer → Play"; }
    # Where the reconnect spent its time: from the transfer to each stage of the second join.
    log "IT-13 #$i: Alice after the transfer: $(jq -r -s '(map(select(.event == "transfer"))[0].t) as $t0
      | map(select(.n == 2 and (.event == "stage" or .event == "play"))) | map("\(.stage // "play") +\((.t - $t0) * 1000 | round) ms") | join(", ")' "$a")"
    drain=$(jq .timings_ms.drain "$r")
    # The drain ended because the clients left, not at the drain timeout (daemon::handoff's
    # DRAIN_TIMEOUT, 500 ms, after the console lines went out).
    jq -e '.timings_ms.drain < 450' "$r" > /dev/null || die "IT-13 #$i: the drain ran to its timeout (${drain} ms)"
    record "$r" it13 "{wall_ms: $wall, transfer_to_play_ms: $ga, transfer_to_play_b_ms: $gb, transferred: .transferred}"
    log "IT-13 #$i: reset ${wall} ms wall (drain ${drain} ms, api→ready $(jq .timings_ms.api_to_ready "$r") ms); transfer → Play on $nid: Alice ${ga} ms, Bob ${gb} ms"
    f=$r
  done
  for i in $(seq 1 "$n"); do
    r=$IT/it13-z$i.json
    t0=$(mono_ms)
    sp --json reset "$(id_of "$f")" > "$r" 2> "$r.err" || { cat "$r.err"; die "IT-13 0-player #$i: reset failed"; }
    wall=$(($(mono_ms) - t0))
    jq -e '.state == "ready" and (has("transferred") | not) and (.timings_ms | has("drain") | not)' "$r" > /dev/null \
      || { jq . "$r" >&2; die "IT-13 0-player #$i: it drained"; }
    record "$r" it13z "{wall_ms: $wall}"
    f=$r
  done
  kill_checked "$f"
  # Plain first joins of freshly restored (warmed) instances: no transfer, no hold. Each restore
  # is one sample; the gate is their p95.
  local j joins=${IT13_JOINS:-20}
  for j in $(seq 1 "$joins"); do
    f=$IT/it13-w$j.json
    spawn_it "IT-13 join #$j" "$f"
    host=$(game_host "$f")
    first_join "w$j"
    record "$f" it13w "{slp_to_play_ms: $join_slp, connect_to_play_ms: $join_con}"
    kill_checked "$f"
  done
  med() { jq -r "select(.it == \"it13w\") | .$1" "$IT/results.jsonl" | stats | sed -n 's/.*median=\([0-9.]*\).*/\1/p'; }
  warm="$(med slp_to_play_ms) $(med connect_to_play_ms)"

  # The baseline: the same recipe without the warmup join.
  dir=$IT/it13-virgin
  sudo rm -rf "$dir"
  cp -R "$(cat "$IT/recipe-dir")" "$dir"
  rm -f "$dir/propel.lock"
  sed -i 's/^name = "it"$/name = "it-virgin"/' "$dir/propel.toml"
  printf 'warmup_join = false\n' >> "$dir/propel.toml"
  virgin_built=1
  sudo "$P" --json build "$dir" > "$IT/build-virgin.json" 2> "$IT/build-virgin.err" \
    || { cat "$IT/build-virgin.err"; die "IT-13: the it-virgin build"; }
  jq -e '.name == "it-virgin" and (.stats | has("warmup_join_ms") | not) and .stats.bake_ms == null' "$IT/build-virgin.json" > /dev/null \
    || { jq -c '{name, stats}' "$IT/build-virgin.json" >&2; die "IT-13: it-virgin didn't reuse the bake or joined anyway"; }
  f=$IT/it13-v0.json
  spawn_into "$f" it-virgin || die "IT-13: the it-virgin spawn failed"
  # It may be in another slot than the instances above.
  host=$(game_host "$f")
  first_join virgin
  virgin="$join_slp $join_con"
  # A reconnect into a virgin instance (Alice alone): the zero-kick path, the JVM not warmed.
  a=$IT/it13-v-alice.client
  client Alice "$a"
  client_event "$a" '.event == "play" and .n == 1' 60
  r=$IT/it13-v1.json
  sp --json reset "$(id_of "$f")" > "$r" 2> "$r.err" || { cat "$r.err"; die "IT-13 virgin: reset failed"; }
  client_event "$a" '.event == "play" and .n == 2' 60
  stop_clients "$a"
  ga=$(since "$a" '.event == "transfer"' '.event == "play" and .n == 2') || { cat "$a" >&2; die "IT-13 virgin: Alice's transfer → Play"; }
  jq -n -c --arg runner "${RUNNER_LABEL:-local}" --argjson t "$ga" '{it: "it13v", runner: $runner, transfer_to_play_ms: $t}' >> "$IT/results.jsonl"
  kill_checked "$r"
  sp snapshots rm it-virgin > /dev/null
  virgin_built=
  trap - EXIT

  ms=$(jq -r 'select(.it == "it13z") | .timings_ms.api_to_ready' "$IT/results.jsonl" | stats)
  jq -n -c --arg runner "${RUNNER_LABEL:-local}" --argjson w "[${warm// /,}]" --argjson v "[${virgin// /,}]" \
    '{it: "it13j", runner: $runner, warm_slp_to_play_ms: $w[0], warm_connect_to_play_ms: $w[1], virgin_slp_to_play_ms: $v[0], virgin_connect_to_play_ms: $v[1]}' >> "$IT/results.jsonl"
  log "IT-13: $n/$n resets kept both players; transfer → Play: $(jq -r 'select(.it == "it13") | .transfer_to_play_ms, .transfer_to_play_b_ms' "$IT/results.jsonl" | stats)"
  log "IT-13: virgin transfer → Play: $ga ms"
  log "IT-13: first join SLP → Play: warmed median ${warm%% *} ms, virgin ${virgin%% *} ms"
  local jp
  jp=$(jq -r 'select(.it == "it13w") | .slp_to_play_ms' "$IT/results.jsonl" | pstats)
  log "IT-13: warmed first join SLP → Play over $joins restores: $jp"
  log "IT-13: zero-kick reset api→ready: $(jq -r 'select(.it == "it13") | .timings_ms.api_to_ready' "$IT/results.jsonl" | stats)"
  log "IT-13: 0-player reset api→ready: $ms"
  # A 0-player reset pays nothing for zero-kick: it stays a restore (CI's spawn bar is 230 ms).
  awk -v m="$(sed -n 's/.*median=\([0-9.]*\).*/\1/p' <<< "$ms")" 'BEGIN { exit !(m <= 400) }' \
    || die "IT-13: the 0-player reset median ($ms) is over 400 ms"
  # The warmup join's point: a warmed first join and reconnect beat the virgin ones.
  awk -v w="${warm%% *}" -v v="${virgin%% *}" 'BEGIN { exit !(w < v) }' \
    || die "IT-13: the warmed first join (${warm%% *} ms) isn't faster than the virgin one (${virgin%% *} ms)"
  wmed=$(jq -r 'select(.it == "it13") | .transfer_to_play_ms, .transfer_to_play_b_ms' "$IT/results.jsonl" | stats | sed -n 's/.*median=\([0-9.]*\).*/\1/p')
  [ -n "$wmed" ] && [ -n "${warm%% *}" ] && [ -n "${virgin%% *}" ] && [ -n "$ga" ] \
    || die "IT-13: a join time is missing (warmed reconnect median '$wmed', virgin '$ga')"
  awk -v w="$wmed" -v v="$ga" 'BEGIN { exit !(w < v) }' \
    || die "IT-13: the warmed reconnect (median $wmed ms) isn't faster than the virgin one ($ga ms)"
  # The full warmup join into Play (its dwell warms C2 and the Play, chunk and Netty paths) leaves
  # every restore's first join up to the p95 sub-second. The medians are lower by far, as long as the
  # chunks around the spawn are loaded when the player comes: 92-167 and 249-362 ms on GitHub's runners,
  # 296-831 and 450-1041 ms while they weren't.
  awk -v p="$(sed -n 's/.* p95=\([0-9.]*\).*/\1/p' <<< "$jp")" -v w="${warm%% *}" -v r="$wmed" \
    'BEGIN { exit !(p != "" && p < 1000 && w <= 250 && r <= 420) }' \
    || die "IT-13: the warmed first joins ($jp; limits p95 1000, median 250 ms) or reconnects (median $wmed, limit 420 ms) are slow"
}

# `into_refused TAG CODE SNAPSHOT`: a reset of the instance in $f into SNAPSHOT is refused as CODE, and
# Alice (whose client writes $a) goes on where she is.
into_refused() {
  local tag=$1 code=$2 snapshot=$3 err=$IT/it13i-refused.err
  if sp --json reset "$(id_of "$f")" --snapshot "$snapshot" --timeout 3s > /dev/null 2> "$err"; then
    die "IT-13 into: $tag: the reset went through"
  fi
  tail -n 1 "$err" | jq -e --arg code "$code" '.error.code == $code' > /dev/null \
    || { cat "$err" >&2; die "IT-13 into: $tag: not $code"; }
  sp exec "$(id_of "$f")" "list" --expect "Alice" > /dev/null || die "IT-13 into: $tag: Alice isn't on the server any more"
  jq -e -s 'all(.[]; .event != "transfer")' "$a" > /dev/null || die "IT-13 into: $tag: Alice was sent away"
  log "IT-13 into: $tag: $(tail -n 1 "$err" | jq -r .error.message)"
}

# `into SNAPSHOT FILE WANT`: Alice joins the instance in $f, whose reset into SNAPSHOT (written to FILE) takes
# her along at the same address, and jq WANT is true of the new instance.
into() {
  local snapshot=$1 r=$2 want=$3
  sp --json reset "$(id_of "$f")" --snapshot "$snapshot" > "$r" 2> "$r.err" || { cat "$r.err" >&2; die "IT-13 into $snapshot: the reset failed"; }
  jq -e --arg host "$host" ".state == \"ready\" and .ports[0].host == \$host and .transferred == 1
    and (has(\"cut_off\") | not) and ($want)" "$r" > /dev/null || { jq . "$r" >&2; die "IT-13 into $snapshot: the new instance"; }
  client_event "$a" '.event == "play" and .n == 2' 60
  sp exec "$(id_of "$r")" "list" --expect "Alice" > /dev/null || die "IT-13 into $snapshot: Alice isn't listed"
  log "IT-13 into $snapshot: transfer → Play $(since "$a" '.event == "transfer"' '.event == "play" and .n == 2') ms, api→ready $(jq .timings_ms.api_to_ready "$r") ms"
  stop_clients "$a"
  f=$r
}

# `reset --snapshot`: a server and its player from `it` into `it-next` (without LuckPerms, with 512 MiB more
# and a port more) and back. Before that, what it is refused for, with Alice online. Not for too little room: how
# much is free changes by itself on a shared runner, so that is the unit tests'.
cmd_it13into() {
  local f=$IT/it13i-0.json a=$IT/it13i-1.client dir=$IT/it13-next r host port taken='' next
  local -a pids=()
  trap 'for p in "${pids[@]}" $taken; do kill "$p" 2> /dev/null; done
    sp kill --all > /dev/null 2>&1; sp volumes rm --force it13i-world > /dev/null 2>&1
    sp snapshots rm --force it-next > /dev/null 2>&1; true' EXIT
  daemon_flags
  sudo rm -rf "$dir"
  cp -R "$(cat "$IT/recipe-dir")" "$dir"
  rm -f "$dir/propel.lock"
  sed -i -e 's/^name = "it"$/name = "it-next"/' -e 's/^plugins = .*/plugins = ["PropelProbe.jar"]/' \
    -e 's/^ports = .*/ports = [8123, 8124]/' -e '/lp creategroup/d' "$dir/propel.toml"
  printf '\n[vm]\nmemory_mib = 2560\n' >> "$dir/propel.toml"
  sp --json build "$dir" > "$IT/build-next.json" 2> "$IT/build-next.err" || { cat "$IT/build-next.err" >&2; die "IT-13 into: the it-next build"; }
  next=$(jq -r .id "$IT/build-next.json")

  spawn_it "IT-13 into" "$f"
  host=$(game_host "$f")
  client Alice "$a"
  client_event "$a" '.event == "play" and .n == 1' 60
  into_refused "no such snapshot" not_found it-nope
  # The host port that the third one of the new snapshot goes to, after those of the game and the probe.
  port=$((${host##*:} + 2))
  python3 -I -c 'import socket, sys, time
s = socket.create_server(("127.0.0.1", int(sys.argv[1])))
print("ready", flush=True)
time.sleep(600)' "$port" > "$IT/it13i-port.out" &
  taken=$!
  for _ in $(seq 1 100); do [ ! -s "$IT/it13i-port.out" ] || break; sleep 0.1; done
  into_refused "another program has port $port" in_use it-next
  kill "$taken"
  wait "$taken" 2> /dev/null || true
  taken=

  into it-next "$IT/it13i-1.json" ".snapshot == \"$next\" and .snapshot_name == \"it-next\"
    and [.ports[] | .guest] == [25565, 8123, 8124] and .ports[2].host == \"127.0.0.1:$port\""
  sp exec "$(id_of "$f")" --shell -- sh -c '! ls /srv/server/plugins | grep -i luckperms' > /dev/null || die "IT-13 into: LuckPerms is still there"
  probe "$f" /bump | jq -e '.mem == 1' > /dev/null || die "IT-13 into: not the new snapshot's state"
  # Plain resets stay on it.
  r=$IT/it13i-2.json
  sp --json reset "$(id_of "$f")" > "$r" || die "IT-13 into: a plain reset"
  jq -e --arg next "$next" '.snapshot == $next' "$r" > /dev/null || { jq . "$r" >&2; die "IT-13 into: the plain reset left the snapshot"; }
  f=$r
  # Back: less memory, fewer ports.
  a=$IT/it13i-2.client
  client Alice "$a"
  client_event "$a" '.event == "play" and .n == 1' 60
  into it "$IT/it13i-3.json" '.snapshot_name == "it" and [.ports[] | .guest] == [25565, 8123]'
  sp exec "$(id_of "$f")" --shell -- sh -c 'ls /srv/server/plugins | grep -i luckperms' > /dev/null || die "IT-13 into: LuckPerms isn't back"
  kill_checked "$f"

  # One with a volume, whose world no snapshot has.
  f=$IT/it13i-vol.json
  spawn_into "$f" "$SNAP" --volume it13i-world || die "IT-13 into: spawn --volume"
  host=$(game_host "$f")
  a=$IT/it13i-3.client
  client Alice "$a" --no-transfer
  client_event "$a" '.event == "play" and .n == 1' 60
  into_refused "a server with a volume" durable_ineligible it-next
  stop_clients "$a"
  sp kill --all > /dev/null
  sp volumes rm --force it13i-world > /dev/null
  sp snapshots rm --force it-next > /dev/null
  trap - EXIT
  log "IT-13 into: into another snapshot and back with the player, at the same address; the refusals touched nobody"
}

# The mock zone after the snapshot: both answers flipped, the TLS names added.
flip_zone() {
  cat > "$MOCK/zone.json" <<'JSON'
{"pos.it.test": "198.18.0.14", "neg.it.test": "198.18.0.13",
 "tls-right.it.test": "198.18.0.11", "tls-wrong.it.test": "198.18.0.12"}
JSON
}

offset_ms() {
  case $1 in
    +*h) echo $((${1:1:-1} * 3600000)) ;;
    +*d) echo $((${1:1:-1} * 86400000)) ;;
    *) die "offset $1" ;;
  esac
}

cmd_it4() {
  local off=$1 n=$2 watch=$3 i f off_ms snap_up
  off_ms=$(offset_ms "$off")
  snap_up=$(jq .stats.snapshot_guest_uptime_ms "$IT/build.json")
  daemon_flags
  flip_zone
  for i in $(seq 1 "$n"); do
    f=$IT/it4${off//[^0-9a-z]/}-$i.json
    sudo python3 tests/it/mocknet.py leaves "$MOCK" $((($(now_ms) + off_ms) / 1000))
    local t0 up
    t0=$(mono_ms)
    spawn_it "IT-4 $off #$i" "$f" --clock-offset "$off"
    up=$(idebug "$f" control '{"op":"health"}' | jq .uptime_ms)
    # Guest monotonic time across the restore (spec IT-4: < 1 s): its uptime past the snapshot
    # point is what it ran since the restore (62–113 ms measured). The host's time for the spawn
    # is reported, never subtracted: that would let a nanoTime jump hide inside a slow spawn.
    local advance=$((up - snap_up)) host=$(($(mono_ms) - t0))
    log "monotonic: +$advance ms since the snapshot point (host: ${host} ms from spawn to health)"
    [ "$advance" -ge 0 ] || die "IT-4 $off #$i: guest nanoTime went back ${advance#-} ms across the restore"
    [ "$advance" -lt 1000 ] || die "IT-4 $off #$i: guest nanoTime advanced ${advance} ms across the restore"
    jq -e --argjson o "$off_ms" '.clock.offset_ms == $o and (.clock.guest_wall_delta_ms | fabs) <= 50' "$f" > /dev/null \
      || { jq .clock "$f" >&2; die "IT-4 $off #$i: guest wall not within ±50 ms of the target"; }
    # The guest's own clock, read now, is host + offset: its reading falls between the host's
    # before and after the request (skew is the distance outside that window; rtt is the window).
    local c lo hi skew rtt
    lo=$(now_ms)
    c=$(probe "$f" /clock)
    hi=$(now_ms)
    rtt=$((hi - lo))
    skew=$(echo "$c" | jq --argjson lo $((lo + off_ms)) --argjson hi $((hi + off_ms)) \
      '.wallMs as $w | if $w < $lo then $lo - $w elif $w > $hi then $w - $hi else 0 end')
    [ "$skew" -lt 1000 ] || die "IT-4 $off #$i: guest wall $c outside host+offset [$((lo + off_ms)), $((hi + off_ms))]"
    # DNS: the answers the snapshot cached (pos → .10, neg → NXDOMAIN) are gone at the first lookup.
    probe "$f" "/dns?host=pos.it.test" | tee "$f.pos" | jq -e '.addrs == ["198.18.0.14"]' > /dev/null \
      || die "IT-4 $off #$i: positive DNS stale: $(cat "$f.pos")"
    probe "$f" "/dns?host=neg.it.test" | tee "$f.neg" | jq -e '.addrs == ["198.18.0.13"]' > /dev/null \
      || die "IT-4 $off #$i: negative DNS stale: $(cat "$f.neg")"
    # TLS at the new time: the leaf valid around it verifies, the one expired an hour before it doesn't.
    probe "$f" "/tls?host=tls-right.it.test" | tee "$f.tls-right" \
      | jq -e '.ok == true and .ip == "198.18.0.11"' > /dev/null || die "IT-4 $off #$i: right-dated TLS: $(cat "$f.tls-right")"
    probe "$f" "/tls?host=tls-wrong.it.test" | tee "$f.tls-wrong" \
      | jq -e '.ok == false and (.cause | test("expired|Expired|validity|NotValid"))' > /dev/null \
      || die "IT-4 $off #$i: wrong-dated TLS not rejected for its date: $(cat "$f.tls-wrong")"
    ladder "$f" "c$i"
    # The watch: no timer storm, nothing logged, at any point.
    local s0 s1 end=$(($(mono_ms) + watch * 1000))
    s0=$(timer_sample "$f")
    while [ "$(mono_ms)" -lt "$end" ]; do
      sleep 10
      s1=$(timer_sample "$f")
      timers_ok "$(id_of "$f")" "$s0" "$s1"
    done
    log_clean "$f" "gc$i was successfully created"
    kill_checked "$f"
    record "$f" "it4" "{offset: \"$off\", nanotime_advance_ms: $advance, spawn_to_health_ms: $host, monotonic_excess_ms: $((advance - host)), wall_skew_ms: $skew, clock_rtt_ms: $rtt}"
    log "IT-4 $off #$i ok: step $(jq .timings_ms.step "$f") ms, steps $(jq .clock.steps "$f"), wall Δ $(jq .clock.guest_wall_delta_ms "$f") ms"
  done
}

# How far the guest's wall clock and its nanoTime have drifted apart since the probe was enabled.
clock_jump() { probe "$1" /state | jq '(.wallSinceEnableMs - .nanosSinceEnableMs) | fabs'; }

# --clock-from snapshot: for the guest no time has passed since the snapshot, after a reset too;
# the plain restore beside it jumped by the snapshot's age.
cmd_it4snap() {
  local f=$IT/it4snap.json r=$IT/it4snap-reset.json jump
  daemon_flags
  spawn_it "IT-4 snapshot clock" "$f"
  jump=$(clock_jump "$f")
  [ "$jump" -gt 2000 ] || die "IT-4 snapshot clock: a plain restore jumped only $jump ms (is the snapshot that young?)"
  kill_checked "$f"
  spawn_it "IT-4 snapshot clock" "$f" --clock-from snapshot
  jq -e '.clock.from == "snapshot" and .clock.offset_ms < -2000 and .clock.rng_injected == 32' "$f" > /dev/null \
    || { jq .clock "$f" >&2; die "IT-4 snapshot clock: the instance's clock"; }
  jump=$(clock_jump "$f")
  [ "$jump" -lt 500 ] || die "IT-4 snapshot clock: the guest's wall jumped $jump ms"
  sp --json reset "$(id_of "$f")" > "$r" || die "IT-4 snapshot clock: reset"
  jump=$(clock_jump "$r")
  [ "$jump" -lt 500 ] || die "IT-4 snapshot clock: the guest's wall jumped $jump ms at the reset"
  jq -e --slurpfile a "$f" '.clock.from == "snapshot" and .clock.offset_ms < $a[0].clock.offset_ms' "$r" > /dev/null \
    || { jq .clock "$r" >&2; die "IT-4 snapshot clock: the reset's clock"; }
  kill_checked "$r"
  log "IT-4 snapshot clock ok: $(jq .clock.offset_ms "$r") ms behind the host"
}

# The bench (spec §7.2 IT-7): `forceload add 0 0 47 47`, 300 cows in there, 100 async chunk-gens;
# worst tick over all of it, steady MSPT after it. `send` runs a console line.
bench() {
  local url=$1 send=$2 out=$3 worst=0 m st i
  "$send" "forceload add 0 0 47 47"
  sleep 10
  curl -fsS "$url/bench?mobs=300&chunks=100" > /dev/null
  local deadline=$(($(mono_ms) + 300000))
  while :; do
    sleep 4
    m=$(curl -fsS "$url/mspt")
    worst=$(echo "$m" | jq --argjson w "$worst" '[.max, $w] | max')
    st=$(curl -fsS "$url/benchstatus")
    echo "$st" | jq -e .finished > /dev/null && break
    [ "$(mono_ms)" -lt "$deadline" ] || die "bench: chunk generation didn't finish: $st"
  done
  sleep 10
  local steady=()
  for i in 1 2 3; do
    m=$(curl -fsS "$url/mspt")
    worst=$(echo "$m" | jq --argjson w "$worst" '[.max, $w] | max')
    steady+=("$(echo "$m" | jq .avg)")
    sleep 5
  done
  jq -n --argjson st "$st" --argjson worst "$worst" --arg steady "${steady[*]}" '{
    steady_mspt: ($steady | split(" ") | map(tonumber) | sort | .[1]),
    worst_tick_ms: $worst, chunkgen_ms: $st.elapsedMs, entities: $st.entities}' > "$out"
  cat "$out"
}

native_send() { echo "$1" >&3; }

cmd_it7_native() {
  local dir=$1 pid
  rm -f "$IT/native.in"
  mkfifo "$IT/native.in"
  exec 3<> "$IT/native.in"
  (cd "$dir" && exec taskset -c 0-3 java -Xms1G -Xmx1G -XX:+UseG1GC -DPaper.WorkerThreadCount=3 -jar paper.jar --nogui < "$IT/native.in" > "$IT/native.log" 2>&1) &
  pid=$!
  # The subshell execs into taskset and then java: $! is the JVM, for `strays` and `cleanup`
  # should this run fail before the `stop`.
  echo "$pid" > "$NATIVE_PID"
  for _ in $(seq 1 600); do
    grep -qE 'Done \([0-9.]+s\)!' "$IT/native.log" && break
    kill -0 "$pid" 2> /dev/null || { tail -50 "$IT/native.log"; die "native Paper exited"; }
    sleep 1
  done
  grep -qE 'Done \(' "$IT/native.log" || die "native Paper didn't start"
  sleep 20
  bench http://127.0.0.1:8123 native_send "$IT/native.json"
  native_send stop
  wait "$pid" || true
  rm -f "$NATIVE_PID"
  exec 3>&-
  if grep -E 'Watchdog|Server thread dump' "$IT/native.log"; then die "native Paper: watchdog"; fi
}

restored_send() { sp exec "$BENCH_ID" "$1" > /dev/null; }

cmd_it7() {
  local backing=${1:-auto} f=$IT/it7-${1:-auto}.json
  [ -s "$IT/native.json" ] || die "run it7-native first"
  if [ "$backing" = auto ]; then daemon_flags; else daemon_flags --memory-backing "$backing"; fi
  spawn_it "IT-7 $backing" "$f"
  BENCH_ID=$(id_of "$f")
  bench "$(probe_url "$f")" restored_send "$f.bench"
  # A line logged after the bench: the log read's positive control.
  sp exec "$BENCH_ID" "say IT7-BENCH-DONE" --expect IT7-BENCH-DONE > /dev/null || die "IT-7 $backing: say"
  local log stalls
  log=$(restored_log "$f" IT7-BENCH-DONE) || exit 1
  if grep -E 'Watchdog|Server thread dump' <<< "$log"; then die "IT-7 $backing: watchdog"; fi
  stalls=$(grep -c "Can't keep up" <<< "$log" || true)
  sp kill "$BENCH_ID" > /dev/null
  record "$f" "it7" "{bench: $(cat "$f.bench"), native: $(cat "$IT/native.json"), cant_keep_up: $stalls}"
  # Chunk-gen: one native sample is the reference, and on shared runners it is bimodal (most runs
  # 6.0-8.7 s, some 3.3-3.8 s, as fast as a hugetlb-2m restore), so a fast one failed uffd-4k's
  # usual 6.1-6.2 s at 1.5x. A 3 s floor absorbs that mode; a 2x regression still fails in both.
  # Worst tick: one tick of two minutes, so it varies a lot. On GitHub's runners uffd-4k takes 1.3 to 3.7
  # times native's (13 runs, on main and not): 446 to 1,207 ms. The stalls this looks for take 10 s and more.
  jq -n --slurpfile r "$f.bench" --slurpfile n "$IT/native.json" '$r[0] as $r | $n[0] as $n |
    {restored: $r, native: $n,
     steady_ok: ($r.steady_mspt <= ([1.5 * $n.steady_mspt, $n.steady_mspt + 1] | max)),
     worst_ok: ($r.worst_tick_ms <= 2000),
     chunkgen_ok: ($r.chunkgen_ms <= ([1.5 * $n.chunkgen_ms, $n.chunkgen_ms + 3000] | max))}' | tee "$f.verdict"
  jq -e '.steady_ok and .worst_ok and .chunkgen_ok' "$f.verdict" > /dev/null || die "IT-7 $backing: MSPT parity"
}

# `no_kicks FILE`: the guest has no spinlocks that sleep until a kick, which the host's KVM may lose
# (`fc::config::cpu_call`).
no_kicks() {
  local said
  said=$(sp exec "$(id_of "$1")" --shell --timeout 10s -- timeout 5 grep -a -m 1 -o "PV spinlocks [a-z]*" /dev/kmsg) || true
  [ "$said" = "PV spinlocks disabled" ] || die "the guest's kernel says \"$said\", not that PV spinlocks are disabled"
}

cmd_it8() {
  local n=${1:-20} i f list kept='' now
  daemon_flags --memory-backing uffd
  for i in $(seq 1 "$n"); do
    f=$IT/it8-$i.json
    spawn_it "IT-8 #$i" "$f"
    jq -e '.memory_backing == "uffd-4k" and .uffd != null' "$f" > /dev/null || die "IT-8: not uffd-4k"
    # Served in 2 MiB blocks, the first server's list of what it asked for is kept, once, for the others.
    if jq -e '.uffd | (.huge_chunks // 0) + (.small_chunks // 0) > 0' "$f" > /dev/null; then
      list=/var/lib/propel/snapshots/$(jq -r .snapshot "$f")/mem.first.json
      sudo jq -e '.pages | length > 0' "$list" > /dev/null || die "IT-8 #$i: no list of what it asked for first"
      now=$(sudo stat -c '%i %y' "$list")
      [ "${kept:=$now}" = "$now" ] || die "IT-8 #$i: the list was written again"
    fi
    ladder "$f" "u$i"
    [ "$i" != 1 ] || [ "$(uname -m)" != x86_64 ] || no_kicks "$f"
    # The handler served the guest's faults: refresh its counters before the kill.
    sudo jq -c .uffd "$(idir "$f")/state.json" > "$f.uffd" || true
    kill_checked "$f"
    record "$f" it8 "{uffd_final: $(cat "$f.uffd")}"
    without_renewal it8 "$i"
    log "IT-8 #$i ok: load→SLP $(jq .timings_ms.load_to_slp "$f") ms, $(cat "$f.uffd")"
  done
  # Spec IT-8: median ≤ 450 ms (no p95 bar). Measured 150–320 ms on GitHub runners.
  local files=()
  for i in $(seq 1 "$n"); do files+=("$IT/it8-$i.json"); done
  slp_gate IT-8 450 "" "${files[@]}"
  renewal_gate it8 "$n"
  # No handler thread or socket outlives its instance.
  local socks
  socks=$(sudo find /run/propel -name 'uffd.sock')
  [ -z "$socks" ] || die "IT-8: a uffd socket is left: $socks"
}

# Two clones; `inject` on/off. Prints the per-source comparison.
clones() {
  local tag=$1 inject=$2 f=$IT/it9-$1.json a b since
  since=$(date +%s)
  local args=(--count 2)
  [ "$inject" = on ] || args+=(--no-inject-entropy)
  spawn_into "$f" "$SNAP" "${args[@]}" || die "IT-9 $tag: spawn"
  jq -e 'length == 2 and all(.[]; .state == "ready")' "$f" > /dev/null || die "IT-9 $tag: 2 ready clones"
  jq '.[0]' "$f" > "$f.0"
  jq '.[1]' "$f" > "$f.1"
  a=$(probe "$f.0" /rng)
  b=$(probe "$f.1" /rng)
  jq -n --argjson a "$a" --argjson b "$b" --arg inject "$inject" --slurpfile f "$f" '{inject: $inject,
    urandom_differ: ($a.urandom != $b.urandom), native_prng_differ: ($a.nativePrng != $b.nativePrng),
    uuid_differ: ($a.uuid != $b.uuid), drbg_differ: ($a.drbg != $b.drbg),
    plain_differ: ($a.plain != $b.plain), math_differ: ($a.math != $b.math),
    worker_differ: ($a.worker != $b.worker), entity_differ: ($a.entity != $b.entity),
    seeded_same: ($a.seeded != null and $a.seeded == $b.seeded),
    ur0_differ: ($f[0][0].clock.ur0 != $f[0][1].clock.ur0),
    renew_ms: [$f[0][].timings_ms.renew],
    rng_injected: [$f[0][].clock.rng_injected], a: $a, b: $b}' | tee "$f.verdict"
  sp kill "$(jq -r '.[0].id' "$f")" "$(jq -r '.[1].id' "$f")" > /dev/null
  for x in 0 1; do record "$f.$x" it9 "{inject: \"$inject\"}"; done
  # Two servers may have ticked differently, so that a comparison alone can miss this.
  if sudo journalctl -u propel.service --since "@$since" --no-pager -o cat \
    | grep -E "Minecraft's random generators: |may repeat the snapshot's" >&2; then
    die "IT-9 $tag: a renewal was incomplete"
  fi
}

cmd_it9() {
  local n=${1:-1} i
  daemon_flags
  for i in $(seq 1 "$n"); do
    clones "on-$i" on
    jq -e '.urandom_differ and .native_prng_differ and .uuid_differ and all(.rng_injected[]; . > 0)' \
      "$IT/it9-on-$i.json.verdict" > /dev/null || die "IT-9: clones share entropy with injection on"
    jq -e '.drbg_differ and .plain_differ and .math_differ and .worker_differ and .entity_differ
           and all(.renew_ms[]; . > 0)' "$IT/it9-on-$i.json.verdict" > /dev/null \
      || die "IT-9: clones share their JVM's random numbers"
    jq -e .seeded_same "$IT/it9-on-$i.json.verdict" > /dev/null || die "IT-9: a seeded Random lost its seed"
    clones "off-$i" off
    # The plugin's own generators repeat without the renewal: what "on" compares can tell.
    jq -e 'all(.rng_injected[]; . == 0) and all(.renew_ms[]; . == null) and .seeded_same
           and (.drbg_differ or .plain_differ | not)' "$IT/it9-off-$i.json.verdict" > /dev/null \
      || die "IT-9: --no-inject-entropy still renewed something"
  done
}

# `reseal FILE`: recomputes fingerprint_hash (sha256 of the RFC 8785 JCS of the fingerprint;
# Python's sorted compact dump is JCS for these string/integer values).
reseal() {
  sudo python3 - "$1" <<'PY'
import hashlib, json, sys
p = sys.argv[1]
m = json.load(open(p))
jcs = json.dumps(m["fingerprint"], sort_keys=True, separators=(",", ":"), ensure_ascii=False)
m["fingerprint_hash"] = "sha256:" + hashlib.sha256(jcs.encode()).hexdigest()
json.dump(m, open(p, "w"), indent=2)
PY
}

cmd_it10() {
  local id man
  daemon_flags
  id=$(jq -r .id "$IT/build.json")
  man=/var/lib/propel/snapshots/$id/manifest.json
  sudo cp "$man" "$IT/manifest.orig"
  # The reseal is JCS: an untouched manifest reseals to its own hash.
  sudo cp "$man" "$IT/manifest.check"
  reseal "$IT/manifest.check"
  [ "$(sudo jq -r .fingerprint_hash "$IT/manifest.check")" = "$(sudo jq -r .fingerprint_hash "$man")" ] \
    || die "IT-10: the reseal isn't the manifest's own hash"
  local field edit
  while IFS='|' read -r field edit; do
    sudo jq "$edit" "$IT/manifest.orig" | sudo tee "$man" > /dev/null
    case $field in fingerprint.*) reseal "$man" ;; esac
    set +e
    sudo "$P" --json spawn "$SNAP" > "$IT/it10.out" 2> "$IT/it10.err"
    local rc=$?
    set -e
    jq -c .error "$IT/it10.err" || cat "$IT/it10.err"
    [ "$rc" = 6 ] || die "IT-10 $field: exit $rc, not 6"
    jq -e --arg f "$field" '.error.code == "snapshot_stale" and .error.details.mismatch == [$f]' "$IT/it10.err" > /dev/null \
      || die "IT-10 $field: the error doesn't name exactly $field"
    log "IT-10 $field → snapshot_stale (exit 6)"
  done <<'EOF'
fingerprint.vmm.version|.fingerprint.vmm.version = "1.0.0"
fingerprint.host_kernel.release|.fingerprint.host_kernel.release = "0.0.0-tampered"
fingerprint.cpu_fingerprint|.fingerprint.cpu_fingerprint = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
expires_at|.expires_at = (now - 3600 | floor | todate)
EOF
  # --rebuild-stale: a new snapshot from recipes/<recipe_hash>/, then the spawn.
  sudo jq '.fingerprint.vmm.version = "1.0.0"' "$IT/manifest.orig" | sudo tee "$man" > /dev/null
  reseal "$man"
  local f=$IT/it10-rebuilt.json
  spawn_into "$f" "$SNAP" --rebuild-stale || die "IT-10: --rebuild-stale"
  jq -e --arg old "$id" '.state == "ready" and .snapshot != $old' "$f" > /dev/null || die "IT-10: not a new snapshot"
  LISTENER=
  ladder "$f" rb
  kill_checked "$f"
  record "$f" it10
  log "IT-10: --rebuild-stale built $(jq -r .snapshot "$f") and spawned it"
  sudo "$P" --json snapshots inspect "$(jq -r .snapshot "$f")" | jq -c '{id, name, eligible, stats}'
}

cmd_it11() {
  local hot f
  # The spawn re-warms it, not the start's pre-warm (a restart drops the hot tier too).
  daemon_flags --no-prewarm
  hot=$(jq -r .artifacts.mem.tiers.hot.path "$IT/build.json")
  sudo rm -f "$hot"
  f=$IT/it11.json
  spawn_it "IT-11" "$f"
  jq -e '.timings_ms.warm > 0' "$f" > /dev/null || die "IT-11: no timings_ms.warm"
  sudo test -f "$hot" || die "IT-11: the hot tier wasn't rehydrated"
  ladder "$f" w1
  kill_checked "$f"
  record "$f" it11
  log "IT-11: rehydrated in $(jq .timings_ms.warm "$f") ms"
  # A corrupted chunk: restore_failed naming it, no hot file, no instance.
  local d idx off len
  d=/var/lib/propel/snapshots/$(jq -r .id "$IT/build.json")
  read -r idx off len < <(sudo jq -r '.pages[(.pages | length) / 2 | floor] | "\(.idx) \(.off) \(.len)"' "$d/mem.index.json")
  flip() {
    sudo python3 - "$d/mem.chunks" "$((off + len / 2))" <<'PY'
import sys
with open(sys.argv[1], "r+b") as f:
    f.seek(int(sys.argv[2])); b = f.read(1); f.seek(int(sys.argv[2])); f.write(bytes([b[0] ^ 0xFF]))
PY
  }
  flip
  sudo rm "$hot"
  set +e
  sudo "$P" --json spawn "$SNAP" > "$IT/it11-bad.out" 2> "$IT/it11-bad.err"
  local rc=$?
  set -e
  jq -c .error "$IT/it11-bad.err" || cat "$IT/it11-bad.err"
  [ "$rc" = 9 ] || die "IT-11: a corrupt chunk exits $rc, not 9"
  jq -e --arg want "chunk $idx (mem.chunks offset $off)" \
    '.error.code == "restore_failed" and (.error.message | contains($want))' "$IT/it11-bad.err" > /dev/null \
    || die "IT-11: the error doesn't name chunk $idx"
  sudo test ! -e "$hot" || die "IT-11: a partial hot tier is left"
  [ "$(sudo "$P" --json ls --all | jq length)" = 0 ] || die "IT-11: an instance is left"
  # Undo, rehydrate again, spawn.
  flip
  spawn_it "IT-11 after repair" "$f"
  kill_checked "$f"
}

# `refused TAG WHAT WANT CMD…`: CMD (a `propel-engine --json …`) must be refused with exit 8,
# `env_unsupported` and WANT in the message. Exit 8 alone proves nothing: `not_implemented`
# exits 8 too. `serve` decides its backing before it checks for root, so these run unprivileged:
# a guard that lets the backing through ends in "needs root" instead.
refused() {
  local tag=$1 what=$2 want=$3 rc=0
  local err=$IT/it12-$tag.err
  shift 3
  "$@" 2> "$err" < /dev/null || rc=$?
  cat "$err"
  if [ "$rc" != 8 ] || ! jq -e --arg w "$want" '.error.code == "env_unsupported" and (.error.message | contains($w))' "$err" > /dev/null; then
    die "IT-12: $what exits $rc with $(jq -c .error "$err" 2> /dev/null || echo "no JSON error"), not env_unsupported \"$want\""
  fi
  log "IT-12: $what → env_unsupported (exit 8)"
}

cmd_it12() {
  local hyperv=$PWD/$FAKE_PROBE/azure-hyperv-nested.json
  refused a "serve file-4k on hyperv-nested" "--memory-backing file-4k is refused on hyperv-nested" \
    env PROPEL_FAKE_PROBE="$hyperv" "$P" --json serve --memory-backing file-4k
  # Apple nested KVM without hugetlb: hugetlb-2m is the only backing allowed there, and it's
  # unavailable, so every request is refused, each for its own reason.
  local apple=$IT/apple-nohuge.json mode want
  jq '.linux.hugetlb.sysfs_2m = false | .linux.hugetlb.trial = null' "$FAKE_PROBE/apple-vz-nested.json" > "$apple"
  while IFS='|' read -r mode want; do
    refused "c-$mode" "serve --memory-backing $mode on apple-vz-nested without hugetlb" "$want" \
      env PROPEL_FAKE_PROBE="$apple" "$P" --json serve --memory-backing "$mode"
  done <<'EOF'
auto|2 MiB hugepages are required on Apple nested KVM
hugetlb-2m|--memory-backing hugetlb: hugetlbfs with 2 MiB pages is not available
uffd|--memory-backing uffd is refused on apple-vz-nested
file-4k|--memory-backing file-4k is refused on apple-vz-nested
EOF
}

# ---- IT-5 / IT-6: the daemon (spec §7.2) ------------------------------------------------------

# `fc_n`: running Firecracker processes.
fc_n() { pgrep -c -x firecracker || true; }

# `split4 FILE`: the 4 instances of a `spawn --count 4` FILE into FILE.0 … FILE.3.
split4() {
  local f=$1 i
  jq -e 'length == 4 and all(.[]; .state == "ready")' "$f" > /dev/null \
    || { jq . "$f" >&2; die "$f: not 4 ready instances"; }
  for i in 0 1 2 3; do jq ".[$i]" "$f" > "$f.$i"; done
}

# `spawn4 TAG FILE`: 4 ready instances at once, with distinct slots, host ports and addresses.
spawn4() {
  local tag=$1 f=$2 t0
  t0=$(mono_ms)
  spawn_into "$f" "$SNAP" --count 4 || die "$tag: spawn --count 4"
  log "$tag: 4 ready in $(($(mono_ms) - t0)) ms"
  split4 "$f"
  jq -e '([.[].slot] | unique | length) == 4' "$f" > /dev/null || die "$tag: the slots aren't distinct"
  jq -e '([.[].ports[].host] | unique | length) == ([.[].ports[]] | length)' "$f" > /dev/null \
    || die "$tag: the host ports aren't distinct"
  jq -e '([.[].ports[].direct] | unique | length) == ([.[].ports[]] | length)' "$f" > /dev/null \
    || die "$tag: the direct addresses aren't distinct"
}

# `alive TAG FILE…`: each instance is listed `ready` and answers SLP.
alive() {
  local tag=$1 f ls
  shift
  ls=$(sp --json ls) || die "$tag: propel-engine ls failed"
  for f in "$@"; do
    jq -e --arg id "$(id_of "$f")" 'any(.[]; .id == $id and .state == "ready")' <<< "$ls" > /dev/null \
      || { echo "$ls" >&2; die "$tag: $(id_of "$f") isn't ready"; }
    "$P" ping "$(game_host "$f")" --json --timeout 5s | jq -e '.version == "Paper 26.3"' > /dev/null \
      || die "$tag: $(id_of "$f") doesn't answer SLP"
  done
}

# `refused_code TAG RC CODE OUT_PREFIX CMD…`: CMD (a `propel-engine --json …`) exits RC with error CODE.
refused_code() {
  local tag=$1 want_rc=$2 code=$3 out=$4 rc=0
  shift 4
  "$@" > "$out.out" 2> "$out.err" < /dev/null || rc=$?
  jq -c .error "$out.err" 2> /dev/null || cat "$out.err"
  [ "$rc" = "$want_rc" ] || die "$tag: exit $rc, not $want_rc"
  jq -e --arg c "$code" '.error.code == $c' "$out.err" > /dev/null || die "$tag: not $code"
}

cmd_it5() {
  local f=$IT/it5.json i pids=() rc
  daemon_flags --max-instances 4
  spawn4 IT-5 "$f"
  # Ladders on all 4 at once.
  LISTENER=
  for i in 0 1 2 3; do
    (ladder "$f.$i" "p$i") > "$IT/it5-ladder-$i.log" 2>&1 &
    pids+=($!)
  done
  for i in 0 1 2 3; do
    wait "${pids[$i]}" || { cat "$IT/it5-ladder-$i.log" >&2; die "IT-5: instance $i's ladder"; }
  done
  # Restored from one snapshot: one listener, the snapshot's, in all 4.
  local l
  l=$(for i in 0 1 2 3; do probe "$f.$i" /state | jq .listenerId; done | sort -u | wc -l)
  [ "$l" = 1 ] || die "IT-5: the 4 instances don't share the snapshot's listener"
  # Chunk generation on all 4 at once (allocation-heavy: every JVM collects).
  for i in 0 1 2 3; do curl -fsS "$(probe_url "$f.$i")/bench?mobs=0&chunks=100" > /dev/null; done
  local deadline=$(($(mono_ms) + 300000)) done=0
  while [ "$done" -lt 4 ]; do
    sleep 4
    done=0
    for i in 0 1 2 3; do
      probe "$f.$i" /benchstatus | jq -e .finished > /dev/null && done=$((done + 1))
    done
    [ "$(mono_ms)" -lt "$deadline" ] || die "IT-5: chunk generation didn't finish on all 4 ($done done)"
  done
  for i in 0 1 2 3; do probe "$f.$i" /benchstatus | jq -c "{i: $i, elapsedMs, entities}"; done
  alive IT-5 "$f".{0,1,2,3}
  [ "$(fc_n)" = 4 ] || die "IT-5: $(fc_n) firecracker processes, not 4"
  [ "$(sp --json ls --all | jq length)" = 4 ] || { sp ls --all >&2; die "IT-5: a VM died"; }
  # A 5th: refused at once, the 4 untouched.
  refused_code "IT-5 5th spawn" 7 capacity_exhausted "$IT/it5-5th" sudo "$P" --json spawn "$SNAP"
  alive "IT-5 after the 5th" "$f".{0,1,2,3}
  log "IT-5: api→ready $(jq -r '.[].timings_ms.api_to_ready' "$f" | stats)"
  for i in 0 1 2 3; do
    record "$f.$i" it5
    kill_inst "$f.$i"
  done
  rc=$(sp --json ls --all | jq length)
  [ "$rc" = 0 ] || die "IT-5: $rc instances left"
}

# Pages the hot files on hugetlbfs hold.
hot_pages() {
  sudo find /run/propel/hugetlbfs -type f -printf '%s\n' 2> /dev/null \
    | awk '{ n += int(($1 + 2097151) / 2097152) } END { print n + 0 }'
}

# Pages the hot files reserve but never populated: each is written through a shared mapping of
# the whole file, which reserves every page, and the zero blocks it skips stay reserved for as
# long as the file exists (hugetlbfs counts populated pages in st_blocks).
hot_holes() {
  sudo find /run/propel/hugetlbfs -type f -printf '%s %b\n' 2> /dev/null \
    | awk '{ n += int(($1 + 2097151) / 2097152) - $2 * 512 / 2097152 } END { print n + 0 }'
}

# `daemon_kill9 TAG`: SIGKILLs the daemon: no Firecracker outlives it by 1 s (PDEATHSIG); then
# waits for its successor (systemd restarts it; the socket would start it anyway).
daemon_kill9() {
  local tag=$1 old now t0
  old=$(daemon_pid)
  [ "${old:-0}" != 0 ] || die "$tag: the daemon isn't running"
  t0=$(mono_ms)
  sudo kill -KILL "$old"
  while [ "$(fc_n)" != 0 ]; do
    if [ $(($(mono_ms) - t0)) -gt 1000 ]; then
      pgrep -a -x firecracker >&2
      die "$tag: firecracker outlived the daemon by 1 s"
    fi
    sleep 0.01
  done
  log "$tag: 0 firecracker $(($(mono_ms) - t0)) ms after the daemon's SIGKILL"
  jq -nc --arg tag "$tag" --argjson ms $(($(mono_ms) - t0)) '{tag: $tag, firecracker_gone_ms: $ms}' >> "$IT/it6-kill9.jsonl"
  for _ in $(seq 1 100); do
    now=$(daemon_pid)
    [ "${now:-0}" != 0 ] && [ "$now" != "$old" ] && break
    sleep 0.1
  done
  daemon_wait
}

# The daemon's host footprint, nothing running: no Firecracker, staging, scratch image or
# instance directory, the 2 MiB pool at the administrator's pages + the hot files', no
# reservation but the hot files' own holes, the slots' conntrack tables empty.
baseline_ok() {
  local tag=$1 ns c
  [ "$(fc_n)" = 0 ] || die "$tag: firecracker running"
  [ -z "$(sudo ls -A /var/lib/propel/snapshots/.staging 2> /dev/null)" ] || die "$tag: snapshot staging left"
  [ -z "$(sudo ls -A /run/propel/shm/staging 2> /dev/null)" ] || die "$tag: shm staging left"
  [ -z "$(sudo ls -A /run/propel/dump 2> /dev/null)" ] || die "$tag: dump staging left"
  if sudo ls -A /var/lib/propel/images | grep -E '^\.'; then die "$tag: a scratch image is left"; fi
  [ -z "$(sudo ls -A "$INSTANCES" 2> /dev/null)" ] || { sudo ls -la "$INSTANCES"; die "$tag: instance dirs left"; }
  [ "$(hp Rsvd)" = "$(hot_holes)" ] || die "$tag: $(hp Rsvd) hugepages reserved, not the hot files' $(hot_holes)"
  [ "$(hp Total)" = $((ADMIN_PAGES + $(hot_pages))) ] \
    || die "$tag: $(hp Total) hugepages, not $ADMIN_PAGES + $(hot_pages) for the hot files"
  for ns in $(sudo ip netns list | awk '/^propel-s/ { print $1 }'); do
    c=$(sudo ip netns exec "$ns" conntrack -C 2> /dev/null || echo 0)
    [ "$c" = 0 ] || die "$tag: $c conntrack entries in $ns"
  done
}

# `crash_build TAG WANT [NEED_FC]`: a build of the IT-6 recipe (CRASH_RECIPE, when set), its
# daemon SIGKILLed once the client printed a line matching WANT (and, with NEED_FC, a VM runs).
crash_build() {
  local tag=$1 want=$2 need_fc=${3:-} recipe=${CRASH_RECIPE:-$RECIPE6} pid rc=0 n
  n=$(sp --json snapshots ls | jq length)
  sudo "$P" build "$recipe" > "$IT/it6a-$tag.out" 2> "$IT/it6a-$tag.err" < /dev/null &
  pid=$!
  local deadline=$(($(mono_ms) + 900000))
  until grep -qE "$want" "$IT/it6a-$tag.err" && { [ -z "$need_fc" ] || [ "$(fc_n)" != 0 ]; }; do
    kill -0 "$pid" 2> /dev/null || { cat "$IT/it6a-$tag.err"; die "IT-6a $tag: the build ended first"; }
    [ "$(mono_ms)" -lt "$deadline" ] || die "IT-6a $tag: no \"$want\" in 15 min"
    sleep 0.05
  done
  daemon_kill9 "IT-6a $tag"
  wait "$pid" || rc=$?
  tail -3 "$IT/it6a-$tag.err"
  [ "$rc" != 0 ] || die "IT-6a $tag: the client reported success"
  health | jq -c .reconcile
  baseline_ok "IT-6a $tag"
  [ "$(sp --json snapshots ls | jq length)" = "$n" ] || die "IT-6a $tag: the aborted build left a snapshot"
  log "IT-6a $tag: killed, client exit $rc, store and host clean"
}

cmd_it6() {
  local dir=$1 f i r
  RECIPE6=$IT/it6-recipe
  RECIPE6S=$IT/it6s-recipe
  # The IT recipe with one more property: its own image. RECIPE6's run_mib is below what a
  # single boot needs, so it bakes and (a) can kill the bake; RECIPE6S is a single boot.
  for r in "$RECIPE6" "$RECIPE6S"; do
    rm -rf "$r"
    mkdir -p "$r"
    cp "$dir/PropelProbe.jar" "$dir/ca.pem" "$r/"
  done
  sed -e 's/^name = "it"$/name = "it6"/' \
    -e 's/^properties = { level-seed = "propel-it" }$/properties = { level-seed = "propel-it", motd = "it6" }/' \
    "$dir/propel.toml" > "$RECIPE6S/propel.toml"
  grep -q 'motd = "it6"' "$RECIPE6S/propel.toml" || die "IT-6: the recipe variant didn't apply"
  { cat "$RECIPE6S/propel.toml"; printf '\n[vm]\nrun_mib = 192\n'; } > "$RECIPE6/propel.toml"
  mocknet_up
  # No pre-warm: it would grow the pool while the footprint is measured.
  daemon_flags --max-instances 4 --no-prewarm
  sudo systemctl restart propel.service
  daemon_wait
  ADMIN_PAGES=$(($(hp Total) - $(hot_pages)))
  baseline_ok "IT-6 start"

  # (a) SIGKILL mid-build, in each phase, and in a single boot's first start.
  CRASH_RECIPE=$RECIPE6S crash_build first-start '^\[bake\] single boot: no bake' fc
  crash_build bake '^\[bake\] baking' fc
  crash_build boot '^\[boot\] booting the snapshot VM' fc
  crash_build settle '^\[settle\]' fc
  crash_build snapshot '^\[snapshot\]'
  sudo "$P" --json build "$RECIPE6" > "$IT/it6a-final.json" 2> "$IT/it6a-final.err" \
    || { cat "$IT/it6a-final.err"; die "IT-6a: the build after the crashes"; }
  local s6
  s6=$(jq -r .id "$IT/it6a-final.json")
  # A build told to stop at a log line does, with that line, and leaves nothing.
  if sp --json build "$RECIPE6" --force --name it6-stopped --fail-on-log 'Starting minecraft server version' \
    > /dev/null 2> "$IT/it6a-stopped.err"; then
    die "IT-6a: --fail-on-log let the build through"
  fi
  tail -n 1 "$IT/it6a-stopped.err" | jq -e '.error.code == "boot_failed"
    and (.error.message | test("the server logged: .*Starting minecraft server version"))
    and any(.error.details.log_tail[]; startswith("paper: ") and test("Starting minecraft server version"))
    and any(.error.details.server_log[]; test("Starting minecraft server version"))
    and all(.error.details.server_log[]; test("^(fc|serial|paper): ") | not)' > /dev/null \
    || { cat "$IT/it6a-stopped.err" >&2; die "IT-6a: the stopped build's error"; }
  sp --json snapshots ls | jq -e 'all(.[]; .name != "it6-stopped")' > /dev/null || die "IT-6a: the stopped build left a snapshot"
  sp snapshots rm "$s6" > /dev/null
  log "IT-6a: the next build succeeded ($s6, removed)"

  # (b) SIGKILL with 4 ready instances: reconcile finds no orphan.
  f=$IT/it6b.json
  spawn4 IT-6b "$f"
  daemon_kill9 IT-6b
  health > "$IT/it6b-health.json"
  jq -c .reconcile "$IT/it6b-health.json"
  jq -e '.reconcile.orphans_killed == 0 and .reconcile.instances_removed == 4' "$IT/it6b-health.json" > /dev/null \
    || die "IT-6b: reconcile isn't orphans_killed 0 / instances_removed 4"
  jq -e '.slots.used == 0 and .instances == 0' "$IT/it6b-health.json" > /dev/null || die "IT-6b: slots or instances held"
  sp --json snapshots ls | jq -e --arg id "$(jq -r .id "$IT/build.json")" \
    'any(.[]; .id == $id and .eligible and .hot_state == "present")' > /dev/null || die "IT-6b: the snapshot isn't hot and eligible"
  baseline_ok IT-6b
  log "IT-6b: reconcile $(jq -c .reconcile "$IT/it6b-health.json")"

  # (c) SIGTERM with 4 instances: exit 0 within 15 s, everything back.
  f=$IT/it6c.json
  spawn4 IT-6c "$f"
  local t0 ms
  t0=$(mono_ms)
  sudo systemctl stop propel.service
  ms=$(($(mono_ms) - t0))
  systemctl show -p Result -p ExecMainCode -p ExecMainStatus propel.service | tee "$IT/it6c-stop.txt"
  if ! grep -qx 'Result=success' "$IT/it6c-stop.txt" || ! grep -qx 'ExecMainStatus=0' "$IT/it6c-stop.txt"; then
    sudo journalctl -u propel.service -n 40 --no-pager >&2
    die "IT-6c: the daemon didn't exit 0"
  fi
  [ "$ms" -le 15000 ] || die "IT-6c: the stop took $ms ms"
  [ -z "$(sudo ip netns list | awk '/^propel-s/')" ] || { sudo ip netns list; die "IT-6c: slot netns left"; }
  [ -z "$(sudo find /sys/fs/cgroup/propel/instances /sys/fs/cgroup/propel-bases -mindepth 1 -maxdepth 1 -type d 2> /dev/null)" ] \
    || die "IT-6c: instance cgroups left"
  baseline_ok IT-6c
  log "IT-6c: SIGTERM → exit 0 in $ms ms, pool at baseline"
  echo "$ms" > "$IT/it6c-stop.ms"
  daemon_wait

  # (d) kill -9 one Firecracker: that instance alone is `crashed`, its slot released.
  f=$IT/it6d.json
  spawn4 IT-6d "$f"
  local victim vpid
  victim=$(id_of "$f.0")
  vpid=$(jq -r .pid "$f.0")
  [[ $(ps -o comm= -p "$vpid") == firecracker ]] || die "IT-6d: pid $vpid isn't $victim's firecracker"
  sudo kill -KILL "$vpid"
  for _ in $(seq 1 100); do
    sp --json ls --all | jq -e --arg id "$victim" 'any(.[]; .id == $id and .state == "crashed")' > /dev/null && break
    sleep 0.1
  done
  sp --json ls --all | tee "$IT/it6d-ls.json" | jq -e --arg id "$victim" \
    'any(.[]; .id == $id and .state == "crashed" and .error.code != null)' > /dev/null \
    || die "IT-6d: $victim isn't crashed with an error"
  jq -c --arg id "$victim" '.[] | select(.id == $id) | .error | {code, message}' "$IT/it6d-ls.json"
  alive IT-6d "$f".{1,2,3}
  for _ in $(seq 1 50); do
    health | jq -e '.slots.used == 3 and .instances == 3' > /dev/null && break
    sleep 0.1
  done
  health | jq -e '.slots.used == 3 and .instances == 3' > /dev/null \
    || { health | jq -c '{slots, instances}'; die "IT-6d: the crashed instance's slot isn't released"; }
  spawn_it "IT-6d replacement" "$IT/it6d-new.json"
  alive "IT-6d after the replacement" "$f".{1,2,3} "$IT/it6d-new.json"
  # Another daemon that is started by hand, with a run directory of its own, is refused before it takes
  # these for what an earlier one left.
  refused_code "IT-6d a second daemon" 2 in_use "$IT/it6d-second" \
    sudo timeout 60 env PROPEL_RUN_DIR="$IT/second-run" "$P" --json serve \
    --listen "unix:$IT/second-run/propel.sock" --http off
  jq -e '.error.message | contains("/run/propel/propel.sock")' "$IT/it6d-second.err" > /dev/null \
    || die "IT-6d: the refusal doesn't say which daemon runs"
  sudo rm -rf "$IT/second-run"
  alive "IT-6d beside a second daemon" "$f".{1,2,3} "$IT/it6d-new.json"
  sp kill --all > /dev/null
  [ "$(sp --json ls --all | jq length)" = 0 ] || die "IT-6d: instances left after kill --all"

  # (e) A spawn racing `snapshots rm`: the spawn waiting for capacity holds the snapshot.
  f=$IT/it6e.json
  spawn4 IT-6e "$f"
  sudo "$P" --json spawn "$SNAP" --wait-capacity 120s > "$IT/it6e-queued.json" 2> "$IT/it6e-queued.err" < /dev/null &
  local qpid=$!
  for _ in $(seq 1 100); do
    [ "$(health | jq .capacity_waiters)" = 1 ] && break
    sleep 0.1
  done
  [ "$(health | jq .capacity_waiters)" = 1 ] || die "IT-6e: the 5th spawn isn't queued"
  refused_code "IT-6e rm" 2 in_use "$IT/it6e-rm" sudo "$P" --json snapshots rm "$SNAP"
  # --force kills the 4 dependents, which admits the queued spawn: the snapshot is still in use.
  refused_code "IT-6e rm --force" 2 in_use "$IT/it6e-rmf" sudo "$P" --json snapshots rm "$SNAP" --force
  wait "$qpid" || { cat "$IT/it6e-queued.err"; die "IT-6e: the queued spawn failed"; }
  jq -e '.state == "ready"' "$IT/it6e-queued.json" > /dev/null || die "IT-6e: the queued spawn isn't ready"
  # What it waited is told apart from its restore (at least the two refused `rm`s, well under its total).
  jq -e '.timings_ms | .queued > 10 and .queued < .api_to_ready' "$IT/it6e-queued.json" > /dev/null \
    || { jq -c .timings_ms "$IT/it6e-queued.json" >&2; die "IT-6e: the wait isn't in timings_ms.queued"; }
  alive "IT-6e queued" "$IT/it6e-queued.json"
  [ "$(sp --json ls --all | jq length)" = 1 ] || { sp ls --all >&2; die "IT-6e: rm --force didn't kill the 4 dependents"; }
  sp --json snapshots inspect "$SNAP" | jq -e '.state == "ready"' > /dev/null || die "IT-6e: the snapshot is gone"
  kill_checked "$IT/it6e-queued.json"
  log "IT-6e: rm → in_use; rm --force with a spawn in flight → in_use, the spawn ready"
  jq -n --slurpfile b "$IT/it6b-health.json" --slurpfile k <(jq -s . "$IT/it6-kill9.jsonl") \
    --argjson stop "$(cat "$IT/it6c-stop.ms")" --slurpfile d "$IT/it6d-ls.json" --arg victim "$victim" '{
    a_phases_killed: ["first-start", "bake", "boot", "settle", "snapshot"], kill9: $k[0],
    b_reconcile: $b[0].reconcile, c_sigterm_stop_ms: $stop,
    d_crashed: ($d[0][] | select(.id == $victim) | {state, error: .error.code}),
    e_rm: "in_use", e_rm_force: "in_use", e_queued_spawn: "ready"}' > "$IT/it6.json"
}

# ---- IT-14 / IT-15: persistent volumes, hibernate and wake ---------------------------------

# `vol_json VOLUME`: the volume's API object.
vol_json() { sp --json volumes inspect "$1"; }

# `inst_json ID`: the instance's API object (asleep and stopped ones too).
inst_json() { sp --json ls --all | jq -e --arg id "$1" '.[] | select(.id == $id)'; }

# `hibernate_into FILE ID [ARGS…]`: `propel-engine --json hibernate ID ARGS…` into FILE, checked asleep.
hibernate_into() {
  local f=$1 id=$2
  shift 2
  sudo "$P" --json hibernate "$id" "$@" > "$f" 2> "$f.err" || { cat "$f.err" >&2; die "$id: hibernate failed"; }
  jq -e '.state == "asleep" and (.ports | length) == 0 and .timings_ms.hibernate > 0' "$f" > /dev/null \
    || { jq . "$f" >&2; die "$id: not asleep after hibernate"; }
}

# `wake_into FILE ID [ARGS…]`: `propel-engine --json wake ID ARGS…` into FILE, checked ready.
wake_into() {
  local f=$1 id=$2
  shift 2
  sudo "$P" --json wake "$id" "$@" > "$f" 2> "$f.err" || { cat "$f.err" >&2; die "$id: wake failed"; }
  jq -e --arg id "$id" '.state == "ready" and .id == $id' "$f" > /dev/null || { jq . "$f" >&2; die "$id: not ready after wake"; }
}

# `restored FILE`: the instance in FILE came from its hibernate snapshot (paged from its chunks
# through userfaultfd, clock stepped), not a cold boot.
restored() { jq -e '.memory_backing == "uffd-4k" and .timings_ms.step != null and .cold_boot_reason == null' "$1" > /dev/null; }
# `restored_since TAG SNAPSHOT EPOCH`: SNAPSHOT's `last_restored_at` is EPOCH (seconds) or later;
# `restored_since TAG SNAPSHOT never`: it has none.
restored_since() {
  local s
  s=$(sp --json snapshots inspect "$2") || die "$1: inspect $2"
  if [ "$3" = never ]; then
    jq -e '.last_restored_at == null' <<< "$s" > /dev/null || die "$1: $2 records a restore: $(jq -c '{last_restored_at}' <<< "$s")"
  else
    jq -e --argjson t "$3" '.last_restored_at != null and (.last_restored_at | sub("\\.[0-9]+"; "") | fromdateiso8601) >= $t' <<< "$s" > /dev/null \
      || die "$1: $2 records no restore since $3: $(jq -c '{last_restored_at}' <<< "$s")"
  fi
}
cold_booted() { jq -e '.memory_backing == "file-4k" and .timings_ms.step == null' "$1" > /dev/null; }
# `woke_cold FILE`: cold-booted for want of its saved memory, and the answer says why.
woke_cold() { cold_booted "$1" && jq -e '.cold_boot_reason | length > 0' "$1" > /dev/null; }

# `asleep_ok TAG ID VOLUME SNAPSHOT GEN`: no VM, no instance dir, no hot file, the volume free
# at GEN with SNAPSHOT committed; the snapshot disk-tier only. Prints the guest RAM held (MiB).
asleep_ok() {
  local tag=$1 id=$2 vol=$3 snap=$4 gen=$5 v rss
  [ "$(fc_n)" = 0 ] || die "$tag: firecracker runs while $id is asleep"
  sudo test ! -e "$INSTANCES/$id" || die "$tag: $INSTANCES/$id is left while asleep"
  v=$(vol_json "$vol")
  jq -e --arg s "$snap" --argjson g "$gen" '.lease == null and .committed_snapshot == $s and .generation == $g and .instance != null' <<< "$v" > /dev/null \
    || { echo "$v" >&2; die "$tag: the volume isn't free at generation $gen with $snap committed"; }
  sp --json snapshots inspect "$snap" | jq -e '.lifecycle == "durable" and .fingerprint.disk_mode == "durable-volume"
    and .artifacts.mem.tiers.hot == null and .artifacts.mem.tiers.disk.state == "ready"' > /dev/null \
    || die "$tag: $snap isn't a durable, disk-tier-only snapshot"
  # `ps` fails when there is none, as there should be.
  rss=$({ ps -o rss= -C firecracker 2> /dev/null || true; } | awk '{ n += $1 } END { print int(n / 1024) }')
  echo "${rss:-0}"
}

# `stale_ok TAG SNAPSHOT`: the superseded hibernate snapshot can't be restored: snapshot_stale
# (exit 6) on its volume's generation.
stale_ok() {
  local tag=$1 snap=$2 rc=0 out
  out=$(sudo "$P" --json spawn "$snap" 2>&1 > /dev/null) || rc=$?
  [ "$rc" = 6 ] || { echo "$out" >&2; die "$tag: spawning superseded $snap exited $rc, not 6"; }
  jq -e '.error.code == "snapshot_stale" and (.error.details.mismatch | index("fingerprint.disk_generation"))' <<< "$out" > /dev/null \
    || { echo "$out" >&2; die "$tag: $snap isn't stale on fingerprint.disk_generation"; }
}

# `mounted_rw TAG ID`: the volume is the guest's server dir, read-write (G-DRV).
mounted_rw() {
  sp exec "$2" --shell -- sh -c 'grep " /srv/server " /proc/mounts' | grep -E '^/dev/vdb /srv/server ext4 rw' > /dev/null \
    || die "$1: /dev/vdb isn't mounted rw at /srv/server"
}

# `marker ID TEXT`: appends TEXT to the world's marker file (through the guest's page cache).
marker() { sp exec "$1" --shell -- sh -c "echo $2 >> /srv/server/propel-it-marker.txt" > /dev/null || die "$1: marker $2"; }
markers() { sp exec "$1" --shell -- cat /srv/server/propel-it-marker.txt | paste -sd' '; }

# `server_data TAG ID`: a score, a team, command storage and a boss bar. They belong to no world: saving
# every world leaves them out. `server_data_ok TAG ID`: they are all there.
server_data() {
  local c
  for c in "scoreboard objectives add propel_it dummy" "scoreboard players set someone propel_it 5" "team add propel_it" \
    "data modify storage propel:it kept set value 7" "bossbar add propel:it \"propel-it-bar\""; do
    sp exec "$2" "minecraft:$c" > /dev/null || die "$1: $c"
  done
  server_data_ok "$1 (just made)" "$2"
}
server_data_ok() {
  sp exec "$2" "minecraft:scoreboard players get someone propel_it" --expect "has 5" --timeout 10s > /dev/null || die "$1: the score is lost"
  sp exec "$2" "minecraft:team list" --expect "\[propel_it\]" --timeout 10s > /dev/null || die "$1: the team is lost"
  sp exec "$2" "minecraft:data get storage propel:it" --expect "kept: 7" --timeout 10s > /dev/null || die "$1: the command storage is lost"
  sp exec "$2" "minecraft:bossbar list" --expect "\[propel-it-bar\]" --timeout 10s > /dev/null || die "$1: the boss bar is lost"
}

# `noise ID MIB`: puts MIB of random bytes into the server's memory and prints their sum, which `noise_sum ID`
# works out anew: what the server doesn't ask for in between shows whether its snapshots have all of it.
noise() {
  sp exec "$1" --shell --timeout 60s -- sh -c "head -c $2M /dev/urandom > /run/noise" > /dev/null || die "$1: $2 MiB of noise"
  noise_sum "$1"
}
noise_sum() { sp exec "$1" --shell --timeout 60s -- sha256sum /run/noise | grep -oE '^[0-9a-f]{64}' || die "$1: the sum of its noise"; }

# No watchdog or Timer storm on the instance in FILE since its wake: the timers over WINDOW s
# and the log since the wake. Every caller's wake restores from the disk tier, so the timers may
# show one catch-up pair (`timers_ok … catchup`).
calm_ok() {
  local f=$1 tag=$2 s1 s2 out bad rc=0
  s1=$(timer_sample "$f")
  sleep "${3:-3}"
  s2=$(timer_sample "$f")
  timers_ok "$(id_of "$f") ($tag)" "$s1" "$s2" catchup
  out=$(sp logs --raw "$(id_of "$f")" | strip_ansi) || die "$tag: propel-engine logs failed"
  bad=$(grep -E 'Watchdog|Can.t keep up|DO NOT REPORT' <<< "$out") || rc=$?
  [ "$rc" -le 1 ] || die "$tag: the log scan failed (grep exit $rc)"
  [ -z "$bad" ] || { printf '%s\n' "$bad" >&2; die "$tag: watchdog or lag lines since the wake"; }
}

cmd_it14() {
  local n=${1:-5} vol=it14-world f id id2 i snap prev gen want_mem want_db mem r h w rss t off since
  daemon_flags
  trap 'sp kill --all > /dev/null 2>&1; sp volumes rm --force it14-world > /dev/null 2>&1; true' EXIT
  # 1. A new volume from the IT snapshot: created, then cold-booted from it.
  f=$IT/it14-0.json
  spawn_into "$f" "$SNAP" --volume "$vol" --name it14 || die "IT-14: spawn --volume failed"
  id=$(id_of "$f")
  jq -e '.state == "ready" and .volume_name == "it14-world"' "$f" > /dev/null || { jq . "$f" >&2; die "IT-14: not ready on its volume"; }
  cold_booted "$f" || { jq . "$f" >&2; die "IT-14: a new volume didn't cold-boot"; }
  log "IT-14: volume $vol created and cold-booted in $(jq .timings_ms.api_to_ready "$f") ms"
  vol_json "$vol" | jq -e --arg id "$id" '.generation == 1 and .lease.instance == $id' > /dev/null || die "IT-14: generation 1 not leased to $id"
  mounted_rw "IT-14 cold boot" "$id"
  probe "$f" /bump | jq -e '.ok and .mem == 1 and .dbBump == 1' > /dev/null || die "IT-14: /bump after the cold boot"
  marker "$id" c0
  # 2. G-DRV across snapshot/load in another instance directory: hibernate, forget the instance
  # (kill: the volume stays with its snapshot), re-attach it as a new instance.
  h=$IT/it14-h0.json
  hibernate_into "$h" "$id"
  snap=$(jq -r .snapshot "$h")
  rss=$(asleep_ok "IT-14 G-DRV" "$id" "$vol" "$snap" 1)
  sp kill "$id" > /dev/null
  vol_json "$vol" | jq -e --arg s "$snap" '.instance == null and .committed_snapshot == $s' > /dev/null || die "IT-14: kill touched the volume"
  f=$IT/it14-1.json
  spawn_into "$f" --volume "$vol" --name it14 || die "IT-14: re-attach failed"
  id2=$(id_of "$f")
  [ "$id2" != "$id" ] || die "IT-14: the re-attach reused $id's directory"
  restored "$f" || { jq . "$f" >&2; die "IT-14: the re-attach didn't restore the committed snapshot"; }
  mounted_rw "IT-14 restore" "$id2"
  # Its memory came back (mem continues), and the disk under it (dbBump continues).
  probe "$f" /bump | jq -e '.ok and .mem == 2 and .dbBump == 2' > /dev/null || die "IT-14: /bump after the restore in $INSTANCES/$id2: $(probe "$f" /state)"
  marker "$id2" c1
  [ "$(markers "$id2")" = "c0 c1" ] || die "IT-14: markers after the restore: $(markers "$id2")"
  log "IT-14: G-DRV: cold boot in $id, snapshot/load in $id2: the volume written from both"
  id=$id2
  want_mem=2
  want_db=2
  prev=$snap
  # 3. Chained cycles: mutate → hibernate → wake (one woken 7 days later).
  for i in $(seq 1 "$n"); do
    gen=$(vol_json "$vol" | jq .generation)
    want_mem=$((want_mem + 1))
    want_db=$((want_db + 1))
    probe "$f" /bump | jq -e --argjson m "$want_mem" --argjson d "$want_db" '.ok and .mem == $m and .dbBump == $d' > /dev/null \
      || die "IT-14 #$i: /bump before the hibernate: $(probe "$f" /state)"
    marker "$id" "m$i"
    sp exec "$id" "lp creategroup it14g$i" --expect "it14g$i was successfully created" --timeout 10s > /dev/null || die "IT-14 #$i: exec"
    h=$IT/it14-h$i.json
    hibernate_into "$h" "$id"
    snap=$(jq -r .snapshot "$h")
    [ "$snap" != "$prev" ] || die "IT-14 #$i: the hibernate reused $prev"
    rss=$(asleep_ok "IT-14 #$i" "$id" "$vol" "$snap" "$gen")
    [ "$rss" = 0 ] || die "IT-14 #$i: ${rss} MiB of guest RAM while asleep"
    # The previous hibernate snapshot went with this one's commit.
    if sp --json snapshots inspect "$prev" > /dev/null 2>&1; then die "IT-14 #$i: superseded $prev is left"; fi
    w=$IT/it14-w$i.json
    off=()
    [ "$i" = 3 ] && off=(--clock-offset +7d)
    restored_since "IT-14 #$i" "$snap" never
    since=$(date +%s)
    t=$(mono_ms)
    wake_into "$w" "$id" "${off[@]}"
    t=$(($(mono_ms) - t))
    restored "$w" || { jq . "$w" >&2; die "IT-14 #$i: the wake didn't restore $snap"; }
    restored_since "IT-14 #$i" "$snap" "$since"
    vol_json "$vol" | jq -e --argjson g $((gen + 1)) --arg id "$id" '.generation == $g and .lease.instance == $id' > /dev/null \
      || die "IT-14 #$i: the wake didn't advance the generation to $((gen + 1))"
    stale_ok "IT-14 #$i" "$snap"
    f=$w
    # From the +7d wake on, every wake keeps the offset: the world's clock never steps back.
    if [ "$i" -ge 3 ]; then
      jq -e '.clock.offset_ms == 604800000' "$f" > /dev/null || die "IT-14 #$i: no +7d clock"
      local gw hw
      gw=$(sp exec "$id" --shell -- date +%s)
      hw=$(date +%s)
      [ $((gw - hw - 604800)) -le 5 ] && [ $((gw - hw - 604800)) -ge -5 ] || die "IT-14 #$i: guest wall $gw isn't host $hw + 7 d"
    fi
    mem=$(probe "$f" /state | jq .mem)
    [ "$mem" = "$want_mem" ] || die "IT-14 #$i: mem $mem after the wake, not $want_mem (RAM not restored)"
    [[ "$(markers "$id")" == *" m$i" ]] || die "IT-14 #$i: markers $(markers "$id")"
    calm_ok "$f" "IT-14 #$i" 3
    record "$w" it14 "{cycle: $i, wake_wall_ms: $t, asleep_guest_ram_mib: $rss, generation: $((gen + 1)),
      hibernate_ms: $(jq -c .timings_ms "$h"), clock_offset_ms: (.clock.offset_ms // 0)}"
    log "IT-14 #$i: hibernate $(jq .timings_ms.hibernate "$h") ms (flush $(jq .timings_ms.flush "$h"), snapshot $(jq .timings_ms.snapshot "$h"), compress $(jq .timings_ms.compress "$h")); wake ${t} ms wall, api→ready $(jq .timings_ms.api_to_ready "$w") ms (ChunkSource, ${off[*]:-no offset})"
    prev=$snap
  done
  # 4. Kill (the world flushed first) → re-attach: the volume cold-boots with every mutation.
  want_db=$((want_db + 1))
  probe "$f" /bump | jq -e --argjson d "$want_db" '.dbBump == $d' > /dev/null || die "IT-14: the last /bump"
  marker "$id" final
  server_data "IT-14" "$id"
  sp kill "$id" > /dev/null
  vol_json "$vol" | jq -e '.lease == null and .committed_snapshot == null and .instance == null' > /dev/null \
    || die "IT-14: the killed instance's lease or snapshot survived"
  f=$IT/it14-final.json
  spawn_into "$f" --volume "$vol" || die "IT-14: the final re-attach failed"
  cold_booted "$f" || { jq . "$f" >&2; die "IT-14: the final re-attach didn't cold-boot"; }
  id=$(id_of "$f")
  probe "$f" /state | jq -e --argjson d "$want_db" '.mem == 0 and .dbBump == $d' > /dev/null \
    || die "IT-14: after kill → re-attach: $(probe "$f" /state) (dbBump $want_db expected)"
  [ "$(markers "$id")" = "c0 c1 $(seq -f 'm%g' 1 "$n" | paste -sd' ') final" ] || die "IT-14: markers after the cold boot: $(markers "$id")"
  sp exec "$id" "lp listgroups" --expect "it14g$n" --timeout 20s > /dev/null || die "IT-14: LuckPerms lost it14g$n"
  server_data_ok "IT-14: after kill → re-attach" "$id"
  # 5. The same without the flush plugin (other.sh).
  without_flush_plugin "$f" "$id"
  # 6. With it again, on a full volume, which ends it.
  full_volume "$f" "$id"
  sp volumes rm "$vol" > /dev/null
  if sp --json snapshots inspect "$prev" > /dev/null 2>&1; then die "IT-14: the volume's hibernate snapshot $prev outlived it"; fi
  trap - EXIT
  log "IT-14: hibernate ms $(jq -r 'select(.it == "it14") | .hibernate_ms.hibernate' "$IT/results.jsonl" | stats)"
  log "IT-14: ChunkSource wake api→ready ms $(jq -r 'select(.it == "it14") | .timings_ms.api_to_ready' "$IT/results.jsonl" | stats)"
}

cmd_it15() {
  local vol=it15-world f id h snap gen w k pid rc out
  local -a pids=()
  daemon_flags
  # One volume per `volumes rm` (it takes exactly one).
  trap 'sp kill --all > /dev/null 2>&1; sp volumes rm --force it15-world > /dev/null 2>&1; sp volumes rm --force it15-b > /dev/null 2>&1; true' EXIT
  f=$IT/it15-0.json
  spawn_into "$f" "$SNAP" --volume "$vol" --name it15 || die "IT-15: spawn --volume failed"
  id=$(id_of "$f")
  probe "$f" /bump | jq -e '.dbBump == 1' > /dev/null || die "IT-15: /bump"
  marker "$id" a
  # (a) An attached volume can't be removed.
  rc=0
  out=$(sudo "$P" --json volumes rm "$vol" 2>&1 > /dev/null) || rc=$?
  if [ "$rc" != 2 ] || ! jq -e '.error.code == "in_use"' <<< "$out" > /dev/null; then
    echo "$out" >&2
    die "IT-15: volumes rm while attached exited $rc"
  fi
  # (b) Three concurrent wakes: one restore.
  h=$IT/it15-h1.json
  hibernate_into "$h" "$id"
  gen=$(vol_json "$vol" | jq .generation)
  for k in 1 2 3; do
    sudo "$P" --json wake "$id" > "$IT/it15-w$k.json" 2> "$IT/it15-w$k.err" &
    pids+=($!)
  done
  for k in 1 2 3; do wait "${pids[$((k - 1))]}" || { cat "$IT/it15-w$k.err" >&2; die "IT-15: wake #$k failed"; }; done
  pid=$(jq .pid "$IT/it15-w1.json")
  for k in 1 2 3; do
    jq -e --argjson p "$pid" --arg id "$id" '.state == "ready" and .id == $id and .pid == $p' "$IT/it15-w$k.json" > /dev/null \
      || die "IT-15: wake #$k isn't the same VM (pid $pid)"
  done
  [ "$(pgrep -c -x firecracker)" = 1 ] || die "IT-15: $(pgrep -c -x firecracker) VMs after 3 wakes"
  vol_json "$vol" | jq -e --argjson g $((gen + 1)) '.generation == $g' > /dev/null || die "IT-15: 3 wakes advanced the generation more than once"
  restored "$IT/it15-w1.json" || die "IT-15: the shared wake didn't restore"
  log "IT-15: 3 concurrent wakes → 1 restore (pid $pid, generation $((gen + 1)))"
  # (c) Kill keeps the volume.
  sp kill "$id" > /dev/null
  vol_json "$vol" | jq -e '.instance == null and .lease == null' > /dev/null || die "IT-15: kill didn't detach the volume"
  sudo test -s "/var/lib/propel/volumes/$(vol_json "$vol" | jq -r .id)/disk.ext4" || die "IT-15: kill removed the disk"
  # (d) A deleted committed snapshot: the wake cold-boots the flushed world.
  f=$IT/it15-1.json
  spawn_into "$f" --volume "$vol" || die "IT-15: re-attach"
  id=$(id_of "$f")
  probe "$f" /bump | jq -e '.dbBump == 2' > /dev/null || die "IT-15: /bump after the re-attach"
  marker "$id" d
  server_data "IT-15" "$id"
  h=$IT/it15-h2.json
  hibernate_into "$h" "$id"
  snap=$(jq -r .snapshot "$h")
  rc=0
  sudo "$P" --json snapshots rm "$snap" > /dev/null 2>&1 || rc=$?
  [ "$rc" = 2 ] || die "IT-15: removing an asleep instance's snapshot without --force exited $rc"
  sp snapshots rm --force "$snap" > /dev/null
  inst_json "$id" | jq -e '.state == "stopped"' > /dev/null || die "IT-15: the instance isn't stopped without its snapshot"
  w=$IT/it15-w4.json
  wake_into "$w" "$id"
  woke_cold "$w" || { jq . "$w" >&2; die "IT-15: no cold boot without the snapshot"; }
  probe "$w" /state | jq -e '.mem == 0 and .dbBump == 2' > /dev/null || die "IT-15: after the cold boot: $(probe "$w" /state)"
  [ "$(markers "$id")" = "a d" ] || die "IT-15: markers after the cold boot: $(markers "$id")"
  server_data_ok "IT-15: asleep, woken without its memory" "$id"
  log "IT-15: a deleted hibernate snapshot → cold boot in $(jq .timings_ms.api_to_ready "$w") ms, the flushed world intact"
  # (e) SIGKILL the daemon while the instance is live, after a hibernate → wake: its committed
  # snapshot is now stale RAM, never to be restored.
  h=$IT/it15-h3.json
  hibernate_into "$h" "$id"
  w=$IT/it15-w5.json
  wake_into "$w" "$id"
  restored "$w" || die "IT-15: the wake before the SIGKILL didn't restore"
  probe "$w" /bump | jq -e '.mem == 1 and .dbBump == 3' > /dev/null || die "IT-15: /bump before the SIGKILL"
  sp exec "$id" --shell -- sync > /dev/null
  daemon_kill9 "IT-15e"
  health | jq -c .reconcile | tee "$IT/it15-reconcile.json"
  jq -e '.leases_released >= 1 and .instances_stopped >= 1 and .orphans_killed == 0' "$IT/it15-reconcile.json" > /dev/null \
    || die "IT-15: reconcile didn't release the lease and stop the instance (or killed an orphan)"
  inst_json "$id" | jq -e '.state == "stopped"' > /dev/null || die "IT-15: not stopped after the daemon's SIGKILL"
  vol_json "$vol" | jq -e '.lease == null' > /dev/null || die "IT-15: the lease survived reconcile"
  w=$IT/it15-w6.json
  wake_into "$w" "$id"
  woke_cold "$w" || { jq . "$w" >&2; die "IT-15: the wake after the SIGKILL restored (stale RAM)"; }
  probe "$w" /state | jq -e '.mem == 0 and .dbBump == 3' > /dev/null || die "IT-15: after the SIGKILL: $(probe "$w" /state)"
  # (f) Removal: after the kill, and with --force while attached.
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null || die "IT-15: volumes rm after the kill"
  spawn_into "$IT/it15-b.json" "$SNAP" --volume it15-b || die "IT-15: second volume"
  out=$(sp --json volumes rm --force it15-b) || die "IT-15: volumes rm --force"
  jq -e --arg id "$(id_of "$IT/it15-b.json")" '.instances_removed == [$id]' <<< "$out" > /dev/null || die "IT-15: --force didn't remove its instance"
  [ "$(fc_n)" = 0 ] || die "IT-15: firecracker left"
  trap - EXIT
  jq -n -c --arg runner "${RUNNER_LABEL:-local}" --slurpfile r "$IT/it15-reconcile.json" \
    --slurpfile cold "$IT/it15-w4.json" --slurpfile kill9 "$IT/it15-w6.json" --slurpfile w "$IT/it15-w1.json" \
    '{it: "it15", runner: $runner, concurrent_wakes: 3, restores: 1, reconcile: $r[0],
      shared_wake_api_to_ready_ms: $w[0].timings_ms.api_to_ready,
      cold_boot_after_snapshot_rm_ms: $cold[0].timings_ms.api_to_ready,
      cold_boot_after_kill9_ms: $kill9[0].timings_ms.api_to_ready}' | tee -a "$IT/results.jsonl"
}

# `java_signal FILE SIG`: sends SIG to the JVM of the instance in FILE (its pid from the guest's
# health, which answers whatever the JVM does).
java_signal() {
  local pid
  pid=$(idebug "$1" control '{"op":"health"}' | jq -r .java.pid)
  gsh "$1" "kill -$2 $pid" > /dev/null || die "$(id_of "$1"): kill -$2 java ($pid)"
}

# `prep_seen FILE CMD`: runs CMD in the guest of the instance in FILE as soon as a `prep` asks its server
# for a garbage collection, over a connection to the JVM's socket for commands (state 02 until the JVM takes
# it, then 03; the socket itself, 01, stays open from the first one on); `flush_seen FILE CMD`: as soon as its
# server writes the first files of a save (by the time it logs that the world is saved, the VM may be paused
# already).
prep_seen() {
  gsh "$1" "until grep -qE ' 0[23] +[0-9]+ .*/[.]java_pid' /proc/net/unix; do sleep 0.01; done; $2" > /dev/null
}
# `prep_held FILE JAVA`: that prep then takes 2 s at least, as the JVM (pid JAVA) stands still for so long.
prep_held() { prep_seen "$1" "kill -STOP $2; (sleep 2; kill -CONT $2) > /dev/null 2>&1 &"; }
flush_seen() {
  local dir=/srv/server/world/dimensions/minecraft/overworld/data/minecraft
  gsh "$1" ": > /tmp/ref; until [ $dir/world_clocks.dat -nt /tmp/ref ]; do :; done; $2" > /dev/null
}

# `hung_in PHASE CODE FILE JAVA`: the JVM (pid JAVA) of the instance in FILE stops in PHASE of a hibernate,
# which is refused there with CODE; the instance is ready again.
hung_in() {
  local phase=$1 code=$2 f=$3 java=$4 id out=$IT/it15w-hib-$1 gc body='{}'
  # It waits for a collection for as long as the hibernate may take.
  [ "$phase" != prep ] || body='{"timeout_ms": 30000}'
  id=$(id_of "$f")
  "${phase}_seen" "$f" "kill -STOP $java" &
  gc=$!
  # The phases it got through, and its error.
  sudo curl -sS --max-time 120 --unix-socket "$SOCK" -H 'Accept: application/x-ndjson' \
    -H 'content-type: application/json' -d "$body" \
    "http://propel/v1/instances/$id/hibernate" > "$out" || die "IT-15w: $phase: the hibernate's stream"
  wait "$gc" || die "IT-15w: stopping the JVM in its $phase"
  jq -e -s --arg last "$phase" --arg code "$code" '.[-1].error.code == $code and .[-2].phase == $last' "$out" > /dev/null \
    || { cat "$out" >&2; die "IT-15w: a server that hangs in its $phase wasn't refused there"; }
  log "IT-15w: $phase: $(jq -r -s '.[-1].error.message' "$out")"
  inst_json "$id" | jq -e '.state == "ready"' > /dev/null || die "IT-15w: not ready after hanging in its $phase"
}

# `nobody_online FILE`: waits ≤ 10 s until the game port of the instance in FILE lists 0
# players (the server sees a client's disconnect a tick after it goes).
nobody_online() {
  local _ addr
  addr=$(jq -r '.ports[] | select(.guest == 25565) | .direct' "$1")
  for _ in $(seq 1 20); do
    mcping "$addr" 1 | jq -e -s 'any(.[]; .event == "pings" and .status.players.online == 0)' > /dev/null && return 0
    sleep 0.5
  done
  die "$(id_of "$1"): the server still lists players"
}

cmd_it15w() {
  local vol=it15w-world f id i v t gc java host c=$IT/it15w-c fw=$IT/it15w-fw
  local -a pids=()
  daemon_flags
  trap 'touch "$c.stop" "$fw.stop"; sp kill --all --force > /dev/null 2>&1; sp volumes rm --force it15w-world > /dev/null 2>&1; true' EXIT
  f=$IT/it15w-0.json
  spawn_into "$f" "$SNAP" --volume "$vol" --name it15w || die "IT-15w: spawn --volume failed"
  id=$(id_of "$f")
  # (a) A disposable spawn --replace over the live volume instance saves its world first. A
  # block in a force-loaded chunk reaches the disk only through a save (Paper autosaves every
  # 5 min); the marker is synced by the save's syncfs.
  probe "$f" /bump | jq -e '.dbBump == 1' > /dev/null || die "IT-15w: /bump"
  sp exec "$id" "forceload add 0 0" --expect "force loaded" --timeout 10s > /dev/null || die "IT-15w: forceload"
  sp exec "$id" "setblock 0 300 0 minecraft:gold_block" --expect "Changed the block" --timeout 10s > /dev/null \
    || die "IT-15w: setblock"
  marker "$id" a
  spawn_it "IT-15w (a)" "$IT/it15w-r.json" --name it15w --replace
  [ "$(id_of "$IT/it15w-r.json")" != "$id" ] || die "IT-15w: --replace kept $id"
  vol_json "$vol" | jq -e '.instance == null and .lease == null' > /dev/null || die "IT-15w: --replace didn't detach the volume"
  sp kill it15w > /dev/null
  f=$IT/it15w-1.json
  spawn_into "$f" --volume "$vol" --name it15w || die "IT-15w: re-attach after --replace"
  id=$(id_of "$f")
  probe "$f" /state | jq -e '.dbBump == 1' > /dev/null || die "IT-15w: --replace lost the save: $(probe "$f" /state)"
  [ "$(markers "$id")" = "a" ] || die "IT-15w: --replace lost the marker: $(markers "$id")"
  sp exec "$id" "execute if block 0 300 0 minecraft:gold_block" --expect "Test passed" --timeout 20s > /dev/null \
    || die "IT-15w: --replace lost the unsaved block (no save before the kill)"
  log "IT-15w: (a) a disposable --replace saved the volume's world first"
  # (b) A frozen JVM can't save: the kill is refused (exit 9, still ready), --force stops it. Until the server
  # answers, another kill is refused at once: it isn't asked for a second save behind the first.
  marker "$id" b
  java_signal "$f" STOP
  refused_code "IT-15w (b)" 9 flush_failed "$IT/it15w-kill" sp --json kill "$id"
  inst_json "$id" | jq -e '.state == "ready"' > /dev/null || die "IT-15w: the refused kill stopped $id"
  t=$(mono_ms)
  refused_code "IT-15w (b) again" 9 flush_failed "$IT/it15w-again" sp --json kill "$id"
  t=$(($(mono_ms) - t))
  [ "$t" -lt 10000 ] || die "IT-15w: (b) the second kill waited ${t} ms for a server that hangs"
  for i in "$IT/it15w-kill.err" "$IT/it15w-again.err"; do
    jq -r .error.message "$i" | grep -qF 'Try again once it answers' || die "IT-15w: (b) $i doesn't say when to try again"
  done
  java_signal "$f" CONT
  sp exec "$id" list --expect "players online" --timeout 60s > /dev/null || die "IT-15w: no answer after the JVM resumed"
  sp kill "$id" > /dev/null || die "IT-15w: kill after the JVM resumed"
  f=$IT/it15w-2.json
  spawn_into "$f" --volume "$vol" --name it15w || die "IT-15w: re-attach after the kill"
  id=$(id_of "$f")
  [ "$(markers "$id")" = "a b" ] || die "IT-15w: the saved kill lost the marker: $(markers "$id")"
  java_signal "$f" STOP
  sp kill "$id" --force > /dev/null || die "IT-15w: kill --force"
  vol_json "$vol" | jq -e '.instance == null and .lease == null' > /dev/null || die "IT-15w: kill --force didn't detach the volume"
  log "IT-15w: (b) a kill that can't save is refused (exit 9) until --force"
  # (c) A player joined past the forwarder (its direct address) refuses a hibernate; so does
  # one through it, and the refusal leaves that one connected (the gate is never touched).
  f=$IT/it15w-3.json
  spawn_into "$f" --volume "$vol" --name it15w || die "IT-15w: re-attach for (c)"
  id=$(id_of "$f")
  # The forced kill must not have cost the server its own settings (written at its start).
  if ! sp exec "$id" --shell -- grep -qx 'online-mode=false' /srv/server/server.properties; then
    sp exec "$id" --shell -- sh -c 'ls -l /srv/server/server.properties; cat /srv/server/server.properties' >&2 || true
    die "IT-15w: after kill --force the volume's server.properties lost online-mode=false"
  fi
  host=$(jq -r '.ports[] | select(.guest == 25565) | .direct' "$f")
  client Direct "$c" --no-transfer
  client_event "$c" '.event == "play"' 30
  refused_code "IT-15w (c) direct" 2 in_use "$IT/it15w-hib1" sp --json hibernate "$id"
  stop_clients "$c"
  host=$(game_host "$f")
  client Forwarded "$fw" --no-transfer
  client_event "$fw" '.event == "play"' 30
  refused_code "IT-15w (c) forwarded" 2 in_use "$IT/it15w-hib2" sp --json hibernate "$id"
  sleep 1
  if jq -e -s 'any(.[]; .event == "error" or .event == "kicked")' "$fw" > /dev/null; then
    cat "$fw" "$fw.err" >&2
    die "IT-15w: the refused hibernate disconnected its player"
  fi
  stop_clients "$fw"
  nobody_online "$f"
  hibernate_into "$IT/it15w-h.json" "$id"
  wake_into "$IT/it15w-w.json" "$id"
  log "IT-15w: (c) players past and through the forwarder refused the hibernate; it went once they left"
  # (d) The JVM killed in the guest ends the instance: a volume's is stopped (and wakes by a
  # cold boot), a disposable one is crashed with the server's last lines.
  java_signal "$IT/it15w-w.json" KILL
  state_within "$id" stopped 30 > /dev/null
  f=$IT/it15w-4.json
  wake_into "$f" "$id"
  woke_cold "$f" || { jq . "$f" >&2; die "IT-15w: a stopped volume instance didn't cold-boot"; }
  sp kill "$id" > /dev/null
  spawn_it "IT-15w (d)" "$IT/it15w-e.json" --name it15w-e
  id=$(id_of "$IT/it15w-e.json")
  java_signal "$IT/it15w-e.json" KILL
  i=$(state_within "$id" crashed 30)
  jq -e '.error | tostring | contains("[server]")' <<< "$i" > /dev/null || { echo "$i" >&2; die "IT-15w: the crash carries no server tail"; }
  sp kill "$id" > /dev/null
  log "IT-15w: (d) a JVM killed in the guest ended both instances (stopped, crashed)"
  # (e) Re-attaching a volume whose instance was forgotten while asleep restores its hibernate
  # snapshot, whose guest RAM serves the metadata version it last had: the new instance's push
  # must go past it, or the guest would keep serving the stale document.
  f=$IT/it15w-5.json
  spawn_into "$f" --volume "$vol" --name it15w --metadata '{"v": 1}' || die "IT-15w: re-attach for (e)"
  id=$(id_of "$f")
  v=$(mds "$f" /v1/metadata | mds_version)
  [ -n "$v" ] || die "IT-15w: no metadata version served"
  sp --json metadata set "$id" '{"v": 2}' | jq -e --argjson v $((v + 1)) '.version == $v' > /dev/null \
    || die "IT-15w: metadata set"
  hibernate_into "$IT/it15w-h2.json" "$id"
  sp kill "$id" > /dev/null || die "IT-15w: kill of the asleep instance"
  f=$IT/it15w-6.json
  spawn_into "$f" --volume "$vol" --name it15w --metadata '{"v": 3}' || die "IT-15w: re-attach after the asleep kill"
  restored "$f" || { jq . "$f" >&2; die "IT-15w: the re-attach didn't restore the hibernate snapshot"; }
  id=$(id_of "$f")
  i=$(mds "$f" /v1/metadata)
  if ! [ "$(mds_version <<< "$i")" -gt $((v + 1)) ] || ! mds_body <<< "$i" | jq -e '. == {"v": 3}' > /dev/null; then
    echo "$i" >&2
    die "IT-15w: the re-attach serves its snapshot's stale metadata (served version $((v + 1)))"
  fi
  log "IT-15w: (e) a re-attach restoring a hibernate snapshot pushed past the version its RAM served"
  # (f) A daemon restart saves the world before stopping it: a block only a save persists is
  # there after the wake, which cold-boots the `stopped` instance.
  marker "$id" f
  sp exec "$id" "forceload add 16 0" --expect "force loaded" --timeout 10s > /dev/null || die "IT-15w: forceload (f)"
  sp exec "$id" "setblock 16 300 0 minecraft:diamond_block" --expect "Changed the block" --timeout 10s > /dev/null \
    || die "IT-15w: setblock (f)"
  sudo systemctl restart propel.service
  daemon_wait
  inst_json "$id" | jq -e '.state == "stopped"' > /dev/null || { inst_json "$id" >&2; die "IT-15w: not stopped after the restart"; }
  [ "$(fc_n)" = 0 ] || die "IT-15w: a VM runs after the restart"
  f=$IT/it15w-7.json
  wake_into "$f" "$id"
  woke_cold "$f" || { jq . "$f" >&2; die "IT-15w: the wake after the restart didn't cold-boot"; }
  grep -qw f <<< "$(markers "$id")" || die "IT-15w: the restart lost the marker: $(markers "$id")"
  sp exec "$id" "execute if block 16 300 0 minecraft:diamond_block" --expect "Test passed" --timeout 20s > /dev/null \
    || die "IT-15w: the restart lost the unsaved block (no save before the shutdown)"
  log "IT-15w: (f) a daemon restart saved the world before stopping it"
  # (g) A server that hangs isn't put to sleep, and loses nothing by the attempt: `server_busy` (exit 4)
  # when it gives no status, and when it hangs as `prep` asks it for a collection. It is ready again, lets a
  # player in, takes metadata, and sleeps once it can.
  java_signal "$f" STOP
  refused_code "IT-15w (g) no status" 4 server_busy "$IT/it15w-hib3" sp --json hibernate "$id"
  java_signal "$f" CONT
  java=$(idebug "$f" control '{"op":"health"}' | jq -r .java.pid)
  host=$(game_host "$f")
  hung_in prep server_busy "$f" "$java"
  java_signal "$f" CONT
  client Late "$fw" --no-transfer
  client_event "$fw" '.event == "play"' 30
  sp --json metadata set "$id" '{"v": 4}' > /dev/null || die "IT-15w: (g) metadata set after hanging"
  mds "$f" /v1/metadata | mds_body | jq -e '.v == 4' > /dev/null \
    || die "IT-15w: (g) the guest doesn't serve the metadata set after hanging"
  stop_clients "$fw"
  nobody_online "$f"
  # A wake while it still collects: it stays up, and the hibernate is told so.
  sudo "$P" --json hibernate "$id" > "$IT/it15w-hib4.out" 2> "$IT/it15w-hib4.err" &
  gc=$!
  prep_held "$f" "$java" || die "IT-15w: (g) no prep"
  wake_into "$IT/it15w-up.json" "$id"
  wait "$gc" && die "IT-15w: (g) the hibernate went on under a server that was woken"
  jq -e '.error.code == "in_use"' "$IT/it15w-hib4.err" > /dev/null \
    || { cat "$IT/it15w-hib4.err" >&2; die "IT-15w: (g) what a hibernate says that a wake called off"; }
  jq -e --argjson pid "$(jq .pid "$f")" '.pid == $pid and .state == "ready"' <<< "$(inst_json "$id")" > /dev/null \
    || { inst_json "$id" >&2; die "IT-15w: (g) the woken server isn't the one that ran"; }
  hibernate_into "$IT/it15w-h3.json" "$id"
  f=$IT/it15w-8.json
  wake_into "$f" "$id"
  restored "$f" || { jq . "$f" >&2; die "IT-15w: (g) the wake didn't restore the memory"; }
  log "IT-15w: (g) a hung server refused two hibernates and a wake called one off; it ran on, and slept once it could"
  # (h) A kill in the middle of a hibernate calls it off and saves the world itself.
  sp exec "$id" "setblock 16 301 0 minecraft:emerald_block" --expect "Changed the block" --timeout 10s > /dev/null \
    || die "IT-15w: setblock (h)"
  sudo "$P" --json hibernate "$id" > "$IT/it15w-hib5.out" 2> "$IT/it15w-hib5.err" &
  gc=$!
  prep_held "$f" "$java" || die "IT-15w: (h) no prep"
  sp kill "$id" > /dev/null || die "IT-15w: (h) the kill during a hibernate"
  wait "$gc" && die "IT-15w: (h) the hibernate was done before the kill"
  jq -e '.error.code == "durable_ineligible"' "$IT/it15w-hib5.err" > /dev/null \
    || { cat "$IT/it15w-hib5.err" >&2; die "IT-15w: (h) what the called off hibernate says"; }
  f=$IT/it15w-9.json
  spawn_into "$f" --volume "$vol" --name it15w || die "IT-15w: re-attach for (h)"
  id=$(id_of "$f")
  sp exec "$id" "execute if block 16 301 0 minecraft:emerald_block" --expect "Test passed" --timeout 20s > /dev/null \
    || die "IT-15w: (h) the kill during a hibernate lost the unsaved block"
  log "IT-15w: (h) a kill during a hibernate saved the world"
  # (i) One that hangs in the middle of its `flush`, when new connections are held already: `flush_failed`
  # after a minute, and it is ready again. (Its own watchdog ends it as soon as it goes on, so this is last.)
  java=$(idebug "$f" control '{"op":"health"}' | jq -r .java.pid)
  hung_in flush flush_failed "$f" "$java"
  sp kill --force "$id" > /dev/null || die "IT-15w: (i) the kill of a server that hangs"
  log "IT-15w: (i) a server that hung in its flush was ready again"
  sp volumes rm "$vol" > /dev/null
  [ "$(fc_n)" = 0 ] || die "IT-15w: firecracker left"
  trap - EXIT
}

# ---- IT-16 / IT-18: the wake-on-join gateway; online mode end to end --------------------------

# `mcping ADDR N`: N Server List Pings through ADDR, one connection each (mcjoin.py's `pings`
# line: each exchange's ms and the last status JSON).
mcping() { python3 -I "$here/mcjoin.py" --addr "$1" --name ping --stop "$IT/never" --ping "$2"; }

# `put_wake ID JSON`: `PUT /v1/instances/ID/wake` with policy JSON; the Instance it answers.
put_wake() {
  sudo curl -fsS --max-time 10 --unix-socket "$SOCK" -X PUT -H 'content-type: application/json' \
    -d "$2" "http://propel/v1/instances/$1/wake"
}

# `kicked_login FILE NAME TEXT [ARGS…]`: mcjoin.py as NAME against $host must get a Login
# `Disconnect` whose reason contains TEXT (never Play); its events in FILE.
kicked_login() {
  local c=$1 name=$2 text=$3
  shift 3
  if python3 -I "$here/mcjoin.py" --addr "$host" --name "$name" --stop "$c.stop" --no-transfer "$@" > "$c" 2> "$c.err"; then
    cat "$c" >&2
    die "$name reached Play; a Disconnect with \"$text\" was expected"
  fi
  jq -e -s --arg t "$text" 'any(.[]; .event == "kicked" and (.reason | startswith("login: ")) and (.reason | contains($t)))' "$c" > /dev/null \
    || { cat "$c" "$c.err" >&2; die "$name: no Login Disconnect with \"$text\""; }
}

# `nearest_rank P FILE`: the P-th percentile (nearest rank) of the `pings` line's ms in FILE.
nearest_rank() { jq --argjson p "$1" '.ms | sort | .[((length * $p / 100) | ceil) - 1] | . * 1000 | round / 1000' "$2"; }

# `ready_within ID SECS`: waits until instance ID is `ready`; its JSON on stdout.
ready_within() { state_within "$1" ready "$2"; }

# `state_within ID STATE SECS`: waits until `ls --all` lists ID in STATE; its object on stdout.
state_within() {
  local id=$1 want=$2 _ j
  for _ in $(seq 1 $(($3 * 2))); do
    if j=$(inst_json "$id" 2> /dev/null) && jq -e --arg s "$want" '.state == $s' <<< "$j" > /dev/null; then
      echo "$j"
      return 0
    fi
    sleep 0.5
  done
  inst_json "$id" >&2 || true
  die "$id isn't $want within $3 s"
}

# Spec §6.6 wake on join (IT-16) on the IT snapshot, through a volume-backed instance's own game
# address: (a) 30 SLPs while asleep are answered from the captured Paper status with no VM and
# no guest RAM (pong p99 ≤ 5 ms); (b) 4 concurrent logins wake it exactly once (generation +1)
# and all reach Play, none throttled; (c) without its hibernate snapshot a login held past a 5 s
# hold gets the cold-boot Disconnect, SLP says Starting… while it cold-boots, and a rejoin
# reaches Play; (d) a name off the allowlist is disconnected without a wake, a listed one wakes
# it; (e) a daemon restart while asleep brings the gateway back on the same port, and a join
# wakes it.
cmd_it16() {
  local vol=it16-world f id h snap gen addr p p50 p99 rss c k j w t hold_ms co host=
  local -a pids=()
  daemon_flags
  # A failure must not leave a protocol client behind either.
  trap 'for p in "${pids[@]}"; do kill "$p" 2> /dev/null; done
    sp kill --all > /dev/null 2>&1; sp volumes rm --force it16-world > /dev/null 2>&1; true' EXIT
  f=$IT/it16-0.json
  spawn_into "$f" "$SNAP" --volume "$vol" --name it16 || die "IT-16: spawn --volume failed"
  id=$(id_of "$f")
  addr=$(game_host "$f")
  host=$addr
  jq -e '.wake.policy.on_join and .wake.gateway == null' "$f" > /dev/null || { jq . "$f" >&2; die "IT-16: no wake-on-join policy"; }
  h=$IT/it16-h1.json
  hibernate_into "$h" "$id"
  jq -e --arg a "$addr" '.wake.gateway == $a' "$h" > /dev/null || { jq . "$h" >&2; die "IT-16: the gateway isn't on $addr"; }
  snap=$(jq -r .snapshot "$h")
  gen=$(vol_json "$vol" | jq .generation)
  # (a) Pings while asleep: the cache answers, nothing wakes.
  p=$IT/it16-pings.json
  mcping "$addr" 30 > "$p" || { cat "$p" >&2; die "IT-16a: the pings failed"; }
  rss=$(asleep_ok "IT-16a" "$id" "$vol" "$snap" "$gen")
  [ "$rss" = 0 ] || die "IT-16a: ${rss} MiB of guest RAM while asleep"
  jq -e '.status.version.protocol == 777 and (.status.version.name | test("Paper"))
    and .status.players.online == 0 and .status.players.max > 0 and (.status.players.sample == null)' "$p" > /dev/null \
    || { jq .status "$p" >&2; die "IT-16a: not the server's own status, asleep"; }
  p50=$(nearest_rank 50 "$p")
  p99=$(nearest_rank 99 "$p")
  jq -e '.ms | length == 30' "$p" > /dev/null || die "IT-16a: not 30 pongs"
  jq -n -e --argjson p "$p99" '$p <= 5' > /dev/null || die "IT-16a: pong p99 ${p99} ms > 5 ms"
  inst_json "$id" | jq -e '.state == "asleep" and .wake.stats.count == 0' > /dev/null || die "IT-16a: a ping woke it"
  log "IT-16a: 30 SLPs asleep: p50 ${p50} ms, p99 ${p99} ms, 0 firecracker, 0 MiB guest RAM; status \"$(jq -r '.status.version.name' "$p")\" (protocol 777, 0 online)"
  # (b) Four concurrent logins: one wake, every one in Play.
  for k in Alice Bob Carol Dave; do client "$k" "$IT/it16-b-$k.client" --no-transfer; done
  for k in Alice Bob Carol Dave; do client_event "$IT/it16-b-$k.client" '.event == "play"' 180; done
  [ "$(fc_n)" = 1 ] || die "IT-16b: $(fc_n) VMs after 4 logins"
  vol_json "$vol" | jq -e --argjson g $((gen + 1)) '.generation == $g' > /dev/null || die "IT-16b: the generation didn't advance exactly once"
  j=$(inst_json "$id")
  # Every login that came while it woke joined that one wake (one that came once it was live, on
  # a fast host, just connects).
  jq -e '.state == "ready" and .memory_backing == "uffd-4k" and .wake.stats.count == 1 and .wake.stats.held_max >= 2
    and .wake.stats.coalesced == .wake.stats.held_max - 1 and .wake.stats.last_ms > 0 and .wake.gateway == null' <<< "$j" > /dev/null \
    || { jq . <<< "$j" >&2; die "IT-16b: not one restore that held the logins"; }
  if sp logs --raw "$id" | grep -F 'Connection throttled' > /dev/null; then die "IT-16b: a login was throttled"; fi
  stop_clients "$IT"/it16-b-*.client
  w=$(jq .wake.stats.last_ms <<< "$j")
  co=$(jq .wake.stats.coalesced <<< "$j")
  log "IT-16b: 4 concurrent logins → 1 wake (restore, login → live ${w} ms), ${co} coalesced, all in Play, generation $((gen + 1))"
  # (c) No hibernate snapshot: the held login gets the cold-boot message at the 5 s hold.
  h=$IT/it16-h2.json
  hibernate_into "$h" "$id" --kick
  snap=$(jq -r .snapshot "$h")
  put_wake "$id" '{"hold_ms": 5000}' | jq -e '.wake.policy.hold_ms == 5000 and .wake.gateway != null' > /dev/null \
    || die "IT-16c: PUT …/wake didn't set the hold"
  sp snapshots rm --force "$snap" > /dev/null
  inst_json "$id" | jq -e '.state == "stopped" and .wake.gateway != null' > /dev/null || die "IT-16c: no gateway while stopped"
  gen=$(vol_json "$vol" | jq .generation)
  c=$IT/it16-c-Erin.client
  t=$(mono_ms)
  kicked_login "$c" Erin "Server is starting up"
  hold_ms=$(($(mono_ms) - t))
  [ "$hold_ms" -ge 4500 ] && [ "$hold_ms" -lt 20000 ] || die "IT-16c: the Disconnect came after ${hold_ms} ms, not the 5 s hold"
  p=$IT/it16-starting.json
  mcping "$addr" 1 > "$p" || die "IT-16c: no SLP answer during the cold boot"
  jq -e '(.status.description | tostring | test("Starting")) and .status.version.protocol == 777' "$p" > /dev/null \
    || { jq .status "$p" >&2; die "IT-16c: SLP doesn't say Starting… during the cold boot"; }
  j=$(ready_within "$id" 300)
  jq -e '.memory_backing == "file-4k" and .timings_ms.step == null' <<< "$j" > /dev/null || die "IT-16c: the wake didn't cold-boot"
  c=$IT/it16-c-Erin2.client
  client Erin "$c" --no-transfer
  client_event "$c" '.event == "play"' 120
  stop_clients "$c"
  vol_json "$vol" | jq -e --argjson g $((gen + 1)) '.generation == $g' > /dev/null || die "IT-16c: the generation didn't advance once"
  log "IT-16c: no snapshot: Disconnect \"$(jq -r -s 'map(select(.event == "kicked"))[0].reason' "$IT/it16-c-Erin.client")\" after ${hold_ms} ms; SLP \"Starting…\" during the cold boot; the rejoin reached Play"
  # (d) The allowlist: an unknown name wakes nothing, a known one wakes it.
  put_wake "$id" '{"known_players": ["Alice"]}' | jq -e '.wake.policy.known_players == ["Alice"] and .wake.policy.hold_ms == 25000' > /dev/null \
    || die "IT-16d: PUT …/wake didn't set the allowlist"
  h=$IT/it16-h3.json
  hibernate_into "$h" "$id" --kick
  snap=$(jq -r .snapshot "$h")
  gen=$(vol_json "$vol" | jq .generation)
  k=$(inst_json "$id" | jq .wake.stats.count)
  kicked_login "$IT/it16-d-Mallory.client" Mallory "not whitelisted"
  sleep 1
  rss=$(asleep_ok "IT-16d" "$id" "$vol" "$snap" "$gen")
  inst_json "$id" | jq -e --argjson k "$k" '.state == "asleep" and .wake.stats.count == $k' > /dev/null || die "IT-16d: Mallory woke it"
  c=$IT/it16-d-Alice.client
  client alice "$c" --no-transfer
  client_event "$c" '.event == "play"' 180
  stop_clients "$c"
  inst_json "$id" | jq -e --argjson k $((k + 1)) '.wake.stats.count == $k' > /dev/null || die "IT-16d: alice didn't wake it once"
  log "IT-16d: Mallory (unlisted) disconnected with 0 wakes; alice (listed as Alice) woke it into Play"
  # (e) A daemon restart while asleep: the gateway is back on the same port.
  h=$IT/it16-h4.json
  hibernate_into "$h" "$id" --kick
  gen=$(vol_json "$vol" | jq .generation)
  sudo systemctl restart propel.service
  daemon_wait
  inst_json "$id" | jq -e --arg a "$addr" '.state == "asleep" and .wake.gateway == $a and .wake.policy.known_players == ["Alice"]' > /dev/null \
    || { inst_json "$id" >&2; die "IT-16e: the gateway isn't back on $addr after the restart"; }
  mcping "$addr" 3 > "$IT/it16-e-pings.json" || die "IT-16e: no SLP answer after the restart"
  jq -e '.status.version.protocol == 777' "$IT/it16-e-pings.json" > /dev/null || die "IT-16e: not the cached status"
  [ "$(fc_n)" = 0 ] || die "IT-16e: a VM runs after the restart"
  c=$IT/it16-e-Alice.client
  client Alice "$c" --no-transfer
  client_event "$c" '.event == "play"' 180
  stop_clients "$c"
  vol_json "$vol" | jq -e --argjson g $((gen + 1)) '.generation == $g' > /dev/null || die "IT-16e: the generation didn't advance once"
  restored <(inst_json "$id") || die "IT-16e: the wake after the restart didn't restore"
  log "IT-16e: after a daemon restart the gateway answered on $addr and a join woke it into Play"
  sp kill "$id" > /dev/null
  [ "$(fc_n)" = 0 ] || die "IT-16: firecracker left"
  if mcping "$addr" 1 > /dev/null 2>&1; then die "IT-16: the killed instance's gateway still answers"; fi
  sp volumes rm "$vol" > /dev/null
  trap - EXIT
  jq -n -c --arg runner "${RUNNER_LABEL:-local}" --slurpfile p "$IT/it16-pings.json" \
    --argjson p50 "$p50" --argjson p99 "$p99" --argjson wake "$w" --argjson hold "$hold_ms" --argjson co "$co" \
    '{it: "it16", runner: $runner, asleep_pings: ($p[0].ms | length), pong_p50_ms: $p50, pong_p99_ms: $p99,
      asleep_firecrackers: 0, asleep_guest_ram_mib: 0, concurrent_logins: 4, wakes: 1, coalesced: $co,
      join_wake_ms: $wake, cold_boot_disconnect_ms: $hold, status: $p[0].status.version}' | tee -a "$IT/results.jsonl"
}

# Online mode end to end (IT-18): the IT recipe as `it-online`, `online-mode=true`, its JVM
# pointed at the mock session server (https://198.18.0.13, mocknet.py) through a truststore of
# the JDK's CAs plus the IT CA. An online client (mcjoin.py --online: RSA, the session join,
# AES/CFB8) reaches Play (1) on a plain spawn, (2) again after a zero-kick reset (its transfer's
# intent rewritten before the Encryption Request), (3) through the wake-on-join gateway of an
# asleep instance and (4) on a restore 24 h ahead; Paper's `hasJoined` answered 200 each time.
cmd_it18() {
  local dir=$IT/it18-recipe src ca=$MOCK/ca.pem f id c r snap vol=it18-world h joins host=
  local -a pids=()
  daemon_flags
  trap 'for p in "${pids[@]}"; do kill "$p" 2> /dev/null; done
    sp kill --all > /dev/null 2>&1; sp volumes rm --force it18-world > /dev/null 2>&1
    sp snapshots rm --force it-online > /dev/null 2>&1; true' EXIT
  mocknet_up
  src=$(cat "$IT/recipe-dir")
  [ -f "${JAVA_HOME:-}/lib/security/cacerts" ] || die "IT-18 needs a JDK's keytool and cacerts (JAVA_HOME)"
  rm -rf "$dir"
  mkdir -p "$dir"
  cp "$ca" "$dir/ca.pem"
  # The JDK's public CAs (Paperclip downloads at the bake) and the IT CA (the session server).
  cp "$JAVA_HOME/lib/security/cacerts" "$dir/truststore.p12"
  chmod u+w "$dir/truststore.p12"
  "$JAVA_HOME/bin/keytool" -importcert -noprompt -alias propel-it -file "$ca" -keystore "$dir/truststore.p12" -storepass changeit > /dev/null \
    || die "IT-18: keytool"
  cat > "$dir/propel.toml" << 'TOML'
# IT-18: the IT server in online mode against the mock session server (tests/it/mocknet.py).
name = "it-online"

[[files]]
src = "truststore.p12"
dest = "propel-it-truststore.p12"

[server]
type = "paper@26.3#273"
eula = true
properties = { level-seed = "propel-it", online-mode = true, enforce-secure-profile = false }

[java]
args = [
  # authlib 10 finds every Mojang service through one discovery document.
  "-Dminecraft.api.discovery.host=https://198.18.0.13/minecraft/client",
  "-Djavax.net.ssl.trustStore=/srv/server/propel-it-truststore.p12",
  "-Djavax.net.ssl.trustStorePassword=changeit",
]

[network]
egress = "nat"
dns = ["198.18.0.53"]
TOML
  [ -f "$src/propel.toml" ] || die "IT-18: run.sh build first (no IT recipe dir)"
  sudo "$P" --json build "$dir" > "$IT/it18-build.json" 2> "$IT/it18-build.err" || { cat "$IT/it18-build.err" >&2; die "IT-18: the online-mode build failed"; }
  jq -e '.state == "ready" and .name == "it-online"' "$IT/it18-build.json" > /dev/null || die "IT-18: no it-online snapshot"
  snap=$(jq -r .id "$IT/it18-build.json")
  disk_ready "$snap"
  grep -F '"path": "/minecraft/client", "status": 200' "$MOCK/ygg.log" > /dev/null \
    || { cat "$MOCK/ygg.log" >&2; die "IT-18: Paper never fetched the mock's service discovery"; }
  sudo truncate -s 0 "$MOCK/ygg.log"
  # (1) + (2): a plain spawn, then a zero-kick reset with the player online.
  f=$IT/it18-1.json
  spawn_into "$f" it-online --name it18 || die "IT-18: spawn failed"
  id=$(id_of "$f")
  host=$(game_host "$f")
  c=$IT/it18-Alice.client
  client Alice "$c" --online https://198.18.0.13 --ca "$ca"
  client_event "$c" '.event == "play" and .n == 1' 120
  jq -e -s 'any(.[]; .stage == "encrypted" and .n == 1)' "$c" > /dev/null || die "IT-18 (1): the login wasn't encrypted"
  r=$IT/it18-reset.json
  sudo "$P" --json reset it18 > "$r" 2> "$r.err" || { cat "$r.err" >&2; die "IT-18 (2): reset failed"; }
  jq -e '.transferred == 1' "$r" > /dev/null || { jq . "$r" >&2; die "IT-18 (2): the player wasn't transferred"; }
  client_event "$c" '.event == "play" and .n == 2' 120
  jq -e -s 'any(.[]; .stage == "encrypted" and .n == 2)' "$c" > /dev/null || die "IT-18 (2): the reconnect wasn't encrypted"
  stop_clients "$c"
  joins=$(grep -cE '"path": "/session/minecraft/hasJoined\?[^"]*\busername=Alice\b[^"]*", "status": 200' "$MOCK/ygg.log" || true)
  [ "$joins" -ge 2 ] || { cat "$MOCK/ygg.log" >&2; die "IT-18: Paper's hasJoined passed $joins time(s) for Alice, not 2"; }
  log "IT-18 (1)(2): online Alice in Play on a spawn and again after a zero-kick reset (hasJoined 200 × $joins)"
  sp kill it18 > /dev/null
  # (3) Wake on join, online.
  f=$IT/it18-3.json
  spawn_into "$f" it-online --volume "$vol" --name it18v || die "IT-18 (3): spawn --volume failed"
  id=$(id_of "$f")
  host=$(game_host "$f")
  h=$IT/it18-h.json
  hibernate_into "$h" "$id"
  c=$IT/it18-Bob.client
  client Bob "$c" --online https://198.18.0.13 --ca "$ca" --no-transfer
  client_event "$c" '.event == "play"' 180
  stop_clients "$c"
  inst_json "$id" | jq -e '.state == "ready" and .wake.stats.count == 1 and .memory_backing == "uffd-4k"' > /dev/null \
    || { inst_json "$id" >&2; die "IT-18 (3): Bob's login didn't wake it once from its snapshot"; }
  grep -E 'hasJoined\?[^"]*\busername=Bob\b[^"]*", "status": 200' "$MOCK/ygg.log" > /dev/null || die "IT-18 (3): no hasJoined 200 for Bob"
  log "IT-18 (3): online Bob woke the asleep instance on join and reached Play"
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null
  # (4) A restore 24 h ahead: the session check (and its TLS) still passes.
  f=$IT/it18-4.json
  spawn_into "$f" it-online --name it18c --clock-offset +24h || die "IT-18 (4): spawn failed"
  jq -e '.clock.offset_ms == 86400000' "$f" > /dev/null || die "IT-18 (4): no +24h clock"
  host=$(game_host "$f")
  c=$IT/it18-Carol.client
  client Carol "$c" --online https://198.18.0.13 --ca "$ca" --no-transfer
  client_event "$c" '.event == "play"' 120
  stop_clients "$c"
  grep -E 'hasJoined\?[^"]*\busername=Carol\b[^"]*", "status": 200' "$MOCK/ygg.log" > /dev/null || die "IT-18 (4): no hasJoined 200 for Carol"
  log "IT-18 (4): online Carol reached Play on a restore at +24h"
  sp kill it18c > /dev/null
  sp snapshots rm it-online > /dev/null
  [ "$(fc_n)" = 0 ] || die "IT-18: firecracker left"
  trap - EXIT
  jq -n -c --arg runner "${RUNNER_LABEL:-local}" --argjson joins "$(grep -c '"status": 200' "$MOCK/ygg.log")" \
    '{it: "it18", runner: $runner, online_mode: true, spawn_play: true, reset_play: true, wake_on_join_play: true,
      clock_offset_24h_play: true, session_requests_200: $joins}' | tee -a "$IT/results.jsonl"
}

# ---- IT-17: checkpoint (snap), the warmup join's scrub, the metadata service ---------------------

# `mds FILE PATH [TIMEOUT]`: GET PATH from the metadata service inside the instance in FILE (bash's
# /dev/tcp: the guest has no curl), the raw response (head and body).
mds() {
  # shellcheck disable=SC2016 # expanded by the guest's bash
  sp exec "$(id_of "$1")" --shell --timeout "${3:-10s}" -- bash -c \
    'exec 3<>/dev/tcp/127.0.0.1/7172 && printf "GET %s HTTP/1.1\r\nHost: mds\r\n\r\n" "$1" >&3 && cat <&3' _ "$2"
}
mds_body() { sed '1,/^\r$/d'; }
mds_version() { tr -d '\r' | sed -n 's/^Propel-Metadata-Version: //Ip'; }

# `offline_uuid NAME`: the offline-mode UUID (v3 of "OfflinePlayer:NAME"), as Paper names its files.
offline_uuid() {
  local h
  h=$(printf 'OfflinePlayer:%s' "$1" | md5sum | cut -c1-32)
  h=${h:0:12}3${h:13:3}$(printf '%x' $(((16#${h:16:1} & 3) | 8)))${h:17}
  echo "${h:0:8}-${h:8:4}-${h:12:4}-${h:16:4}-${h:20:12}"
}

# `half_open PORT`: host sockets on PORT neither listening nor closed (TIME-WAIT is closed).
half_open() {
  sudo ss -Htan "( sport = :$1 or dport = :$1 )" | grep -cv -e '^LISTEN' -e '^TIME-WAIT' || true
}

# `no_half_open TAG PORT`: waits ≤ 5 s for the clients' connections on PORT to close.
no_half_open() {
  local _ n
  for _ in $(seq 1 50); do
    n=$(half_open "$2")
    [ "$n" = 0 ] && return 0
    sleep 0.1
  done
  sudo ss -tan "( sport = :$2 or dport = :$2 )" >&2
  die "$1: $n half-open socket(s) on :$2"
}

# `drops`: packets Propel's guest → host drops (`PROPEL-INPUT`, `PROPEL-FORWARD`) have counted.
drops() {
  local c
  for c in PROPEL-INPUT PROPEL-FORWARD; do
    sudo iptables -w -L "$c" -v -x -n 2> /dev/null | awk '$3 == "DROP" { n += $1 } END { print n + 0 }'
  done | awk '{ n += $1 } END { print n + 0 }'
}

# The machine goes off right after a snap (`systemctl stop`, then everything in RAM gone): the daemon finishes
# the copy to disk first, and the next one starts servers from it. A restart doesn't wait for that copy: the
# next daemon makes it.
snap_then_off() {
  local f=$IT/it17-off.json s=$IT/it17-off-snap.json since
  spawn_it "IT-17" "$f"
  probe "$f" /bump > /dev/null
  sp --json snap "$(id_of "$f")" --name it17-off > "$s" 2> "$s.err" || { cat "$s.err"; die "IT-17: the snap before the end failed"; }
  sudo systemctl stop propel.service
  [ "$(systemctl show -p Result --value propel.service)" = success ] || die "IT-17: the daemon didn't end well"
  sudo umount /run/propel/hugetlbfs /run/propel/shm /run/propel/dump 2> /dev/null || true
  [ -z "$(sudo find /run/propel -name '*.mem')" ] || die "IT-17: memory outlived the machine"
  daemon_wait
  spawn_into "$f" it17-off || die "IT-17: a snap didn't survive the end of the machine"
  probe "$f" /bump | jq -e '.mem == 2' > /dev/null || die "IT-17: it isn't at the snap's state"
  since=$(date +%s)
  sp --json snap "$(id_of "$f")" --name it17-again > "$s" 2> "$s.err" || { cat "$s.err"; die "IT-17: the snap before a restart failed"; }
  sudo systemctl restart propel.service
  daemon_wait
  if sudo journalctl -u propel.service --since "@$since" --no-pager -o cat | grep 'finishing its copy'; then
    die "IT-17: a restart waited for a copy"
  fi
  disk_ready it17-again
  sp snapshots rm it17-off > /dev/null
  sp snapshots rm it17-again > /dev/null
}

# (a) `propel-engine snap --name midgame --fork 1` with Alice and Bob in Play: both transferred and
# spliced into the successor (same slot and address), whose state is the checkpoint's; a reset of
# the successor, the fork and a fresh `spawn midgame` all start at the checkpoint, not the
# recipe's snapshot; no half-open socket is left; a volume-backed instance is refused.
# (b) The build's warmup join (into Play, then scrubbed) leaves nothing on a fresh restore: no
# PropelWarmup files and no usercache entry; after a real player joined and a full save, that
# player's files are saved and still no PropelWarmup player file exists.
# (c) Two clones with their own metadata, served inside each guest on 127.0.0.1:7172; a long
# poll wakes on `metadata set` within 200 ms; a reset re-pushes (version + 1); no guest → host
# connection, and the service isn't reachable from the host.
cmd_it17() {
  local f s succ fork g r a b id sid host port rc v carol uuid=eb5abcb6-ece6-3229-9839-f210e856f29f
  local c1 c2 lp lpid t0 woke d0 out ip cur n
  local -a pids=()
  trap 'for p in "${pids[@]}"; do kill "$p" 2> /dev/null; done
    sp kill --all > /dev/null 2>&1; sp volumes rm --force it17-world > /dev/null 2>&1
    sp snapshots rm --force midgame > /dev/null 2>&1; sp snapshots rm --force it17-layer > /dev/null 2>&1
    sp snapshots rm --force it17-owned > /dev/null 2>&1
    sp snapshots rm --force it17-off > /dev/null 2>&1; sp snapshots rm --force it17-again > /dev/null 2>&1
    for n in $(seq 1 "${IT17_SNAPS:-8}"); do sp snapshots rm --force "it17p-$n" > /dev/null 2>&1; done; true' EXIT
  daemon_flags

  # (a) -----------------------------------------------------------------------------------------
  f=$IT/it17-a.json
  spawn_it "IT-17" "$f"
  host=$(game_host "$f")
  port=${host##*:}
  id=$(id_of "$f")
  a=$IT/it17-alice.client
  b=$IT/it17-bob.client
  client Alice "$a"
  client Bob "$b"
  client_event "$a" '.event == "play" and .n == 1' 60
  client_event "$b" '.event == "play" and .n == 1' 60
  sp exec "$id" "list" --expect "Alice.*Bob|Bob.*Alice" > /dev/null || die "IT-17: $id doesn't list both players"
  # Mid-game state: the probe's counter at 2 (the snapshot's is 0).
  probe "$f" /bump > /dev/null
  probe "$f" /bump | jq -e '.mem == 2' > /dev/null || die "IT-17: /bump isn't at 2"
  s=$IT/it17-snap.json
  sp --json snap "$id" --name midgame --fork 1 > "$s" 2> "$s.err" || { cat "$s.err"; die "IT-17: snap failed"; }
  jq -e --arg id "$id" --arg host "$host" '.snapshot.name == "midgame" and .snapshot.lifecycle == "ephemeral"
    and .snapshot.lineage.kind == "checkpoint" and .snapshot.lineage.instance == $id
    and .transferred == 2 and .instance.id != $id and .instance.state == "ready"
    and .instance.ports[0].host == $host and .instance.transferred == 2
    and (.forks | length) == 1 and .forks[0].state == "ready" and .forks[0].snapshot == .snapshot.id
    and (has("fork_error") | not) and .timings_ms.blink > 0
    and .memory.hot == "fresh" and .memory.staging == "ram"' "$s" > /dev/null \
    || { jq . "$s" >&2; die "IT-17: the snap's answer (with room to spare: a fresh hot tier, staged in RAM)"; }
  succ=$IT/it17-succ.json
  fork=$IT/it17-fork.json
  jq .instance "$s" > "$succ"
  jq '.forks[0]' "$s" > "$fork"
  sid=$(id_of "$succ")
  for c in "$a" "$b"; do
    client_event "$c" '.event == "play" and .n == 2' 60
    jq -e -s --arg host "$host" 'any(.[]; .event == "transfer" and "\(.host):\(.port)" == $host)' "$c" > /dev/null \
      || { cat "$c" >&2; die "IT-17: the transfer doesn't name $host"; }
  done
  sp exec "$sid" "list" --expect "Alice.*Bob|Bob.*Alice" > /dev/null || die "IT-17: the successor doesn't list both players"
  probe "$succ" /bump | jq -e '.mem == 3' > /dev/null || die "IT-17: the successor isn't at the checkpoint's state"
  stop_clients "$a" "$b"
  no_half_open "IT-17 after the snap" "$port"
  log "IT-17: snap → midgame: 2 players transferred and back in Play; blink $(jq .timings_ms.blink "$s") ms, total $(jq .timings_ms.total "$s") ms ($(jq -c .timings_ms "$s"))"
  # A reset of the successor rolls back to the checkpoint.
  r=$IT/it17-reset.json
  sp --json reset "$sid" > "$r" 2> "$r.err" || { cat "$r.err"; die "IT-17: reset of the successor failed"; }
  jq -e --arg s "$(jq -r .snapshot.id "$s")" '.snapshot == $s and .state == "ready"' "$r" > /dev/null \
    || { jq . "$r" >&2; die "IT-17: the reset didn't restore the checkpoint"; }
  probe "$r" /bump | jq -e '.mem == 3' > /dev/null || die "IT-17: the reset didn't roll back to the checkpoint"
  probe "$fork" /bump | jq -e '.mem == 3' > /dev/null || die "IT-17: the fork isn't at the checkpoint's state"
  kill_inst "$fork"
  g=$IT/it17-fresh.json
  spawn_into "$g" midgame || die "IT-17: spawn midgame failed"
  probe "$g" /bump | jq -e '.mem == 3' > /dev/null || die "IT-17: a fresh midgame instance isn't at the checkpoint's state"
  kill_inst "$g"
  # A checkpoint that nothing follows: the instance ends with it, its slot and port free, and its
  # fork (which needs no successor either) is at its state. The CLI has no flag for it.
  g=$IT/it17-layer.json
  sudo curl -fsS --max-time 60 --unix-socket "$SOCK" -H 'content-type: application/json' \
    -d '{"name": "it17-layer", "restore_successor": false, "spawn": 1}' \
    "http://propel/v1/instances/$(id_of "$r")/checkpoint" > "$g" || die "IT-17: the checkpoint without a successor failed"
  jq -e '.snapshot.name == "it17-layer" and (has("instance") | not) and .transferred == 0
    and (has("fork_error") | not) and (.forks | length) == 1 and .forks[0].state == "ready"
    and .timings_ms.blink == null' "$g" > /dev/null || { jq . "$g" >&2; die "IT-17: the answer without a successor"; }
  jq '.forks[0]' "$g" > "$g.fork"
  sp --json ls --all | jq -e --arg id "$(id_of "$r")" --arg f "$(id_of "$g.fork")" \
    'all(.[]; .id != $id) and any(.[]; .id == $f)' > /dev/null \
    || die "IT-17: the instance outlived a checkpoint without a successor"
  probe "$g.fork" /bump | jq -e '.mem == 4' > /dev/null || die "IT-17: the layer's fork isn't at its state"
  kill_inst "$g.fork"
  disk_ready it17-layer
  sp snapshots rm it17-layer > /dev/null || die "IT-17: snapshots rm it17-layer"
  no_half_open "IT-17 after the kills" "$port"
  record "$succ" it17 "{blink_ms: $(jq .timings_ms.blink "$s"), snap_total_ms: $(jq .timings_ms.total "$s"), snap_timings_ms: $(jq -c .timings_ms "$s"), transferred: 2}"
  # A volume-backed instance: durable_ineligible (exit 6), untouched.
  v=$IT/it17-vol.json
  spawn_into "$v" "$SNAP" --volume it17-world --no-wake-on-join || die "IT-17: spawn --volume failed"
  rc=0
  sp --json snap "$(id_of "$v")" > /dev/null 2> "$v.snap.err" || rc=$?
  if [ "$rc" != 6 ] || ! jq -e '.error.code == "durable_ineligible"' "$v.snap.err" > /dev/null; then
    cat "$v.snap.err" >&2
    die "IT-17: snap of a volume-backed instance: exit $rc"
  fi
  sp --json ls | jq -e --arg id "$(id_of "$v")" 'any(.[]; .id == $id and .state == "ready")' > /dev/null \
    || die "IT-17: the refused snap touched the volume-backed instance"
  sp kill "$(id_of "$v")" > /dev/null
  sp volumes rm --force it17-world > /dev/null
  # Its disk tier is written in the background, as a build's.
  disk_ready midgame
  sp snapshots rm midgame > /dev/null || die "IT-17: snapshots rm midgame"
  snap_then_off
  log "IT-17 (a): reset, fork and a fresh spawn all start at the checkpoint; snap of a volume-backed instance is durable_ineligible"

  # (a2) $IT17_SNAPS (8) snaps in a row with no player: each one's blink (the paused window)
  # and a spawn of the new snapshot right after it (its hot tier ready before the disk tier).
  f=$IT/it17-p.json
  spawn_it "IT-17" "$f"
  cur=$(id_of "$f")
  for n in $(seq 1 "${IT17_SNAPS:-8}"); do
    s=$IT/it17-p$n.json
    sp --json snap "$cur" --name "it17p-$n" > "$s" 2> "$s.err" || { cat "$s.err"; die "IT-17: snap $n failed"; }
    jq -e '.instance.state == "ready" and .timings_ms.blink > 0 and (.timings_ms.prep == null)' "$s" > /dev/null \
      || { jq . "$s" >&2; die "IT-17: snap $n's answer"; }
    cur=$(jq -r .instance.id "$s")
    g=$IT/it17-p$n-spawn.json
    spawn_into "$g" "it17p-$n" || die "IT-17: the spawn after snap $n"
    jq -nc --arg runner "${RUNNER_LABEL:-local}" --slurpfile s "$s" --slurpfile g "$g" \
      '{it: "it17p", runner: $runner, blink_ms: $s[0].timings_ms.blink, snap_total_ms: $s[0].timings_ms.total,
        stage_ms: $s[0].timings_ms.stage, post_snap_spawn_ms: $g[0].timings_ms.api_to_ready,
        post_snap_spawn_load_to_slp_ms: $g[0].timings_ms.load_to_slp}' >> "$IT/results.jsonl"
    kill_inst "$g"
  done
  sp kill "$cur" > /dev/null
  for n in $(seq 1 "${IT17_SNAPS:-8}"); do
    disk_ready "it17p-$n"
    sp snapshots rm "it17p-$n" > /dev/null || die "IT-17: snapshots rm it17p-$n"
  done
  # This run's answers only: results.jsonl keeps earlier runs' rows.
  blinks=$(for n in $(seq 1 "${IT17_SNAPS:-8}"); do jq -r .timings_ms.blink "$IT/it17-p$n.json"; done | pstats)
  spawns=$(for n in $(seq 1 "${IT17_SNAPS:-8}"); do jq -r .timings_ms.api_to_ready "$IT/it17-p$n-spawn.json"; done | pstats)
  log "IT-17 (a2): ${IT17_SNAPS:-8} snaps: blink $blinks ms; post-snap spawn api→ready $spawns ms"

  # (b) -----------------------------------------------------------------------------------------
  f=$IT/it17-b.json
  spawn_it "IT-17" "$f"
  host=$(game_host "$f")
  id=$(id_of "$f")
  # Freshly restored: the scrub before the snapshot left no PropelWarmup file and no usercache
  # entry (nothing has saved usercache.json since). A failing `find` fails the check.
  out=$(sp exec "$id" --shell -- sh -c "find /srv/server -name '$uuid*' && { grep -l PropelWarmup /srv/server/usercache.json 2> /dev/null || true; }") \
    || die "IT-17: looking for PropelWarmup's traces failed"
  [ -z "$out" ] || die "IT-17: a fresh restore has a PropelWarmup trace: $out"
  carol=$(offline_uuid Carol)
  a=$IT/it17-carol.client
  client Carol "$a" --no-transfer
  client_event "$a" '.event == "play" and .n == 1' 60
  stop_clients "$a"
  # A full save writes every player's files (a `stop` would end the VM with its JVM: the guest
  # powers off on a JVM exit the host didn't ask for).
  sp exec "$id" "save-all flush" --expect "Saved the game" --timeout 60s > /dev/null \
    || die "IT-17: save-all flush didn't finish within 60 s"
  # Carol's files are on disk (Paper 26.3's players/data or the legacy playerdata)...
  out=$(sp exec "$id" --shell -- find /srv/server \( -path '*/players/data/*' -o -path '*/playerdata/*' \) -name "$carol.dat") \
    || die "IT-17: looking for Carol's player data failed"
  [ -n "$out" ] || die "IT-17: the save didn't write Carol's player data ($carol.dat)"
  # ...and none of PropelWarmup's: data, stats or advancements, new or legacy layout. (Paper's
  # in-memory user cache may write a name → UUID line for it to usercache.json: no player file.)
  out=$(sp exec "$id" --shell -- find /srv/server \( -path '*/players/*' -o -path '*/playerdata/*' \
    -o -path '*/stats/*' -o -path '*/advancements/*' \) -name "$uuid*") \
    || die "IT-17: looking for PropelWarmup's player files failed"
  [ -z "$out" ] || die "IT-17: PropelWarmup's player files after the save: $out"
  kill_inst "$f"
  log "IT-17 (b): a fresh restore has no PropelWarmup file or usercache entry; after a full save Carol's data is on disk and no PropelWarmup player file exists"

  # (c) -----------------------------------------------------------------------------------------
  d0=$(drops)
  c1=$IT/it17-c1.json
  c2=$IT/it17-c2.json
  spawn_into "$c1" "$SNAP" --name it17-red --owner it17 --metadata '{"team": "red", "n": 1}' || die "IT-17: spawn red failed"
  spawn_into "$c2" "$SNAP" --name it17-blue --metadata '{"team": "blue", "n": 2}' || die "IT-17: spawn blue failed"
  mds "$c1" /v1/metadata | mds_body | jq -e '. == {"team": "red", "n": 1}' > /dev/null || die "IT-17: red's metadata"
  mds "$c2" /v1/metadata/team | mds_body | jq -e '. == "blue"' > /dev/null || die "IT-17: blue's /team"
  mds "$c1" /v1/instance | mds_body | jq -e --arg id "$(id_of "$c1")" \
    '.id == $id and .name == "it17-red" and .snapshot_name == "it" and .version == 1' > /dev/null \
    || { mds "$c1" /v1/instance >&2; die "IT-17: red's /v1/instance"; }
  # A long poll on version 1 wakes on the PUT.
  lp=$IT/it17-longpoll.txt
  (mds "$c2" "/v1/metadata?wait=1&timeout_ms=30000" 40s > "$lp" 2> "$lp.err"; mono_ms > "$lp.t") &
  lpid=$!
  pids+=("$lpid")
  sleep 2
  kill -0 "$lpid" 2> /dev/null || { cat "$lp" "$lp.err" >&2; die "IT-17: the long poll answered before the PUT"; }
  t0=$(mono_ms)
  sp --json metadata set it17-blue '{"team": "green"}' | jq -e '.version == 2' > /dev/null || die "IT-17: metadata set"
  wait "$lpid" || { cat "$lp.err" >&2; die "IT-17: the long poll failed"; }
  pids=()
  woke=$(($(cat "$lp.t") - t0))
  if [ "$(mds_version < "$lp")" != 2 ] || ! mds_body < "$lp" | jq -e '. == {"team": "green"}' > /dev/null; then
    cat "$lp" >&2
    die "IT-17: the long poll didn't answer version 2"
  fi
  [ "$woke" -lt 200 ] || die "IT-17: the long poll woke ${woke} ms after the PUT (> 200 ms)"
  # A reset re-pushes the metadata to the new instance, version + 1.
  r=$IT/it17-c1r.json
  sp --json reset it17-red > "$r" 2> "$r.err" || { cat "$r.err"; die "IT-17: reset red"; }
  mds "$r" /v1/instance | mds_body | jq -e --arg id "$(id_of "$r")" '.id == $id and .version == 2' > /dev/null \
    || die "IT-17: the reset didn't re-push the instance"
  mds "$r" /v1/metadata/team | mds_body | jq -e '. == "red"' > /dev/null || die "IT-17: the reset lost red's metadata"
  # So does its owner, also through a checkpoint, whose forks are nobody's.
  jq -e '.owner == "it17"' "$r" > /dev/null || die "IT-17: the reset lost red's owner"
  g=$IT/it17-owned.json
  sp --json snap it17-red --name it17-owned --fork 1 > "$g" 2> "$g.err" || { cat "$g.err"; die "IT-17: snap red"; }
  jq -e '.instance.owner == "it17" and .instance.snapshot_name == "it17-owned" and (.forks[0] | has("owner") | not)' "$g" > /dev/null \
    || { jq . "$g" >&2; die "IT-17: the owner after a snap"; }
  jq '.forks[0]' "$g" > "$g.fork"
  kill_inst "$g.fork"
  jq .instance "$g" > "$r"
  # The service is the guest's own: not reachable at its direct address from the host.
  ip=$(jq -r '.ports[0].direct' "$r")
  ip=${ip%:*}
  if timeout 3 bash -c "exec 3<>/dev/tcp/$ip/7172" 2> /dev/null; then die "IT-17: $ip:7172 answers from the host"; fi
  [ "$(drops)" = "$d0" ] || die "IT-17: guest → host drops went from $d0 to $(drops)"
  kill_inst "$r"
  disk_ready it17-owned
  sp snapshots rm it17-owned > /dev/null || die "IT-17: snapshots rm it17-owned"
  kill_checked "$c2"
  trap - EXIT
  jq -n -c --arg runner "${RUNNER_LABEL:-local}" --argjson w "$woke" '{it: "it17c", runner: $runner, long_poll_wake_ms: $w}' >> "$IT/results.jsonl"
  log "IT-17 (c): 2 clones, their own metadata; long poll woke ${woke} ms after the PUT; reset re-pushed (version 2); 0 guest → host connections"
}

# ---- IT-upgrade: restarts and upgrades with hot snapshots in place ---------------------------

NR_HUGEPAGES=/sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages

# `daemon_crash`: SIGKILLs the daemon and leaves it down, its hot tiers in place: a stop drops them.
daemon_crash() {
  local conf=/run/systemd/system/propel.service.d/it-crash.conf
  sudo mkdir -p "$(dirname "$conf")"
  printf '[Service]\nRestart=no\n' | sudo tee "$conf" > /dev/null
  sudo systemctl daemon-reload
  sudo systemctl kill -s KILL propel.service
  for _ in $(seq 1 100); do
    systemctl is-active -q propel.service || break
    sleep 0.1
  done
  sudo rm -f "$conf"
  sudo systemctl daemon-reload
  sudo systemctl reset-failed propel.service || true
}

# `upgrade_restart TAG [SETUP FLAGS…]`: the upgrade sequence of wsl/install.sh (how a WSL2
# distro upgrades) against this host's daemon — failed units reset, `propel-engine setup`, daemon-reload,
# restart (`start_over_hot`) over the hot tiers the old daemon leaves, as releases up to 0.2.0 do.
upgrade_restart() {
  local tag=$1
  shift
  sudo systemctl reset-failed propel.socket propel.service || true
  sudo "$P" --quiet setup "$@" || die "$tag: propel-engine setup"
  daemon_crash
  start_over_hot "$tag"
}

# `start_over_hot TAG`: starts the daemon that `daemon_crash` left down: it must answer and stay up:
# no exit 8, no systemd restart (a crash loop ends in `start-limit-hit`, propel.socket with it).
# Sets UPGRADE_SINCE (epoch s) for journal greps.
start_over_hot() {
  local tag=$1 since pid
  since=$(date +%s)
  sudo systemctl start propel.service
  daemon_wait
  pid=$(daemon_pid)
  sleep 2
  if [ "$(daemon_pid)" != "$pid" ] || ! systemctl is-active -q propel.service; then
    sudo journalctl -u propel.service --since "@$since" --no-pager >&2
    die "$tag: the daemon didn't stay up"
  fi
  if systemctl is-failed -q propel.socket; then die "$tag: propel.socket failed"; fi
  if sudo journalctl -u propel.service --since "@$since" --no-pager | grep -E 'status=8|could be freed of' >&2; then
    die "$tag: the daemon refused to start at least once"
  fi
  sudo journalctl -u propel.service --since "@$since" --no-pager -o cat | grep -E 'evicted' >&2 || true
  UPGRADE_SINCE=$since
}

# `hot_of ID`: the hot tier's path snapshot ID records ("null" without one).
hot_of() { sp --json snapshots inspect "$1" | jq -r '.artifacts.mem.tiers.hot.path'; }

# `tamper ID JQ [reseal]`: edits snapshot ID's manifest with JQ (resealed after a fingerprint edit).
tamper() {
  local man=/var/lib/propel/snapshots/$1/manifest.json
  sudo jq "$2" "$man" | sudo tee "$man.it" > /dev/null
  sudo mv "$man.it" "$man"
  if [ "${3:-}" = reseal ]; then reseal "$man"; fi
}

# Hugepages held outside Propel (an administrator's reservation, another hugetlbfs user): one
# file on a private hugetlbfs mount. `hog_up LEAVE_MIB` grows the pool by what's available but
# LEAVE_MIB and fills it; `hog_down` gives it all back.
HOG=$IT/hog
hog_up() {
  local leave=$1 avail want total0 got
  sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  avail=$(awk '$1 == "MemAvailable:" { print int($2 / 1024) }' /proc/meminfo)
  want=$(((avail - leave) / 2))
  [ "$want" -gt 0 ] || die "hog: only $avail MiB available"
  sudo mkdir -p "$HOG"
  mountpoint -q "$HOG" || sudo mount -t hugetlbfs -o pagesize=2M propel-it-hog "$HOG"
  total0=$(hp Total)
  echo $((total0 + want)) | sudo tee "$NR_HUGEPAGES" > /dev/null
  got=$(($(hp Total) - total0))
  echo "$got" > "$IT/hog.pages"
  [ "$got" -ge "$want" ] || log "hog: only $got of the $want pages asked for were granted"
  sudo fallocate -l $((got * 2097152)) "$HOG/hog" || die "hog: fallocate of $got pages"
  log "hog: $got 2 MiB pages held outside Propel ($avail MiB were available): $(grep -E '^(MemAvailable|HugePages_(Total|Free|Rsvd))' /proc/meminfo | awk '{ print $1 $2 }' | paste -sd' ')"
}
hog_down() {
  local got
  [ -s "$IT/hog.pages" ] || return 0
  got=$(cat "$IT/hog.pages")
  sudo rm -f "$HOG/hog"
  if mountpoint -q "$HOG"; then sudo umount "$HOG" || true; fi
  echo $(($(hp Total) - got)) | sudo tee "$NR_HUGEPAGES" > /dev/null || true
  rm -f "$IT/hog.pages"
}

# Swap off while memory is hogged, so the pool can't grow by paging the runner out and the
# low-headroom start is the same every run; `swaps_on` turns back on what was on.
swaps_off() {
  swapon --show=NAME --noheadings > "$IT/swaps" || true
  sudo swapoff -a
}
swaps_on() {
  local s
  [ -f "$IT/swaps" ] || return 0
  while read -r s; do
    if [ -n "$s" ]; then sudo swapon "$s" || true; fi
  done < "$IT/swaps"
  rm -f "$IT/swaps"
}

# `pruned FILE WHAT REASON`: the prune report in FILE removes WHAT for REASON.
pruned() { jq -e --arg w "$2" --arg r "$3" 'any(.details[]; .what == $w and .reason == $r)' "$1" > /dev/null; }
# `prune_kept FILE ID`: the report keeps ID, with a warning naming it (something uses it).
prune_kept() { jq -e --arg w "$2" 'all(.removed[]; . != $w) and any(.warnings[]; contains($w))' "$1" > /dev/null; }

# `hot_gone PATH`: the hot file PATH is gone within a minute.
hot_gone() {
  for _ in $(seq 1 60); do
    sudo test -e "$1" || return 0
    sleep 1
  done
  return 1
}

# `cooled ID WANT`: cools snapshot ID; its hot tier is WANT (a regular expression).
cooled() {
  local got
  got=$(sudo curl -fsS --max-time 10 --unix-socket "$SOCK" -X POST "http://propel/v1/snapshots/$1/cool" | jq -r .hot)
  [[ "$got" =~ ^($2)$ ]] || die "cool $1: its hot tier is '$got', not $2"
}

# IT-upgrade: the daemon restarts through the upgrade sequence with a hot snapshot in
# /run/propel/hugetlbfs and its disk tier committed: it counts the hot pages as its own, starts
# first time and restores from that snapshot at once. With a second hot snapshot and the rest of
# memory held by hugepages outside Propel it still starts, by evicting the older hot tier (its
# disk tier re-warms it on the next spawn), and evicts the other's once nothing uses it. A
# snapshot that its client cools leaves RAM, and one in use doesn't. A stop
# leaves no hot tier, and the next start pre-warms the snapshot used last. A plain `snapshots
# prune` then removes an expired snapshot, a stale one and an interrupted operation's leftover —
# never a snapshot a live or an asleep instance uses. It prunes `build`'s snapshot too: run it last (or `build` again after it).
cmd_upgrade() {
  local a b c f hot_a hot_b hot_c vol=itu-world vid h hsnap r leftover t
  daemon_flags
  trap 'swaps_on; hog_down; sudo systemctl reset-failed propel.socket propel.service > /dev/null 2>&1; sp kill --all > /dev/null 2>&1; sp volumes rm --force itu-world > /dev/null 2>&1; true' EXIT
  a=$(jq -r .id "$IT/build.json")
  disk_ready "$a"
  hot_a=$(hot_of "$a")
  sudo test -f "$hot_a" || die "IT-upgrade: $a has no hot file"
  # 1. The upgrade sequence over the hot snapshot.
  upgrade_restart "IT-upgrade" --ci
  sudo test -f "$hot_a" || die "IT-upgrade: the restart removed $hot_a"
  health | jq -e '.memory_backing.mode == "hugetlb-2m" and (.memory_backing.reason | contains("held by Propel"))' > /dev/null \
    || { health | jq -c .memory_backing >&2; die "IT-upgrade: the backing doesn't count the hot snapshot"; }
  log "IT-upgrade: restarted over $(hot_pages) hot pages: $(health | jq -r .memory_backing.reason)"
  # 2. A spawn right after it restores the hot tier as it is.
  f=$IT/itu-1.json
  spawn_into "$f" "$a" || die "IT-upgrade: the spawn after the restart"
  jq -e '.state == "ready" and (.timings_ms.warm // 0) == 0' "$f" > /dev/null \
    || { jq . "$f" >&2; die "IT-upgrade: not ready from the hot tier"; }
  ladder "$f" itu1
  kill_checked "$f"
  record "$f" itu
  # 3. Low headroom: a second hot snapshot (on the cached bake), the rest held outside Propel.
  sp --json build "$(cat "$IT/recipe-dir")" --force > "$IT/itu-build2.json" 2> "$IT/itu-build2.err" \
    || { cat "$IT/itu-build2.err"; die "IT-upgrade: the second build"; }
  b=$(jq -r .id "$IT/itu-build2.json")
  disk_ready "$b"
  hot_b=$(hot_of "$b")
  sudo test -f "$hot_b" || die "IT-upgrade: $b has no hot file"
  daemon_crash
  swaps_off
  # With the older tier evicted too, the host stays short (under a fifth of its RAM): what the
  # memory keeper does is checked below.
  hog_up 700
  start_over_hot "IT-upgrade (low headroom)"
  sudo journalctl -u propel.service --since "@$UPGRADE_SINCE" --no-pager -o cat | grep -F "evicted the hot tier of $a" > /dev/null \
    || die "IT-upgrade: the daemon didn't evict the older hot tier ($a)"
  sudo test ! -e "$hot_a" || die "IT-upgrade: $hot_a is still there"
  sudo test -f "$hot_b" || die "IT-upgrade: the newer hot tier ($hot_b) went too"
  sp --json snapshots inspect "$a" | jq -e '.artifacts.mem.tiers.hot == null and .artifacts.mem.tiers.disk.state == "ready" and .eligible' > /dev/null \
    || die "IT-upgrade: $a isn't a disk-tier snapshot that can restore"
  swaps_on
  f=$IT/itu-2.json
  spawn_into "$f" "$b" || die "IT-upgrade: the spawn with memory held outside Propel"
  kill_checked "$f"
  # Nothing uses it any more, and the host is short: the memory keeper drops it too, and the pages
  # of the instance with it.
  hot_gone "$hot_b" || die "IT-upgrade: $b's idle hot tier stays on a host short of memory"
  sudo journalctl -u propel.service --since "@$UPGRADE_SINCE" --no-pager -o cat \
    | grep -F "evicted the idle hot tier of $b" >&2 || die "IT-upgrade: the memory keeper didn't log what it dropped"
  hog_down
  log "IT-upgrade: the low-headroom start evicted $a's hot tier and kept $b's, until nothing used it"
  # The evicted one re-warms from its disk tier.
  f=$IT/itu-3.json
  spawn_into "$f" "$a" || die "IT-upgrade: the spawn of the evicted snapshot"
  jq -e '.state == "ready" and .timings_ms.warm > 0' "$f" > /dev/null || { jq . "$f" >&2; die "IT-upgrade: $a wasn't re-warmed"; }
  sudo test -f "$hot_a" || die "IT-upgrade: $a's hot tier wasn't re-warmed"
  ladder "$f" itu3
  # A client that goes on from a checkpoint cools the snapshot it was taken on, then the new one.
  sp --json snap "$(jq -r .id "$f")" > "$IT/itu-snap.json" || die "IT-upgrade: the snap"
  c=$(jq -r .snapshot.id "$IT/itu-snap.json")
  cooled "$a" 'gone|leaving'
  hot_gone "$hot_a" || die "IT-upgrade: $a was cooled and $hot_a is still there"
  cooled "$c" stays
  hot_c=$(hot_of "$c")
  jq .instance "$IT/itu-snap.json" > "$f"
  kill_checked "$f"
  cooled "$c" 'gone|leaving'
  hot_gone "$hot_c" || die "IT-upgrade: $c was cooled and stays hot"
  sp snapshots rm "$c" > /dev/null || die "IT-upgrade: rm $c"
  f=$IT/itu-4.json
  spawn_into "$f" "$a" || die "IT-upgrade: the spawn of the cooled snapshot"
  jq -e '.state == "ready" and .timings_ms.warm > 0' "$f" > /dev/null || { jq . "$f" >&2; die "IT-upgrade: $a was cooled and not re-warmed"; }
  kill_checked "$f"
  # A stopped daemon leaves none behind.
  sudo systemctl stop propel.service
  [ "$(hot_pages)" = 0 ] || die "IT-upgrade: a stop left $(hot_pages) hot pages"
  # The next start pre-warms the one used last.
  t=$(date +%s)
  sudo systemctl start propel.service
  daemon_wait
  for _ in $(seq 1 60); do
    sudo journalctl -u propel.service --since "@$t" --no-pager -o cat | grep -F "pre-warmed $a from its disk tier" >&2 && break
    sleep 1
  done
  sudo test -f "$hot_a" || die "IT-upgrade: the start after a stop didn't pre-warm $a"
  # 4. A plain prune. Asleep: a volume's instance from b, hibernated, its snapshot expired.
  f=$IT/itu-vol.json
  spawn_into "$f" "$b" --volume "$vol" --name itu || die "IT-upgrade: spawn --volume"
  vid=$(id_of "$f")
  h=$IT/itu-h.json
  hibernate_into "$h" "$vid"
  hsnap=$(jq -r .snapshot "$h")
  tamper "$hsnap" '.expires_at = (now - 3600 | floor | todate)'
  # Live: an instance of b, and b stale (another Firecracker, as after an upgrade).
  f=$IT/itu-live.json
  spawn_into "$f" "$b" || die "IT-upgrade: the live instance"
  tamper "$b" '.fingerprint.vmm.version = "1.0.0"' reseal
  # Expired: a. And an interrupted operation's leftover.
  tamper "$a" '.expires_at = (now - 3600 | floor | todate)'
  leftover=/var/lib/propel/snapshots/.staging/op_itupgrade
  sudo mkdir -p "$leftover"
  echo x | sudo tee "$leftover/vmstate" > /dev/null
  r=$IT/itu-prune-dry.json
  sp --json snapshots prune --dry-run > "$r"
  pruned "$r" "$a" expired || { jq . "$r" >&2; die "IT-upgrade: a plain prune doesn't remove the expired $a"; }
  pruned "$r" snapshots/.staging/op_itupgrade leftover || { jq . "$r" >&2; die "IT-upgrade: the leftover isn't pruned"; }
  prune_kept "$r" "$b" || { jq . "$r" >&2; die "IT-upgrade: the live instance's stale $b isn't kept"; }
  prune_kept "$r" "$hsnap" || { jq . "$r" >&2; die "IT-upgrade: the asleep instance's $hsnap isn't kept"; }
  sp --json snapshots prune --dry-run --keep-expired | jq -e --arg a "$a" 'all(.removed[]; . != $a)' > /dev/null \
    || die "IT-upgrade: --keep-expired removes $a"
  r=$IT/itu-prune.json
  sp --json snapshots prune > "$r"
  jq -c '{removed, warnings}' "$r" >&2
  if sp --json snapshots inspect "$a" > /dev/null 2>&1; then die "IT-upgrade: $a survived the prune"; fi
  sudo test ! -e "$leftover" || die "IT-upgrade: the leftover survived the prune"
  sp --json snapshots inspect "$b" > /dev/null || die "IT-upgrade: the prune removed $b under a live instance"
  sp --json snapshots inspect "$hsnap" > /dev/null || die "IT-upgrade: the prune removed $hsnap under an asleep instance"
  probe "$f" /state > /dev/null || die "IT-upgrade: the live instance didn't survive the prune"
  # Once nothing uses it, the stale one goes; the asleep instance's stays.
  kill_checked "$f"
  r=$IT/itu-prune2.json
  sp --json snapshots prune > "$r"
  pruned "$r" "$b" stale || { jq . "$r" >&2; die "IT-upgrade: the stale $b wasn't pruned once unused"; }
  sp --json snapshots inspect "$hsnap" > /dev/null || die "IT-upgrade: $hsnap went with an asleep instance on it"
  sp kill "$vid" > /dev/null
  sp volumes rm "$vol" > /dev/null
  trap - EXIT
  log "IT-upgrade: a plain prune removed the expired, the stale and the leftover, and kept what live and asleep instances use"
}

# ---- IT-23: plugins loaded into running servers ---------------------------------------------------

cmd_it23() {
  sudo python3 -B "$here/late.py" "$P" "$IT/late" "$@" | tee "$IT/it23.txt" >&2
  tail -n 1 "$IT/it23.txt" | jq -c --arg runner "${RUNNER_LABEL:-local}" '. + {it: "it23", runner: $runner}' \
    >> "$IT/results.jsonl"
}

# ---- IT-25: layered builds ------------------------------------------------------------------------

cmd_it25() {
  sudo python3 -B "$here/layers.py" "$P" "$IT/layers" "$@" | tee "$IT/it25.txt" >&2
  tail -n 1 "$IT/it25.txt" | jq -c --arg runner "${RUNNER_LABEL:-local}" '. + {it: "it25", runner: $runner}' \
    >> "$IT/results.jsonl"
}

cmd_leftovers() {
  if strays; then die "an instance, firecracker, gVisor sandbox or native Paper is left (above)"; fi
  # A daemon just started may be pre-warming: the room for that is held in a directory here.
  for _ in $(seq 1 100); do
    [ -n "$(sudo ls -A "$INSTANCES" 2> /dev/null)" ] || break
    sleep 0.1
  done
  [ -z "$(sudo ls -A "$INSTANCES" 2> /dev/null)" ] || { sudo ls -la "$INSTANCES"; die "instance dirs left"; }
  [ -z "$(sudo find /run/propel -name reserved.json)" ] || die "a reservation is left"
  [ "$(sp --json volumes ls | jq length)" = 0 ] || { sp volumes ls >&2; die "volumes left"; }
  [ "$(sp --json network ls | jq length)" = 0 ] || { sp network ls >&2; die "networks left"; }
  # No group rule outlives its network (a chain never created holds none).
  local groups
  if groups=$(sudo iptables -w -S PROPEL-GROUPS 2> /dev/null); then
    ! grep -v '^-N' <<< "$groups" || die "PROPEL-GROUPS rules left (above)"
  fi
  grep -E '^HugePages_(Total|Free|Rsvd)' /proc/meminfo
  # One instance's worth idles for the next spawn; removing the snapshots hands every grown
  # page back.
  local s
  for s in $(sudo "$P" --json snapshots ls | jq -r '.[].id'); do sudo "$P" snapshots rm "$s" > /dev/null; done
  grep -E '^HugePages_(Total|Free|Rsvd)' /proc/meminfo
  [ "$(hp Total)" = 0 ] || die "$(hp Total) hugepages left after removing every snapshot"
  log "no instance, firecracker, reservation, directory or hugepage left"
}

cmd_strays() {
  if strays; then return 0; fi
  log "no instance, firecracker or native Paper"
}

# Stops everything a failed or interrupted run left: every instance, any Firecracker that
# outlived `kill`, native Paper, the mock network; the daemon goes back to its unit's flags.
# Snapshots, results and the mock CA stay.
cmd_cleanup() {
  # IT-upgrade's hugepage hog, IT-tight's balloon, sampler, swap and shrunken tmpfs, IT-26's machine, if
  # one died holding them; a daemon it left crash-looped.
  hog_down
  machine_down
  ramwatch_down
  balloon_down
  swaps_on
  shm_back
  sudo systemctl reset-failed propel.socket propel.service || true
  sudo "$P" kill --all > /dev/null || log "propel-engine kill --all failed; restarting the daemon"
  # A restart's reconcile kills what the daemon lost track of (and releases its slots, cgroups,
  # reservations and directories).
  sudo rm -f "$DROPIN"
  sudo systemctl daemon-reload
  sudo systemctl restart propel.service
  daemon_wait
  sudo "$P" kill --all > /dev/null || true
  if [ -s "$NATIVE_PID" ]; then
    local pid
    pid=$(cat "$NATIVE_PID")
    # Only the JVM it7-native started, not whatever reused its pid since.
    if [[ "$(ps -o args= -p "$pid" 2> /dev/null || true)" == *"paper.jar --nogui"* ]]; then
      kill "$pid" || true
      for _ in $(seq 1 300); do kill -0 "$pid" 2> /dev/null || break; sleep 0.1; done
      kill -KILL "$pid" 2> /dev/null || true
    fi
    rm -f "$NATIVE_PID"
  fi
  mocknet_down
  objstore_down
  if strays; then die "cleanup: the above is still left"; fi
  log "cleanup: no instance, firecracker, native Paper or mock network left"
}

# After a failed IT: stop what it left (cleanup) and bring the mock network back, so the next IT
# starts clean and still has it. Nothing to do after a passing one.
cmd_recover() {
  if strays 2> /dev/null; then
    cmd_cleanup
    mocknet_up
  fi
}

# Every metric of this run (results.jsonl, IT-1, IT-6, IT-7 and IT-9 verdicts, which ITs passed) as
# one JSON object: the per-runner record docs/acceptance-v0.1.md is written from.
cmd_acceptance() {
  local r=$IT/results.jsonl
  [ -s "$r" ] || : > "$r"
  jq -s --arg runner "${RUNNER_LABEL:-local}" \
    --slurpfile it1 <(cat "$IT/it1.json" 2> /dev/null || echo null) \
    --slurpfile it6 <(cat "$IT/it6.json" 2> /dev/null || echo null) \
    --slurpfile it9 <(cat "$IT"/it9-*.json.verdict 2> /dev/null | jq -s 'map(del(.a, .b))') \
    --slurpfile passed <(jq -s . "$IT/passed.jsonl" 2> /dev/null || echo '[]') '
    def st: sort as $a | ($a | length) as $n
      | if $n == 0 then null else
          {n: $n,
           median: (if $n % 2 == 1 then $a[($n - 1) / 2] else ($a[$n / 2 - 1] + $a[$n / 2]) / 2 end),
           p95: $a[(($n * 0.95) | ceil) - 1], min: $a[0], max: $a[$n - 1]}
        end;
    def of($it; f): [.[] | select(.it == $it) | f | select(. != null)] | st;
    def timings($it): {
      restores: ([.[] | select(.it == $it)] | length),
      memory_backing: ([.[] | select(.it == $it) | .memory_backing] | unique),
      load_to_slp_ms: of($it; .timings_ms.load_to_slp), api_to_ready_ms: of($it; .timings_ms.api_to_ready),
      load_ms: of($it; .timings_ms.load), step_ms: of($it; .timings_ms.step), admit_ms: of($it; .timings_ms.admit)};
    {runner: $runner, passed: $passed[0], it1: $it1[0],
     it2: timings("it2"), it3: timings("it3"),
     it4: (timings("it4") + {
       by_offset: ([.[] | select(.it == "it4") | .offset] | group_by(.) | map({offset: .[0], restores: length})),
       guest_wall_delta_abs_ms: of("it4"; .clock.guest_wall_delta_ms | fabs),
       nanotime_advance_ms: of("it4"; .nanotime_advance_ms), steps: of("it4"; .clock.steps)}),
     it5: timings("it5"), it6: $it6[0],
     it7: [.[] | select(.it == "it7") | {memory_backing, restored: .bench, native, cant_keep_up}],
     it8: (timings("it8") + {fault_us_p50: of("it8"; .uffd_final.fault_us_p50), fault_us_p99: of("it8"; .uffd_final.fault_us_p99)}),
     it9: $it9[0], it10: timings("it10"), it11: (timings("it11") + {warm_ms: of("it11"; .timings_ms.warm)}),
     step_ms_all: ([.[] | .timings_ms.step | select(. != null)] | st)}' "$r" > "$IT/acceptance.json"
  jq -c '{runner, passed: [.passed[].cmd], it2: .it2.load_to_slp_ms, it8: .it8.load_to_slp_ms}' "$IT/acceptance.json"
}

cmd_summary() {
  local r=$IT/results.jsonl
  [ -s "$r" ] || { echo "no results"; return 0; }
  echo '```'
  for it in it2 it3 it4 it5 it6 it8 it9 it10 it11; do
    local n
    n=$(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.load_to_slp' "$r" | grep -c . || true)
    [ "$n" -gt 0 ] || continue
    echo "$it ($(jq -r --arg it "$it" 'select(.it == $it) | .memory_backing' "$r" | sort -u | tr '\n' ' '))"
    echo "  load→SLP ms     $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.load_to_slp' "$r" | stats)"
    echo "  load ms         $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.load' "$r" | stats)"
    echo "  STEP ms         $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.step' "$r" | stats)"
    echo "  api→ready ms    $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.api_to_ready' "$r" | stats)"
    echo "  admit ms        $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.admit' "$r" | stats)"
  done
  if grep -q '"it":"it14"' "$r"; then
    echo "it14 volumes: hibernate → wake (ChunkSource)"
    echo "  hibernate ms     $(jq -r 'select(.it == "it14") | .hibernate_ms.hibernate' "$r" | stats)"
    echo "    flush ms       $(jq -r 'select(.it == "it14") | .hibernate_ms.flush' "$r" | stats)"
    echo "    snapshot ms    $(jq -r 'select(.it == "it14") | .hibernate_ms.snapshot' "$r" | stats)"
    echo "    compress ms    $(jq -r 'select(.it == "it14") | .hibernate_ms.compress' "$r" | stats)"
    echo "  wake api→ready ms $(jq -r 'select(.it == "it14") | .timings_ms.api_to_ready' "$r" | stats)"
    echo "  wake load→SLP ms  $(jq -r 'select(.it == "it14") | .timings_ms.load_to_slp' "$r" | stats)"
    echo "  asleep guest RAM MiB $(jq -r 'select(.it == "it14") | .asleep_guest_ram_mib' "$r" | stats)"
  fi
  local arm
  if grep -q '"it":"it19a"' "$r"; then
    echo "it19a remote paging: wake → Play (4 Gbit, 1.5 ms each way)"
    for arm in local lazy dtr; do
      echo "  $arm wall ms $(jq -r --arg a "$arm" 'select(.it == "it19a" and .arm == $a) | .wall_ms // empty' "$r" | stats)"
    done
    echo "  dtr pull ms  $(jq -r 'select(.it == "it19a" and .arm == "dtr") | .pull_ms // empty' "$r" | stats)"
    echo "  lazy bytes before login $(jq -r 'select(.it == "it19a" and .arm == "lazy") | .uffd.remote.bytes_before_login // empty' "$r" | stats)"
    echo "  lazy bytes total        $(jq -r 'select(.it == "it19a" and .arm == "lazy") | .uffd.remote.bytes_total // empty' "$r" | stats)"
    echo "  chunk file bytes        $(jq -r 'select(.it == "it19a" and .arm == "lazy") | .chunks_bytes // empty' "$r" | stats)"
    echo "  lazy fault wait p50 ms  $(jq -r 'select(.it == "it19a" and .arm == "lazy") | .uffd.remote.fault_wait_ms_p50 // empty' "$r" | stats)"
    echo "  local fault wait p50 ms $(jq -r 'select(.it == "it19a" and .arm == "local") | .uffd.disk.fault_wait_ms_p50 // empty' "$r" | stats)"
  fi
  if grep -q '"it":"it19c"' "$r"; then
    for arm in 50ms 120ms 120ms-unknown 120ms-away 100mbit; do
      echo "it19c store at $arm: wake → Play ms $(jq -r --arg a "$arm" 'select(.it == "it19c" and .arm == $a) | .wall_ms // empty' "$r" | stats)"
    done
  fi
  jq -r 'select(.it == "it19b") | "it19b: corrupt chunk \(.corrupt_chunk) → \(.crash_error); prune --remote removed \(.gc_removed | map("\(.id) (\(.reason))") | join(", ")), kept \(.gc_kept | map("\(.id) (\(.reason))") | join(", "))"' "$r"
  jq -r 'select(.it == "it15") | "it15: \(.concurrent_wakes) concurrent wakes → \(.restores) restore; reconcile \(.reconcile | tostring); cold boot after snapshot rm \(.cold_boot_after_snapshot_rm_ms) ms, after SIGKILL \(.cold_boot_after_kill9_ms) ms"' "$r"
  jq -r 'select(.it == "it17") | "it17 snap: \(.transferred) players, blink \(.blink_ms) ms, total \(.snap_total_ms) ms \(.snap_timings_ms | tostring); successor api→ready \(.timings_ms.api_to_ready) ms"' "$r"
  if grep -q '"it":"it17p"' "$r"; then
    echo "it17 snaps with no player"
    echo "  blink ms                 $(jq -r 'select(.it == "it17p") | .blink_ms' "$r" | pstats)"
    echo "  snap total ms            $(jq -r 'select(.it == "it17p") | .snap_total_ms' "$r" | pstats)"
    echo "  post-snap spawn api→ready ms $(jq -r 'select(.it == "it17p") | .post_snap_spawn_ms' "$r" | pstats)"
  fi
  jq -r 'select(.it == "it26" and .hibernate_ms) | "a woken server saved with \(.hibernate_with_mib_left) MiB left: \(.hibernate_ms) ms (it had \(.own_mib) MiB)"' "$r"
  jq -r 'select(.it == "it26" and .servers) | "room by expected use: \(.servers) servers of 2 GiB on a machine of 7 GiB (\(.servers_whole) counted whole); \(.least_left_mib) MiB left once all had used their room"' "$r"
  jq -r 'select(.it == "tight") | "tight (~5.6 GiB): MemAvailable ≥ \(.min_mem_available_mib) MiB throughout, \(.build_evictions) hot tier(s) evicted by builds, \(.concurrent_build_waits // 0) wait(s) for room by 2 builds at once; hibernate \(.hibernate_ms) ms, staged on disk \(.disk_staged_hibernate_ms) ms; a build staged on disk \(.disk_staged_build_ms) ms; snap over its parent hot tier, staged on disk: blink \(.snap_blink_ms) ms, then \(.snap2_blink_ms) ms; snap --fork 1 \(.fork)"' "$r"
  if grep -q '"it":"itt' "$r"; then
    echo "tight re-warms ms: $(jq -r 'select(.it == "itt") | .timings_ms.warm' "$r" | pstats)"
    echo "tight cold re-warms after a reboot ms: $(jq -r 'select(.it == "itt-reboot") | .cold_rewarm_ms // .timings_ms.warm' "$r" | pstats)"
  fi
  jq -r 'select(.it == "it17c") | "it17 metadata: long poll woke \(.long_poll_wake_ms) ms after the PUT"' "$r"
  if grep -q '"it":"it13"' "$r"; then
    echo "it13 zero-kick reset"
    echo "  wall ms          $(jq -r 'select(.it == "it13") | .wall_ms' "$r" | stats)"
    echo "  drain ms         $(jq -r 'select(.it == "it13") | .timings_ms.drain' "$r" | stats)"
    echo "  api→ready ms     $(jq -r 'select(.it == "it13") | .timings_ms.api_to_ready' "$r" | stats)"
    echo "  transfer→Play ms $(jq -r 'select(.it == "it13") | .transfer_to_play_ms, .transfer_to_play_b_ms' "$r" | stats) (2 players)"
    echo "  virgin transfer→Play ms $(jq -r 'select(.it == "it13v") | .transfer_to_play_ms' "$r" | stats)"
    echo "  first join SLP→Play ms: warmed $(jq -r 'select(.it == "it13j") | .warm_slp_to_play_ms' "$r" | stats)"
    echo "  first join SLP→Play ms: virgin $(jq -r 'select(.it == "it13j") | .virgin_slp_to_play_ms' "$r" | stats)"
    echo "it13z 0-player reset"
    echo "  wall ms          $(jq -r 'select(.it == "it13z") | .wall_ms' "$r" | stats)"
    echo "  api→ready ms     $(jq -r 'select(.it == "it13z") | .timings_ms.api_to_ready' "$r" | stats)"
  fi
  echo "STEP over all restores: $(jq -r '.timings_ms.step // empty' "$r" | stats)"
  echo "steps: $(jq -r '.clock.steps // empty' "$r" | sort | uniq -c | tr '\n' ' ')"
  echo "IT-4 |wall Δ| ms: $(jq -r 'select(.it == "it4") | .clock.guest_wall_delta_ms | fabs' "$r" | stats)"
  echo "IT-4 guest nanoTime advance across the restore ms: $(jq -r 'select(.it == "it4") | .nanotime_advance_ms' "$r" | stats)"
  jq -r 'select(.it == "it7") | "IT-7 \(.memory_backing): restored steady \(.bench.steady_mspt) ms worst \(.bench.worst_tick_ms) ms chunkgen \(.bench.chunkgen_ms) ms | native steady \(.native.steady_mspt) worst \(.native.worst_tick_ms) chunkgen \(.native.chunkgen_ms) | can'"'"'t keep up \(.cant_keep_up)"' "$r"
  jq -r 'select(.it == "it8") | .uffd_final | "uffd: faults \(.demand_faults) copied \(.bytes_copied) zero \(.zero_blocks) p50 \(.fault_us_p50) us p99 \(.fault_us_p99) us"' "$r" | tail -3
  for v in "$IT"/it9-*.json.verdict; do
    [ -f "$v" ] && jq -c 'del(.a, .b)' "$v"
  done
  echo '```'
  echo
  cmd_percentiles "$IT/results.jsonl"
}

# The headline latencies, one row each: `label|jq filter over one result` (empty: no sample).
PERCENTILES=(
  'hot spawn api→ready ms|select(.it == "it2") | .timings_ms.api_to_ready'
  'hot spawn load→SLP ms|select(.it == "it2") | .timings_ms.load_to_slp'
  'cold re-warm after a reboot ms|select(.it == "itt-reboot") | .cold_rewarm_ms // .timings_ms.warm'
  'zero-kick reset api→ready ms|select(.it == "it13") | .timings_ms.api_to_ready'
  'zero-kick reset wall ms|select(.it == "it13") | .wall_ms'
  'zero-kick reset transfer→Play ms|select(.it == "it13") | .transfer_to_play_ms, .transfer_to_play_b_ms'
  '0-player reset api→ready ms|select(.it == "it13z") | .timings_ms.api_to_ready'
  'snap blink ms|select(.it == "it17p") | .blink_ms'
  'snap total ms|select(.it == "it17p") | .snap_total_ms'
  'post-snap spawn api→ready ms|select(.it == "it17p") | .post_snap_spawn_ms'
  'durable wake api→ready ms|select(.it == "it14") | .timings_ms.api_to_ready'
  'durable wake → Play ms (local disk tier)|select(.it == "it19a" and .arm == "local") | .wall_ms // empty'
  'propel-engine build, cold, wall ms|select(.it == "build" and .kind == "cold") | .wall_ms'
  'propel-engine build, plugin rebuild, wall ms|select(.it == "build" and .kind == "plugin_rebuild") | .wall_ms'
  'propel-engine build, plugin rebuild, critical path ms|select(.it == "build" and .kind == "plugin_rebuild") | .critical_path_ms // empty'
  'warmed first join SLP→Play ms|select(.it == "it13w") | .slp_to_play_ms'
)

# `percentiles [FILE…]`: the PERCENTILES rows over FILE… (default: this run's results.jsonl) as a
# markdown table; a metric no IT measured is left out.
cmd_percentiles() {
  local files=("$@") row label filter p
  [ "${#files[@]}" -gt 0 ] || files=("$IT/results.jsonl")
  echo '| metric | n | p50 | p95 | p99 |'
  echo '|---|---:|---:|---:|---:|'
  for row in "${PERCENTILES[@]}"; do
    label=${row%%|*}
    filter=${row#*|}
    # Line by line: a truncated line (a job killed mid-append) drops itself, not every line after.
    p=$({ cat "${files[@]}" 2> /dev/null | jq -rR "(fromjson? // empty) | $filter" 2> /dev/null | grep -E '^[0-9.]+$' || true; } | pstats)
    [ "$p" != "n=0" ] || continue
    sed -E 's/^n=([0-9]+) p50=([0-9.]+) p95=([0-9.]+) p99=([0-9.]+)$/| '"$label"' | \1 | \2 | \3 | \4 |/' <<< "$p"
  done
}

# `deadline CMD ARGS…`: the most a subcommand may take, in seconds, from its counts (a green run
# takes a fraction of it). Past it the command fails (exit 124) instead of hanging the job, so
# CI's diagnostics step still runs.
deadline() {
  local n=${2:-}
  case $1 in
    build) echo 900 ;;
    rebuild) echo 900 ;;
    it1) echo 1200 ;;
    it2 | it3) echo $((180 + ${n:-10} * 30)) ;;
    it4) echo $((180 + ${3:-3} * (${4:-20} + 60))) ;;
    it8) echo $((300 + ${n:-20} * 30)) ;;
    it9) echo $((300 + ${n:-1} * 180)) ;;
    it5 | it10 | it13into) echo 900 ;;
    it13) echo $((480 + ${n:-3} * 60 + ${IT13_JOINS:-20} * 30)) ;;
    it14) echo $((900 + ${n:-5} * 240)) ;;
    it15) echo 1800 ;;
    it15w) echo 600 ;;
    it16) echo 1500 ;;
    it17) echo 1800 ;;
    it18) echo 1800 ;;
    it22) echo 3600 ;;
    it22net) echo 1800 ;;
    it14fabric) echo $((900 + ${n:-10} * 120)) ;;
    it19a) echo $((600 + ${n:-${IT19_RUNS:-10}} * 3 * 90)) ;;
    it19b) echo 1800 ;;
    it19c) echo $((600 + ${n:-3} * 5 * 150)) ;;
    it21) echo $((900 + ${n:-20} * 45 + ${3:-10} * 30)) ;;
    it23) echo 1200 ;;
    it24 | it26 | it28) echo 1800 ;;
    it25) echo 3000 ;;
    it27 | it29) echo 900 ;;
    it6) echo 2400 ;;
    it7 | it7-native | it11) echo 600 ;;
    upgrade) echo 900 ;;
    tight) echo 2400 ;;
    *) echo 300 ;;
  esac
}

cmd=${1:?usage: run.sh <command> [args]}
# Re-run under `timeout` once (IT_NO_DEADLINE=1 skips it, e.g. to debug by hand). `timeout`
# signals the whole process group: `sudo` relays the signal to the propel-engine it runs.
if [ -z "${IT_UNDER_DEADLINE:-}" ] && [ -z "${IT_NO_DEADLINE:-}" ]; then
  limit=$(deadline "$@")
  rc=0
  IT_UNDER_DEADLINE=1 timeout --kill-after=30s "$limit" "$0" "$@" || rc=$?
  if [ "$rc" = 124 ] || [ "$rc" = 137 ]; then
    log "FAIL: run.sh $* exceeded its ${limit} s deadline"
  fi
  exit "$rc"
fi
shift
case $cmd in
  it7-native)
    preflight
    cmd_it7_native "$@"
    ;;
  build | rebuild | it1 | it2 | it3 | it4 | it4snap | it5 | it6 | it7 | it8 | it9 | it10 | it11 | it12 | it13 | it13into | it14 | it15 | it15w | it16 | it17 | it18 | it22 | it22net | it14fabric | it19a | it19b | it19c | it21 | it23 | it24 | it25 | it26 | it27 | it28 | it29 | upgrade | tight)
    preflight
    t0=$(mono_ms)
    "cmd_$cmd" "$@"
    jq -nc --arg cmd "$cmd" --arg args "$*" --argjson ms $(($(mono_ms) - t0)) '{cmd: $cmd, args: $args, ms: $ms}' >> "$IT/passed.jsonl"
    ;;
  leftovers | summary | percentiles | strays | cleanup | recover | acceptance) "cmd_$cmd" "$@" ;;
  *) die "unknown command $cmd" ;;
esac
