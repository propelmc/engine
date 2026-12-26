# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# shellcheck disable=SC2154,SC2153 # run.sh sets `here` and SNAP
# IT-19a/b/c (remote paging), sourced by tests/it/run.sh: an S3-compatible store (objstore.py, SigV4)
# in its own network namespace behind `tc netem` 4 Gbit / 1.5 ms each way, the daemon pushing to,
# pulling from and paging in from it (`propel-engine serve --remote-url`).
#
#   run.sh it19a [N]   wake → Play on one volume, N rounds of three arms: local (the hibernate
#                      snapshot's chunks on disk), lazy (only in the store: paged in by Range GETs)
#                      and download-then-restore (`snapshots pull --chunks`, then the wake: a
#                      hibernate snapshot always restores from its local chunks). The dtr arm
#                      also times `snapshots warm` (the whole memory decompressed, what [H]'s
#                      download-then-restore did before a File-backend restore) between the pull
#                      and the wake, reported apart: the verdict's dtr time is pull + wake → Play,
#                      the strictest download-first time Propel has. Asserts whole-chunk paging
#                      (at most 1.5 loads per stored chunk), lazy fetching fewer bytes before
#                      login than the full chunk file, its chunks loaded ahead of the server
#                      with the list the snapshot was pushed with, uffd.disk / uffd.remote telemetry
#                      populated, and lazy's median at most 0.9 of dtr's (0.70 on the CI runners).
#   run.sh it19b       failures: a corrupt chunk after ready → crashed (remote_fetch_failed, its
#                      chunk named, fetched twice); on a volume → stopped, the next wake cold-boots
#                      the world; a store outage mid-session → the same, and one before a server is
#                      snapped (`--prep`) or put to sleep → that fails with it within 20 s, what was
#                      saved before still there; a server that is saved over a link of 100 Mbit, from a
#                      store that goes away for 5 s once its VM is gone → saved, with memory that it
#                      never asked for since its restore, on disk too, and pushed; a missing chunk
#                      file or index → refused before the fork (asleep, generation kept); the lease
#                      while an instance pages from the store, gone after; remote GC keeps leased and
#                      committed snapshots and removes expired and superseded ones.
#   run.sh it19c [N]   a store that isn't near: N lazy wakes each with 50 and with 120 ms added to every
#                      request, with 120 ms and no list of what the server asks for first, from 120 ms
#                      away (60 each way: a new connection takes several times that), and over a
#                      link of 100 Mbit, which 16 loads at once more than fill. None fails, from the
#                      far store no median is what one chunk after the other would take, and the list
#                      saves at least 15 in 100 of it. In the 120 ms arm it is the one that a pull
#                      brought: its snapshots are removed here and pulled again.

S3_NS=pit-s3
S3_HOST_IF=pits0
S3_NS_IF=pits1
# A /30 clear of Propel's slot ranges (172.16.x guests, 10.201.x slot links).
S3_HOST_IP=10.250.0.1
S3_IP=10.250.0.2
S3_PORT=9000
S3_URL=http://$S3_IP:$S3_PORT
S3_BUCKET=propel-it
S3_PREFIX=ci
S3_KEY=propel-it
S3_DIR=$IT/objstore
REMOTE_URL=$S3_URL/$S3_BUCKET/$S3_PREFIX
# Each direction: 1.5 ms, 4 Gbit (the paging measurements' shaped link).
S3_SHAPE=(delay 1.5ms rate 4gbit limit 100000)
OBJSTORE_CMD='[o]bjstore\.py --listen'

# `s3_shape NETEM…`: shapes both directions of the store's link.
s3_shape() {
  sudo tc qdisc replace dev "$S3_HOST_IF" root netem "$@"
  sudo ip netns exec "$S3_NS" tc qdisc replace dev "$S3_NS_IF" root netem "$@"
}

# Starts the store (idempotent): its netns, the shaped veth pair, the server with a fresh-once
# secret in $S3_DIR/secret.
objstore_up() {
  mkdir -p "$S3_DIR"
  [ -s "$S3_DIR/secret" ] || head -c 30 /dev/urandom | base64 | tr -d '/+=\n' > "$S3_DIR/secret"
  [ -e "/run/netns/$S3_NS" ] || sudo ip netns add "$S3_NS"
  ip link show "$S3_HOST_IF" > /dev/null 2>&1 \
    || sudo ip link add "$S3_HOST_IF" type veth peer name "$S3_NS_IF" netns "$S3_NS"
  sudo ip addr replace "$S3_HOST_IP/30" dev "$S3_HOST_IF"
  sudo ip link set "$S3_HOST_IF" up
  sudo ip -n "$S3_NS" link set lo up
  sudo ip -n "$S3_NS" addr replace "$S3_IP/30" dev "$S3_NS_IF"
  sudo ip -n "$S3_NS" link set "$S3_NS_IF" up
  s3_shape "${S3_SHAPE[@]}"
  if ! pgrep -f "$OBJSTORE_CMD" > /dev/null; then
    sudo ip netns exec "$S3_NS" setsid nohup python3 -I "$here/objstore.py" --listen "$S3_IP:$S3_PORT" \
      --root "$S3_DIR/data" --access-key "$S3_KEY" --secret-file "$S3_DIR/secret" > "$S3_DIR/serve.log" 2>&1 < /dev/null &
    for _ in $(seq 1 50); do grep -q serving "$S3_DIR/serve.log" 2> /dev/null && break; sleep 0.1; done
    grep -q serving "$S3_DIR/serve.log" || { cat "$S3_DIR/serve.log"; die "objstore didn't start"; }
  fi
  s3ctl reset > /dev/null
  log "objstore: $REMOTE_URL (SigV4), shaped ${S3_SHAPE[*]} each way; $(ping -c 5 -i 0.2 -q "$S3_IP" | tail -1)"
}

# Undoes `objstore_up` (the data under $S3_DIR stays for the diagnostics). Idempotent.
objstore_down() {
  if pgrep -f "$OBJSTORE_CMD" > /dev/null; then
    sudo pkill -f "$OBJSTORE_CMD" || true
    for _ in $(seq 1 50); do pgrep -f "$OBJSTORE_CMD" > /dev/null || break; sleep 0.1; done
    if pgrep -f "$OBJSTORE_CMD" > /dev/null; then sudo pkill -KILL -f "$OBJSTORE_CMD" || true; fi
  fi
  # The link first: deleting it removes both ends at once, while a deleted netns destroys its
  # veth later, so `ip link del` after it raced the kernel ("Cannot find device").
  if ip link show "$S3_HOST_IF" > /dev/null 2>&1; then
    sudo ip link del "$S3_HOST_IF" 2> /dev/null || ! ip link show "$S3_HOST_IF" > /dev/null 2>&1 \
      || die "objstore: can't delete $S3_HOST_IF"
  fi
  if [ -e "/run/netns/$S3_NS" ]; then sudo ip netns del "$S3_NS"; fi
}

