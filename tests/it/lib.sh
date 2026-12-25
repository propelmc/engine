# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# Shared helpers of the restore integration tests (spec §7.2), sourced by tests/it/run.sh.
#
# Needs: root via sudo, /dev/kvm, jq, curl, python3; PROPEL = the propel-engine binary; IT = a scratch
# directory (results land in $IT/results.jsonl, one JSON object per measured restore).

set -euo pipefail

P=${PROPEL:?set PROPEL to the propel-engine binary}
IT=${IT:?set IT to a scratch directory}
mkdir -p "$IT"
INSTANCES=/run/propel/instances
# The ladder's log scan (spec §7.2 ladder row 7).
BAD_LOG='ERROR|Exception|Watchdog|Can.t keep up|netty|SQLITE_IOERR|DO NOT REPORT'
# The mock network's server (`pgrep -f`). The brackets keep the pattern from matching a command
# line that contains it, such as the `sudo pkill -f …` running it.
MOCKNET_CMD='[m]ocknet\.py serve'
# The daemon under test is systemd's `propel.service`, socket-activated on SOCK as `propel-engine setup`
# installs it; an IT that needs other `serve` flags sets them in this runtime drop-in.
SOCK=/run/propel/propel.sock
DROPIN=/run/systemd/system/propel.service.d/it.conf
# The rule `mocknet_up` puts ahead of Propel's `PROPEL-INPUT` drop (and `mocknet_down` removes).
MOCK_ACCEPT=(-i 'pvh+' -d 198.18.0.0/24 -j ACCEPT)
# Native Paper of `run.sh it7-native`, while it runs.
NATIVE_PID=$IT/native.pid

