#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Propel's API, end to end: build the 3-line recipe next to this script, spawn a server with
# `POST /v1/instances` over the daemon's Unix socket, read it back over the bearer-token HTTP
# listener on 127.0.0.1:7171, ping it, run a console command, reset it in place, kill it.
#
# Needs: a running daemon you can reach (on Linux: `sudo propel-engine setup`, then membership of the
# `propel` group; on a Mac: `propel-engine setup`, then `propel-engine serve` in another terminal; in
# CI: the setup-engine action), curl and jq.
#
# Env: PROPEL (the CLI, default `propel-engine`), PROPEL_SOCK (default /run/propel/propel.sock, on a Mac
# ~/.propel/run/propel.sock), PROPEL_HTTP (default http://127.0.0.1:7171), PROPEL_API_TOKEN (default:
# read from /var/lib/propel/api-token, on a Mac ~/.propel/api-token), DEMO_OUT (a directory to keep
# every response in).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
PROPEL=${PROPEL:-propel-engine}
if [ "$(uname)" = Darwin ]; then
  home=${PROPEL_HOME:-$HOME/.propel}
  default_sock=${PROPEL_RUN_DIR:-$home/run}/propel.sock token_file=$home/api-token
  hint="run \`propel-engine serve\` in another terminal"
else
  default_sock=/run/propel/propel.sock token_file=/var/lib/propel/api-token
  hint="join the propel group"
fi
SOCK=${PROPEL_SOCK:-$default_sock}
HTTP=${PROPEL_HTTP:-http://127.0.0.1:7171}
OUT=${DEMO_OUT:-$(mktemp -d)}
mkdir -p "$OUT"

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
die() {
  echo "demo: $*" >&2
  exit 1
}

TOKEN=${PROPEL_API_TOKEN:-}
if [ -z "$TOKEN" ]; then
  TOKEN=$(cat "$token_file" 2> /dev/null) \
    || die "no PROPEL_API_TOKEN and $token_file isn't readable ($hint)"
fi

# `api METHOD PATH [JSON]` over the Unix socket, `web METHOD PATH [JSON]` over HTTP with the
# token: print the body, fail on a non-2xx status (its error body says why).
call() {
  local method=$1 path=$2 body=${3:-} out code
  shift 3
  out=$(mktemp)
  code=$(curl -sS --max-time 120 -o "$out" -w '%{http_code}' -X "$method" \
    -H 'Content-Type: application/json' ${body:+--data "$body"} "$@" "$path") || die "$method $path: curl failed"
  cat "$out"
  rm -f "$out"
  [[ $code == 2* ]] || die "$method $path: HTTP $code"
}
api() { call "$1" "http://propel$2" "${3:-}" --unix-socket "$SOCK"; }
web() { call "$1" "$HTTP$2" "${3:-}" -H "Authorization: Bearer $TOKEN"; }

instance=""
cleanup() {
  if [ -n "$instance" ]; then
    "$PROPEL" kill "$instance" --ignore-missing > /dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

step "propel-engine build (bake once, then snapshot; cached on the next run)"
"$PROPEL" --json build "$here" --name api-demo > "$OUT/build.json"
jq '{id, name, cached: (.cached // false), server: .guest.server, critical_path_ms: .stats.critical_path_ms}' "$OUT/build.json"
snapshot=$(jq -r .id "$OUT/build.json")

step "POST /v1/instances over the Unix socket ($SOCK)"
api POST /v1/instances "{\"snapshot\":\"$snapshot\",\"auto_name\":true}" > "$OUT/instance.json"
instance=$(jq -r .id "$OUT/instance.json")
name=$(jq -r .name "$OUT/instance.json")
jq '{id, name, snapshot_name, state, slot, memory_backing, ports, clock, timings_ms}' "$OUT/instance.json"
host=$(jq -r '.ports[] | select(.role == "game") | .host' "$OUT/instance.json")
echo "api_to_ready: $(jq .timings_ms.api_to_ready "$OUT/instance.json") ms (load→SLP $(jq .timings_ms.load_to_slp "$OUT/instance.json") ms); Minecraft on $host"

step "GET /v1/instances/$instance over HTTP ($HTTP, Authorization: Bearer …)"
unauth=$(curl -s --max-time 10 -o /dev/null -w '%{http_code}' "$HTTP/v1/instances/$instance")
echo "without the token: HTTP $unauth"
[ "$unauth" = 401 ] || die "expected 401 without the token"
web GET "/v1/instances/$instance" | tee "$OUT/instance-http.json" | jq -c '{id, state, slot}'
jq -e '.state == "ready"' "$OUT/instance-http.json" > /dev/null || die "the instance isn't ready"

step "propel-engine ping $host (a real Server List Ping)"
"$PROPEL" ping "$host"
"$PROPEL" --json ping "$host" > "$OUT/ping.json"

step "propel-engine exec: a console command, its output matched"
"$PROPEL" exec "$instance" "say hello from the api demo" --expect "hello from the api demo" | tee "$OUT/exec.txt"
# The same over HTTP: the lines it logged, ANSI-stripped.
web POST "/v1/instances/$instance/exec" '{"line":"list","idle_ms":500}' | tee "$OUT/exec-http.json" | jq -c '{matched, lines}'

step "propel-engine reset: a fresh copy of the snapshot in the same slot and port"
"$PROPEL" --json reset "$instance" > "$OUT/reset.json"
instance=$(jq -r .id "$OUT/reset.json")
jq '{id, name, state, slot, ports, timings_ms}' "$OUT/reset.json"
host2=$(jq -r '.ports[] | select(.role == "game") | .host' "$OUT/reset.json")
[ "$host2" = "$host" ] || die "reset moved the server from $host to $host2"
[ "$(jq -r .name "$OUT/reset.json")" = "$name" ] || die "reset renamed $name"
"$PROPEL" ping "$host2"

step "propel-engine kill"
"$PROPEL" kill "$instance"
api GET "/v1/instances?all=true" | jq -e --arg id "$instance" 'all(.[]; .id != $id or .state == "gone")' > /dev/null \
  || die "$instance is still listed"
instance=""
echo "done: responses in $OUT"