# `s3ctl OP[?QUERY]`: a fault switch (objstore.py's /__ctl/); `s3get OP`: its state, log, listing.
s3ctl() { curl -fsS --max-time 10 -X POST "$S3_URL/__ctl/$1"; }
s3get() { curl -fsS --max-time 30 "$S3_URL/__ctl/$1"; }
# `s3ls REL`: the objects under <bucket>/<prefix>/REL, as [{"key", "size"}].
s3ls() { s3get "ls?prefix=$S3_BUCKET/$S3_PREFIX/$1"; }

# The daemon with the store: its URL, its credentials in the unit's environment.
remote_daemon() {
  DAEMON_ENV="PROPEL_REMOTE_ACCESS_KEY_ID=$S3_KEY PROPEL_REMOTE_SECRET_ACCESS_KEY=$(cat "$S3_DIR/secret")" \
    daemon_flags --remote-url "$REMOTE_URL" --remote-region us-east-1
  health | jq -e --arg s "$S3_URL/$S3_BUCKET" --arg p "$S3_PREFIX" \
    '.remote.store == $s and .remote.prefix == $p and .remote.signed == true and (.remote.host_id | startswith("h_"))' > /dev/null \
    || { health | jq .remote >&2; die "the daemon doesn't report the store"; }
  # A Firecracker daemon offers every feature, the remote tier among them.
  health | jq -e '.backend == "firecracker" and .features == ["blobs", "guest.renew_entropy", "instances.checkpoint",
    "instances.checkpoint_lean", "instances.clock_from", "instances.clock_offset", "instances.metadata", "instances.owner", "instances.plugins", "instances.reset_snapshot", "networks",
    "plugins.resolve", "snapshots.cool", "snapshots.fail_on_log", "snapshots.layers", "snapshots.prune_grace", "snapshots.remote", "snapshots.wait_capacity", "volumes"]' > /dev/null \
    || { health | jq .features >&2; die "Firecracker's Health.features"; }
}

snap_json() { sp --json snapshots inspect "$1"; }

# `push_wait ID`: waits (≤ 5 min) for snapshot ID's remote tier and for no background push left.
push_wait() {
  local _
  for _ in $(seq 1 600); do
    if snap_json "$1" | jq -e '.artifacts.mem.tiers.remote.state == "ready"' > /dev/null \
      && health | jq -e '.remote.pushes_pending == 0' > /dev/null; then
      return 0
    fi
    sleep 0.5
  done
  health | jq .remote >&2
  die "$1: no ready remote tier after 5 min"
}

# `drop_local ID`: `snapshots push ID --drop-local`: its memory only in the store now, its
# manifest there (uploaded last).
drop_local() {
  local id=$1
  sp --json snapshots push "$id" --drop-local > "$IT/push-$id.json" 2> "$IT/push-$id.err" \
    || { cat "$IT/push-$id.err" >&2; die "$id: push --drop-local failed"; }
  jq -e '.artifacts.mem.tiers.hot == null and .artifacts.mem.tiers.disk == null
    and .artifacts.mem.tiers.remote.state == "ready" and (.artifacts.mem.tiers.remote | has("public") | not)' "$IT/push-$id.json" > /dev/null \
    || { jq .artifacts.mem.tiers "$IT/push-$id.json" >&2; die "$id: its memory isn't remote-only"; }
  sudo test ! -e "/var/lib/propel/snapshots/$id/mem.chunks" || die "$id: mem.chunks is left after --drop-local"
  s3ls snapshots/ | jq -e --arg id "$id" '[.[].key | select(test("/" + $id + "/(manifest\\.json|vmstate|mem\\.index\\.json|mem\\.chunks)$"))] | length == 4' > /dev/null \
    || { s3ls snapshots/ >&2; die "$id: the store doesn't hold its manifest, vmstate, index and chunks"; }
}

# `remote_dir ID`: where the store keeps snapshot ID's objects on disk (its remote tier's key prefix).
remote_dir() {
  local k
  k=$(snap_json "$1" | jq -r '.artifacts.mem.tiers.remote.key_prefix // empty')
  [ -n "$k" ] || die "$1: no remote tier"
  echo "$S3_DIR/data/$S3_BUCKET/$k"
}

# `lease_gone ID`: waits (≤ 10 s) until no lease on snapshot ID is left in the store.
lease_gone() {
  local _
  for _ in $(seq 1 50); do
    [ "$(s3ls "leases/$1/" | jq length)" = 0 ] && return 0
    sleep 0.2
  done
  s3ls "leases/$1/" >&2
  die "$1: a lease outlived its instance"
}

# `lease_drop TAG ID`: once the store is back: the lease of an instance that ended while it was away couldn't
# be deleted. It lapses within the lease TTL (5 min), but what follows wants the snapshot judged on its own.
lease_drop() {
  if [ "$(s3ls "leases/$2/" | jq length)" != 0 ]; then
    log "$1: the lease on $2 outlived the outage (it lapses within 5 min); removing it"
    sudo rm -rf "$S3_DIR/data/$S3_BUCKET/$S3_PREFIX/leases/$2"
  fi
}

# `remote_quiet ID`: waits (≤ 120 s) until the guest of ID has asked the store for nothing for 3 s: what is
# still only there is what nobody but a dump asks for.
remote_quiet() {
  local n='' m same=0 _
  for _ in $(seq 1 120); do
    m=$(inst_json "$1" | jq .uffd.remote.requests)
    if [ "$m" = "$n" ]; then same=$((same + 1)); else same=0; fi
    [ "$same" -lt 3 ] || return 0
    n=$m
    sleep 1
  done
  die "$1 still asks the store for memory"
}