log() { printf '[%s] %s\n' "$(date +%T.%3N)" "$*" >&2; }
die() { log "FAIL: $*"; exit 1; }
sp() { sudo "$P" "$@"; }
# Wall-clock ms, only for comparisons with a wall clock: the runner's clock can be stepped
# (hypervisor time sync), so intervals use `mono_ms` (/proc/uptime, 10 ms resolution).
now_ms() { date +%s%3N; }
mono_ms() {
  local up
  read -r up _ < /proc/uptime
  echo $((10#${up/./} * 10))
}
strip_ansi() { sed 's/\x1b\[[0-9;]*m//g'; }

# `spawn_into FILE ARGS…`: `propel-engine --json spawn ARGS…` into FILE (stderr kept next to it).
spawn_into() {
  local out=$1
  shift
  if ! sudo "$P" --json spawn "$@" > "$out" 2> "$out.err"; then
    cat "$out.err" >&2
    return 1
  fi
}

# Fields of the instance JSON in FILE.
id_of() { jq -r .id "$1"; }
game_host() { jq -r '.ports[0].host' "$1"; }
probe_url() { echo "http://$(jq -r '.ports[] | select(.guest == 8123) | .direct' "$1")"; }
idir() { echo "$INSTANCES/$(id_of "$1")"; }
# `propel-engine debug …` against the instance in FILE.
idebug() {
  local f=$1
  shift
  sudo env PROPEL_INSTANCE_DIR="$(idir "$f")" "$P" debug "$@"
}
gsh() { idebug "$1" exec --shell -- sh -c "$2"; }
probe() { curl -fsS --max-time 10 "$(probe_url "$1")$2"; }

kill_inst() { sp kill "$(id_of "$1")" > /dev/null; }

# `GET /v1/health` over the daemon's socket.
health() { sudo curl -fsS --max-time 10 --unix-socket "$SOCK" http://propel/v1/health; }

# Waits until the daemon answers (socket activation starts it on the first request).
daemon_wait() {
  local _
  for _ in $(seq 1 300); do
    health > /dev/null 2>&1 && return 0
    sleep 0.1
  done
  sudo journalctl -u propel.service -n 60 --no-pager >&2 || true
  die "the daemon didn't answer within 30 s"
}

# `daemon_flags [SERVE FLAGS…]`: the daemon runs with these `propel-engine serve` flags (none: the
# unit's own command line), restarted if it ran with others. A restart kills every instance.
# `DAEMON_ENV="K=V …"` (no spaces inside a value) adds `Environment=` lines: the object store's
# credentials (remote.sh). The drop-in records only their hash.
daemon_flags() {
  local want="$*" have="" env="${DAEMON_ENV:-}" envsum="" had="" kv
  local -a envs=()
  read -r -a envs <<< "$env"
  [ -z "$env" ] || envsum=$(sha256sum <<< "$env" | cut -c1-16)
  if sudo test -f "$DROPIN"; then
    have=$(sudo sed -n 's/^# flags: //p' "$DROPIN")
    had=$(sudo sed -n 's/^# env: //p' "$DROPIN")
  fi
  if [ "$want" = "$have" ] && [ "$envsum" = "$had" ] && systemctl is-active -q propel.service; then
    daemon_wait
    return 0
  fi
  if [ -z "$want" ] && [ -z "$env" ]; then
    sudo rm -f "$DROPIN"
  else
    sudo mkdir -p "$(dirname "$DROPIN")"
    # Created with its mode first (credentials: 0600), then filled: tee keeps the mode.
    sudo install -m "$([ -z "$env" ] && echo 0644 || echo 0600)" /dev/null "$DROPIN"
    {
      printf '# flags: %s\n' "$want"
      [ -z "$envsum" ] || printf '# env: %s\n' "$envsum"
      printf '[Service]\n'
      for kv in "${envs[@]}"; do printf 'Environment=%s\n' "$kv"; done
      [ -z "$want" ] || printf 'ExecStart=\nExecStart=%s serve %s\n' "$(daemon_exe)" "$want"
    } | sudo tee "$DROPIN" > /dev/null
  fi
  sudo systemctl daemon-reload
  sudo systemctl restart propel.service
  daemon_wait
  log "daemon: propel-engine serve ${want:-(unit defaults)} (pid $(health | jq .pid))"
}

# The binary propel.service runs, as the unit `propel-engine setup` installed names it (its
# `.system.daemon_exe`): setup's root-owned copy in /usr/local/lib/propel when $P isn't in a
# system directory, so a drop-in never has root run a binary the runner user can replace. $P
# only for a unit that names no binary.
daemon_exe() {
  local exe
  exe=$(sed -n 's/^ExecStart=\([^ ]*\) serve.*/\1/p' /etc/systemd/system/propel.service 2> /dev/null | tail -n 1)
  echo "${exe:-$P}"
}

# The daemon's main pid.
daemon_pid() { systemctl show -p MainPID --value propel.service; }

# What a run can leave behind that the next one would trip over: instances Propel lists,
# Firecracker processes or a gVisor sandbox, a native Paper. Prints them to stderr and succeeds
# if there are any.
strays() {
  local n found=1
  n=$(sudo "$P" --json ls --all | jq length) || die "propel-engine ls --all failed"
  if [ "$n" != 0 ]; then
    sudo "$P" ls --all >&2
    found=0
  fi
  pgrep -a -x firecracker >&2 && found=0
  # A gVisor sandbox: runsc, its sentry, its null-netns bind mount or inner netns.
  pgrep -a -x 'runsc|gvisor_sentry' >&2 && found=0
  if grep null-netns /proc/self/mountinfo >&2; then found=0; fi
  if ip netns list | grep '^propel-g' >&2; then found=0; fi
  if [ -s "$NATIVE_PID" ] && kill -0 "$(cat "$NATIVE_PID")" 2> /dev/null; then
    log "native Paper (pid $(cat "$NATIVE_PID")) is running"
    found=0
  fi
  return $found
}

# `disk_ready ID`: waits for the background disk tier of snapshot ID (≤ 5 min).
disk_ready() {
  local _
  for _ in $(seq 1 600); do
    sp --json snapshots inspect "$1" | jq -e '.artifacts.mem.tiers.disk.state == "ready"' > /dev/null && return 0
    sleep 0.5
  done
  die "$1: the disk tier isn't ready after 5 min"
}

# Every IT starts from nothing: a failed or interrupted run's leftovers would skew it.
preflight() {
  if strays; then die "leftovers from a previous run (above); run tests/it/run.sh cleanup"; fi
}

# Records one measured restore: the instance JSON plus `extra` (a jq object expression).
record() {
  local f=$1 it=$2 extra=${3:-'{}'}
  jq -c --arg it "$it" --arg runner "${RUNNER_LABEL:-local}" "{it: \$it, runner: \$runner, id, memory_backing, timings_ms, clock, uffd} + $extra" "$f" >> "$IT/results.jsonl"
}

# n, p50, p95 and p99 (nearest rank) of numbers on stdin.
pstats() {
  sort -g | awk '{a[NR]=$1} END {
    if (NR == 0) { print "n=0"; exit }
    split("50 95 99", ps, " ")
    out = "n=" NR
    for (i = 1; i <= 3; i++) {
      k = int(NR * ps[i] / 100 + 0.999999); if (k < 1) k = 1; if (k > NR) k = NR
      out = out sprintf(" p%d=%.1f", ps[i], a[k])
    }
    print out
  }'
}

# Median and p95 of numbers on stdin.
stats() {
  sort -g | awk '{a[NR]=$1} END {
    if (NR == 0) { print "n=0"; exit }
    m = (NR % 2) ? a[(NR + 1) / 2] : (a[NR / 2] + a[NR / 2 + 1]) / 2
    p = a[int(NR * 0.95 + 0.999999)]; if (p == "") p = a[NR]
    printf "n=%d median=%.1f p95=%.1f min=%.1f max=%.1f\n", NR, m, p, a[1], a[NR]
  }'
}

# The timers' counters now: `<sched> <timer> <schedMinThreeMs> <timerMinThreeMs>
# <guest nanoTime ms since the probe's enable>`.
timer_sample() {
  probe "$1" /state | jq -r '"\(.sched) \(.timer) \(.schedMinThreeMs) \(.timerMinThreeMs) \(.nanosSinceEnableMs)"'
}

# Ladder row 8: over the window between two samples, neither the SES nor the Timer bursts (excess ≤ 2
# runs, three runs in a row take ≥ 450 ms). Both run every 500 ms from 500 ms after enable, so their
# counts against guest nanoTime also catch a storm that ended before the first sample (a wall-clock
# Timer catching up a +24 h step runs 172,800 times). Windows are guest nanoTime, read with the
# counts: the clock the timers run on, which no host clock step moves.
#
# Three runs, not two: one that is late has the next close behind it, and the one after that is on
# time. The garbage collection before each snapshot holds the whole server up for some 0.5 s. Runs that
# are made up for come together, however many.
#
# `timers_ok TAG S1 S2 [catchup]`: with `catchup` (a wake from the disk tier, a gVisor restore),
# three closer ones pass while both counts stay within expect + 1. Faulting the world in from
# compressed chunks can stall the guest for longer than a period once, and a fixed-rate timer then runs
# its missed period back to back: one pair, one extra run at most. The probe looks at its last 16 runs
# (~8 s), so it still sees that pair from the wake. A storm — a clock step's catch-up, a timer that
# keeps bursting — shows up in the counts, which this never relaxes (nor the totals since enable).
timers_ok() {
  local a b
  read -r -a a <<< "$2"
  read -r -a b <<< "$3"
  local dt=$((b[4] - a[4]))
  local expect=$(((dt + 250) / 500))
  local ds=$((b[0] - a[0])) dtm=$((b[1] - a[1]))
  log "timers over ${dt} ms: sched +$ds timer +$dtm (expected ~$expect), least time for three ${b[2]} / ${b[3]} ms"
  [ $((ds - expect)) -le 2 ] || die "$1: SES burst (+$ds in ${dt} ms)"
  [ $((dtm - expect)) -le 2 ] || die "$1: Timer burst (+$dtm in ${dt} ms)"
  # And no stall: a timer that stopped after the restore must not pass for "no burst". The bar
  # is half the expected runs, from 3 expected up: a short window's count depends on where it
  # starts in the 500 ms period, runs due near its end can sit behind a GC pause or a busy host
  # CPU, and the counts and nanoTime aren't read atomically, but a stalled timer runs 0 times.
  if [ "$expect" -ge 3 ]; then
    [ "$ds" -ge $((expect / 2)) ] || die "$1: SES stalled (+$ds in ${dt} ms, ~$expect due)"
    [ "$dtm" -ge $((expect / 2)) ] || die "$1: Timer stalled (+$dtm in ${dt} ms, ~$expect due)"
  fi
  if ! awk -v s="${b[2]}" -v t="${b[3]}" 'BEGIN { exit !((s < 0 || s >= 450) && (t < 0 || t >= 450)) }'; then
    [ "${4:-}" = catchup ] && [ $((ds - expect)) -le 1 ] && [ $((dtm - expect)) -le 1 ] \
      || die "$1: a timer ran three times within 450 ms (catch-up storm)"
    log "$1: tolerated one catch-up pair (counts within ~$expect + 1)"
  fi
  local due=$((b[4] / 500))
  [ "${b[0]}" -le $((due + 2)) ] && [ "${b[1]}" -le $((due + 2)) ] \
    || die "$1: sched ${b[0]} / timer ${b[1]} runs in ${b[4]} ms of guest nanoTime (≤ $((due + 2)) due)"
}

# `restored_log FILE WANT`: the Paper log since the restore, ANSI-stripped, read whole before
# anything scans it (a scan piped from `propel-engine logs` passes when the read fails). Use it as
# `log=$(restored_log …) || exit 1`, then grep the variable.
#
# A scan for lines that must be absent passes on an empty or misplaced read, so each read has
# two controls. WANT, a fixed string the test made this instance log after its restore (an
# `exec --expect` match or a `say`), must be in it: `exec` reads the same log store, so the line
# is there by construction, and only a read that ends early or comes back empty misses it. The
# warmup's last line (`[PROBE] dns done`, tests/it/propel.toml) must not be: it precedes the
# snapshot point, so only a read that starts before it sees it.
restored_log() {
  local f=$1 want=$2 id raw out
  id=$(id_of "$f")
  raw=$(sp logs --raw "$id") || die "$id: propel-engine logs failed"
  out=$(strip_ansi <<< "$raw")
  if ! grep -qF -- "$want" <<< "$out"; then
    tail -20 <<< "$out" >&2
    die "$id: \"$want\" isn't in the log since the restore ($(wc -l <<< "$out") lines read)"
  fi
  if grep -qF '[PROBE] dns done' <<< "$out"; then
    die "$id: the log since the restore starts before the snapshot point"
  fi
  printf '%s\n' "$out"
}

# `log_clean FILE WANT`: ladder row 7, nothing bad logged since the snapshot point (WANT as in
# `restored_log`).
log_clean() {
  local f=$1 want=$2 log bad rc=0
  log=$(restored_log "$f" "$want") || exit 1
  # grep exits 1 for no match, 2 on an error (which must not read as clean).
  bad=$(grep -E "$BAD_LOG" <<< "$log") || rc=$?
  [ "$rc" -le 1 ] || die "the log scan failed (grep exit $rc)"
  if [ -n "$bad" ]; then
    printf '%s\n' "$bad" >&2
    die "$(id_of "$f"): the log since the restore has error lines"
  fi
}

# Ladder row 6: LuckPerms' watch-files covers a new directory's inode (inotify wd in the JVM's
# fdinfo), and the probe's own WatchService sees events. With LADDER_NO_FDINFO=1 (gVisor, whose
# procfs lists an inotify fd's flags but none of its watches) only the probe's events count.
watch_ok() {
  local f=$1 tag=$2 pid before
  before=$(probe "$f" /state | jq .watchEvents)
  if [ "${LADDER_NO_FDINFO:-}" = 1 ]; then
    gsh "$f" "mkdir /srv/server/plugins/LuckPerms/wt-$tag; touch /srv/server/plugins/LuckPerms/touch-$tag" > /dev/null \
      || die "$(id_of "$f"): mkdir/touch under plugins/LuckPerms"
  else
    pid=$(idebug "$f" control '{"op":"health"}' | jq -r .java.pid)
    gsh "$f" "D=/srv/server/plugins/LuckPerms/wt-$tag; mkdir \$D; touch /srv/server/plugins/LuckPerms/touch-$tag
    INO=\$(printf '%x' \$(stat -c %i \$D)); ok=0
    for i in \$(seq 1 300); do
      for fd in /proc/$pid/fd/*; do case \"\$(readlink \$fd 2>/dev/null)\" in *inotify*) grep -q \"ino:\$INO \" /proc/$pid/fdinfo/\${fd##*/} && ok=1;; esac; done
      [ \$ok = 1 ] && break; sleep 0.01
    done
    [ \$ok = 1 ]" > /dev/null || die "$(id_of "$f"): LuckPerms' watch didn't cover a new directory"
  fi
  for _ in $(seq 1 50); do
    [ "$(probe "$f" /state | jq .watchEvents)" -ge $((before + 2)) ] && return 0
    sleep 0.1
  done
  die "$(id_of "$f"): the probe's WatchService saw < 2 events"
}

