# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# IT-21 (M10b): the gVisor backend, sourced by tests/it/run.sh. The daemon runs `serve` on gVisor:
# forced on a KVM runner (`setup --backend gvisor` writes `serve --backend gvisor` into the unit),
# picked by `auto` on a runner without /dev/kvm. `run.sh build` built the IT snapshot through
# the same daemon (bake and snapshot in a sandbox, `runsc checkpoint`).

# Leftovers of a sandbox: runsc and sentry processes, the sandbox's /proc/<pid>/ns/net bind mounts
# (`null-netns`) and the inner network namespaces (`propel-g<n>`).
gv_runsc() { pgrep -c -x runsc || true; }
gv_sentries() { pgrep -c -x gvisor_sentry || true; }
gv_null_netns() { grep -c null-netns /proc/self/mountinfo || true; }
gv_inner_netns() { ip netns list | grep -c '^propel-g' || true; }

# `gv_clean TAG`: no sandbox left.
gv_clean() {
  local r s m g
  r=$(gv_runsc) s=$(gv_sentries) m=$(gv_null_netns) g=$(gv_inner_netns)
  [ "$r$s$m$g" = 0000 ] || die "$1: $r runsc, $s sentry processes, $m null-netns mounts, $g propel-g netns left"
}

# `gv_mib FILE`: what the instance in FILE holds, from its cgroup (MiB).
gv_mib() {
  echo $(($(sudo cat "/sys/fs/cgroup/propel/instances/$(id_of "$1")/memory.current") >> 20))
}