# `without_store TAG OUT_PREFIX CMD…`: the store goes away, and CMD, which saves a server after a garbage
# collection, must fail with remote_fetch_failed as soon as that is known, not once its patience with the guest
# ends (a minute and more). The VM goes with it.
without_store() {
  local tag=$1 out=$2 t0 took _
  shift 2
  s3ctl 'set?outage=reset' > /dev/null
  t0=$(mono_ms)
  refused_code "$tag" 10 remote_fetch_failed "$out" "$@"
  took=$(($(mono_ms) - t0))
  s3ctl 'set?outage=off' > /dev/null
  [ "$took" -le 20000 ] || die "$tag: it took $took ms to fail"
  # Before the pause the answer comes first, and the VM ends a moment later.
  for _ in $(seq 1 50); do
    [ "$(fc_n)" != 0 ] || break
    sleep 0.1
  done
  [ "$(fc_n)" = 0 ] || die "$tag: a VM outlived it"
  log "$tag: failed after $took ms; $(sudo journalctl -u propel.service -n 200 -o cat | grep -E 'refused|failed after the pause' | tail -n 1)"
}

# `await_play FILE SECS`: waits (polling every 20 ms) for mcjoin.py's Play in FILE.
await_play() {
  local c=$1 _
  for _ in $(seq 1 $(($2 * 50))); do
    grep -q '"event": "play"' "$c" 2> /dev/null && return 0
    if grep -qE '"event": "(error|kicked)"' "$c" 2> /dev/null; then
      cat "$c" "$c.err" >&2
      die "the protocol client failed"
    fi
    sleep 0.02
  done
  cat "$c" "$c.err" >&2
  die "the protocol client didn't reach Play in $2 s"
}

# `tele_wait ID TIER OUT`: the instance's object into OUT once its `uffd.TIER` counters have their
# login cut (refreshed every second while it runs).
tele_wait() {
  local id=$1 tier=$2 out=$3 _
  for _ in $(seq 1 100); do
    inst_json "$id" > "$out" && jq -e --arg t "$tier" '.uffd[$t].bytes_before_login != null' "$out" > /dev/null && return 0
    sleep 0.2
  done
  jq .uffd "$out" >&2
  die "$id: uffd.$tier never got its bytes_before_login"
}

# `tele_ok TAG FILE TIER`: the chunk tier's telemetry is populated and consistent.
tele_ok() {
  jq -e --arg t "$3" '.uffd[$t] | . != null and .bytes_total > 0 and .requests > 0 and .bytes_before_login != null
    and .bytes_before_login > 0 and .bytes_before_login <= .bytes_total and .fault_wait_ms_p50 != null
    and .fault_wait_ms_p99 != null and .retries >= 0 and .chunk_failures >= 0 and .stalls_over_100ms >= 0
    and (.prefetch | has("chunks") and has("useful") and has("wasted"))' "$2" > /dev/null \
    || { jq .uffd "$2" >&2; die "$1: uffd.$3 isn't populated"; }
}

# `state_within ID STATE SECS`: waits until instance ID is listed in STATE.
state_within() {
  local _
  for _ in $(seq 1 $(($3 * 5))); do
    inst_json "$1" 2> /dev/null | jq -e --arg s "$2" '.state == $s' > /dev/null && return 0
    sleep 0.2
  done
  inst_json "$1" >&2 || true
  die "$1: not $2 within $3 s"
}

# `fault_more ID`: in the background, makes the guest touch memory it hasn't since the restore:
# a heap walk (a full GC over the whole old generation), every cached small file, and a join.
# Their pids go to FAULT_PIDS: `fault_done` waits for them alone (a bare `wait` would also wait
# for the object store, a child of this shell too).
FAULT_PIDS=()
fault_more() {
  local id=$1 f=$2
  (
    timeout 60 sudo "$P" exec "$id" "spark heapsummary" --timeout 50s > /dev/null 2>&1 || true
    timeout 60 sudo "$P" exec "$id" --shell -- sh -c 'find / -xdev -type f -size -8M -exec cat {} + > /dev/null 2>&1; true' > /dev/null 2>&1 || true
  ) &
  FAULT_PIDS+=("$!")
  ( timeout 60 python3 -I "$here/mcjoin.py" --addr "$(game_host "$f")" --name Faulter --stop "$IT/never" --no-transfer > /dev/null 2>&1 || true ) &
  FAULT_PIDS+=("$!")
}

fault_done() {
  [ "${#FAULT_PIDS[@]}" = 0 ] || wait "${FAULT_PIDS[@]}" || true
  FAULT_PIDS=()
}

# `refused_wake TAG ID`: `propel-engine wake ID` must fail with remote_fetch_failed (exit 10).
refused_wake() {
  local rc=0 out
  out=$(sudo "$P" --json wake "$2" 2>&1 > /dev/null) || rc=$?
  if [ "$rc" != 10 ] || ! jq -e '.error.code == "remote_fetch_failed"' <<< "$out" > /dev/null; then
    echo "$out" >&2
    die "$1: wake exited $rc, not remote_fetch_failed (10)"
  fi
  echo "$out"
}

# `it19_down VOLUME…`: an IT's end (or failure): its instances killed, its volumes removed.
it19_down() {
  local v
  sp kill --all > /dev/null 2>&1 || true
  for v in "$@"; do sp volumes rm --force "$v" > /dev/null 2>&1 || true; done
  s3ctl reset > /dev/null 2>&1 || true
}

# Median of the numbers in FILE (one per line).
median() { sort -g "$1" | awk '{a[NR]=$1} END { if (NR == 0) print "null"; else print (NR % 2) ? a[(NR + 1) / 2] : (a[NR / 2] + a[NR / 2 + 1]) / 2 }'; }