# The per-restore ladder (spec §7.2): SLP, /bump, /state, /spark, exec --expect, WatchService,
# log scan, timers. `bump` is the dbBump the first /bump must return (snapshot + 1 = 1).
ladder() {
  local f=$1 tag=$2 bump=${3:-1} id s1 s2 st
  id=$(id_of "$f")
  "$P" ping "$(game_host "$f")" --json --timeout 5s | jq -e '.version == "Paper 26.3"' > /dev/null \
    || die "$id: SLP"
  s1=$(timer_sample "$f")
  probe "$f" /bump | jq -e --argjson b "$bump" '.ok == true and .err == "" and .dbBump == $b' > /dev/null \
    || die "$id: /bump: $(probe "$f" /state)"
  st=$(probe "$f" /state)
  echo "$st" | jq -e '.binds == 1 and .listenerClosed == false and .dbErrors == 0' > /dev/null \
    || die "$id: /state $st"
  if [ -z "${LISTENER:-}" ]; then
    LISTENER=$(echo "$st" | jq .listenerId)
  fi
  echo "$st" | jq -e --argjson l "$LISTENER" '.listenerId == $l' > /dev/null \
    || die "$id: the listener isn't the snapshot's"
  probe "$f" /spark | jq -e '.api == true' > /dev/null || die "$id: /spark"
  sp exec "$id" "lp creategroup g$tag" --expect "g$tag was successfully created" --timeout 10s > /dev/null \
    || die "$id: exec --expect"
  watch_ok "$f" "$tag"
  sleep 1
  s2=$(timer_sample "$f")
  # shellcheck disable=SC2086 # LADDER_TIMERS is one word or none
  timers_ok "$id" "$s1" "$s2" ${LADDER_TIMERS:-}
  log_clean "$f" "g$tag was successfully created"
}