# Spec M10b IT-21a/b:
# (a) N spawn → ladder (SLP, SQLite, the probe's listener, exec --expect, the probe's
#     WatchService, the log scan, 0 Timer bursts) → kill, each leaving no sandbox; load→SLP median and p95 gated;
# (b) a Play join, `exec`, `logs`, metadata (mds) and control on a restore of the checkpoint,
#     then a zero-kick reset with the player in Play (transferred, held, spliced);
# (c) rollback, RB times (IT-3);
# (d) refusals (env_unsupported): --clock-offset, --clock-from, a volume, snap, hibernate, wake, volumes
#     create, push, pull, an extra port 52; control's port refused to non-root host users;
# (e) admission: spawns until RAM refuses one (capacity_exhausted), the admitted ones live;
# then nothing of any sandbox is left.
cmd_it21() {
  local n=${1:-20} rb=${2:-10} i f r c id host ip mib
  local -a files=() adm=() pids=()
  # shellcheck disable=SC2154 # p is the trap's own loop variable
  trap 'for p in "${pids[@]}"; do kill "$p" 2> /dev/null; done; true' EXIT
  daemon_flags
  health | jq -e '.backend == "gvisor" and .memory_backing.mode == "memfd" and .assets.gvisor != null' > /dev/null \
    || { health >&2; die "IT-21: the daemon isn't on the gVisor backend"; }
  log "IT-21: $(health | jq -c '{backend, memory_backing, assets, host: .host.kvm}')"
  sp --json snapshots inspect "$SNAP" > "$IT/it21-snapshot.json" || die "IT-21: snapshots inspect"
  jq -e '.fingerprint.vmm.name == "gvisor" and .stats.prep_ms == null and .artifacts.pages_meta.bytes > 0
    and .artifacts.mem.tiers.hot.kind == "tmpfs"' "$IT/it21-snapshot.json" > /dev/null \
    || { jq -c '{fingerprint, stats, artifacts}' "$IT/it21-snapshot.json" >&2; die "IT-21: the snapshot isn't a gVisor checkpoint"; }
  gv_clean "IT-21 before"

  # (a)
  # shellcheck disable=SC2034 # the ladder's (lib.sh): the snapshot's listener, from the first
  LISTENER=
  # gVisor's procfs lists no inotify watches: the ladder counts the probe's WatchService events.
  # shellcheck disable=SC2034 # read by lib.sh's watch_ok
  LADDER_NO_FDINFO=1
  # The least time that three runs of the probe took is of its last 16 (~8 s): on a slow host (seen on both CI
  # runners) that reaches back past the checkpoint into the build's warmup join, where one stall leaves a
  # fixed-rate pair in every restore of that snapshot. One pair passes; the counts (≤ expected + 1) and the totals
  # since enable still catch any storm.
  # shellcheck disable=SC2034 # read by lib.sh's ladder
  LADDER_TIMERS=catchup
  for i in $(seq 1 "$n"); do
    f=$IT/it21-$i.json
    spawn_it "IT-21 #$i" "$f"
    jq -e '.backend == "gvisor" and .memory_backing == "memfd" and .timings_ms.step == null' "$f" > /dev/null \
      || { jq . "$f" >&2; die "IT-21 #$i: not a gVisor restore"; }
    ladder "$f" "v$i"
    mib=$(gv_mib "$f")
    kill_checked "$f"
    gv_clean "IT-21 #$i"
    files+=("$f")
    record "$f" it21 "{wall_ms: $(cat "$f.wall"), cgroup_mib: $mib}"
    log "IT-21 #$i ok: load→SLP $(jq .timings_ms.load_to_slp "$f") ms, $mib MiB"
  done
  # A regression gate, not the Firecracker bar: the sandbox loads its whole checkpoint before
  # it runs (`--background=false`).
  slp_gate IT-21 2000 3000 "${files[@]}"
  log "IT-21: api→ready $(jq -r .timings_ms.api_to_ready "${files[@]}" | stats)"
  log "IT-21: memory per instance (MiB) $(jq -r 'select(.it == "it21") | .cgroup_mib' "$IT/results.jsonl" | stats)"

  # (b)
  f=$IT/it21-play.json
  spawn_into "$f" "$SNAP" --metadata '{"it": 21}' || die "IT-21 play: spawn"
  id=$(id_of "$f")
  host=$(game_host "$f")
  c=$IT/it21-alice.client
  client Alice "$c"
  client_event "$c" '.event == "play" and .n == 1' 60
  log "IT-21: Alice's join: SLP → Play $(since "$c" '.stage == "slp"' '.event == "play"') ms"
  sp exec "$id" "list" --expect "Alice" > /dev/null || die "IT-21 play: exec list"
  sp logs "$id" --raw | strip_ansi | grep -F 'Alice joined the game' > /dev/null || die "IT-21 play: logs lack the join"
  mds "$f" /v1/metadata | mds_body | jq -e '. == {"it": 21}' > /dev/null || die "IT-21 play: metadata"
  mds "$f" /v1/instance | mds_body | jq -e --arg id "$id" '.id == $id and .version == 1' > /dev/null \
    || die "IT-21 play: /v1/instance"
  idebug "$f" control '{"op":"health"}' | jq -e '.java.pid > 0' > /dev/null || die "IT-21 play: control health"
  # Control is the guest's TCP 52 behind the slot's address: root's (the daemon's) only. Tried
  # as `nobody`, whoever runs the IT.
  ip=$(jq -r '.ports[0].direct | split(":")[0]' "$f")
  sudo -n -u nobody true || die "IT-21: can't run a command as nobody"
  if sudo -n -u nobody timeout 5 bash -c "exec 3<> /dev/tcp/$ip/52" 2> /dev/null; then
    die "IT-21: a non-root host user reached the guest's control port"
  fi
  r=$IT/it21-reset.json
  sp --json reset "$id" > "$r" 2> "$r.err" || { cat "$r.err"; die "IT-21: reset failed"; }
  jq -e --arg id "$id" --arg host "$host" '.state == "ready" and .id != $id and .ports[0].host == $host
    and .transferred == 1' "$r" > /dev/null || { jq . "$r" >&2; die "IT-21: the reset didn't transfer Alice"; }
  client_event "$c" '.event == "play" and .n == 2' 60
  sp exec "$(id_of "$r")" "list" --expect "Alice" > /dev/null || die "IT-21: the new instance doesn't list Alice"
  mds "$r" /v1/instance | mds_body | jq -e '.version == 2' > /dev/null || die "IT-21: the reset's metadata version"
  mds "$r" /v1/metadata | mds_body | jq -e '. == {"it": 21}' > /dev/null || die "IT-21: the reset lost the metadata"
  stop_clients "$c"
  log "IT-21: zero-kick reset: drain $(jq .timings_ms.drain "$r") ms, api→ready $(jq .timings_ms.api_to_ready "$r") ms, transfer → Play $(since "$c" '.event == "transfer"' '.event == "play" and .n == 2') ms"
  record "$r" it21r
  kill_checked "$r"
  gv_clean "IT-21 reset"

  # (c)
  cmd_it3 "$rb"
  gv_clean "IT-21 rollback"

  # (d) What gVisor refuses is exactly what its Health.features leaves out.
  health | jq -e '.backend == "gvisor" and .features == ["blobs", "guest.renew_entropy", "instances.metadata", "instances.owner", "instances.reset_snapshot", "networks", "plugins.resolve", "snapshots.cool", "snapshots.fail_on_log", "snapshots.prune_grace", "snapshots.wait_capacity"]' > /dev/null \
    || { health | jq .features >&2; die "IT-21: gVisor's Health.features"; }
  refused_code "IT-21 --clock-offset" 8 env_unsupported "$IT/it21-clock" sudo "$P" --json spawn "$SNAP" --clock-offset 24h
  refused_code "IT-21 --clock-from" 8 env_unsupported "$IT/it21-from" sudo "$P" --json spawn "$SNAP" --clock-from snapshot
  refused_code "IT-21 --volume" 8 env_unsupported "$IT/it21-volume" sudo "$P" --json spawn "$SNAP" --volume it21
  f=$IT/it21-snap.json
  spawn_into "$f" "$SNAP" || die "IT-21: spawn for snap"
  refused_code "IT-21 snap" 8 env_unsupported "$IT/it21-snapref" sudo "$P" --json snap "$(id_of "$f")" --name it21
  refused_code "IT-21 hibernate" 8 env_unsupported "$IT/it21-hib" sudo "$P" --json hibernate "$(id_of "$f")"
  refused_code "IT-21 wake" 8 env_unsupported "$IT/it21-wake" sudo "$P" --json wake "$(id_of "$f")"
  refused_code "IT-21 volumes create" 8 env_unsupported "$IT/it21-vol" sudo "$P" --json volumes create "$SNAP" --name it21
  refused_code "IT-21 push" 8 env_unsupported "$IT/it21-push" sudo "$P" --json snapshots push "$SNAP"
  refused_code "IT-21 pull" 8 env_unsupported "$IT/it21-pull" sudo "$P" --json snapshots pull "$(jq -r .id "$IT/it21-snapshot.json")"
  sudo curl -sS --max-time 10 --unix-socket "$SOCK" -H 'content-type: application/json' \
    -d "{\"plugins\": [{\"sha256\": \"$(printf '0%.0s' {1..64})\", \"file_name\": \"A.jar\"}]}" \
    "http://propel/v1/instances/$(id_of "$f")/plugins" | jq -e '.error.code == "env_unsupported"' > /dev/null \
    || die "IT-21: plugins for a running server"
  # An extra port 52 would forward host users to the sandbox's control server.
  mkdir -p "$IT/it21-p52"
  printf '%s\n' 'name = "it21-p52"' '[server]' 'type = "paper@26.3#273"' 'eula = true' \
    '[network]' 'ports = [52]' > "$IT/it21-p52/propel.toml"
  refused_code "IT-21 port 52" 8 env_unsupported "$IT/it21-p52" sudo "$P" --json build "$IT/it21-p52"
  alive "IT-21 after the refused snap" "$f"
  kill_checked "$f"
  [ "$(sp --json volumes ls | jq length)" = 0 ] || die "IT-21: a refused spawn left a volume"

  # (e) RAM, not the slots, ends it: 16 slots.
  daemon_flags --backend gvisor --slots 16 --max-instances 16
  for i in $(seq 1 16); do
    f=$IT/it21-adm-$i.json
    if sudo "$P" --json spawn "$SNAP" > "$f" 2> "$f.err"; then
      adm+=("$f")
      continue
    fi
    jq -e '.error.code == "capacity_exhausted" and (.error.message | test("RAM"))' "$f.err" > /dev/null \
      || { cat "$f.err" >&2; die "IT-21: spawn $i failed, not refused for RAM"; }
    break
  done
  local admitted=${#adm[@]}
  [ "$admitted" -lt 16 ] || die "IT-21: all 16 admitted: RAM never refused"
  [ "$admitted" -ge 3 ] || die "IT-21: only $admitted admitted: too few to tell that kills make room"
  log "IT-21: admission: $admitted admitted, #$((admitted + 1)) refused ($(jq -r .error.message "$f.err"))"
  alive "IT-21 after the refusal" "${adm[@]}"
  [ "$(gv_sentries)" -ge "${#adm[@]}" ] || die "IT-21: fewer sandboxes than admitted instances"
  # Kills make room for one more. Two: the last one admitted may have fitted by a few MiB, and
  # MemAvailable comes back up to ~150 MiB short of what a kill freed (the kernel's per-CPU free
  # lists aren't in it), so one isn't always enough.
  kill_inst "${adm[-1]}"
  kill_inst "${adm[-2]}"
  spawn_into "$f" "$SNAP" || die "IT-21: a spawn after two kills"
  unset 'adm[-1]'
  adm[-1]=$f
  jq -n -c --arg runner "${RUNNER_LABEL:-local}" --argjson n "$admitted" \
    --argjson avail "$(awk '/^MemAvailable:/ { print int($2 / 1024) }' /proc/meminfo)" \
    '{it: "it21a", runner: $runner, admitted: $n, mem_available_mib_after: $avail}' >> "$IT/results.jsonl"
  for f in "${adm[@]}"; do kill_inst "$f"; done
  [ "$(sp --json ls --all | jq length)" = 0 ] || die "IT-21: instances left"
  daemon_flags
  gv_clean "IT-21"
  trap - EXIT
  log "IT-21: $n restores, the join, a zero-kick reset, $rb rollbacks, the refusals and admission passed; no sandbox left"
}