cmd_it19a() {
  local n=${1:-${IT19_RUNS:-10}} vol=it19a-world f id h snap i arm w c s t0 wk pl wm wall cb tier slp stored loads
  local host=''
  # shellcheck disable=SC2034 # client() and stop_clients() use it
  local -a pids=()
  objstore_up
  remote_daemon
  trap 'it19_down it19a-world' EXIT
  for arm in local lazy dtr dtr-warm; do : > "$IT/it19a-$arm.ms"; done
  f=$IT/it19a-0.json
  spawn_into "$f" "$SNAP" --volume "$vol" --name it19a || die "IT-19a: spawn --volume failed"
  id=$(id_of "$f")
  cold_booted "$f" || { jq . "$f" >&2; die "IT-19a: a new volume didn't cold-boot"; }
  marker "$id" a0
  for i in $(seq 1 "$n"); do
    for arm in local lazy dtr; do
      h=$IT/it19a-h-$arm-$i.json
      case $arm in
        local) hibernate_into "$h" "$id" ;;
        lazy)
          # The hibernate's own background push, then the local tiers dropped.
          hibernate_into "$h" "$id" --push
          push_wait "$(jq -r .snapshot "$h")"
          drop_local "$(jq -r .snapshot "$h")"
          ;;
        dtr)
          hibernate_into "$h" "$id"
          drop_local "$(jq -r .snapshot "$h")"
          ;;
      esac
      snap=$(jq -r .snapshot "$h")
      cb=$(snap_json "$snap" | jq '.artifacts.mem.tiers.disk.bytes // .artifacts.mem.tiers.remote.bytes')
      stored=$(sudo jq '.pages | length' "/var/lib/propel/snapshots/$snap/mem.index.json")
      w=$IT/it19a-w-$arm-$i.json
      c=$IT/it19a-c-$arm-$i.client
      s3ctl reset > /dev/null
      t0=$(mono_ms)
      pl=0
      wm=0
      if [ "$arm" = dtr ]; then
        sp --json snapshots pull "$snap" --chunks > "$IT/it19a-pull-$i.json" 2> "$IT/it19a-pull-$i.err" \
          || { cat "$IT/it19a-pull-$i.err" >&2; die "IT-19a #$i: pull --chunks failed"; }
        pl=$(($(mono_ms) - t0))
        jq -e '.artifacts.mem.tiers.disk.state == "ready" and .artifacts.mem.tiers.remote.state == "ready"' "$IT/it19a-pull-$i.json" > /dev/null \
          || die "IT-19a #$i: the pull didn't make a ready disk tier"
        # The whole memory decompressed, as [H]'s download-then-restore did before restoring:
        # timed apart (a wake never restores from it) and kept off this arm's clock. Its hot file
        # lives until the next hibernate supersedes this snapshot (removed with it): one at a time.
        wm=$(mono_ms)
        sp --json snapshots warm "$snap" > "$IT/it19a-warm-$i.json" 2> "$IT/it19a-warm-$i.err" \
          || { cat "$IT/it19a-warm-$i.err" >&2; die "IT-19a #$i: snapshots warm failed"; }
        wm=$(($(mono_ms) - wm))
        t0=$((t0 + wm))
        echo "$((pl + wm))" >> "$IT/it19a-dtr-warm.ms"
      fi
      wake_into "$w" "$id"
      wk=$(($(mono_ms) - t0 - pl))
      restored "$w" || { jq . "$w" >&2; die "IT-19a $arm #$i: the wake didn't restore $snap"; }
      # shellcheck disable=SC2034 # client() connects to it
      host=$(game_host "$w")
      client "Joiner$i" "$c" --no-transfer
      await_play "$c" 120
      wall=$(($(mono_ms) - t0))
      tier=disk
      [ "$arm" = lazy ] && tier=remote
      s=$w.stats
      tele_wait "$id" "$tier" "$s"
      tele_ok "IT-19a $arm #$i" "$s" "$tier"
      if [ "$arm" = lazy ]; then
        jq -e '.uffd.disk == null' "$s" > /dev/null || die "IT-19a lazy #$i: paged from a local disk tier"
        jq -e --argjson cb "$cb" '.uffd.remote.bytes_before_login < $cb' "$s" > /dev/null \
          || die "IT-19a lazy #$i: fetched all ${cb} chunk bytes before login (not lazy)"
        jq -e '.uffd.remote.prefetch.chunks > 0' "$s" > /dev/null || die "IT-19a lazy #$i: nothing was loaded ahead"
        s3ls snapshots/ | jq -e --arg id "$snap" 'any(.[]; .key | endswith("/" + $id + "/mem.first.json"))' > /dev/null \
          || die "IT-19a lazy #$i: the push left mem.first.json out"
      else
        jq -e '.uffd.remote == null' "$s" > /dev/null || die "IT-19a $arm #$i: paged from the store"
      fi
      # Whole-chunk faults load each chunk about once (64 KiB ones loaded each ~10 times).
      loads=$(jq --arg t "$tier" '.uffd[$t].requests' "$s")
      [ "$((loads * 2))" -le "$((stored * 3))" ] \
        || die "IT-19a $arm #$i: $loads chunk loads for $stored stored chunks (over 1.5 per chunk)"
      stop_clients "$c"
      slp=$(since "$c" '.stage == "slp"' '.event == "play"')
      echo "$wall" >> "$IT/it19a-$arm.ms"
      record "$s" it19a "{arm: \"$arm\", round: $i, wall_ms: $wall, wake_ms: $wk, pull_ms: $pl, warm_ms: $wm, slp_to_play_ms: $slp,
        chunks_bytes: $cb, stored_chunks: $stored, chunk_loads: $loads, store: $(s3get state | jq -c '{requests, bytes_sent}')}"
      log "IT-19a $arm #$i: wake → Play ${wall} ms (pull ${pl}, wake ${wk}, SLP → Play ${slp} ms; warm ${wm} ms apart); $loads loads of $stored stored chunks; uffd.$tier $(jq -c --arg t "$tier" '.uffd[$t] | {bytes_before_login, bytes_total, requests, retries, fault_wait_ms_p50, fault_wait_ms_p99}' "$s") of ${cb} chunk bytes"
    done
  done
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null
  trap - EXIT
  local ml mz md mw
  ml=$(median "$IT/it19a-local.ms")
  mz=$(median "$IT/it19a-lazy.ms")
  md=$(median "$IT/it19a-dtr.ms")
  mw=$(median "$IT/it19a-dtr-warm.ms")
  jq -nc --argjson l "$ml" --argjson z "$mz" --argjson d "$md" --argjson w "$mw" --arg runner "${RUNNER_LABEL:-local}" \
    '{it: "it19a-verdict", runner: $runner, local_median_ms: $l, lazy_median_ms: $z, download_then_restore_median_ms: $d,
      pull_and_warm_median_ms: $w, lazy_beats_dtr: ($z < $d)}' \
    | tee "$IT/it19a.json" >> "$IT/results.jsonl"
  for arm in local lazy dtr; do log "IT-19a $arm wake → Play ms $(stats < "$IT/it19a-$arm.ms")"; done
  log "IT-19a dtr pull + warm, before any restore, ms $(stats < "$IT/it19a-dtr-warm.ms")"
  log "IT-19a verdict: local=${ml} ms, lazy=${mz} ms, dtr=${md} ms (pull+warm=${mw} ms), lazy_beats_dtr=$(jq -r .lazy_beats_dtr "$IT/it19a.json")"
  # One chunk after the other (~480 of them, ~7 ms each) lost to a single-stream bulk pull (~0.9 s) and
  # a local wake: 5480 ms against 1745. Loaded ahead, by several threads: 1215.
  jq -e '.lazy_median_ms <= 0.9 * .download_then_restore_median_ms' "$IT/it19a.json" > /dev/null \
    || die "IT-19a: a lazy wake (median ${mz} ms) isn't clearly faster than download-then-restore (${md} ms)"
}