# The setup every job shares: the mock network of IT-4 and its zone at build time.
mocknet_up() {
  local dir=$IT/mocknet
  mkdir -p "$dir"
  sudo ip link add pit0 type dummy 2> /dev/null || true
  sudo ip link set pit0 up
  for a in 53 10 11 12 13 14; do sudo ip addr replace "198.18.0.$a/32" dev pit0; done
  # Slots reach it through the host's INPUT, which Propel's chain closes to them: the test's
  # ACCEPT goes first in that chain (Propel re-creates the chain only when its own rules are
  # missing, and this lays them down exactly).
  if ! sudo iptables -w -C PROPEL-INPUT -i 'pvh+' -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP 2> /dev/null; then
    sudo iptables -w -N PROPEL-INPUT 2> /dev/null || true
    sudo iptables -w -F PROPEL-INPUT
    sudo iptables -w -A PROPEL-INPUT -i 'pvh+' -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP
  fi
  sudo iptables -w -C INPUT -j PROPEL-INPUT 2> /dev/null || sudo iptables -w -I INPUT -j PROPEL-INPUT
  sudo iptables -w -C PROPEL-INPUT "${MOCK_ACCEPT[@]}" 2> /dev/null \
    || sudo iptables -w -I PROPEL-INPUT 1 "${MOCK_ACCEPT[@]}"
  [ -f "$dir/ca.pem" ] || python3 tests/it/mocknet.py ca "$dir"
  echo '{"pos.it.test": "198.18.0.10"}' > "$dir/zone.json"
  # A server left by a run with another IT dir would answer from that dir's zone and leaves.
  local _pid cmd
  while read -r _pid cmd; do
    [[ -z $cmd || $cmd == *" serve $dir" ]] \
      || die "a mock network serves another directory ($cmd); run tests/it/run.sh cleanup"
  done <<< "$(pgrep -af "$MOCKNET_CMD" || true)"
  if ! pgrep -f "$MOCKNET_CMD" > /dev/null; then
    sudo setsid nohup python3 tests/it/mocknet.py serve "$dir" > "$dir/serve.log" 2>&1 < /dev/null &
    for _ in $(seq 1 50); do grep -q serving "$dir/serve.log" 2> /dev/null && break; sleep 0.1; done
    grep -q serving "$dir/serve.log" || { cat "$dir/serve.log"; die "mocknet didn't start"; }
  fi
}

# Undoes `mocknet_up`: its server, its ACCEPT and its dummy interface (with the addresses on it).
# The `PROPEL-INPUT` chain, its drop and the `INPUT` jump are Propel's own rules (mocknet_up only
# lays them down early), so they stay. Idempotent.
mocknet_down() {
  if pgrep -f "$MOCKNET_CMD" > /dev/null; then
    sudo pkill -f "$MOCKNET_CMD" || true
    for _ in $(seq 1 50); do pgrep -f "$MOCKNET_CMD" > /dev/null || break; sleep 0.1; done
    if pgrep -f "$MOCKNET_CMD" > /dev/null; then sudo pkill -KILL -f "$MOCKNET_CMD" || true; fi
  fi
  while sudo iptables -w -C PROPEL-INPUT "${MOCK_ACCEPT[@]}" 2> /dev/null; do
    sudo iptables -w -D PROPEL-INPUT "${MOCK_ACCEPT[@]}"
  done
  if ip link show pit0 > /dev/null 2>&1; then sudo ip link del pit0; fi
}