cmd_it19b() {
  local vol=it19b-world sid hid f e id h s1 s2 s3 s4 w out idx off chunk gen fake mpath fdir r pr what sum pid t0
  objstore_up
  remote_daemon
  trap 'it19_down it19b-world' EXIT
  hid=$(health | jq -r .remote.host_id)
  sid=$(snap_json "$SNAP" | jq -r .id)
  # For (7), a snapshot whose server has random bytes in its memory.
  f=$IT/it19b-snapped.json
  h=$IT/it19b-snap.json
  spawn_into "$f" "$SNAP" || die "IT-19b (7): spawn"
  sum=$(noise "$(id_of "$f")" 64)
  sp --json snap "$(id_of "$f")" > "$h" || die "IT-19b (7): snap"
  sp kill "$(jq -r .instance.id "$h")" > /dev/null
  s1=$(jq -r .snapshot.id "$h")
  disk_ready "$s1"
  drop_local "$s1"
  # The IT snapshot's memory only in the store: its spawns page it in lazily.
  drop_local "$sid"

  # (5) A lazy instance leases its snapshot while it lives.
  f=$IT/it19b-lease.json
  spawn_into "$f" "$SNAP" || die "IT-19b: a lazy spawn failed"
  jq -e '.state == "ready" and .memory_backing == "uffd-4k"' "$f" > /dev/null || { jq . "$f" >&2; die "IT-19b: the lazy spawn isn't a uffd restore"; }
  # It is counted with all that it loads, also what is still on its way.
  sudo jq -e --argjson loads "$(snap_json "$SNAP" | jq .artifacts.mem.nonzero_bytes)" \
    '$loads > 0 and .resource == "server" and .loads == $loads' "$INSTANCES/$(id_of "$f")/reserved.json" > /dev/null \
    || { sudo cat "$INSTANCES/$(id_of "$f")/reserved.json" >&2; die "IT-19b: the lazy spawn isn't counted with what it loads"; }
  s3ls "leases/$sid/" | jq -e --arg k "$S3_BUCKET/$S3_PREFIX/leases/$sid/$hid" 'map(.key) == [$k]' > /dev/null \
    || { s3ls leases/ >&2; die "IT-19b: no lease $sid/$hid while the instance lives"; }
  health | jq -e '.remote.leases == 1' > /dev/null || die "IT-19b: health doesn't count the lease"
  "$P" --json ping "$(game_host "$f")" > /dev/null || die "IT-19b: SLP on the lazy instance"
  kill_inst "$f"
  lease_gone "$sid"
  health | jq -e '.remote.leases == 0' > /dev/null || die "IT-19b: health still counts a lease"
  log "IT-19b (5): lease leases/$sid/$hid while the lazy instance lived, removed with it"

  # (7) A server is snapped whose memory is still partly in the store. The dump leaves out what it never asked
  # for, and that comes once its VM is gone. There is no way back then, so neither a slow link nor a store that
  # goes away for a while may end it. And it is all there: the successor has what its parent never touched.
  spawn_into "$f" "$s1" || die "IT-19b (7): a lazy spawn of a snapped server failed"
  jq -e '.memory_backing == "uffd-4k"' "$f" > /dev/null || { jq . "$f" >&2; die "IT-19b (7): the lazy spawn isn't a uffd restore"; }
  id=$(id_of "$f")
  remote_quiet "$id"
  s3_shape delay 1.5ms rate 100mbit limit 100000
  t0=$(mono_ms)
  sp --json snap "$id" > "$h" 2> "$h.err" &
  pid=$!
  for _ in $(seq 1 300); do
    [ "$(fc_n)" != 0 ] || break
    sleep 0.1
  done
  s3ctl 'set?outage=reset' > /dev/null
  sleep 5
  kill -0 "$pid" 2> /dev/null || { cat "$h.err" >&2; die "IT-19b (7) snap: over without the store, which has some of its memory"; }
  s3ctl 'set?outage=off' > /dev/null
  wait "$pid" || { cat "$h.err" >&2; die "IT-19b (7) snap: failed, and its server is lost"; }
  s3_shape "${S3_SHAPE[@]}"
  id=$(jq -r .instance.id "$h")
  [ "$(noise_sum "$id")" = "$sum" ] || die "IT-19b (7) snap: the successor lost memory that its parent never asked for"
  log "IT-19b (7) snap: made in $(($(mono_ms) - t0)) ms over 100 Mbit, without the store for 5 s of it"
  sp kill "$id" > /dev/null
  # It is kept like any other, though its parent is only in the store: it gets a disk tier, starts from that
  # once its memory is gone, as after a reboot, and can be pushed.
  s2=$(jq -r .snapshot.id "$h")
  disk_ready "$s2"
  sudo rm -f "$(snap_json "$s2" | jq -r .artifacts.mem.tiers.hot.path)"
  spawn_into "$f" "$s2" || die "IT-19b (7) snap: it doesn't start without its hot tier"
  jq -e '.timings_ms.warm > 0' "$f" > /dev/null || { jq . "$f" >&2; die "IT-19b (7) snap: it didn't start from its disk tier"; }
  [ "$(noise_sum "$(id_of "$f")")" = "$sum" ] || die "IT-19b (7) snap: its disk tier isn't what was saved"
  kill_inst "$f"
  drop_local "$s2"
  log "IT-19b (7) snap: started from its disk tier, and pushed"
  sp snapshots rm --force "$s2" > /dev/null
  sp snapshots rm --force "$s1" > /dev/null

  # The store goes away before the garbage collection of `--prep`, which asks for much of it. The snapshot that
  # the server runs from is as good as before: (1) spawns from it.
  spawn_into "$f" "$SNAP" || die "IT-19b (7): a lazy spawn failed"
  id=$(id_of "$f")
  remote_quiet "$id"
  without_store "IT-19b (7) snap --prep" "$IT/it19b-snap" sudo "$P" --json snap --prep "$id"
  # `failed` if the dump missed a chunk. Before the pause it is a ready server that lost its memory: `crashed`,
  # listed a moment after the answer.
  for _ in $(seq 1 50); do
    inst_json "$id" | jq -e '(.state == "failed" or .state == "crashed") and .error.code == "remote_fetch_failed"' > /dev/null && break
    sleep 0.1
  done
  inst_json "$id" | jq -e '(.state == "failed" or .state == "crashed") and .error.code == "remote_fetch_failed"' > /dev/null \
    || { inst_json "$id" >&2; die "IT-19b (7) snap --prep: the snapped instance isn't listed with its error"; }

  # (1) Every chunk corrupt after ready: the first fault's frame is fetched twice (the retry from
  # the origin), then the instance crashes with remote_fetch_failed naming that chunk.
  f=$IT/it19b-corrupt.json
  spawn_into "$f" "$SNAP" || die "IT-19b: the second lazy spawn failed"
  id=$(id_of "$f")
  idx=$(remote_dir "$sid")/mem.index.json
  s3ctl reset > /dev/null
  s3ctl "set?corrupt=$sid/mem.chunks" > /dev/null
  fault_more "$id" "$f"
  state_within "$id" crashed 90
  s3ctl "set?corrupt=" > /dev/null
  inst_json "$id" > "$IT/it19b-crashed.json"
  fault_done
  jq -e '.error.code == "remote_fetch_failed" and (.error.details.chunk | type == "number")' "$IT/it19b-crashed.json" > /dev/null \
    || { jq .error "$IT/it19b-crashed.json" >&2; die "IT-19b: the crash isn't remote_fetch_failed with its chunk"; }
  chunk=$(jq .error.details.chunk "$IT/it19b-crashed.json")
  off=$(sudo jq --argjson c "$chunk" '[.pages[] | select(.idx == $c)][0].off // empty' "$idx")
  [ -n "$off" ] || die "IT-19b: the error names chunk $chunk, which the index doesn't have"
  s3get log > "$IT/it19b-corrupt-log.json"
  # The store flips a corrupt GET's first byte: the failed chunk starts the ranges it was in.
  jq -e --arg r "bytes=$off-" '[.[] | select(.corrupted and (.range | startswith($r)))] | length >= 2' "$IT/it19b-corrupt-log.json" > /dev/null \
    || { jq -c '.[] | select(.corrupted)' "$IT/it19b-corrupt-log.json" | head -20 >&2; die "IT-19b: chunk $chunk (at $off) wasn't fetched again after a corrupt frame"; }
  [ "$(fc_n)" = 0 ] || die "IT-19b: a VM outlived the crash"
  lease_gone "$sid"
  s3ctl reset > /dev/null
  log "IT-19b (1): chunk $chunk (@ $off) corrupt on $(jq --arg r "bytes=$off-" '[.[] | select((.range // "") | startswith($r))] | length' "$IT/it19b-corrupt-log.json") fetches → crashed: $(jq -r .error.message "$IT/it19b-crashed.json")"

  # (2) On a volume: a corrupt chunk while waking → stopped; the next wake cold-boots the world.
  f=$IT/it19b-0.json
  spawn_into "$f" "$SNAP" --volume "$vol" --name it19b || die "IT-19b: spawn --volume failed"
  id=$(id_of "$f")
  cold_booted "$f" || die "IT-19b: a new volume didn't cold-boot"
  marker "$id" b1
  h=$IT/it19b-h1.json
  hibernate_into "$h" "$id" --push
  s1=$(jq -r .snapshot "$h")
  push_wait "$s1"
  drop_local "$s1"
  gen=$(vol_json "$vol" | jq .generation)
  s3ctl "set?corrupt=$s1/mem.chunks" > /dev/null
  out=$(refused_wake "IT-19b (2)" "$id")
  state_within "$id" stopped 30
  inst_json "$id" | jq -e '.error.code == "remote_fetch_failed"' > /dev/null || die "IT-19b (2): stopped without remote_fetch_failed"
  # The generation moved on at the wake: that snapshot is never restored again.
  vol_json "$vol" | jq -e --argjson g $((gen + 1)) '.generation == $g and .lease == null' > /dev/null || die "IT-19b (2): the volume isn't free at generation $((gen + 1))"
  [ "$(fc_n)" = 0 ] || die "IT-19b (2): a VM outlived the failed wake"
  s3ctl reset > /dev/null
  w=$IT/it19b-w2.json
  wake_into "$w" "$id"
  woke_cold "$w" || { jq . "$w" >&2; die "IT-19b (2): the next wake didn't cold-boot"; }
  [ "$(markers "$id")" = b1 ] || die "IT-19b (2): markers after the cold boot: $(markers "$id")"
  log "IT-19b (2): corrupt chunk on wake → stopped ($(jq -r .error.message <<< "$out")); next wake cold-booted, the world intact"

  # (3) The store goes away mid-session, after writes: stopped; the next wake cold-boots them.
  marker "$id" b2
  h=$IT/it19b-h2.json
  hibernate_into "$h" "$id" --push
  s2=$(jq -r .snapshot "$h")
  push_wait "$s2"
  drop_local "$s2"
  w=$IT/it19b-w3.json
  wake_into "$w" "$id"
  restored "$w" || { jq . "$w" >&2; die "IT-19b (3): the wake didn't page in $s2"; }
  for _ in $(seq 1 25); do inst_json "$id" | jq -e '.uffd.remote.requests > 0' > /dev/null && break; sleep 0.2; done
  inst_json "$id" | jq -e '.uffd.remote.requests > 0' > /dev/null || die "IT-19b (3): the wake didn't page from the store"
  s3ls "leases/$s2/" | jq -e 'length == 1' > /dev/null || die "IT-19b (3): no lease on $s2 while awake"
  sp exec "$id" --shell -- sh -c 'echo b3 >> /srv/server/propel-it-marker.txt; sync' > /dev/null || die "IT-19b (3): marker b3"
  s3ctl "set?outage=reset" > /dev/null
  fault_more "$id" "$w"
  state_within "$id" stopped 90
  fault_done
  inst_json "$id" > "$IT/it19b-outage.json"
  jq -e '.error.code == "remote_fetch_failed"' "$IT/it19b-outage.json" > /dev/null \
    || { jq .error "$IT/it19b-outage.json" >&2; die "IT-19b (3): stopped without remote_fetch_failed"; }
  s3ctl "set?outage=off" > /dev/null
  lease_drop "IT-19b (3)" "$s2"
  w=$IT/it19b-w4.json
  wake_into "$w" "$id"
  woke_cold "$w" || { jq . "$w" >&2; die "IT-19b (3): the wake after the outage didn't cold-boot"; }
  [ "$(markers "$id")" = "b1 b2 b3" ] || die "IT-19b (3): markers after the cold boot: $(markers "$id")"
  log "IT-19b (3): outage mid-session → stopped ($(jq -r .error.message "$IT/it19b-outage.json")); cold boot kept b1 b2 b3"

  # (4) A fetch that fails before the fork: refused, nothing started, still asleep, the
  # generation kept — the chunk file missing, then the index.
  marker "$id" b4
  h=$IT/it19b-h3.json
  hibernate_into "$h" "$id" --push
  s3=$(jq -r .snapshot "$h")
  push_wait "$s3"
  drop_local "$s3"
  gen=$(vol_json "$vol" | jq .generation)
  for what in mem.chunks mem.index.json; do
    s3ctl "set?missing=$s3/$what" > /dev/null
    [ "$what" = mem.chunks ] || sudo rm -f "/var/lib/propel/snapshots/$s3/mem.index.json"
    refused_wake "IT-19b (4) $what" "$id" > "$IT/it19b-prefork-$what.err"
    inst_json "$id" | jq -e '.state == "asleep"' > /dev/null || die "IT-19b (4) $what: not asleep after a refused wake"
    vol_json "$vol" | jq -e --argjson g "$gen" '.generation == $g and .lease == null' > /dev/null \
      || die "IT-19b (4) $what: the refused wake moved the generation past $gen"
    [ "$(fc_n)" = 0 ] || die "IT-19b (4) $what: a VM started"
  done
  s3ctl "set?missing=" > /dev/null
  w=$IT/it19b-w5.json
  wake_into "$w" "$id"
  restored "$w" || { jq . "$w" >&2; die "IT-19b (4): the wake once the store answers didn't restore $s3"; }
  sudo test -s "/var/lib/propel/snapshots/$s3/mem.index.json" || die "IT-19b (4): the index wasn't fetched again"
  [ "$(markers "$id")" = "b1 b2 b3 b4" ] || die "IT-19b (4): markers after the restore: $(markers "$id")"
  log "IT-19b (4): a missing chunk file or index → refused before the fork, asleep at generation $gen; restored once back"

  # (7) The same while a server is put to sleep: stopped, with all that its volume has. Its last snapshot
  # isn't restored again, as after any wake, but stays until there is a new one.
  sp exec "$id" --shell -- sh -c 'echo b5 >> /srv/server/propel-it-marker.txt; sync' > /dev/null || die "IT-19b (7): marker b5"
  remote_quiet "$id"
  without_store "IT-19b (7) hibernate" "$IT/it19b-hibernate" sudo "$P" --json hibernate "$id"
  state_within "$id" stopped 10
  inst_json "$id" | jq -e '.error.code == "remote_fetch_failed"' > /dev/null || die "IT-19b (7): stopped without remote_fetch_failed"
  s3ls snapshots/ | jq -e --arg id "$s3" 'any(.[].key; contains("/" + $id + "/"))' > /dev/null || die "IT-19b (7): $s3 is gone"
  lease_drop "IT-19b (7)" "$s3"
  w=$IT/it19b-w6.json
  wake_into "$w" "$id"
  woke_cold "$w" || { jq . "$w" >&2; die "IT-19b (7): the wake after the failed hibernate didn't cold-boot"; }
  [ "$(markers "$id")" = "b1 b2 b3 b4 b5" ] || die "IT-19b (7): markers after the cold boot: $(markers "$id")"

  # (6) Remote GC: a leased snapshot and a committed one stay; expired and superseded ones go.
  h=$IT/it19b-h4.json
  hibernate_into "$h" "$id" --push
  s4=$(jq -r .snapshot "$h")
  push_wait "$s4"
  lease_gone "$s3"
  e=$IT/it19b-gc.json
  spawn_into "$e" "$SNAP" || die "IT-19b (6): a lazy spawn failed"
  fake=snp_00000000000000000000EXP1RD
  # An expired snapshot in the store: the IT snapshot's manifest under another id, beside it (the
  # fingerprint hash leaves the id and the expiry out).
  mpath=$(remote_dir "$sid")/manifest.json
  fdir=$(dirname "$(dirname "$mpath")")/$fake
  sudo mkdir -p "$fdir"
  sudo jq --arg f "$fake" '.id = $f | .created_at = "2000-12-31T00:00:00Z" | .expires_at = "2001-01-01T00:00:00Z"
    | if .artifacts.mem.tiers.remote then .artifacts.mem.tiers.remote.key_prefix |= sub("/[^/]+$"; "/" + $f) else . end' "$mpath" \
    | sudo tee "$fdir/manifest.json" > /dev/null
  printf vmstate | sudo tee "$fdir/vmstate" > /dev/null
  for pr in dry real; do
    r=$IT/it19b-prune-$pr.json
    if [ "$pr" = dry ]; then sp --json snapshots prune --remote --dry-run > "$r"; else sp --json snapshots prune --remote > "$r"; fi
    jq -e --arg sid "$sid" --arg s4 "$s4" --arg fake "$fake" --arg s1 "$s1" --arg s2 "$s2" --arg s3 "$s3" '
      def reason($id; $l): (.[$l][] | select(.id == $id) | .reason) // null;
      reason($sid; "kept") == "leased" and reason($s4; "kept") == "committed" and reason($fake; "removed") == "expired"
      and reason($s1; "removed") == "superseded" and reason($s2; "removed") == "superseded" and reason($s3; "removed") == "superseded"
      and .freed_bytes > 0' "$r" > /dev/null || { jq . "$r" >&2; die "IT-19b (6): prune --remote ($pr) judged wrongly"; }
  done
  jq -e '.dry_run == true' "$IT/it19b-prune-dry.json" > /dev/null || die "IT-19b (6): the dry run isn't one"
  s3ls snapshots/ > "$IT/it19b-after-gc.json"
  jq -e --arg sid "$sid" --arg s4 "$s4" --arg fake "$fake" --arg s1 "$s1" --arg s2 "$s2" --arg s3 "$s3" '
    def has_id($id): any(.[].key; contains("/" + $id + "/"));
    has_id($sid) and has_id($s4) and (has_id($fake) | not) and (has_id($s1) | not) and (has_id($s2) | not) and (has_id($s3) | not)' \
    "$IT/it19b-after-gc.json" > /dev/null || { jq -r '.[].key' "$IT/it19b-after-gc.json" >&2; die "IT-19b (6): the store after prune --remote"; }
  log "IT-19b (6): prune --remote kept $sid (leased) and $s4 (committed), removed $fake (expired) and $s1 $s2 $s3 (superseded), $(jq .freed_bytes "$IT/it19b-prune-real.json") bytes"
  kill_inst "$e"
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null
  trap - EXIT
  jq -nc --arg runner "${RUNNER_LABEL:-local}" --argjson chunk "$chunk" --slurpfile c "$IT/it19b-crashed.json" --slurpfile g "$IT/it19b-prune-real.json" \
    '{it: "it19b", runner: $runner, corrupt_chunk: $chunk, crash_error: $c[0].error.message, gc_removed: ($g[0].removed | map({id, reason})), gc_kept: ($g[0].kept | map({id, reason}))}' \
    >> "$IT/results.jsonl"
  # The crashed instance stays listed (`ls --all`) until the daemon restarts; the job's next
  # step (`leftovers`) wants none. A restart without the store also deletes nothing: no lease is held.
  DAEMON_ENV='' daemon_flags
  objstore_down
}

cmd_it19c() {
  local n=${1:-3} vol=it19c-world f id h w c s i arm snap t0 wall
  # The medians may take this long (ms): about twice what they do. With one chunk after the other it is
  # 27 s and more from a far store. Over the slow link the server has to live, no more: 200 MB take 16 s.
  local -A most=([50ms]=8000 [120ms]=13000 [120ms-unknown]=18000 [120ms-away]=32000 [100mbit]=60000)
  local host=''
  # shellcheck disable=SC2034 # client() and stop_clients() use it
  local -a pids=()
  objstore_up
  remote_daemon
  trap 'it19_down it19c-world' EXIT
  f=$IT/it19c-0.json
  spawn_into "$f" "$SNAP" --volume "$vol" --name it19c || die "IT-19c: spawn --volume failed"
  id=$(id_of "$f")
  # A wake to learn from first, so that the others have a list, and a player: the first one that ever joins
  # a server waits for seconds.
  hibernate_into "$IT/it19c-h-0.json" "$id"
  wake_into "$IT/it19c-w-0.json" "$id"
  # shellcheck disable=SC2034 # client() connects to it
  host=$(game_host "$IT/it19c-w-0.json")
  client Far0 "$IT/it19c-c-0.client" --no-transfer
  await_play "$IT/it19c-c-0.client" 120
  stop_clients "$IT/it19c-c-0.client"
  for arm in 50ms 120ms 120ms-unknown 120ms-away 100mbit; do
    : > "$IT/it19c-$arm.ms"
    for i in $(seq 1 "$n"); do
      h=$IT/it19c-h-$arm-$i.json
      w=$IT/it19c-w-$arm-$i.json
      c=$IT/it19c-c-$arm-$i.client
      s=$w.stats
      hibernate_into "$h" "$id"
      snap=$(jq -r .snapshot "$h")
      drop_local "$snap"
      if [ "$arm" = 120ms ]; then
        # As on another host: with what a pull brings, the list too.
        sudo rm -r "/var/lib/propel/snapshots/$snap"
        sp --json snapshots pull "$snap" > "$IT/it19c-pull-$i.json" 2> "$IT/it19c-pull-$i.err" \
          || { cat "$IT/it19c-pull-$i.err" >&2; die "IT-19c $arm #$i: the pull failed"; }
        sudo test -s "/var/lib/propel/snapshots/$snap/mem.first.json" || die "IT-19c $arm #$i: the pull left mem.first.json out"
      fi
      case $arm in
        50ms) s3ctl 'set?delay=50' > /dev/null ;;
        120ms) s3ctl 'set?delay=120' > /dev/null ;;
        120ms-unknown)
          s3ctl 'set?delay=120' > /dev/null
          sudo rm "/var/lib/propel/snapshots/$snap/mem.first.json"
          ;;
        120ms-away) s3_shape delay 60ms rate 4gbit limit 100000 ;;
        100mbit) s3_shape delay 1.5ms rate 100mbit limit 100000 ;;
      esac
      t0=$(mono_ms)
      wake_into "$w" "$id"
      restored "$w" || { jq . "$w" >&2; die "IT-19c $arm #$i: the wake didn't restore $snap"; }
      # shellcheck disable=SC2034 # client() connects to it
      host=$(game_host "$w")
      client "Far$i" "$c" --no-transfer
      await_play "$c" 120
      wall=$(($(mono_ms) - t0))
      s3ctl reset > /dev/null
      s3_shape "${S3_SHAPE[@]}"
      tele_wait "$id" remote "$s"
      stop_clients "$c"
      echo "$wall" >> "$IT/it19c-$arm.ms"
      record "$s" it19c "{arm: \"$arm\", round: $i, wall_ms: $wall}"
      log "IT-19c $arm #$i: wake → Play ${wall} ms; $(jq -c '.uffd | {demand_faults, remote}' "$s")"
    done
  done
  # Put to sleep that far away, right after a wake: the dump asks the store for all that the server didn't.
  hibernate_into "$IT/it19c-h-near.json" "$id"
  drop_local "$(jq -r .snapshot "$IT/it19c-h-near.json")"
  s3_shape delay 60ms rate 4gbit limit 100000
  wake_into "$IT/it19c-w-far.json" "$id"
  hibernate_into "$IT/it19c-h-far.json" "$id"
  s3_shape "${S3_SHAPE[@]}"
  log "IT-19c: put to sleep 120 ms away: $(jq -c .timings_ms "$IT/it19c-h-far.json")"
  sp kill "$id" > /dev/null
  sp volumes rm "$vol" > /dev/null
  trap - EXIT
  for arm in 50ms 120ms 120ms-unknown 120ms-away 100mbit; do log "IT-19c $arm wake → Play ms $(stats < "$IT/it19c-$arm.ms")"; done
  for arm in "${!most[@]}"; do
    wall=$(median "$IT/it19c-$arm.ms")
    [ "${wall%.*}" -le "${most[$arm]}" ] || die "IT-19c $arm: a wake takes $wall ms (median), more than ${most[$arm]}"
  done
  # Measured: 0.67 to 0.71. Without this nothing says that the list is used at all.
  jq -en --argjson known "$(median "$IT/it19c-120ms.ms")" --argjson unknown "$(median "$IT/it19c-120ms-unknown.ms")" \
    '$known <= 0.85 * $unknown' > /dev/null || die "IT-19c: a wake with the list isn't clearly faster than one without"
}
