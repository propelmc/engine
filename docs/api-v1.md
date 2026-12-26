# Propel HTTP API v1

Licensed under the Apache License, Version 2.0 (see ../LICENSE-APACHE).

This is the reference for the HTTP/JSON API that the Propel daemon (`propel-engine serve`) serves. The
`propel-engine` CLI is a client of this API (and so is the front door `propel`, with its modules). With `--json`, it prints the API's objects unchanged, and its
exit codes come from the same error codes. Everything below describes what the code does. Where the
code goes beyond or differs from `docs/v0.1-spec.md` §5.2, the code wins.

Examples marked **captured** are verbatim daemon output from a KVM integration run. They are
pretty-printed, and `…` marks a value trimmed for length. All other examples are illustrative.

- [Overview](#overview)
- [Listeners](#listeners)
- [Requests and responses](#requests-and-responses)
- [Streaming (NDJSON)](#streaming-ndjson)
- [Errors](#errors)
- [Backends](#backends)
- [Capabilities (`features`)](#capabilities-features)
- [Machine CLI](#machine-cli)
- [Routes](#routes)
  - [Health](#get-v1health)
  - [Blobs](#blobs)
  - [Plugins](#plugins)
  - [Snapshots](#snapshots)
  - [Instances](#instances)
  - [Reserved v0.2 routes](#reserved-v02-routes)
- [Objects](#objects)

## Overview

| | |
|---|---|
| Base path | `/v1` |
| API version | `1` (`propel_proto::API_VERSION`) |
| Version header | every response carries `Propel-Api: 1`: successes, errors, 404/405 fallbacks and the TCP listener's 401 |
| Request bodies | `application/json` (the `Content-Type` header is not checked); raw bytes for `POST /v1/blobs` |
| Responses | `application/json`, `application/x-ndjson` for streams, or `application/octet-stream` for `GET /v1/blobs/…` |
| Ids | snapshots `snp_<ULID>`, instances `ins_<ULID>`, volumes `vol_<ULID>`, networks `net_<ULID>` (a 26-character Crockford ULID) |

Clients should check the `Propel-Api` header. The CLI refuses an answer that lacks it ("the answer
isn't from a Propel daemon").

**Resolving ids and names.** Every `{id}` path segment takes a full id, a unique id prefix (the
`snp_` / `ins_` / `vol_` / `net_` prefix plus at least 4 ULID characters, any case), or a name:

- A prefix that matches more than one object is `invalid_argument` (400).
- A snapshot name resolves to the last built `ready` snapshot with that name that is eligible on this
  host. If none is eligible, it resolves to the last built one with that name. A spawn by name says so
  if the last built one lost its memory and an older one is started (`older_snapshot_reason`). A build that found its
  snapshot there already (`cached: true`) counts: with a change undone, the name means the old one again.
- An instance name resolves to a live instance before an exited one, and to the newest one first.

## Listeners

The daemon serves the same router on two listeners.

### Unix socket

| | |
|---|---|
| Path | `/run/propel/propel.sock` (`propel-engine serve --listen unix:PATH` to change it) |
| Daemons | one per Linux host, whatever `PROPEL_HOME` and `PROPEL_RUN_DIR` say: another `serve` ends with `in_use` before it touches anything |
| Owner / mode | `root:propel`, `0660`. Access control is the file mode: root and members of the `propel` group can connect |
| Auth | none beyond the file mode |
| Logging | each connection's peer credentials are logged: `propel-engine serve: connection from pid P uid U gid G` |

The CLI uses this socket by default (`--host unix:PATH` or `PROPEL_HOST` to point it elsewhere).

### TCP listener (bearer token)

| | |
|---|---|
| Address | `127.0.0.1:7171` by default; plain HTTP, no TLS |
| Auth | `Authorization: Bearer <token>` on every request, every route included. The comparison is constant-time |
| Token file | `$PROPEL_HOME/api-token`, which is `/var/lib/propel/api-token` for the system daemon. Mode `0640`, owner `root:propel` |
| Token | 32 random bytes, hex-encoded, written on the daemon's first start. An existing file is kept, but its mode and owner are reset to `0640 root:propel` on every start |
| Missing or wrong token | `401` `unauthorized` (CLI exit 3), with `WWW-Authenticate: Bearer`, `Propel-Api: 1` and `Connection: close`: the connection is closed after it |
| Connections | at most 256 at once; past that, new ones wait in the kernel's backlog. A connection with no request in flight and nothing written to it for **30 s** is closed (one that connects and sends nothing, or trickles a request's head, included); a request in flight, however long, or a stream's keepalives keep it open. A blob download is kept open by the bytes its client takes: one that takes none for that long is closed |

The TCP listener lets clients without Unix-socket support talk to Propel: Java's `HttpClient`,
Kotlin, Node `fetch`, Python and `curl`.

**`propel-engine serve --http ADDR|off`:**

| value | effect |
|---|---|
| *(default)* `127.0.0.1:7171` | listen on loopback port 7171 |
| `ADDR:PORT` (loopback, e.g. `127.0.0.1:8080`, `[::1]:7171`) | listen there |
| a non-loopback address (e.g. `0.0.0.0:7171`) | refused at startup unless `--http-allow-remote` is also passed |
| `off` | no TCP listener; only the Unix socket is served |

If the TCP address can't be bound (`bind --http ADDR: … (another daemon? --http off disables it)`)
or the token file can't be read or written, the daemon exits before serving any request.

### Startup, socket activation and shutdown

- `propel-engine setup` installs `propel.socket` (`ListenStream=/run/propel/propel.sock`,
  `SocketGroup=propel`, `SocketMode=0660`) and `propel.service`, and enables only the socket. The
  daemon therefore starts on the first connection to the Unix socket. Until then, nothing listens on
  `127.0.0.1:7171`. Any Unix-socket request starts the daemon, for example
  `curl --unix-socket /run/propel/propel.sock http://propel/v1/health` or `propel-engine ls`.
- With socket activation (`LISTEN_FDS`), the daemon takes the first Unix and the first TCP
  listening socket systemd passes. If systemd passes no TCP socket, the daemon binds `--http`
  itself. `propel-engine serve --session` binds its own sockets and ignores `LISTEN_FDS`.
- If the daemon binds the Unix socket itself, a stale socket file is replaced. A socket that a live
  daemon answers on is `in_use`.
- On SIGTERM or SIGINT, or after `--idle-exit DUR` with no requests and nothing running (no
  instance, build or background disk tier), the daemon stops accepting connections. It then
  saves the world of every server with a volume (up to 30 s; one that can't be saved is named in the log),
  cancels builds, kills every instance, drops every hot tier it can re-warm from a disk tier and
  returns the hugepage pool to its baseline: a stopped daemon holds no RAM but the hot tiers of
  memory-only snapshots and of those whose disk tier it was still writing. Open
  streams, such as a followed log, are cut. A spawn, reset or build still in flight gets `503`
  `daemon_unreachable` ("it is shutting down"). The daemons on macOS and in the WSL2 distro on Windows end this way
  after 10 and 15 minutes unused, so clients there see the API go away until a `propel-engine` command
  (`connect`) starts it again.
  **[Checkpoints](#post-v1instancesidcheckpoint) that are only in RAM yet** would be lost if the machine goes off next, so
  the daemon finishes their disk tiers first, the newest first, up to 5 minutes, and its log names each. It doesn't when
  systemd restarts its service: the next daemon writes them. Started by hand or in a container it can't tell, and takes about
  5 s, longer on a slow disk. A build's snapshot isn't waited for. A checkpoint that still lost its memory (the power failed,
  or time ran out) stays in the list, `eligible: false` with a reason of kind `memory_lost`, until you remove it (`snapshots rm`
  or `snapshots prune`). `propel-engine doctor` names it. (On macOS none of this is needed: that memory is on disk from the
  start.)
  A daemon that ends unused removes the socket it bound before it stops answering: a client either gets
  its answer or finds no daemon.
- At start, the daemon pre-warms one snapshot in the background: of those a re-warm can serve
  (not a hibernate snapshot, its disk tier ready), the one last used (its `last_restored_at`, else
  its `created_at`), if its hot tier is missing (after a reboot or a restart), and only if that hot
  tier and one instance of it fit beside everything else with nothing evicted, and the hot tier
  leaves [the host enough RAM](#ram-propel-gives-back). A spawn, reset or checkpoint of another
  snapshot, a wake, a volume-backed spawn, a hibernate, a build, `rm`, `prune`, `warm`,
  `volumes rm` or the shutdown cancels it between chunks, leaving nothing behind; a spawn of that snapshot waits for it and finds the hot tier
  ready. The log says `pre-warmed ID from its disk tier in N ms`. `propel-engine serve
  --no-prewarm` turns it off.

### RAM Propel gives back

A snapshot's hot tier is a cache of its guest's whole memory: with it a spawn takes about 0.1 s,
without it the spawn re-warms it from the disk tier first (about 0.6 s more for 2 GiB). The daemon
keeps one only while it is worth its RAM, with nothing to configure. It never drops one that is in use
or has no ready disk tier. The others go

- when unused for 10 minutes, counted from the end of their last instance;
- as soon as the host is short of memory, whatever took it: less than a fifth of its RAM available
  (at least 512 MiB, at most 4 GiB), or less than twice that while programs stall on memory
  (`some avg10` of `/proc/pressure/memory` at 10 % or more). The longest unused go first, until there
  is room again;
- while the idle ones together hold more than 30 % of the host's RAM, except the one used last;
- when their client says it no longer needs them ([`cool`](#post-v1snapshotsidcool)).

The second and third spare a hot tier used in the past 30 seconds. The 2 MiB pages an ended instance
leaves for the next one go back 30 seconds after the last instance or build, sooner when a request
needs the room, when a removal or prune you ask for drops a hot tier, or on a host nearly out of
memory (half the limits above). The log says `evicted the idle hot tier of ID (N MiB): WHY`, and the
snapshot's `hot_state` is `none`. With `--hugepages static` the pool is set aside for Propel, so hot tiers in it stay.

### What memory is made of

Under Firecracker the daemon chooses this once, as it starts (`propel-engine serve --memory-backing`;
Health's [`memory_backing`](#health) says what and why). `auto` takes the first of these that the host does
well:

| `memory_backing` | the snapshot's memory | a server's own memory | where |
|---|---|---|---|
| `file-4k` | a file on a tmpfs in 2 MiB pages, which all its servers map | what it changes, in pages of 4 KiB | bare metal with Linux 6.1 or newer, where the kernel puts tmpfs files into 2 MiB pages (`/sys/kernel/mm/transparent_hugepage/shmem_enabled` is there and isn't `deny`) |
| `hugetlb-2m` | a file in the pool of 2 MiB pages | what it changes, in pages of 2 MiB: after 20 idle minutes nearly half of a 2 GiB server | in VMs, on older kernels, and with `--hugepages static` |
| `uffd-4k` | a file on a tmpfs, copied to a server as it touches it | what it touched | where the pool of 2 MiB pages can't hold a server and its snapshot |

In a VM `file-4k` is refused, as servers stall there for seconds. The exception is one on KVM without Hyper-V's
features: there it works when asked for, but a start takes seconds.

On bare metal the default is right for many servers, or for ones that are idle most of the time: each takes far
less memory (260 MB instead of 880 after 20 idle minutes), and checkpoints and several starts at once are faster.
Small pages cost some speed though: measured on a Ryzen 5 7600, about 3 % per tick of a busy server, 16 ms per
reset and 30 ms per first join. For a few servers that are busy all the time, on a machine with memory to spare,
`propel-engine serve --memory-backing hugetlb` is the better choice.

With `hugetlb-2m` chosen by `auto`, some servers may be on `uffd-4k` all the same: where the host has the memory,
but only in pieces smaller than 2 MiB. That is common on one that has run for long. The snapshot or server that the
pool can't grow for is in small pages then. In a VM, a start or reset in those takes 0.2 to 0.3 s longer, and a tick
up to a tenth. Whoever asks for `--memory-backing hugetlb`, or sets pages aside with `--hugepages static`, gets 2 MiB
pages or `capacity_exhausted`.

- **How to see it:** the output of the build, the start or `snapshots warm` says so (`in 4 KiB pages, which is
  slower: the host could make only 1776 of 2112 2 MiB pages`), and the daemon's log too. `propel-engine ls -v` lists
  what each server is on; over the API that is its `memory_backing`, with the reason in `memory_backing_reason`.
  Once a request couldn't have more of them than the pool had, `propel-engine doctor` warns (`2 MiB pages`) and Health
  has a `memory_backing.instead`, until one can or the host has enough large pieces again. Smaller requests may get
  theirs meanwhile.
- **What brings it back:** a running server stays on what it is on, and so does one that takes its place after a reset
  or a `snap`. After `spawn --replace` it is in 2 MiB pages if there is room for them beside the old one, but not if
  both are of the same snapshot and that is in small pages itself. Each other new one is tried in 2 MiB pages again,
  unless servers of its snapshot run on small ones. So once the host has large pieces again, stop the snapshot's
  servers and start them anew; `--replace` doesn't do. Its memory is copied to 2 MiB pages then, if there is room for
  that, and otherwise used as it is. If `doctor` still warns after hours, reboot the host. For good,
  set the pages aside as it boots: `hugepages=<number>` on the kernel's command line, and `--hugepages static`.
- **What it costs others:** for want of 2 MiB pages only idle snapshots that are in such pages leave RAM. Those in
  small ones would bring none, and stay for their next start.

How much memory has to be free for a server is told under [How servers are counted](#how-servers-are-counted).
The daemon can start with another backing than
the last one had, or an upgrade can choose another: the snapshots in RAM that its servers can't map are
dropped, their pages handed back, and the next restore re-warms each from its disk tier. One that has no disk
tier yet goes when that is written; a memory-only one is moved when it is next restored.

With `file-4k`, `/run/propel/shm` is mounted `huge=within_size`, as large as the host's RAM: the admission is
what limits it. A 2 MiB page takes 2 MiB of free memory in one piece. What a snapshot didn't get of them when it
was written, the kernel is asked for once more, for half a second at most (longer beyond 2 GiB), though never
while a checkpoint's players wait. Servers run on either. The log says for each snapshot how much of its memory
is in them, `propel-engine doctor` (`Snapshots in RAM`) for all of them together.

On the [`hvf` backend](#backends) a hot tier is a file on disk. It takes no RAM that macOS can't have
back, so it goes only when no server has run from it for 3 days, while the disk is nearly full (less
than a fiftieth of it free, at least 2 GiB, at most 10 GiB; the longest unused first), or with `cool`; a
daemon that stops leaves it for the next one.

There a build, a checkpoint and a hibernate take the disk space of the whole memory before anyone is
touched, and hand back what the memory doesn't fill. On a disk short of it, idle hot tiers go as above;
if that isn't enough, the request is `503 capacity_exhausted` and the server runs on. `need` is a quarter
more than the memory: APFS never gives all that is free.

### macOS

A Mac runs the daemon itself, as its user (`sudo` is refused with `env_unsupported`): the socket is
`~/.propel/run/propel.sock`, and a port's `direct` address is on `127.0.0.1` too. Nothing keeps that
daemon running: `propel-engine connect` (or any command) starts it, and it ends after 10 minutes with no
request and nothing running. It has no TCP listener, so no token either. A `propel-engine serve` you run
yourself has both, as on Linux: `127.0.0.1:7171`, or what `--http` says, with the token in
`~/.propel/api-token`. There is one daemon for each home, whatever it listens on: a second one is
`in_use`. The run directory's path may have 55 bytes, because of the sockets in it: with a deeper
`PROPEL_HOME`, set `PROPEL_RUN_DIR` to a short one too, for every command.

### Windows

The daemon runs in a WSL2 distro of Propel's own (`propel`), and WSL forwards its TCP listener:
`127.0.0.1:7171` on Windows is the API. `propel-engine setup`, each daemon upgrade and each
`propel-engine connect` (not `--no-start`) mirror its token to `%LOCALAPPDATA%\propel\api-token`, for its
owner alone. A port's `direct` address (`10.201.<slot>.2:<port>`) is inside the distro, so it can't be
reached from Windows: the CLI drops these addresses, other HTTP clients should use `host`.

### curl examples

```sh
# Unix socket (the host part of the URL is ignored).
curl --unix-socket /run/propel/propel.sock http://propel/v1/health

# TCP listener with the bearer token (readable by the propel group).
TOKEN=$(cat /var/lib/propel/api-token)          # on Windows %LOCALAPPDATA%\propel\api-token
curl -H "Authorization: Bearer $TOKEN" http://127.0.0.1:7171/v1/health

# Spawn one instance of the snapshot named lp-demo.
curl --unix-socket /run/propel/propel.sock -H 'Content-Type: application/json' \
  -d '{"snapshot":"lp-demo"}' http://propel/v1/instances

# A streaming build: the recipe as propel.toml text, progress as NDJSON (-N: no buffering).
jq -n --rawfile r propel.toml '{recipe: $r}' |
  curl -N -H "Authorization: Bearer $TOKEN" -H 'Accept: application/x-ndjson' \
    -H 'Content-Type: application/json' --data-binary @- http://127.0.0.1:7171/v1/snapshots

# Follow an instance's Paper log.
curl -N --unix-socket /run/propel/propel.sock 'http://propel/v1/instances/ins_01M9FRDT/logs?follow=true'
```

## Requests and responses

- **JSON bodies are strict.** Every request object rejects unknown fields. A typo such as
  `"dry-run"` or `"cnt"` is `400 invalid_argument`, never silently ignored. This applies to
  `CreateSnapshotRequest`, `ResolvePluginsRequest` and its URL plugins, `UploadedInputs`, `UploadedFile`, `PruneRequest`,
  `CreateInstanceRequest`, `ResetRequest` and `ExecRequest`. Malformed or mistyped JSON is also
  `400 invalid_argument` (`request body: …`).
- **An empty body (or one that is only whitespace) means `{}`.** Routes whose body fields are all
  optional (`prune`, `reset`) can therefore be called with no body.
- **Body limit:** JSON bodies are capped at 2 MiB (2,097,152 bytes, axum's default). A larger body
  is `400 invalid_argument`. `POST /v1/blobs` has no limit.
- **Query parameters are strict too.** An unknown parameter, or a value that doesn't parse, is
  `400 invalid_argument` (`query: …`). Booleans are `true` / `false`.
- Success responses are a JSON object or array with the status listed for each route.
- **Unknown routes** get `404 not_found`, with `details: {"kind":"route","id":"GET /v2/nope"}`.
- **A known route with the wrong method** gets `405 Method Not Allowed`, and the body's code is
  `invalid_argument` (`"PUT is not allowed on /v1/health"`). This is the one response whose HTTP
  status doesn't come from its code's mapping (`invalid_argument` maps to 400).
- The daemon has no request timeout of its own. Long requests, such as a blocking build or a spawn
  or build that waits for capacity, are bounded by their own `timeout_ms` / `wait_capacity_ms` and
  by the client's timeout. The CLI allows 600 s for a plain call (6 h for a push, a pull or a warm) and
  60 s of silence on a stream; a spawn whose client gives up is cancelled (below).

## Streaming (NDJSON)

Streams are `Content-Type: application/x-ndjson`: one JSON value per line, each line ending with
`\n`. Readers should skip empty lines.

| route | streams when | keepalive |
|---|---|---|
| `POST /v1/snapshots` | the request's `Accept` header contains `application/x-ndjson` (one of several comma-separated values is enough). Otherwise the request blocks and returns the final Snapshot | the latest phase's progress event again, without `msg`, every **2 s** while nothing else is sent: `{"event":"progress","phase":"settle"}` |
| `GET /v1/instances/{id}/logs` | always, whatever the `Accept` header | an empty line (`\n`) after **10 s** of silence on a followed log |
| `POST /v1/instances/{id}/hibernate` | the request's `Accept` header contains `application/x-ndjson` | the latest phase's progress event again, without `msg`, every **2 s** (an empty line before the first phase). A client that leaves does **not** cancel it: a started hibernate always finishes |

**Client disconnect cancels.** When the client of a streaming build goes away, the next write fails.
The keepalive ensures a write happens at least every 2 s. The daemon then cancels the build, and the
build checks the cancel flag at every step. A blocking (non-NDJSON) build is cancelled too when
the server drops its request. A followed log stops when its client goes away. A spawn
(`POST /v1/instances`) is cancelled too: queued for capacity, it leaves the queue; started, every
instance it started is killed, and none is left listed (all or nothing); a `volume` spawn keeps
its volume (and saves the world if it got as far as `ready`). A client with its own
timeout (`curl --max-time`, an SDK's) therefore ends its spawn with it: give it at least
`wait_capacity_ms` + the readiness timeout. A spawn that completed just as its client left can't
tell it: its instances stay live, listed, until a `DELETE` — give it a `name` to find them. A
reset (`…/reset`) is cancelled as long as it waits or prepares: the old instance runs on as if nobody had asked. Once
its players are told to move it finishes, client or not. A checkpoint (`…/checkpoint`) and a hibernate are **not**
cancelled: once started they always finish.

**Status codes on a stream.** Once a stream has started, the status is `200` and stays `200`:

- A build's request body is parsed before streaming starts. A malformed body is therefore a normal
  JSON error response. Every later failure, the recipe's own problems included, arrives as the
  stream's final `{"event":"error",…}` line.
- A log request waits up to 500 ms for its first line. An error before that line, such as an
  unknown or stopped instance, is a normal JSON error response with its status. An error after
  streaming has started just ends the stream. A quiet followed log starts streaming (status 200,
  no lines yet) after the 500 ms.

## Errors

### Error body

Every error response, and every `error` NDJSON event, carries the same object. The CLI prints the
same object on stderr with `--json`.

```json
{"error": {"code": "not_found", "message": "snapshot \"lp-dmeo\" not found", "retryable": false,
           "details": {"kind": "snapshot", "id": "lp-dmeo"}}}
```

| field | type | |
|---|---|---|
| `code` | string | a stable [error code](#error-codes) |
| `message` | string | human-readable; not stable |
| `retryable` | bool | whether repeating the identical request can succeed without changing anything |
| `details` | object, optional | structured data, by code (below); omitted when there is none |

An error that one Propel process relays from another (an instance's failure, for example) is passed
through verbatim: code, message, `retryable` and `details`.

**`Retry-After`.** Every `503` response carries `Retry-After` in seconds. For `capacity_exhausted`,
the value is `details.retry_after_s`. For a relayed 503 error, it is `details.retry_after_s` when
present. Otherwise it is `1`.

**Captured:** `503`, `Retry-After: 1`. The daemon runs with `--max-instances 4`, four instances
are live, and a fifth spawn arrives without `wait_capacity_ms`:

```json
{
  "error": {
    "code": "capacity_exhausted",
    "message": "capacity exhausted: instances: all 4 of this daemon's slots are in use (propel-engine serve --max-instances) needs 1 slot, 0 slots available",
    "retryable": true,
    "details": {
      "available": 0,
      "need": 1,
      "resource": "instances: all 4 of this daemon's slots are in use (propel-engine serve --max-instances)",
      "retry_after_s": 1,
      "unit": "slots"
    }
  }
}
```

**Captured:** `409`. `DELETE /v1/snapshots/{id}` while a queued spawn holds the
[store](#the-store-lock):

```json
{
  "error": {
    "code": "in_use",
    "message": "store \"/var/lib/propel\" is in use by a build, blob upload or read, plugin resolve, restore, checkpoint, hibernate or transfer in progress (retry once it ends)",
    "retryable": false,
    "details": {
      "dependents": [
        "a build, blob upload or read, plugin resolve, restore, checkpoint, hibernate or transfer in progress (retry once it ends)"
      ],
      "id": "/var/lib/propel",
      "kind": "store"
    }
  }
}
```

**Captured:** `409`. The same snapshot with `?force=true`: the live instances were killed, which
admitted the queued spawn, and that spawn now restores from the snapshot:

```json
{
  "error": {
    "code": "in_use",
    "message": "snapshot \"snp_01M9FRC9K5MJZ5WYC6SNAZ4T7T\" is in use by ins_01M9FRKF1RXYJ9BMQGGA6A15Y7",
    "retryable": false,
    "details": {
      "dependents": ["ins_01M9FRKF1RXYJ9BMQGGA6A15Y7"],
      "id": "snp_01M9FRC9K5MJZ5WYC6SNAZ4T7T",
      "kind": "snapshot"
    }
  }
}
```

### Error codes

The mapping is defined on `propel_proto::ErrorCode`. The HTTP status and the CLI exit code both come
from the code, never from anything else. The one exception is the 405 response described above.
Rows marked `*` are values that spec §5.1/§5.2 left open and the code completes.

| code | HTTP | CLI exit | retryable | `details` |
|---|---|---|---|---|
| `internal` | 500 | 1 | no | — |
| `invalid_argument` | 400 | 2 | no | — |
| `recipe_invalid` | 422 | 2 | no | `{path, problems: [string]}` (`path` may be `null`) |
| `daemon_unreachable` | 503 `*` | 3 | yes | `{host}` |
| `version_mismatch` | 409 `*` | 3 | no | `{client, daemon, remedy?}` |
| `unauthorized` | 401 `*` | 3 `*` | no | — |
| `timeout` | 408 | 4 | no | `{what, after_ms}` |
| `expect_not_matched` | 422 | 4 | no | `{expect, lines: [string]}` |
| `not_found` | 404 | 5 | no | `{kind, id}` |
| `in_use` | 409 | 2 `*` | no | `{kind, id, dependents: [string]}` |
| `name_conflict` | 409 | 2 `*` | no | `{name}` |
| `snapshot_stale` | 409 | 6 | no | `{snapshot_id, mismatch: [field], reasons: [IneligibleReason]}` |
| `unsupported_snapshot` | 409 `*` | 6 | no | same as `snapshot_stale` |
| `capacity_exhausted` | 503 | 7 | yes | `{resource, unit, need, available, retry_after_s}`; `unit` is what `need` and `available` count: `pages` (2 MiB hugepages, those the pool could still grow by included), `MiB` (RAM, or the disk space of a memory dump, where `resource` begins with `space for a memory dump in ` and names the directory; on a Mac it is never RAM), `slots` or `instances` (queued requests). A request refused while queued behind another that is short (its `wait_capacity_ms` ran out, or it had none) reports that one's shortfall, in its unit; `instances` (`need` 1, `available` 0) when the one ahead was only admitting. The message says `pages` in MiB. A RAM `resource` says what the need is made of: `build RAM (2064 MiB for it + 512 MiB kept free for the host)`, with `N MiB promised to other VMs and copies, not yet used,` before the last part when other VMs or staging copies have room promised that they don't use yet; so does an instance's over `pages`: `memory (2048 MiB for this server + 882 MiB promised to running ones, not yet used)`. A server that counts with [less than its memory](#how-servers-are-counted) says with what: `4 KiB guest RAM (512 MiB for it + 6656 MiB promised to other VMs and copies, not yet used, + 512 MiB kept free for the host; a server of 2048 MiB counts with 512 MiB to grow)`, and `420 MiB of it for what is still empty in its snapshot's memory` where that is part of it |
| `env_unsupported` | 501 | 8 | no | `{remedy}` when there is one |
| `not_implemented` | 501 | 8 `*` | no | `{feature, available_in}` |
| `boot_failed` | 500 `*` | 9 | no | `{log_tail: [string]}` when there is a log tail |
| `restore_failed` | 500 `*` | 9 | no | `{log_tail}` when there is one |
| `guest_crashed` | 500 `*` | 9 | no | `{log_tail}` when there is one |
| `step_failed` | 500 `*` | 9 | no | — |
| `durable_ineligible` | 409 | 6 | no | `{instance, reason}` (hibernating an instance without a volume, or not `ready`; `reset` of a live volume-backed instance, or plugins for one; `PUT …/wake` on an instance without a volume; a volume for a Folia or Velocity snapshot) |
| `flush_failed` | 500 | 9 | no | — (the guest couldn't save the world or `syncfs` it before a hibernate, a kill or a `replace`, or its volume is full or may lack something the server wrote; the instance stays `ready`) |
| `plugin_load_failed` | 422 | 9 | no | `{log_tail}` when there is one ([a plugin didn't load](#post-v1instancesidplugins) into a running server, or the server crashed or hung as it did; or a checkpoint of an instance that this happened to) |
| `infra_kvm_entry_failed` | 503 | 10 | yes | — |
| `download_failed` | 503 `*` | 10 | yes | `{url}` |
| `remote_fetch_failed` | 503 | 10 | yes | `{chunk}` when one chunk failed (its index in `mem.index.json`): a remote tier couldn't be read within the fetch policy: 3 requests of 2 s each for a chunk the server waits for (2 if what comes is corrupt), including those sent while it was still loaded ahead of the server, and 10 s of [stalls](#object-store) in all |
| `remote_store_failed` | 503 | 10 | yes | — (the object store refused or failed a push, a pull's listing, a lease or a remote prune) |
| `server_busy` | 503 `*` | 4 `*` | yes | `{instance, what, after_ms, retry_after_s}`: before its memory was to be saved (a hibernate or a checkpoint), the instance's server didn't do `what` within `after_ms`: `finish its garbage collection` (a checkpoint asks for one only with `prep`) or `answer a status ping`. It is in the middle of something and would come back too busy to answer, so nothing was saved: it runs on as it was |

Two more fields can be in the `details` of an error that a server is behind, whatever its code:

- `lacked_memory: true`: the server had too little memory, or a full Java heap, and that is why it failed or came
  before that. The message says which, and to set a larger `memory_mib`. A program with a setting of its own for the
  memory can name that one instead. It isn't there if the machine ran out of memory, not the server.
- `server_log: [string]`: of `log_tail`, the lines that the server itself logged, without the `paper: ` before them.
  In `log_tail` those of its VM (`fc: `, `serial: `) come first. It is absent if the server logged nothing, or if
  `log_tail` doesn't say whose its lines are: then there is only `log_tail`.

Every 503 (`daemon_unreachable`, `capacity_exhausted`, `infra_kvm_entry_failed`,
`download_failed`, `remote_fetch_failed`, `remote_store_failed`, `server_busy`) carries `Retry-After`. Exit code 0 means success. The exit codes 1–10 are all
used.

Notes on where codes come from:

- `daemon_unreachable` is mostly produced by the client, when it can't connect. The daemon itself
  returns it while it shuts down.
  Where `propel.service` on this Linux host has ended by itself, the client's message has the service's
  own last error (if the caller may read the journal, else systemd's result), where its log is, and how to
  start it again.
- `version_mismatch` is produced by the client: the build-id handshake of the macOS and Windows clients. The daemon
  returns it only when a guest speaks another control protocol.
- `unauthorized` comes only from the TCP listener.
- `snapshot_stale` is returned for every ineligible snapshot (an expired one included), unless one of
  the reasons is `unsupported`, which makes it `unsupported_snapshot`.

### The store lock

Requests that read or add to the daemon's store share it: a build (for its whole run, queued for
room included), `POST /v1/blobs`, `HEAD` and `GET /v1/blobs/…` (until the blob is open, not while
it streams), `POST /v1/plugins/resolve`, a spawn (until its restores have
reported), a reset, a checkpoint, plugins for a running instance, a hibernate, a volume's creation, a
push and a pull. `DELETE /v1/snapshots/{id}`, `POST /v1/snapshots/prune` (local) and
`POST /v1/snapshots/{id}/warm` take it alone, and so does `DELETE /v1/volumes/{id}` to remove the volume's hibernate snapshots (while the
store is shared, it leaves them to the next prune and still succeeds).

- **A sharing request waits for it:** while a removal, prune or warm holds the store, it waits up
  to 30 s for it to end (they are short), then fails with `409 in_use` and `details.kind:
  "store"`. A streamed build says it waits in one progress line (`waiting for the snapshot store:
  …`). A reset or a checkpoint waits before its `timeout_ms` starts; a hibernate waits at most 30 s
  or its `timeout_ms`, whichever ends first.
- **A request that takes it alone never waits for another request:** while one shares the store, it
  fails at once with the same `409 in_use` (`kind: "store"`). Builds and queued spawns can hold the
  store for minutes. Only the daemon's own short cleanup is waited for.
- Either way nothing the request is about has changed, so a client may send it again later.

## Backends

The daemon runs every VM on one backend, chosen once at start (`propel-engine serve --backend
auto|firecracker|gvisor|hvf`, `PROPEL_BACKEND`) and reported as `backend` in [Health](#health), in
`propel-engine doctor --json` and on every [Instance](#instance):

- **`firecracker`** — Firecracker microVMs on KVM. `auto` picks it wherever `/dev/kvm` works;
  `--backend firecracker` without KVM is `env_unsupported` with doctor's reason.
- **`gvisor`** — a gVisor (`runsc`) sandbox per instance, for hosts without KVM: `auto` picks it
  when KVM is missing and `sudo propel-engine setup` installed gVisor (setup installs it itself on a host
  without KVM, or with `--backend gvisor`, which also writes `serve --backend gvisor` into
  `propel.service`). `doctor` and `serve` say `no KVM: gVisor (no page sharing, ~1.5 GiB per
  Paper instance)`. With neither, `serve` exits `env_unsupported`. `propel-engine doctor --backend
  gvisor` checks gVisor on a host with KVM (plain `doctor` checks what `auto` picks there).
- **`hvf`** — microVMs of Propel's own on macOS (Apple's Hypervisor.framework): what `auto` means there, on
  any Apple silicon with macOS 15 or later. The other two are `env_unsupported` on a Mac, as this one is on
  Linux.

On `hvf`:

- the guest is the one Firecracker runs, with the same kernel; each VM is a process of its own, and its
  network is that process: it has no address of its own on the Mac;
- `memory_backing` is `"file-4k"`: every restore maps the snapshot's memory file copy-on-write, so clones
  share what they only read. The hot tier is that file (its `kind` is `"disk"`), there is no
  huge page pool (Health's `hugepages` stays at 0), and no request waits or is refused for lack of RAM:
  `--max-instances` is the only limit;
- a server costs the memory it uses, not what it may use, so its JVM starts with a small heap and gives
  back what it no longer needs; a recipe's `java.args` come after those options and win;
- a snapshot's `fingerprint.vmm.name` is `"propel-vm-host"`: snapshots of the other backends are
  ineligible here, and the other way round;
- not there yet, `env_unsupported` (exit 8): remote tiers. A checkpoint always writes its own hot tier
  (no `instances.checkpoint_lean`).

On gVisor:

- the platform is `systrap`, the network gVisor's own netstack (`--network=sandbox`), the root
  file system the snapshot's server image extracted once per image (`debugfs rdump`) under an
  in-memory overlay; `runsc checkpoint --compression=none` writes the snapshot,
  `runsc restore --background=false` restores it;
- `memory_backing` is `"memfd"`: each sandbox's memory is its own, nothing is shared between
  instances. Admission reserves, whatever [`--room`](#how-servers-are-counted) says, the snapshot's `memory_mib` per instance against
  `MemAvailable` − 512 MiB, less what live sandboxes were promised and their own cgroup's
  `anon` + `shmem` doesn't hold yet (Health's `hugepages` stays at 0); a hot tier written on
  tmpfs (a rehydrate from the disk tier) is admitted the same way first;
- a snapshot's `fingerprint.vmm.name` is `"gvisor"` (its `version` the runsc release), its
  `artifacts.pages_meta` is the checkpoint's page metadata, its hot tier is the uncompressed
  pages file on tmpfs and its disk tier the same zstd-1 chunks as Firecracker's. A Firecracker
  snapshot is ineligible on a gVisor daemon and the other way round (`fingerprint.vmm.name`);
- a restore runs no clock step: `timings_ms.step` is absent and `vmm_spawn` is `0` (`load` is
  `runsc restore` until the guest's control server answers); `stats.prep_ms` of a gVisor snapshot
  is `null` (no guest prep before the checkpoint);
- the guest's control server listens on TCP port 52 in the sandbox (reachable on the slot's
  address by root only: the host drops other users' connections to it); a recipe exposing port
  52 is refused at build, and a snapshot exposing it (a Firecracker one rebuilt with
  `--rebuild-stale`) at restore;
- a bake writes the server dir as a host directory (behind a `0700` parent) that is packed back
  into the image afterwards: the image's size bounds the result (`mke2fs` refuses a larger
  tree), not what the bake may write meanwhile;
- `env_unsupported` (exit 8): `--clock-offset` and `--clock-from snapshot` (a sandbox's clock is
  the host's), volumes and everything durable (`--volume`, `POST /v1/volumes`, `hibernate`,
  `wake`), `checkpoint` (`propel-engine snap`), and remote tiers (`push`, `pull`, `prune --remote`, a remote-only snapshot;
  `serve --remote-url` refuses to start). `PUT …/wake` is refused too, and an `asleep` instance
  a Firecracker daemon left stays asleep with no gateway. Everything else — spawn, reset
  (zero-kick included), exec, logs, metadata, network groups, prune — works as on Firecracker,
  except that prune keeps the other backend's snapshots (stale here: `fingerprint.vmm.name`)
  for a switch back; `snapshots rm` removes one.

## Capabilities (`features`)

[Health](#health)'s `features` lists what this daemon offers, decided by its build and its
[backend](#backends) and sorted. A client checks it before it plans around a capability instead
of trying a route and parsing the refusal. A daemon that predates the field sends none (read it
as an empty list).

| feature | what it means | `firecracker` | `gvisor` | `hvf` |
|---|---|---|---|---|
| `blobs` | `HEAD` / `GET` / `POST /v1/blobs` | yes | yes | yes |
| `guest.renew_entropy` | every restore renews the guest kernel's and the JVM's random state | yes | yes | yes |
| `instances.checkpoint` | `POST /v1/instances/{id}/checkpoint` (`propel-engine snap`) | yes | no | yes |
| `instances.checkpoint_lean` | with `memory_backing: "hugetlb-2m"`, a checkpoint short of memory stages on disk, or takes over its parent snapshot's hot tier, before it is refused; every answer says what it took ([`memory`](#post-v1instancesidcheckpoint)) | yes | no | no |
| `instances.clock_from` | `clock_from` on `POST /v1/instances`: a guest that goes on from the snapshot's own time | yes | no | yes |
| `instances.clock_offset` | `clock_offset_ms` on `POST /v1/instances` | yes | no | yes |
| `instances.metadata` | `PUT /v1/instances/{id}/metadata` and the guest [metadata service](#metadata-service) | yes | yes | yes |
| `instances.owner` | `owner` on `POST /v1/instances` and on an [instance](#instance): whose it is | yes | yes | yes |
| `instances.plugins` | [`POST /v1/instances/{id}/plugins`](#post-v1instancesidplugins): plugins for a server that runs already | yes | no | yes |
| `instances.reset_snapshot` | `snapshot` on [`POST /v1/instances/{id}/reset`](#post-v1instancesidreset): another snapshot at the same address; `wait_capacity_ms` there too | yes | yes | yes |
| `networks` | `/v1/networks`: one-way [network groups](#network-groups) | yes | yes | yes |
| `plugins.resolve` | `POST /v1/plugins/resolve` | yes | yes | yes |
| `snapshots.cool` | [`POST /v1/snapshots/{id}/cool`](#post-v1snapshotsidcool): a client says it no longer needs a snapshot in RAM | yes | yes | yes |
| `snapshots.fail_on_log` | `fail_on_log` on `POST /v1/snapshots`: a build stops at a log line that says it can't work | yes | yes | yes |
| `snapshots.layers` | [layered builds](recipe.md#layered-builds): `snapshot.layers` in a recipe, `layering` on a [snapshot](#snapshot), `?bases=true` on `GET /v1/snapshots` | yes | no | yes |
| `snapshots.prune_grace` | `grace_s` on `POST /v1/snapshots/prune`: unreferenced files changed (uploaded, asked for) within the grace are kept, so a [prune can run beside other work](#a-prune-beside-other-work) | yes | yes | yes |
| `snapshots.remote` | remote tiers: push, pull and restores paged from an [object store](#object-store) | yes | no | no |
| `snapshots.wait_capacity` | `wait_capacity_ms` on `POST /v1/snapshots`: a build [waits for room](#waiting-for-room) | yes | yes | yes |
| `volumes` | volumes made and used (`POST /v1/volumes`, a spawn's volume), hibernate, wake and [wake on join](#wake-on-join); listing and deleting volumes works on every backend | yes | no | yes |

What a backend lacks is exactly what its daemon refuses with `env_unsupported`: the daemon
checks each request against this same list.

A feature is what the backend can do, not whether it is configured: `snapshots.remote` says the
daemon can push, pull and page remote tiers, and Health's `remote` (present only with
`propel-engine serve --remote-url`) says whether an object store is set up to do it with.

Stability rules within API v1:

1. A name is `<area>.<capability>`: lowercase ASCII letters, `.` and `_`.
2. A name is never renamed or repurposed. A backend without the capability leaves it out.
3. A name is added only when a client would change what it does on its presence: a new route, a
   route only some backends serve, a guest behaviour a client relies on, or a request field an
   older daemon would silently ignore or refuse. An additive response field gets no feature.
4. `features` is additive and optional, so it keeps `Propel-Api: 1`. A breaking change bumps the
   API version instead.

## Machine CLI

The HTTP API is the integration contract. Of the `propel-engine` CLI, only these invocations are
part of it, with the same stability rules as the API (fields are only ever added); every other command's
output is for people. With `--json`, the result is one JSON object on stdout, progress goes to
stderr, and a failure is the [error body](#error-body) on stderr with its exit code.

| command | |
|---|---|
| `propel-engine connect --json [--no-start]` | where to reach the daemon (below) |
| `propel-engine uninstall [--force] [--purge] [--json]` | the reverse of `setup` (below) |
| `propel-engine setup --json [--ci]` | installs the runtime and the daemon (Linux), the runtime alone (macOS; no `system` in the answer, as nothing of the system is touched, but [`old_vm`](#propel-engine-uninstall---force---purge---json) where there is one), or the WSL2 distro with this build's daemon (Windows). On Linux, `system.daemon_exe` is the binary the service runs (the one setup ran as when it is root's alone in `/usr/local/bin` or `/usr/bin`, else setup's root-owned copy in `/usr/local/lib/propel`), `system.daemon_copy` is that copy's change (`created`, `updated`, `unchanged`; `null` without one), and `system.restart_pending` is `true` while the running daemon has yet to pick up a changed unit or runs another build than setup's (every setup run says so until it has): setup never restarts a busy daemon, or one it can't ask (`sudo systemctl restart propel.service` once it is idle) |
| `propel-engine doctor --json` | the host's readiness report. Its `memory_backing` is what a daemon started now would decide on: `mode`, `reason`, `warnings` and, where there is one, `fallback`, what a server or snapshot gets if the host has the memory but [can't make 2 MiB pages of it](#what-memory-is-made-of) |
| `propel-engine version --json` | this binary's version, build id and embedded digests; on a Mac that is set up also `e2fsprogs`, the directory of the programs that servers' disks are made with (absent if there are none) |
| `propel-engine vm config --json [--idle-timeout DUR\|off]` | the WSL2 distro, and how long it stays up unused (Windows, where one that isn't set up is `not_found`, exit 5; elsewhere `env_unsupported`, exit 8) |

The binary is `propel-engine` (it was `propel` before the front door CLI took that name). It runs
no plugins or modules: an unknown subcommand is a usage error (exit 2, `invalid_argument`).

Each `propelmc/engine` release publishes, beside the four `propel-engine-<target>` binaries, an
`engine.json` manifest (schema version 1):

```json
{
  "schema_version": 1,
  "version": "0.2.0",
  "build_id": "1e7c19e00000",
  "api": 1,
  "targets": {
    "x86_64-unknown-linux-musl": { "file": "propel-engine-x86_64-unknown-linux-musl", "sha256": "<64-hex>" },
    "aarch64-unknown-linux-musl": { "file": "propel-engine-aarch64-unknown-linux-musl", "sha256": "<64-hex>" },
    "aarch64-apple-darwin": { "file": "propel-engine-aarch64-apple-darwin", "sha256": "<64-hex>" },
    "x86_64-pc-windows-msvc": { "file": "propel-engine-x86_64-pc-windows-msvc.exe", "sha256": "<64-hex>" }
  }
}
```

`api` is the API major version the binaries serve (`GET /v1/health` `.api`, `version --json`
`.api`). `SHA256SUMS` lists the same binaries, and both files are signed with the release key
(`engine.json.minisig`, `SHA256SUMS.minisig`, minisign), whose public half is
[`.github/minisign.pub`](../.github/minisign.pub): verify a signature before trusting the file's
URLs or hashes.

### `propel-engine connect --json [--no-start]`

Run once when a client starts, when its cached endpoint stops answering, or after a `401`: it
reports where the daemon is, and starts it unless `--no-start`. It is short-lived (no proxy, no
resident agent). On a Linux host with `--host http://127.0.0.1:7171`:

```json
{
  "api": 1,
  "running": true,
  "endpoint": "http://127.0.0.1:7171",
  "token_file": "/var/lib/propel/api-token",
  "engine": {"version": "0.2.0", "build_id": "1e7c19e00000"},
  "backend": "firecracker",
  "features": ["blobs", "guest.renew_entropy", "instances.checkpoint", "instances.checkpoint_lean",
               "instances.clock_from", "instances.clock_offset", "instances.metadata",
               "instances.owner", "instances.plugins", "instances.reset_snapshot", "networks",
               "plugins.resolve", "snapshots.cool", "snapshots.fail_on_log", "snapshots.layers",
               "snapshots.prune_grace", "snapshots.remote", "snapshots.wait_capacity", "volumes"]
}
```

| field | |
|---|---|
| `api` | the API version this binary speaks |
| `running` | the daemon answered. `false` only with `--no-start` |
| `endpoint` | `unix:PATH` or `http://HOST:PORT` |
| `token_file` | the file holding the bearer token for an `http://` endpoint, read it per connection. `null` for a Unix socket (it needs none), when `PROPEL_API_TOKEN` supplies the token, and for an `http://` `--host` when no token file can be read |
| `engine` | `{version, build_id}`: the daemon's when it runs, else this binary's (what a start runs) |
| `backend` | the daemon's [backend](#backends); `null` when not running |
| `features` | the daemon's [features](#capabilities-features); `[]` when not running |

`connect` never prints the token itself, so it never ends up in a log or captured output.

- **Linux.** The endpoint is the daemon's socket (`unix:/run/propel/propel.sock`), or `--host` /
  `PROPEL_HOST` (an `http://` host names the token file read for it: `$PROPEL_HOME/api-token`,
  else `~/.propel/api-token`, the first that can be read). `connect` asks `GET /v1/health`, which
  socket activation answers by starting the daemon. With `--no-start` it never starts one: on the
  socket `propel.socket` listens on (the default, or `unix:/run/propel/propel.sock` named by
  `--host`) with `propel.service` installed, it asks systemd first (`systemctl show -p
  ActiveState --value propel.service`) and reports `inactive`, `failed` or `deactivating` as
  `running: false` without connecting (any other answer, `activating` included, or a `systemctl` that can't be
  asked, and it asks the daemon). A socket nothing listens on is `running: false` too.
- **macOS.** The endpoint is the daemon's socket
  (`$PROPEL_HOME/run/propel.sock`, as `unix:` and its absolute path) and `token_file` is `null`. `connect` starts the daemon, and
  replaces an idle one of another build; with `--no-start` neither, and none is `running: false`.
- **Windows.** The endpoint is the token-authenticated TCP API of the daemon in the WSL2 distro
  (`http://127.0.0.1:7171`) and `token_file` its mirrored token
  (`%LOCALAPPDATA%\propel\api-token`, owner-only). `connect` starts a sleeping distro (progress lines
  on stderr), upgrades an idle daemon of another build, and mirrors the token again, so a client
  that got `401` (a distro set up again has a new token) runs `connect` and reads the file once more.
  `--no-start` changes nothing: no distro started, no daemon upgraded (one of another build is
  reported as it is), and no token mirrored, so it never repairs a rotated token: after a `401`,
  run `connect` without `--no-start`. A sleeping distro (or a daemon that doesn't answer yet) is
  `running: false` and left as it is; a stale mirrored token there is `unauthorized`.
- **Errors.** `daemon_unreachable` (exit 3): nothing set up (`propel-engine setup` first), or a daemon
  that doesn't answer. `version_mismatch` (exit 3): a daemon of another API version (`--no-start`
  too, on every platform), or (macOS, Windows, without `--no-start`) a busy daemon of another build. `unauthorized` (exit 3): a wrong
  token for `--host`, or a stale mirrored one under `--no-start`.

### `propel-engine uninstall [--force] [--purge] [--json]`

Removes what `propel-engine setup` installed on this host. It never removes the daemon `--host` /
`PROPEL_HOST` names: naming another one (anything but Linux's own `unix:/run/propel/propel.sock`)
is refused with `invalid_argument` (exit 2). A second run finds nothing to remove and succeeds. `--purge` means the same on every host: the daemon's data
(snapshots, images, volumes) goes too; without it, whatever holds that data stays.

- **Linux** (root): refused with `in_use` (exit 2, hint `sudo propel-engine uninstall --force`) while the
  daemon is busy (Health's `busy`: instances, builds, background jobs, network groups); an idle
  or stopped daemon is asked without being started, and one that can't be asked is refused with
  `daemon_unreachable` (exit 3, hint `sudo propel-engine uninstall --force`).
  Then `propel.socket` and `propel.service` are stopped and disabled, `/usr/local/lib/propel`
  (Propel's own: the root-owned copy of the binary, with anything else in it) is removed, then
  the units, their drop-ins and links, the udev rule and the modprobe option
  (`systemctl daemon-reload`; with a rule, `udevadm control --reload-rules`, `udevadm trigger
  --name-match=kvm` and `udevadm settle`, so `/dev/kvm` gets its default mode back at once). The
  `propel` group stays. The daemon's own directories, `/var/lib/propel` and `/run/propel`, stay
  unless `--purge` (never a `PROPEL_HOME` or `PROPEL_RUN_DIR` of the caller's environment);
  `--purge` unmounts the daemon's own mounts inside them (source `propel`) and removes both. It
  refuses with `env_unsupported` (exit 8), before anything is stopped, a directory that is a
  mount point or a symlink itself, one with anything else mounted inside it, or a host whose
  `/proc/self/mountinfo` can't be read (mounts are matched by the directory's path and its
  resolved one). A daemon that was started by hand is to be ended first (`in_use`, exit 2). Not root: `env_unsupported` (exit 8). Without `--purge`, the human output says
  the data was kept when `/var/lib/propel` exists.
- **macOS**: refused with `in_use` (exit 2, hint `propel-engine
  uninstall --force`) while the daemon is busy; else the daemon is stopped, and once it has saved its
  worlds and is gone, the runtime and the run directory go (not one that `PROPEL_RUN_DIR` names), and
  with `--purge` the snapshots, images and volumes too. Without it they stay, and a later
  `propel-engine uninstall --purge` still removes them. The Lima VM of version 0.3 and earlier stays
  either way, with its worlds: while it is there, `old_vm` says so. A home that `setup` never ran in
  stays as it is.
- **Windows**: the `propel` distro holds every snapshot, image and volume, so an existing one is
  deleted only with `--purge`: without it, `invalid_argument` (exit 2, hint `propel-engine uninstall
  --purge`). It is refused with `in_use` (exit 2) while its daemon is busy (asked even when the distro
  isn't listed as running), and with `daemon_unreachable` (exit 3) while it runs but its daemon can't
  be asked (both hint `--force`); a sleeping distro runs nothing. Then the distro is deleted, as
  `propel-engine vm destroy --force` does, with the mirrored token, and with `--purge` also the rootfs
  download, and the distro's and cache directories when that empties them (never a directory with
  anything else in it). With no distro (never set up, or WSL no longer installed) the leftovers go
  without `--purge`; the distro is found even when the client's directory is gone (WSL registers it
  machine-wide). The bridge's lock file stays.

```json
{
  "schema": "propel.uninstall/v1",
  "vm": null,
  "units": ["propel.socket", "propel.service"],
  "removed": ["/usr/local/lib/propel/propel-engine", "/usr/local/lib/propel", "/etc/systemd/system/propel.service", "/etc/systemd/system/propel.socket"],
  "purged": []
}
```

`vm` is `{name, deleted}` on Windows (`deleted: false` when there was no distro) and `null` elsewhere,
`units` the systemd units stopped and removed (Linux), `removed` every file and directory removed, and
`purged` what `--purge` removed (the daemon's data on Linux and macOS, the bridge's state on Windows).

`old_vm` is only there on a Mac that has the Lima VM of an earlier version, which nothing uses any more:
`{path, stop, delete, docs}`. `stop` is the shell command that stops it (servers may still run in it),
`docs` says how to save a world from it. `delete` is the shell command that deletes it **with every
world and snapshot in it**: show it with those words, and never run it unasked.

## Routes

| method & path | request | success | notable errors |
|---|---|---|---|
| `GET /v1/health` | — | `200` [Health](#health) | none (never fails) |
| `HEAD /v1/blobs/sha256:{hex}` | — | `200` present / `404` absent (no body) | `400` malformed digest, `409` ([store](#the-store-lock), no body) |
| `GET /v1/blobs/sha256:{hex}` | — | `200` the blob's bytes | `400` malformed digest, `404` absent, `409 in_use` ([store](#the-store-lock)) |
| `POST /v1/blobs` | raw bytes + `Propel-Sha256` header | `201` `{"sha256","bytes"}` | `400` missing header or hash mismatch, `409 in_use` |
| `POST /v1/plugins/resolve` | [ResolvePluginsRequest](#post-v1pluginsresolve) | `200` [ResolvePluginsResponse](#post-v1pluginsresolve) | `400` (a malformed request, a local path), `422 recipe_invalid` (an unknown project or version, a bad `lock`), `409 in_use`, `503 download_failed` |
| `POST /v1/snapshots` | [CreateSnapshotRequest](#post-v1snapshots) | `201` Snapshot, `200` Snapshot with `cached: true`, or an NDJSON stream | `422 recipe_invalid`, `400`, `409 in_use`, `503 capacity_exhausted` / `download_failed`, `500 boot_failed` / `step_failed` |
| `GET /v1/snapshots` | `?bases=true` | `200` `[Snapshot]` | `400` |
| `GET /v1/snapshots/{id}` | — | `200` Snapshot | `404` |
| `DELETE /v1/snapshots/{id}` | `?force=true` | `200` `{"removed":[id],"freed_bytes"}` | `409 in_use`, `404` |
| `POST /v1/snapshots/prune` | [PruneRequest](#post-v1snapshotsprune) | `200` prune report (remote: [RemotePruneResponse](#remote-gc)) | `400`, `409 in_use`, `503 remote_store_failed` |
| `POST /v1/snapshots/{id}/warm` | — | `200` warm report | `404`, `409 in_use`, `500 restore_failed` |
| `POST /v1/snapshots/{id}/cool` | — | `200` [cool report](#post-v1snapshotsidcool) | `404` |
| `POST /v1/snapshots/{id}/push` | [PushRequest](#post-v1snapshotsidpush) | `200` Snapshot | `400` (no object store, no disk tier), `404`, `409 in_use` (`drop_local` while live instances restore from it; the [store](#the-store-lock)), `503 remote_store_failed` |
| `POST /v1/snapshots/pull` | [PullRequest](#post-v1snapshotspull) | `201` Snapshot (new here), `200` Snapshot (already here) | `400` (no object store for an id, a different snapshot under that id here), `404`, `409 in_use` ([store](#the-store-lock)), `503 remote_store_failed` / `remote_fetch_failed` |
| `POST /v1/instances` | [CreateInstanceRequest](#post-v1instances) | `201` Instance (`count: 1`) or `[Instance]` (`count > 1`) | `400`, `404`, `409 snapshot_stale` / `unsupported_snapshot` / `name_conflict` / `in_use`, `503 capacity_exhausted` / `infra_kvm_entry_failed`, `500 restore_failed` / `step_failed` / `flush_failed` (a `replace` whose holder's world couldn't be saved) / `internal` (a `volume` looked up while a volume record is unreadable) |
| `GET /v1/instances` | `?all=true` | `200` `[Instance]` | |
| `GET /v1/instances/{id}` | — | `200` Instance | `404` |
| `POST /v1/instances/{id}/reset` | `{"snapshot"?, "timeout_ms"?, "wait_capacity_ms"?}` | `200` Instance (the new one) | `404` (also an `asleep` or `stopped` one: not running), `409 durable_ineligible` (a live volume-backed one) / `in_use` ([store](#the-store-lock), or an extra port [another snapshot](#a-reset-into-another-snapshot) needs), `409 snapshot_stale` / `unsupported_snapshot`, `503 capacity_exhausted`, `500 restore_failed` |
| `POST /v1/instances/{id}/checkpoint` | [CheckpointRequest](#post-v1instancesidcheckpoint) | `201` [CheckpointResponse](#post-v1instancesidcheckpoint) | `400`, `404` (not running), `409 durable_ineligible` (a volume-backed one) / `in_use` (players still listed; it is loading plugins, or in another checkpoint; the [store](#the-store-lock)), `422 plugin_load_failed` (plugins failed in it before), `503 capacity_exhausted` / `server_busy` / `remote_fetch_failed`, `500 restore_failed` / `guest_crashed` |
| `PUT /v1/instances/{id}/metadata` | any JSON (≤ 64 KiB; empty body: `{}`) | `200` `{"version": n}` | `400` (too big, not JSON), `404`, `409 in_use` (not `ready`: asleep, stopped, starting) |
| `POST /v1/instances/{id}/plugins` | [LoadPluginsRequest](#post-v1instancesidplugins) | `200` [LoadPluginsResponse](#post-v1instancesidplugins) | `400` (these can't be loaded late), `404` (not running, or a blob that wasn't uploaded), `408 timeout` (the guest didn't take the files), `409 durable_ineligible` (a volume-backed one) / `in_use`, `422 plugin_load_failed`, `500 internal`, `501 env_unsupported` (not Paper or Purpur, still starting, or too little room) |
| `POST /v1/instances/{id}/exec` | [ExecRequest](#post-v1instancesidexec) | `200` console or shell result | `400`, `404`, `408 timeout`, `422 expect_not_matched`, `501 env_unsupported` |
| `GET /v1/instances/{id}/logs` | `?from=N&follow=true` | `200` NDJSON of LogEvent | `404` |
| `DELETE /v1/instances/{id}` | `?ignore_missing=true`, `?force=true` | `200` `{"id","state":"gone"}` | `404`, `500 flush_failed` (a world it could not save; still running) |
| `POST /v1/instances/{id}/hibernate` | [HibernateRequest](#post-v1instancesidhibernate) | `200` Instance (`asleep`) or an NDJSON stream | `404`, `409 durable_ineligible` / `in_use` (players; the [store](#the-store-lock)) / `snapshot_stale`, `503 server_busy` / `capacity_exhausted` / `remote_fetch_failed`, `500 flush_failed` / `guest_crashed` |
| `POST /v1/instances/{id}/wake` | [WakeRequest](#post-v1instancesidwake) | `200` Instance (`ready`) | `400` (an instance without a volume, or a `failed`/`crashed` one), `404`, `408 timeout` (it never settled out of `hibernating`), `409 in_use`, `503 capacity_exhausted` / `remote_fetch_failed` / `remote_store_failed`, `500 boot_failed` |
| `PUT /v1/instances/{id}/wake` | [WakePolicy](#wake-on-join) | `200` Instance | `400` (a bad policy), `404`, `409 durable_ineligible` (an instance without a volume) |
| `POST /v1/volumes` | [CreateVolumeRequest](#post-v1volumes) | `201` [Volume](#volume) | `400`, `404`, `409 name_conflict` / `durable_ineligible` (a checkpoint, a Folia or Velocity server) / `in_use` ([store](#the-store-lock)), `503 capacity_exhausted` (a [layered](recipe.md#layered-builds) snapshot's own server image has to be made first, and for 5 minutes there was no room for that) |
| `GET /v1/volumes` | — | `200` `[Volume]` | |
| `GET /v1/volumes/{id}` | — | `200` Volume | `404`, `500 internal` (a name or prefix while a volume record is unreadable) |
| `DELETE /v1/volumes/{id}` | `?force=true` | `200` `{"id","instances_removed":[id]}` | `404`, `409 in_use` |
| `POST /v1/networks` | [CreateNetworkRequest](#post-v1networks) | `201` [Network](#network) | `400`, `404` (an instance not running), `409 name_conflict` / `in_use` (an instance already in a network) |
| `GET /v1/networks` | — | `200` `[Network]` | |
| `GET /v1/networks/{id}` | — | `200` Network | `404` |
| `DELETE /v1/networks/{id}` | — | `200` Network (as it was) | `404` |
| *reserved v0.2* | `/v1/proxies…` | — | `501 not_implemented` |

### `GET /v1/health`

This route is cheap and never fails. It returns the [Health](#health) object. Clients use its
`build_id` to compare against `propel-engine version --json`.

### Blobs

Blobs carry a recipe's local inputs (`path` plugins, `files`, the `world` directory's deterministic
tar) from the client to the daemon, and the jars of [resolved plugins](#plugins) back. They are
content-addressed by sha256. A blob that no snapshot's recipe uses stays until a
[prune](#post-v1snapshotsprune) after its grace: `HEAD`, `GET` and `POST` each renew it ([a prune
beside other work](#a-prune-beside-other-work)). Whoever may use the API can read every blob whose
digest they know, Velocity's forwarding secret included (its digest is in `propel.lock`).

#### `HEAD /v1/blobs/sha256:{hex}`

Checks whether a blob is already stored, so the client can skip the upload, and renews its
prune grace as an upload would. The path segment takes `sha256:<64 hex digits>` or the bare hex.
The answer has the status and headers of the `GET` below, and never a body. It waits for a
removal, prune or warm holding the [store](#the-store-lock) (`409 in_use` past the wait).

| status | meaning |
|---|---|
| `200` | present; `Content-Length` is its size |
| `404` | absent |
| `400` | not a sha256 digest |
| `409` | a removal, prune or warm held the [store](#the-store-lock) for as long as it waits |

#### `GET /v1/blobs/sha256:{hex}`

The blob itself, streamed from the store. The path segment is the same as for `HEAD`.

| status | body |
|---|---|
| `200` | the blob's bytes: `Content-Type: application/octet-stream`, with its exact `Content-Length` |
| `400 invalid_argument` | not a sha256 digest |
| `404 not_found` | absent, with `details: {"kind":"blob","id":"sha256:<hex>"}` |
| `409 in_use` | a removal, prune or warm held the [store](#the-store-lock) for as long as it waits |

A blob that can't be read to its end cuts the connection before `Content-Length` bytes were sent. A
download that has started is finished even when the blob is removed meanwhile.

#### `POST /v1/blobs`

The body is the blob's raw bytes, streamed. There is no size limit.

| header | |
|---|---|
| `Propel-Sha256` | required: `sha256:<hex>` or bare hex. The body must hash to it |

| status | body |
|---|---|
| `201` | `{"sha256": "<bare hex>", "bytes": <n>}` |
| `400 invalid_argument` | the header is missing or malformed, the body doesn't hash to it, or the body failed mid-upload. Nothing is stored |
| `409 in_use` | a snapshot removal, prune or warm held the [store](#the-store-lock) for as long as the upload waits |

### Plugins

#### `POST /v1/plugins/resolve`

Turns remote plugins into jars in the store, the way a [build](#post-v1snapshots) of a recipe that
names them does: the same sources and checks, the same lock pins, and no download of a jar that the
store has (a Modrinth jar is found by the sha512 that Modrinth publishes). It is for a client that
needs the jars themselves: each is then served by [`GET /v1/blobs/{sha256}`](#get-v1blobssha256hex).

**Request (`ResolvePluginsRequest`, strict):**

| field | type | default | |
|---|---|---|---|
| `server_type` | string | required | the server the plugins are for: `paper`, `folia`, `purpur`, `fabric` or `velocity`, or a recipe's `server.type` (`paper@26.3`; a build or loader it pins changes nothing here). It decides which Modrinth versions fit. For Fabric, the plugins are mods, and the version filters them; without one, the version of a Fabric `lock` does, else none |
| `plugins` | array | required | what to resolve (below); may be empty |
| `lock` | string | none | the text of a `propel.lock`. A Modrinth plugin (or Fabric mod) that it pins for this server is taken as pinned, without asking Modrinth; the rest is resolved anew |
| `offline` | bool | `false` | use the `lock` and the store alone. A Modrinth plugin without a pin, or a jar that isn't in the store, is `download_failed` |

A plugin is one of:

- `"modrinth:<project>@<version>"`: an exact version, as in a recipe;
- `{"url": "https://…/Name-1.0.jar", "sha256": "sha256:<hex>"}` (or the bare hex), both required.

A local path is refused: the daemon never reads one.

```json
{"server_type": "paper@26.2",
 "plugins": ["modrinth:bkcommonlib@2.0.2",
             {"url": "https://cdn.modrinth.com/data/P1OZGk5p/versions/yUv4dWFN/ViaVersion-5.13.1.jar",
              "sha256": "sha256:8c3ddd053a536b77f1a7fedb2846b08c216000f9dd6f40e3f2980ef28938a29f"}]}
```

**Response (`ResolvePluginsResponse`):** `200`, once every jar is in the store, with one entry per
requested plugin, in the request's order.

| field | type | |
|---|---|---|
| `plugins[].filename` | string | the jar's file name, never a path: what a build installs it as in `plugins/` (or `mods/`) |
| `plugins[].sha256` | string | `sha256:<hex>` |
| `plugins[].bytes` | integer | its size |

```json
{"plugins": [{"filename": "BKCommonLib-2.0.2-2034.jar",
              "sha256": "sha256:8fce8623ef5f3a94293798d6ec1bec569bf062eae78aa3591637e2fe3639b7c7",
              "bytes": 9480633},
             {"filename": "ViaVersion-5.13.1.jar",
              "sha256": "sha256:8c3ddd053a536b77f1a7fedb2846b08c216000f9dd6f40e3f2980ef28938a29f",
              "bytes": 6609382}]}
```

**Errors.** Every plugin is looked up before any jar is downloaded: the error is the first failed lookup
in the request's order, else the first failed download. Nothing is returned for the others; jars that
were downloaded stay in the store.

| code | when |
|---|---|
| `400 invalid_argument` | malformed JSON, an unknown field or server software, a plugin that isn't one of the two forms or is a local path. The message names every plugin that can't be one (`plugins[2]: …`); one of another JSON shape fails the whole body (`request body: …`) |
| `422 recipe_invalid` | Modrinth has no such project or version for this server, a plugin can't run on Folia, two different jars have one file name, a file name (Modrinth's or the `lock`'s) is no plain `.jar` name, or `lock` isn't a lock |
| `409 in_use` | a snapshot removal, prune or warm held the [store](#the-store-lock) for as long as the resolve waits |
| `503 download_failed` | an API or a download failed after its retries, or a jar isn't what its digest says |

The request isn't cancelled when its client leaves: what it downloads is there for the next one.
The answer renews each jar's prune grace: a prune removes them only once that has passed (`404`
then; resolve them again).

### Snapshots

A **Snapshot** is the full `propel.snapshot/v1` manifest (spec §2.2), with this host's view
of it added at the top level. See [Snapshot](#snapshot).

#### `POST /v1/snapshots`

Builds a snapshot: resolve → bake (cached) → boot → warmup → settle → prep → snapshot → hot tier
→ commit. If an identical eligible snapshot already exists, it is returned instead.

**Request (`CreateSnapshotRequest`):**

| field | type | default | |
|---|---|---|---|
| `recipe` | string or object | required | the `propel.toml` **text**, plugin shorthand allowed (`plugins = ["modrinth:luckperms@5.5.71"]`). Or the recipe as a JSON object in the **full schema**: the object form doesn't expand shorthand. Validated for a build, `eula = true` included |
| `name` | string | the recipe's `name` | `[a-z0-9][a-z0-9._-]{0,62}`, not starting with `snp_` |
| `store` | `"disk"` \| `"memory"` | `"disk"` | `disk`: the hot tier, plus a compressed disk tier written in the background. `memory`: the hot tier only, which a reboot loses |
| `force` | bool | `false` | build anew even if an identical eligible snapshot exists |
| `max_age_s` | integer | the recipe's `snapshot.max_age` | at least 60 |
| `locked` | bool | `false` | fail (`422 recipe_invalid`) if the resolution would change `lock` |
| `lock` | object or string | none | the client's `propel.lock`, as JSON or as its TOML text. It pins remote inputs. Without it, a pinned server build whose jar the store has resolves with no network all the same ([recipe.md](recipe.md#how-inputs-are-resolved)) |
| `origin` | string | none | the recipe's path on the client, used in messages |
| `inputs` | object | none | the recipe's local inputs, uploaded as blobs first (below) |
| `wait_capacity_ms` | integer | `0` | `0`: when there is no room for one of the build's VMs, fail at once with `503 capacity_exhausted`. `> 0`: wait for room, queued in FIFO order with spawns, for up to this long from the request's arrival, then fail the same way ([below](#waiting-for-room)). Only a daemon with the [`snapshots.wait_capacity`](#capabilities-features) feature knows the field: an older one refuses it as unknown |
| `fail_on_log` | `[string]` | `[]` | regular expressions (Rust `regex` syntax): as soon as the snapshot VM's server logs an ANSI-stripped line one of them matches, before it is ready, the build fails with `500 boot_failed`: the message has the line, `details.log_tail` what was logged from it on (for 1 s more, so a stack trace is in it). A bake's log isn't matched. An identical snapshot already built is reused whatever its boot logged. Only a daemon with the [`snapshots.fail_on_log`](#capabilities-features) feature knows the field |

`inputs` (`UploadedInputs`, strict) maps the recipe's array indexes, written as JSON object keys,
to blob digests:

| field | type | |
|---|---|---|
| `plugins` | `{"<i>": [{"name": "X.jar", "sha256": "<hex>"}]}` | the jars of `path` plugin `plugins[i]`, in the client's expansion order. A `name` must be a plain `*.jar` file name |
| `files` | `{"<i>": "<hex>"}` | the sha256 of `files[i].src` |
| `world` | `"<hex>"` | the sha256 of the world directory's deterministic tar |

The daemon never reads local paths. A recipe with local inputs whose blob is missing from `inputs`
fails with `400 invalid_argument`: `inputs.files[0]: missing`, or `blob sha256:… was not uploaded
(POST /v1/blobs first)`.

```json
{"recipe": "[server]\ntype = \"paper@26.3#273\"\neula = true\n", "name": "lp-demo", "store": "disk"}
```

##### Waiting for room

A build boots up to two VMs: the bake's (the guest's memory) unless its image is cached or the
build is [single-boot](recipe.md#single-boot-builds), then the snapshot's (the guest's memory and
16 MiB for its state, plus as much again for the staging copy of its memory). Each is admitted
against RAM just before it boots, after the resolve, the downloads and the packing, which run
beside other requests. Short of room, idle hot tiers are evicted first, as for a spawn. If that is
not enough for the staging copy, it goes to the store's disk, as a checkpoint's
[`disk`](#a-checkpoints-memory) staging does: with the same 512 MiB left free, and only where
`memory_backing` is `hugetlb-2m` or `file-4k` (elsewhere the copy becomes the hot tier, which is RAM). The VM alone then needs
RAM: 2576 MiB for a 2 GiB guest, with the 512 MiB kept free for the host, rather than 4624. The
build is then slower by what the disk needs to write and read the memory, and one `progress` line
says so. The snapshot's `stats.staging` says which it was, `"ram"` or `"disk"` (on macOS
always the latter, where the hot tiers are). If even that is not enough:

- with `wait_capacity_ms: 0`, the build fails at once with `capacity_exhausted` (a `503`, or a
  stream's `error` line), its `details` the shortfall (`resource` starts with `build RAM`, `unit`
  `MiB`). So does a build that would only queue behind a request already waiting for room, even
  with room for itself: the `details` are then that request's shortfall, in its unit (`pages`,
  `MiB`, `slots` or `instances`);
- otherwise it waits in the daemon's capacity queue, in arrival order with spawns (counted in
  Health's `capacity_waiters`), and retries whenever room is freed, and every second. Each VM's
  admission queues anew, at the back (so a spawn that arrived during the bake goes before the snapshot VM); one
  deadline, `wait_capacity_ms` from the request's arrival, covers both. For each VM it waits for, a
  streaming build sends one `progress` line saying what for, in the phase it waits in (`bake` or
  `boot`), then only keepalives until it goes on:
  `{"event":"progress","phase":"boot","msg":"waiting for room: needs 2576 MiB, 1280 MiB available"}`
  (`queued behind a request that needs …` when it waits behind another). At the deadline it fails
  with `capacity_exhausted` and the shortfall it last met: its own, or, still queued, that of the
  request ahead of it (as a spawn's). A client that goes away while the build waits takes it out
  of the queue.

The snapshot's memory then takes over the room of the VM it came from, so there is normally nothing to
wait for. If the host ran short meanwhile all the same, a build with a `wait_capacity_ms` waits for
it too rather than throw its finished boot away (a `progress` line in phase `hot`), and nothing
queued is admitted before it: until its deadline, or 15 s if that is nearer or past. One without
gets 2 s, as another build's VM may be ending just then.

```json
{"error": {"code": "capacity_exhausted",
  "message": "capacity exhausted: build RAM (2064 MiB for it + 512 MiB kept free for the host) needs 2576 MiB, 1280 MiB available",
  "retryable": true,
  "details": {"resource": "build RAM (2064 MiB for it + 512 MiB kept free for the host)",
              "unit": "MiB", "need": 2576, "available": 1280, "retry_after_s": 1}}}
```

**Response (blocking):** `201` and the new Snapshot. If a cached snapshot was returned, the status
is `200` and the Snapshot has `"cached": true`. A build's response also carries `lock` (this
resolution's lock, to write to `propel.lock`) and `lock_changed`. `lock_changed` is `true` when
`lock` differs from the request's lock, or when the request sent none.

**Response (streaming, `Accept: application/x-ndjson`):** `200`, then `BuildEvent` lines tagged by
`event`:

| event | fields | |
|---|---|---|
| `progress` | `phase`, `msg?`, `pct?` | a phase started or reported something. Keepalives repeat the latest phase without `msg`. The daemon never sends `pct` |
| `result` | `snapshot` | the final Snapshot. Always the last line on success |
| `error` | `error` | the [error object](#error-body). Always the last line on failure |

The phases, in order: `resolve`, `bake`, `boot`, `warmup`, `settle`, `prep`, `snapshot`, `hot`,
`commit`. Phases can be skipped: a cached snapshot goes straight from `resolve` to `commit`.

A stream reconstructed from a captured build's progress lines (the `result` snapshot is
shortened):

```
{"event":"progress","phase":"resolve","msg":"resolving the recipe"}
{"event":"progress","phase":"resolve","msg":"Resolving Paper 26.3 build 273 (Fill v3)"}
{"event":"progress","phase":"resolve","msg":"Resolving modrinth:luckperms@5.5.71"}
{"event":"progress","phase":"bake","msg":"cached image sha256:db93c9ec73d9"}
{"event":"progress","phase":"boot","msg":"booting the snapshot VM"}
{"event":"progress","phase":"boot","msg":"ready in 12.4 s (Paper Done 8.1 s)"}
{"event":"progress","phase":"warmup","msg":"[1/1] lp creategroup base"}
{"event":"progress","phase":"warmup","msg":"warmup join as PropelWarmup (protocol 777)"}
{"event":"progress","phase":"warmup","msg":"joined in … ms, stayed … s for … chunks; waiting for PropelWarmup to leave"}
{"event":"progress","phase":"warmup","msg":"running 300 ticks at once, so PropelWarmup's chunks unload"}
{"event":"progress","phase":"warmup","msg":"removed what PropelWarmup left: world/players/data/eb5abcb6-ece6-3229-9839-f210e856f29f.dat, …, usercache.json"}
{"event":"progress","phase":"settle","msg":"settling 0.5 s"}
{"event":"progress","phase":"settle"}
…
{"event":"progress","phase":"prep","msg":"GC.run + drop_caches"}
{"event":"progress","phase":"snapshot","msg":"pause + snapshot/create"}
{"event":"progress","phase":"hot","msg":"2048 MiB → hugetlbfs"}
{"event":"progress","phase":"commit","msg":"snp_01M9FRCN4W4823QYAN6T0J7J6E"}
{"event":"result","snapshot":{"id":"snp_01M9FRCN4W4823QYAN6T0J7J6E","name":"lp-demo",…,"eligible":true,"ineligible_reasons":[]}}
```

`msg` texts are for people and are not stable, except how three of them start: `waiting for room`
([above](#waiting-for-room)), `short of memory: `, in phase `prep`, when a started server has hardly any
memory left before anyone plays, and `building again: `, in phase `resolve`, when a snapshot has the
build's name and can't be reused: `building again: the snapshot "lobby" was built by another version
of the Propel runtime`.

#### `GET /v1/snapshots`

`200` and every snapshot in the store, oldest first. A snapshot directory whose manifest is missing
or unusable is listed as `{"id": …, "state": "broken", "error": "<why>", "eligible": false,
"ineligible_reasons": []}`. `error` is `"no manifest"` when the manifest is missing.

The bases of [layered builds](recipe.md#layered-builds) are Propel's own and not among them. With
`?bases=true` they are, each with its [`base`](#snapshot). Under their ids the other routes take them as they
take any snapshot, but for [push](#post-v1snapshotsidpush): a base stays where it was made.

#### `GET /v1/snapshots/{id}`

`200` Snapshot. Returns `404 not_found` when no snapshot matches.

#### `DELETE /v1/snapshots/{id}`

| query | default | |
|---|---|---|
| `force` | `false` | kill the live instances restoring from it first |

`200` `{"removed": ["snp_…"], "freed_bytes": <n>}`. A snapshot that a live (or queued) spawn
restores from is never removed. Without `force`, that is `409 in_use` with
`details.dependents` = the instance ids. The removal takes the [store](#the-store-lock)
exclusively without waiting, so a running build or a spawn still holding the store makes it
`409 in_use` (`kind: "store"`) at once too. See the captured examples under [Errors](#errors).

A snapshot that can't be read, that a newer version of Propel made, or whose files are recorded in another
place (a home that was moved) is removed too, by its id or the start of it that `snapshots ls` shows. A prune
keeps those, and collects nothing meanwhile that they may need.

#### `POST /v1/snapshots/prune`

**Request (`PruneRequest`, strict; every field optional, an empty body is fine):**

| field | type | default | |
|---|---|---|---|
| `keep_expired` | bool | `false` | keep snapshots past their `expires_at` (removed otherwise) |
| `keep_stale` | bool | `false` | keep stale snapshots: ineligible on this host for a reason other than expiry (removed otherwise) |
| `expired` | bool | absent | how older clients, which always sent it, asked for expired snapshots' removal: `false` keeps them as it did then; absent or `true`, they are removed. `true` with `keep_expired` is `400` |
| `stale` | bool | absent | the same for stale snapshots; `true` with `keep_stale` is `400` |
| `keep_last` | integer | none | keep the N snapshots of each name that were built last (unnamed ones group by recipe). A checkpoint counts as built when it was made or, if that is later, when a build last answered with the snapshot it came from: it is never removed in favour of that one. The snapshot that the name means is kept besides, if it isn't among them. `0` is `400` |
| `dry_run` | bool | `false` | report what would be removed and change nothing |
| `verify` | bool | `false` | verify every snapshot's files in full (sha256 of the vmstate, the images and each disk-tier chunk) and remove the corrupt ones |
| `grace_s` | integer | `600` | keep unreferenced recipes, images, blobs and caches changed less than this many seconds ago ([below](#a-prune-beside-other-work)); `0` removes them all. Only a daemon with the [`snapshots.prune_grace`](#capabilities-features) feature knows the field: an older one refuses it as unknown, and has no grace |
| `remote` | bool | `false` | prune the daemon's [object store](#object-store) instead of the local store ([remote GC](#remote-gc)). Takes only `dry_run`: `keep_last`, `verify`, `keep_*` and `grace_s` with it are `400` |

A prune always removes the leftovers of interrupted operations, snapshot directories without a
usable manifest, `invalid` and lost snapshots (memory-only with the hot file gone), orphan hot files,
and recipes, images and blobs that no remaining snapshot references (but those within the
grace); and, unless `keep_expired` / `keep_stale`, expired snapshots and stale ones (ineligible on this host for a reason other than
expiry: a kernel, CPU or Propel upgrade changed its fingerprint, an image went missing or changed
size, a volume moved on from a hibernate snapshot's generation; never one built for the other
backend, whose `fingerprint.vmm.name` differs: a warning names it, and `snapshots rm` removes
it). A [base](recipe.md#layered-builds) goes as it does when [the daemon prunes by
itself](#what-the-daemon-prunes-by-itself), all of them on a disk that is nearly full too, and unless `keep_stale`
one that no build can use here any more. An expired snapshot that is also
stale is removed as stale unless `keep_stale` too. So an empty body cleans everything unusable but
what changed within the grace.
The CLI (`propel-engine snapshots prune`, `--keep-expired`, `--keep-stale`) sends `expired` and `stale`
as `true` unless kept, so a daemon that predates these defaults removes the same. It never removes a snapshot that
a live instance restores from, a volume's committed hibernate snapshot (or one an `asleep`
instance wakes from, even when stale on this host: `DELETE …?force=true` drops it), or one this
build can't fully judge. It takes the [store](#the-store-lock) exclusively without waiting,
so it returns `409 in_use` (`kind: "store"`) at once while a build or spawn holds the store.

##### What the daemon prunes by itself

A few minutes after its start and every 6 hours, the daemon removes

- snapshots that expired more than 3 days ago (until then [`rebuild_stale`](#post-v1instances) can
  rebuild them);
- the leftovers of interrupted operations, and hot files no snapshot records;
- [bases](recipe.md#layered-builds) that no build used for 3 days, that a newer one of the same server and
  the same plugins replaced or that are more than two, and all of them when the disk is nearly full;
- unreferenced recipes, images, blobs and caches that haven't changed for 3 days.

It never removes a snapshot for another reason (stale, invalid, lost, superseded, its manifest
damaged), nor one that something uses. While anything holds the store, a disk tier is being written,
or a push or pull is under way, it tries again 10 minutes later. A removal, prune or warm asked for
meanwhile waits for it to end. The log says `pruned N item(s) long expired or unused`.

##### A prune beside other work

A build or spawn holds the [store](#the-store-lock) while it runs, so a prune never removes what
one uses. What it could remove is what a client has uploaded or checked for a build it is about to
start: a blob's files are unreferenced until that build's snapshot exists. The grace keeps it:

- An unreferenced file changed less than `grace_s` seconds ago (default 600) is kept: a recipe
  record, a baked image and its record (both while either is young), a blob with its digest-index
  and server-build entries, a patched Paperclip or base world and its record.
- `POST /v1/blobs`, `HEAD` and `GET /v1/blobs/…` and `POST /v1/plugins/resolve`'s answer renew a
  blob's grace, under the store: a prune either ran before (the `HEAD` says `404`, so the client
  uploads it) or keeps it for the whole grace.
- So a client that checks or uploads its inputs and then starts its build within the grace never
  loses one to a prune; a build that finds one gone fails with `400 invalid_argument` (`blob
  sha256:… was not uploaded`), and its client may upload it again.
- The report's `warnings` say how many files the grace kept and their bytes; a later prune removes
  them.

A client that bounds disk use on its own removes its snapshots with
`DELETE /v1/snapshots/{id}`, then sends `{"keep_expired": true, "keep_stale": true}` to free their
images and blobs without touching anyone else's snapshots, once [`snapshots.prune_grace`](#capabilities-features)
says the sweep is safe.

**Response:** `200` and the prune report. Spec §5.2 shows only `removed` and `freed_bytes`. The
daemon sends the full report:

| field | type | |
|---|---|---|
| `removed` | `[string]` | snapshot ids, and paths relative to the store (`images/…`, `blobs/sha256/…`, `blobs/sha512/…`, `blobs/sha1/…`, `blobs/servers/…`, `recipes/…`) |
| `freed_bytes` | integer | |
| `dry_run` | bool | |
| `details` | `[{what, reason, bytes, detail?}]` | one per removed item. `reason` is one of `leftover`, `broken`, `invalid`, `lost`, `expired`, `stale`, `corrupt`, `superseded` (a [base](recipe.md#layered-builds) too that isn't kept any more, whatever the request says of snapshots), `orphan_hot`, `unreferenced` |
| `kept` | `[string]` | the snapshot ids that remain |
| `warnings` | `[string]` | what was left alone and why |

**Captured**, with `{"dry_run": true, "verify": true}` after one chunk of a disk tier was
corrupted:

```json
{
  "details": [
    {
      "bytes": 342825070,
      "detail": "restore failed: chunk 449 (mem.chunks offset 188388839) is corrupt: sha256 26d265ce…, index says 557f8682…",
      "reason": "corrupt",
      "what": "snp_01M9FRCN4W4823QYAN6T0J7J6E"
    }
  ],
  "dry_run": true,
  "freed_bytes": 342825070,
  "kept": ["snp_01M9FRBFEG9N4AEF040VJB41FA"],
  "removed": ["snp_01M9FRCN4W4823QYAN6T0J7J6E"],
  "warnings": []
}
```

#### `POST /v1/snapshots/{id}/cool`

Says that the client doesn't need the snapshot in RAM any more, such as the one it took a
[checkpoint](#post-v1instancesidcheckpoint) on and goes on without. Its hot tier then doesn't wait
for the [10 minutes](#ram-propel-gives-back) of an unused one. The snapshot stays, and the next spawn
re-warms it from its disk tier. The body is ignored.

It is a hint, and never takes a hot tier from anybody: one that an instance uses stays, as if nobody
had asked. A client asks once it no longer uses the snapshot itself. It waits for nothing, the
[store](#the-store-lock) included, so a client may ask in the middle of its work.

**Response:** `200` and

| field | type | |
|---|---|---|
| `id` | string | |
| `hot` | `"gone"` \| `"leaving"` \| `"stays"` | `gone`: not in RAM (any more). `leaving`: something holds it for now, such as the writer of its disk tier. It goes within seconds of that ending, unless an instance is restored from it or it is [warmed](#post-v1snapshotsidwarm) before. `stays`: something uses it, it is all the snapshot has (`store: "memory"`), or it is in a static hugepage pool |

#### `POST /v1/snapshots/{id}/warm`

The body is ignored. This verifies the snapshot (the vmstate and images in full, plus every
disk-tier chunk's sha256). If the hot tier is missing, for example after a reboot, it is rebuilt
from the disk tier: up to 4 threads decompress chunks straight into the hot file (a tmpfs one
leaves its all-zero 4 KiB blocks unwritten, or 2 MiB ones with `file-4k`). `warm` takes the [store](#the-store-lock)
exclusively (`409 in_use` at once while a build or spawn holds it) and always hashes every file in
full.

A spawn whose hot tier is missing re-warms it the same way, except that a server or rootfs
image whose stamp (device, inode, size, mtime and ctime) is unchanged since Propel last hashed it
is trusted without hashing it again; the stamps are kept in `$PROPEL_HOME/verified/`. Only the
daemon's own local store is trusted this way: a pull, a push, `warm` and `prune --verify` hash in
full.

A warmed hot tier stays as long as any other ([RAM Propel gives back](#ram-propel-gives-back)): 10
minutes unused, less on a host short of memory. Warming one that is there already doesn't count as
a use.

**Response:** `200` and the warm report:

| field | type | |
|---|---|---|
| `id` | string | |
| `rehydrated` | bool | `false` when the hot tier was already present, so `warm` only verified |
| `hot` | `{kind, path}` | `kind` is `hugetlbfs`, `tmpfs` or `disk` |
| `hot_reason` | string, optional | why it was put into 4 KiB pages where the daemon's servers have 2 MiB ones: the host has the memory, but [can't make enough of them](#what-memory-is-made-of) |
| `verified_chunks` | integer | disk-tier chunks read and verified (0 without a disk tier) |
| `timings_ms` | object | `verify`, plus `verify_chunks` (already hot) or `warm` (rehydrated) |

**Captured** (rehydrated after the hot file was removed):

```json
{
  "hot": {"kind": "hugetlbfs", "path": "/run/propel/hugetlbfs/snp_01M9FRCN4W4823QYAN6T0J7J6E.mem"},
  "id": "snp_01M9FRCN4W4823QYAN6T0J7J6E",
  "rehydrated": true,
  "timings_ms": {"verify": 614.809, "warm": 891.919},
  "verified_chunks": 825
}
```

The call fails with `500 restore_failed` when a file is corrupt, or when the snapshot is
memory-only and its hot tier is gone.

**Captured:**

```json
{
  "error": {
    "code": "restore_failed",
    "message": "restore failed: chunk 449 (mem.chunks offset 188388839) is corrupt: sha256 26d265cef3f376b2638733ed1d914b8f1842061584dd65883cd7ecccf4b87915, index says 557f8682420beb4e45e6562028d0e71d10f1caf0ba15a8f2e04ba03162c5f585",
    "retryable": false
  }
}
```

### Object store

`propel-engine serve --remote-url URL` (or `PROPEL_REMOTE_URL`) gives the daemon an S3-compatible object
store (AWS S3, Cloudflare R2, MinIO, …) to push snapshots to, pull them from and page their
memory in from lazily. `URL` is `http(s)://host[:port]/bucket[/prefix]` (path-style, the default)
or, with `--remote-addressing virtual`, `http(s)://bucket.host[:port][/prefix]`. The region is
`--remote-region`, else `PROPEL_REMOTE_REGION`, else `AWS_REGION`, else `us-east-1` (R2: `auto`).
Requests are signed with SigV4 when the daemon's environment has `PROPEL_REMOTE_ACCESS_KEY_ID` /
`PROPEL_REMOTE_SECRET_ACCESS_KEY` (else `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`, and
`AWS_SESSION_TOKEN`), and anonymous otherwise. Credentials are never written to a manifest, a
record or a log: a remote tier records only the store's endpoint and bucket. `--remote-push-hibernate`
pushes every hibernate snapshot in the background.

**Layout** under the prefix:

```
snapshots/<fingerprint_hash as sha256-…>/<id>/vmstate
                                            /mem.index.json
                                            /mem.chunks       propel.chunks/v1, the disk tier's bytes
                                            /boot.log         optional
                                            /mem.first.json   optional: what a server from it asks for first
                                            /server.ext4      only of what was made of a base: its server image
                                            /manifest.json    uploaded last
leases/<id>/<host_id>                       {"expires_at", "snapshot", "host"}
```

Objects are immutable: a push never rewrites one that is there with the right size, and a remote
snapshot is visible only once its `manifest.json` exists, so a listing without one is an
interrupted upload. A host restoring from a remote tier holds a **lease** (`h_` + 16 hex digits,
random, kept in `$PROPEL_HOME/remote-host-id`) for as long as an instance pages from it: written
before the restore, rewritten every 60 s with a 5 min expiry, deleted when its last instance ends.
Remote GC counts a lease as pinning until 5 min past its `expires_at` on its own clock (hosts'
clocks may disagree by that much), so a host that dies pins a snapshot for at most 10 min.

**Lazy restore.** A snapshot whose memory is only remote (`tiers.remote` ready, no hot or disk
tier) restores with `memory_backing: "uffd-4k"`: the native userfaultfd handler pages each 2 MiB
chunk in with a Range GET, verifies its sha256 against the local `mem.index.json` and decompresses
it. Every fetched frame is also kept in an unlinked spill file on the daemon's disk, so a chunk is
fetched once however often the guest comes back to it.

A woken server asks for hundreds of chunks before it answers, so 16 threads load them ahead, each on
a keep-alive connection of its own: those it asked for on its last wake, or the first server of its
snapshot did (`mem.first.json`), or without such a list the two after each it asks for. What it asks
for itself always goes first, and one more thread loads nothing else. Once it is ready, four of
these threads stay for what it asks for later. Without the list, or with a damaged one, the wake is
only slower.

Each request gets 2 s, and a chunk 3 requests (50 → 400 ms backoff, a corrupt frame retried once). A
chunk that fails while it is loaded ahead is tried again when the server asks for it (a thread that
fails twice in a row loads nothing ahead any more), but one it already waits for has failed for good.

And the server may stall for 10 s in all. It stalls once it has waited for a chunk for longer than the
store's distance explains: 8 times what the quickest answer so far took to begin (a load on a new
connection takes about 7 round trips), but at least 100 ms and at most 1.5 s. However many chunks it
waits for at once, only the time counts, and what is loaded ahead and nobody waits for never does.

Too many loads at once make each of them slow, too, on a slow or shared link. So stalls while more than
one chunk is loaded aren't taken from those 10 s. Instead half of the 16 threads stop for each 0.5 s of
them, and fewer of the server's own requests are sent at once, until after 2.5 s it is one after the
other. A store that is only far away keeps all 16. So does one of whose requests a single one hangs: if a
chunk asked for later came in time and no other is late, it isn't the link, and the stall is taken from the
10 s (not where the limit is 1.5 s, as a chunk may take that long from so far away). What a failure does:

| failure | result |
|---|---|
| before the VM is forked (the lease, the index, `mem.chunks` missing) | `503 remote_fetch_failed` (`remote_store_failed` for the lease); nothing started, an `asleep` instance stays asleep, its volume's generation unmoved |
| after the fork, a durable instance | the VM is killed, the instance is `stopped` with `remote_fetch_failed`; its generation moved on, so the snapshot is never retried and the next `wake` cold-boots the volume |
| after the fork, an ephemeral instance | the VM is killed with `remote_fetch_failed` and `details.chunk`: a spawn still waiting for ready fails with it (the instance listed `failed`); a ready instance is `crashed` |
| while a server is put to sleep or snapped, before the pause | that ends at once with `503 remote_fetch_failed`, whatever step it was at: nothing is committed, and what was saved before stays. The VM is killed: a durable instance is `stopped` as above, with the world as it was last saved (all of it from `flush` on), an ephemeral one `crashed` |
| after the pause, once the VM is gone and what the server never asked for is fetched into its new snapshot | the store is asked again until nothing came for 60 s; the 2 s per request hold, the 10 s of stalls don't. Then the same, but an ephemeral instance is `failed` |
| the store unreachable at a hibernate's push | the local disk tier stays authoritative; the push is retried in the background (1 s → 60 s) and holds `--idle-exit` off (and `propel-engine vm stop` / an upgrade on Windows); a daemon restarted meanwhile resumes it with `--remote-push-hibernate` |

#### `POST /v1/snapshots/{id}/push`

Uploads the snapshot (its `vmstate`, `mem.index.json`, disk tier `mem.chunks`, and `boot.log` and
`mem.first.json` if it has them, then its `manifest.json`) and records `artifacts.mem.tiers.remote` locally. It waits for a disk
tier still being written, and has one that [failed](#a-failed-disk-tier) tried once more: failing again, that is
the answer, `500 internal` with the reason. A snapshot without a disk tier (`store: "memory"`) is `400`. A host that restores
it needs the same server image, which isn't uploaded, but for a [layered](recipe.md#layered-builds)
snapshot's and that of its checkpoints: that is its base's, so no other host has it. Pushing a snapshot that is already there uploads only what is
missing, that image too. A base itself is `400`: it is of use to the builds of its own host alone, and a pull refuses one as well. A different snapshot under the same id is refused. A public snapshot pulled without
`trust_publisher` is `400` (pushed, it would reach other hosts as this store's own): pull it
again with `trust_publisher` first.

**Request (`PushRequest`, strict; an empty body is fine):**

| field | type | default | |
|---|---|---|---|
| `drop_local` | bool | `false` | once the remote tier is ready, remove the local hot tier and `mem.chunks` (`mem.index.json` stays: a lazy restore verifies each chunk against it). `409 in_use` while a live instance restores from the snapshot |

**Response:** `200` and the [Snapshot](#snapshot).

#### `POST /v1/snapshots/pull`

Fetches a remote snapshot's manifest, `vmstate` and `mem.index.json`, verifies them against the
manifest, and commits it locally with its remote tier (and, with `chunks`, a disk tier). `boot.log` and
`mem.first.json` come along if they are there; the manifest doesn't cover them, and nothing depends
on them. A layered snapshot's server image (some 300 MB) comes along, unless this host has it. It is named
by its content, so no build here takes it for its own. A snapshot already here gains what it lacks.

**Request (`PullRequest`, strict):**

| field | type | default | |
|---|---|---|---|
| `remote` | string | required | a snapshot id (found by listing the store), `sha256-…/<id>` under the store's `snapshots/`, or an `http(s)://` URL of a snapshot's directory, read without credentials (a public tier: any host restores from it, no lease) |
| `chunks` | bool | `false` | also download `mem.chunks` whole and verify it (download-then-restore) |
| `trust_publisher` | bool | `false` | required for an `http(s)://` URL (CLI: `--trust-publisher`): you vouch for the publisher. Without it a URL pull is refused with `400 invalid_argument` before anything is fetched |

**Response:** `201` and the [Snapshot](#snapshot) when it is new here, `200` when it was here
already.

**Trust.** A pull verifies that every object a restore needs matches its manifest, and every chunk its
index — which proves the objects are the publisher's, not that the publisher is trustworthy. The two
it can do without are not covered: `boot.log` is only shown, and `mem.first.json` only says in which
order the chunks are loaded, each still checked against the index. A snapshot is
a whole machine: its `vmstate` names the drive files Firecracker reopens on load, and its memory
runs as the guest. Pull only from a store or URL whose publisher you would let run a VM on this
host; a public URL is a trust decision, the same as running its image. Until Propel runs
Firecracker under its jailer, that decision is explicit: a URL pull needs `trust_publisher`, which
the local remote tier records as `trusted: true`, and a public tier without it (pulled by an older
build, or a manifest edited by hand) is never restored — `unsupported_snapshot` with the reason
`artifacts.mem.tiers.remote.trusted`. A publisher's own manifest can't claim it: the pull sets it.
Pulling the same snapshot again from the same URL with `trust_publisher` marks it trusted:
nothing else is fetched unless it lacks something.

#### Remote GC

`POST /v1/snapshots/prune` with `{"remote": true}` lists the store and removes, manifest first,
then its leases and objects:

| `reason` | |
|---|---|
| `expired` | past its `expires_at` |
| `superseded` | a hibernate snapshot of a volume here that commits another one now |
| `incomplete` | no manifest an hour after its last upload (an interrupted push) |

and keeps (`kept`, with why): `leased` (a lease from any host, until 5 min past its expiry), `committed` (a volume's
or asleep instance's snapshot here), `live` (a live instance restores from it), `uploading` (no
manifest yet), `unknown` (a manifest this build can't read) and `current`.

**Response (`RemotePruneResponse`):** `{dry_run, removed: [RemotePruned], kept: [RemotePruned],
freed_bytes}`, where `RemotePruned` is `{id, key, reason, bytes, detail?}` and `key` is
`sha256-…/<id>`.

### Instances

#### `POST /v1/instances`

Restores `count` instances of a snapshot. The response comes once all of them are ready (or, with
`wait: "none"`, restored).

**Request (`CreateInstanceRequest`, strict):**

| field | type | default | |
|---|---|---|---|
| `snapshot` | string | required without `volume` | id, unique id prefix or name |
| `volume` | string | none | a volume id, unique id prefix or name: the instance mounts it read-write as the server directory (see [volumes](#volumes)). An existing volume is re-attached (`snapshot` may be empty); a new valid name creates it from `snapshot` (8 GiB). Requires `count: 1`; the volume must not be attached to another instance (`409 in_use`) |
| `name` | string | none | `[a-z0-9][a-z0-9._-]{0,62}`, not starting with `snp_`. With `count > 1`, the instances are named `<name>-1` … `<name>-<count>` |
| `auto_name` | bool | `false` | without `name`: name each instance `<snapshot name>-<n>` (`srv-<n>` for an unnamed snapshot), with the lowest `n ≥ 1` no live instance holds, so a killed instance's number is reused. The daemon picks the names atomically, so concurrent spawns never collide; the base is shortened to keep a name within 63 characters. Ignored when `name` is set. The CLI sends it whenever `--name` is absent |
| `count` | integer | `1` | `1..=64`. Anything else is `400` (`count must be in 1..=64`) |
| `clock_offset_ms` | integer | `0` | the guest's wall clock is stepped to the host's plus this offset (may be negative) |
| `clock_from` | `"host"` \| `"snapshot"` | `"host"` | `snapshot`: the guest's wall clock isn't stepped, but [goes on from the snapshot's time](#the-guests-clock). Not with a `clock_offset_ms` or a `volume` (`400`); Firecracker only (`env_unsupported`). Only a daemon with the [`instances.clock_from`](#capabilities-features) feature knows the field |
| `wait` | `"ready"` \| `"none"` | `"ready"` | `ready`: answer once the server answers a Server List Ping (SLP). `none`: answer right after the restore and clock step, with `state: "starting"` |
| `timeout_ms` | integer | `30000` | how long after the clock step to wait for the first SLP answer (of a server [that gives none](recipe.md#a-server-without-a-done-line): for its port to take a connection). Missing it is `500 restore_failed` (`no SLP answer on … within N ms of the clock step`), not `408` |
| `wait_capacity_ms` | integer | `0` | `0`: when capacity is short, fail at once with `503 capacity_exhausted`. `> 0`: queue in FIFO order (counted in Health's `capacity_waiters`) for up to this long, then fail the same way |
| `rebuild_stale` | bool | `false` | if the snapshot is ineligible here, rebuild it from its recorded recipe and spawn from the result (the request blocks for the build). The rebuild [waits for room](#waiting-for-room) within the same `wait_capacity_ms`; with `0` it fails fast as a build would |
| `replace` | bool | `false` | kill the instances that already hold the requested names (live ones, and volume-backed ones asleep or stopped), once the snapshot is ready to restore; a volume-backed one's world is saved first, as `DELETE` does (a failed save is `500 flush_failed`), and its volume stays. Without it, a taken name is `409 name_conflict` |
| `inject_entropy` | bool | `true` | inject 32 bytes of host entropy with the clock step, and renew the server's random generators. Turn it off only to test what clones share |
| `wake` | [WakePolicy](#wake-on-join) | on, 25 s hold, anyone | with `volume` only (`400` otherwise): the instance's wake-on-join gateway |
| `metadata` | any JSON | `{}` | what the guest's [metadata service](#metadata-service) serves; at most 64 KiB encoded (`400` otherwise). Each instance of a `count > 1` spawn gets the same; set them apart with `PUT …/metadata` |
| `owner` | string | none | whose the instances are: a client's own tag (`[a-z0-9][a-z0-9._-]{0,62}`), so it finds its instances whatever snapshot they are on. A `reset`'s and a checkpoint's successor keep it, as does a volume's instance through hibernate and wake; a checkpoint's forks don't have it. Only a daemon with the [`instances.owner`](#capabilities-features) feature knows the field |

**Semantics:**

- Names are checked first, so a conflict fails before anything is restored. A `reset` keeps the
  name, automatic or not. Then the snapshot is
  resolved and checked for eligibility, and its hot tier is made usable (rehydrated from the disk
  tier if needed). The instances are then started in parallel. Each one takes a capacity turn,
  admits (instance cap, network slot, hugepages or RAM), restores and waits for SLP.
- **All or nothing:** if any instance of the request fails, every instance it started is killed,
  none is listed afterwards, and the response is the first error.
- A `KVM_EXIT_FAIL_ENTRY` is retried once automatically. A second failure is
  `503 infra_kvm_entry_failed`.
- A spawn holds the [store](#the-store-lock) (shared) until its restores have reported. It holds
  it even while queued for capacity, so a concurrent `rm` / `prune` / `warm` gets `409 in_use`.
- A spawn queued for capacity holds nothing the request ahead of it needs: the snapshot's hot
  tier is held only until its instances are started and from an instance's admission until its
  restore has mapped it. While queued, it may be evicted for the request ahead (its disk tier
  stays); it is re-warmed once the instance is admitted (reported in `timings_ms.warm`).

##### The guest's clock

A restored guest has two clocks. Its monotonic one (`System.nanoTime()`, ticks, schedulers) always
goes on from the moment the snapshot was taken. Its wall clock (`System.currentTimeMillis()`) is
stepped to the host's, so to a plugin that counts in wall time everything since the snapshot
passed at once: a 30 s countdown that the snapshot caught half way is long over.

With `clock_from: "snapshot"` the wall clock goes on from there too, and the two agree. The guest is
then behind the host by the snapshot's age (`clock.offset_ms`), for as long as it runs. A `reset`
starts at the snapshot's time again. A checkpoint's successor and the forks it starts go on from the
checkpoint's time; an instance spawned from that checkpoint later says `clock_from` itself. What
depends on the right time is wrong by as much: log timestamps, the dates of files and players,
tokens and certificates issued since the snapshot ("not yet valid"), and anything compared with
another machine's clock.

**Response:** `201` and one Instance when `count` is 1, or an array of Instances in request order
when `count > 1`.

**Captured** (`POST /v1/instances` `{"snapshot": "snp_01M9FRCN4W4823QYAN6T0J7J6E"}` → `201`):

```json
{
  "id": "ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG",
  "name": null,
  "snapshot": "snp_01M9FRCN4W4823QYAN6T0J7J6E",
  "state": "ready",
  "slot": 0,
  "backend": "firecracker",
  "memory_backing": "hugetlb-2m",
  "ports": [
    {"guest": 25565, "proto": "tcp", "role": "game", "host": "127.0.0.1:25600", "direct": "10.201.0.2:25565"}
  ],
  "clock": {
    "offset_ms": 0,
    "target_ns": 1796899006823800175,
    "guest_wall_delta_ms": 0,
    "steps": 1,
    "rng_injected": 32,
    "first_delta_ms": -0.928775,
    "ur0": "768186dac68dbaaf324f0825c17cd62b"
  },
  "timings_ms": {
    "vmm_spawn": 0.636,
    "load": 10.361,
    "step": 3.262,
    "slp": 48.036,
    "api_to_ready": 154.960803,
    "load_to_slp": 61.706,
    "admit": 82.712
  },
  "pid": 3348,
  "created_at": "2026-12-10T10:36:46.718044103Z",
  "log_offset": 15764
}
```

#### `GET /v1/instances`

| query | default | |
|---|---|---|
| `all` | `false` | also list exited instances (`failed`, `crashed`): the last 100 are kept until killed. `asleep` and `stopped` instances are always listed |

`200` `[Instance]`, sorted by id (creation order).

#### `GET /v1/instances/{id}`

`200` Instance, live or exited (`failed` / `crashed`). Returns `404 not_found` if nothing matches.

#### `POST /v1/instances/{id}/reset`

Kills a live instance and restores a fresh one from the same snapshot, or [another](#a-reset-into-another-snapshot), **in the same slot**, so it
gets the same host ports. A Minecraft client never has to change server address. The clock offset,
`clock_from` and `inject_entropy` carry over. The successor's capacity turn goes to the front of the
queue and its slot is reserved before the old instance is killed, so nothing else can take what the
kill frees.

**Request (`ResetRequest`, strict; an empty body is fine):**

| field | type | default | |
|---|---|---|---|
| `snapshot` | string | the instance's own | start [another one](#a-reset-into-another-snapshot) in its place: an id, a unique prefix of one, or a name, found as `POST /v1/instances` does |
| `timeout_ms` | integer | `30000` | bounds the handover and the wait for the first SLP answer, and the wait for room without `wait_capacity_ms` |
| `wait_capacity_ms` | integer | as `timeout_ms` | how long to wait for room, from the request's arrival, while the old instance runs on: `0` not at all, then it is `503 capacity_exhausted` at once |

A volume-backed instance can't be reset (`409 durable_ineligible`): its world is the volume, not
the snapshot. Hibernate and wake it, or kill it and spawn `--volume` again.

**Response:** `200` and the **new** Instance, which has a new `ins_` id, the same `name`, `slot` and
`ports`, and `state: "ready"`. The old id is gone. Resetting an instance that isn't live is
`404 not_found` (`running instance "<id> (<state>)" not found`).

**Zero-kick.** Players connected through the `host` game port on Minecraft 1.20.5+ (protocol ≥ 766)
are not kicked. Before the kill, the daemon holds every new connection on the slot's ports, sends
the old instance's console `minecraft:transfer <host> <port> <player>` for each player (plain
`transfer` on Fabric and a vanilla jar, which have no namespaced commands; the host and port their
client used; only valid player names and plain or quoted hosts are sent, within 500 ms in all; a
Velocity proxy transfers nobody: its players are kicked), and waits up to 500 ms more for them to disconnect. A login counts as a player
only once its server has let it in (16 KiB sent back), and a name two connections claim is sent
for neither, so an unauthenticated `Login Start` can't redirect a real player. Their reconnects are then held across the kill and spliced into the
new instance once it answers SLP. The reconnect's handshake intent (transfer, `3`) is rewritten to
a login (`2`), so Paper's default `accepts-transfers=false` admits it: no `server.properties`
change, plugin or re-bake. Everything else is replayed byte for byte, so `online-mode=true`
encryption stays end-to-end. Older clients are disconnected as before. A transfer that fails only
means that player is cut at the 500 ms drain timeout; it never fails the reset, and a failed restore
closes the held reconnects at once. The reconnects are held until the reset's `--timeout`. With
nobody to transfer, or no transfer the console took, the reset takes the plain path at no extra
cost. Otherwise the response also carries `transferred` (the players the console sent
`/transfer`, and who left for it) and `timings_ms.drain`; the request and every other field are unchanged.

A player who isn't transferred is cut off, and the response says so: `cut_off` is `{"players": 2, "why": "…"}`, for a
client that is too old, a server software without that command, and one that seems not to know it: its players are still
there 500 ms later. There is no other way to keep them; they can join again once the new instance is ready. Players of a
[network group](#network-groups) who come through its proxy aren't counted.

##### A reset into another snapshot

With `snapshot` (`propel-engine reset ID --snapshot SNAPSHOT`) the new instance is of that one: another plugin, more memory,
another version or server software. The players' address stays as it is, and they are handed over as at any reset. The new
instance's `snapshot` is the one that a later plain reset rolls back to.

**A refusal comes before anyone is touched:** the snapshot isn't there (`404`), can't start on this host (`409 snapshot_stale`)
or is a hibernate snapshot, there is too little room, or a port is taken. The old server then runs on with its players on it.
So it does if the client leaves before that.

**What only its start shows comes too late for that.** The old server ends before the new one starts, as at any reset. If
that fails, the error says why, the old one is gone and its players are disconnected: spawn again. So spawn a new snapshot
once before you reset into it.

- **Room.** What the old server leaves is the new one's. What it needs beyond that has to be free while the old one still
  runs: snapshots that nothing uses leave RAM for it, then it is waited for, `wait_capacity_ms` at most, then it is
  `503 capacity_exhausted`. The start gets all of `timeout_ms` after that.
- **Ports.** Host ports go by their place in the snapshot's list, so the game port is the same, and the second extra
  port of the new snapshot has the host port that the second one of the old had. Ports that the old one didn't have are
  opened first; one that another program has is `409 in_use`. If the new one has fewer, the rest refuse connections.
- **Another Minecraft version.** The old server's software sends its players over, whatever the new one is. Whom the new
  server lets in, it says itself: a proxy, or a plugin for other versions, may let in more than one. Propel asks it
  once it is ready, as each client's server list would. Whom it turns away reads there which version it wants, and counts in
  `cut_off`, not in `transferred`. The reset takes place all the same. The answer is taken at its word: with a plugin that
  shows a made-up version in the server list, players may count in `cut_off` who were let in. Only a number below 1 is
  known to be none.
- **Online mode** is the new snapshot's. A player who came to a server without it, and has no account, is turned away by one with it.
- **Network groups.** The new instance takes the old one's place, as at any reset. Whether its software fits that place
  isn't checked, as it isn't when a group is made.
- **Volumes.** An instance with one is refused, as at any reset: its world is the volume, which no snapshot has.

#### `POST /v1/instances/{id}/checkpoint`

Snapshots a live instance **where it stands**, without kicking its players, and carries on from the
new snapshot in the same slot: a later `reset` rolls back to this point, `POST /v1/instances` with
the new snapshot's name starts more instances at it, and `spawn` forks start right away. Only an
ephemeral instance can be checkpointed: a volume-backed one is `409 durable_ineligible` (its world
is the volume; hibernate it instead).

**Request (`CheckpointRequest`, strict; an empty body is fine):**

| field | type | default | |
|---|---|---|---|
| `name` | string | `<snapshot name>-snap-<n>` | the new snapshot's name; the auto name takes the lowest free `n` and counts on from a checkpoint's base (`lobby-snap-1` → `lobby-snap-2`); `snap-<n>` for an unnamed snapshot. A build never takes a checkpoint as its cached snapshot, whatever its name |
| `spawn` | integer | `0` | forks: `0..=64` more instances restored from the new snapshot, named `<name>-<n>`, with the instance's metadata |
| `timeout_ms` | integer | `30000` | bounds each wait of its own: for capacity, for the players to leave, then for the successor's and each fork's SLP. Not writing the memory out, which takes as long as [its plan](#a-checkpoints-memory) does |
| `prep` | bool | `false` | prep the guest (GC, drop caches) before the drain, as a build does: may shrink the disk tier (hardly with a snapshot built with `snapshot.prep = false`, whose kernel runs without `init_on_free=1`), adds 1–2 s to the request, never to the blink. Left out where the machine has no room for all of the server's memory, which it goes through. A server that doesn't finish it in 158 s is `503 server_busy`, before anyone is touched |
| `restore_successor` | bool | `true` | `false`: no instance carries on. The old one ends with its snapshot, its players are disconnected and its slot is free; `spawn` forks start all the same |

**Pipeline.** Everything is admitted **before anyone is touched**: a capacity turn ahead of the queue (what the
old VM frees goes to its successor alone), a [memory plan](#a-checkpoints-memory) for the hot tier
and the staging copy, the forks' memory and free slots for them (checked, not
held: forks that lose that room to a spawn meanwhile come back as `fork_error`). A shortfall is
`503 capacity_exhausted` with the instance untouched. The staging file is then preallocated at
its full size (`timings_ms.stage`; in RAM on a hugetlbfs host in `/run/propel/dump`, a tmpfs mounted
`huge=always` when the kernel allows it, plain tmpfs otherwise), and with `prep` the guest is
prepped, all before anyone is touched. Then the slot is reserved for the successor
and drained exactly like a [zero-kick reset](#post-v1instancesidreset): new connections held
(with nobody to transfer too), `minecraft:transfer` sent to each 1.20.5+ player (`transfer` on
Fabric and a vanilla jar; a Velocity proxy transfers nobody: its players are kicked), ≤ 500 ms for
them to leave. Once the server lists
nobody online (≤ 5 s; otherwise `409 in_use`, or `503 server_busy` when it doesn't answer at all,
and the instance is left `ready`, its held reconnects let back in), the guest is paused, snapshotted and killed — never resumed. The hot
tier is filled, the manifest committed, and the successor restored from the new snapshot into the
same slot and ports; the held reconnects are spliced into it. The forks come next, and only then
does the snapshot's disk tier start being written in the background (as for a build) — or at
once, should the successor or the forks fail after the commit. Only a checkpoint of a memory-only
snapshot (`store: "memory"`) has none; one of a snapshot that is only in the object store has.
With `restore_successor: false` nobody is transferred: the players are disconnected, connections
held meanwhile are closed, and the slot is free before the forks start.

**Response:** `201` and

| field | type | |
|---|---|---|
| `snapshot` | [Snapshot](#snapshot) | the new one: `lifecycle: "ephemeral"`, `lineage: {"kind": "checkpoint", "parent_snapshot", "instance", "metadata_version"}`, the recipe and identity of its parent, `stats.checkpoint_*_ms` and, as in `memory`, `stats.checkpoint_hot`, `staging` and `checkpoint_changed_bytes` |
| `instance` | [Instance](#instance), optional | absent with `restore_successor: false`; else the successor: a new `ins_` id with the old `name`, `slot` and `ports`, `snapshot` the new one. Like a reset's, it carries `transferred` and `timings_ms.drain` when players were transferred, and `cut_off` when some couldn't be |
| `forks` | `[Instance]` | the forks, `[]` without `spawn` |
| `fork_error` | [error object](#error-body), optional | the forks failed (all or none are kept); the snapshot and successor stand. The CLI exits with its code |
| `transferred` | integer | players sent `minecraft:transfer`, who left for it (`transfer` on Fabric and a vanilla jar; always 0 for a Velocity proxy) |
| `timings_ms` | object | `admit`, `stage`, `prep` (with `prep: true`), `drain`, `snapshot`, `hot`, `commit`, `restore` and `blink` (the slot's dark time: drain → successor ready; both only with a successor) and `total`, in ms; each optional |
| `memory` | object, optional | the [memory plan](#a-checkpoints-memory) it took: `hot` (`"fresh"` or `"parent"`), `staging` (`"ram"` or `"disk"`) and `changed_bytes`, the bytes written into the hot tier (for `"parent"`, only what differs). Absent from a daemon without the feature `instances.checkpoint_lean` |

#### A checkpoint's memory

The new snapshot needs a hot tier, and its memory a place to be dumped to. With `mem` the guest's
memory, the first of these that fits is taken:

| `hot` | `staging` | takes, besides the forks' | |
|---|---|---|---|
| `fresh` | `ram` | `mem` of 2 MiB pages and `mem` + 16 MiB of RAM | the fast way: what a host with room always does |
| `fresh` | `disk` | `mem` of 2 MiB pages and `mem` of the store's disk | |
| `parent` | `ram` | `mem` + 16 MiB of RAM | |
| `parent` | `disk` | `mem` of the store's disk | no new memory at all |

The parent snapshot's hot tier is kept first, then speed counts. Before any of them is given up, the
idle hot tiers of other snapshots are evicted for it.

- **`fresh`** is a new hot file beside the parent snapshot's.
- **`parent`** takes over the hot file the instance was restored from, rewritten where its memory
  differs. The parent snapshot stays, with its disk tier only (`hot_state: "none"`), and re-warms
  from it when next restored. Only when that disk tier is ready (a pending one is finished first)
  and no other live instance restores from the parent; otherwise the refusal says why it wasn't.
- **`disk`** stages the dump under `snapshots/.staging/`, so the blink takes as long as the disk needs
  to write and read back `mem`: seconds rather than tenths of one. It leaves at least 512 MiB of
  that disk free, and needs a filesystem that can allocate space ahead (ext4 and XFS can).

All four are for `memory_backing: "hugetlb-2m"`. Elsewhere on Linux the staging copy becomes the hot tier:
it is always `fresh` + `ram`, for `mem` + 16 MiB of RAM in all. On macOS it is a file on the store's disk,
which the copy becomes: always `fresh` + `disk`, at the speed of the fast path and for no RAM of its
own.

**Failures.** Refused before the pause (players still listed, the guest's control channel gone, a
stop), the instance stays `ready`, its slot's held connections are let in and a hot tier it took
over goes back to the parent snapshot. After the pause, or if the server crashed before it (its VM
exited, or its memory can't be [fetched from the object store](#object-store) any more), the VM is gone:
the slot's gate is idled (held clients are closed, never left hanging), the staging files and an
uncommitted hot tier removed (one taken over still goes back if nothing was written to it yet; else the
parent re-warms from its disk tier), and the instance is listed (`ls --all`) with the error: as `failed`,
or `crashed` if it came before the pause. What it crashed of is the answer then (`remote_fetch_failed`,
`guest_crashed`), whatever step the checkpoint was at. A committed snapshot whose successor fails
to restore stays (`500 restore_failed`; spawn it to retry).

#### `PUT /v1/instances/{id}/metadata`

Replaces what a `ready` instance's guest serves on its [metadata service](#metadata-service). The
body is the metadata itself (any JSON value, at most 64 KiB encoded; an empty body is `{}`). The
daemon pushes it over the guest's control channel and answers once the guest serves it:

```json
{"version": 3}
```

Versions count per instance: `1` at spawn, `+1` per `PUT`, and `+1` again for a reset's or a
checkpoint's successor (which keeps the metadata, a `PUT` during the drain included). A restore
from a checkpoint's snapshot (its successor, its forks, a later spawn) starts past the version its
guest RAM already serves (`lineage.metadata_version`), so a long poll captured in the snapshot
wakes on the first push. A guest long poll waiting on the old version wakes at once. An instance
that is not `ready` (`starting`, `asleep`, `stopped`, …), or that a reset or checkpoint is
replacing, is `409 in_use`: metadata reaches a running guest only. A push that fails still uses
up its version. A volume-backed instance keeps its metadata across hibernate and wake (a cold
boot pushes it too).

#### Metadata service

Every guest serves read-only HTTP/1.1 on **`127.0.0.1:7172`**, inside the VM only (plugins, scripts,
the server itself); the host never connects to it, and no guest connection to the host exists:
the daemon pushes each change over vsock. Every `200` carries `Propel-Metadata-Version: <n>`.

| request | answer |
|---|---|
| `GET /v1/instance` | `{"id", "name", "snapshot", "snapshot_name"?, "slot", "created_at", "version"}` (`503` before the first push) |
| `GET /v1/metadata` | the metadata (`{}` until the first push) |
| `GET /v1/metadata/<pointer>` | one value by JSON pointer (`404` with the version header if absent) |
| `?wait=<version>&timeout_ms=<ms>` on the metadata routes | long poll: answers at once if the version is not `<version>`, else on the next change or after `timeout_ms` (default and maximum 30000) with the unchanged state |

At most 16 connections at a time (the 17th gets `503`; a long poll holds one until it answers),
a 4 KiB request head (`431` past it), 5 s to send it (`408` otherwise); `GET`/`HEAD` only (`405`
otherwise). A restored clone answers with its own instance and metadata
before it is reported ready: the push follows the clock step.

#### `POST /v1/instances/{id}/plugins`

Loads plugins into the server of a `ready` instance, Paper or Purpur, without a restart. Jars and
files are uploaded first ([`POST /v1/blobs`](#blobs)). The answer comes when the plugins are
enabled and the server has gone through a tick with them, so a
[checkpoint](#post-v1instancesidcheckpoint) may follow at once: its snapshot has the plugins. A `reset`
goes back to the instance's snapshot, without them.

**Request (`LoadPluginsRequest`, strict):**

```json
{"plugins": [{"sha256": "8f43…", "file_name": "Foo.jar"}],
 "files": [{"sha256": "1c0a…", "dest": "plugins/Foo/config.yml"}],
 "timeout_ms": 60000}
```

| field | type | default | |
|---|---|---|---|
| `plugins[].sha256`, `files[].sha256` | string | | the blob: `sha256:<hex>` or the bare hex |
| `plugins[].file_name` | string | | the jar's plain name in `plugins/`, ending in `.jar` |
| `files[].dest` | string | | a path in `plugins/`, relative to the server directory. The files are there before the first plugin loads. One that the server has is replaced |
| `timeout_ms` | integer | `60000` | how long the server may take, from when it has the files; at most `600000` |

Plugins that need each other go into one request, in any order: they load in the order of their
`depend` and `softdepend`. A request is at most 500 jars and files and 128 MiB, which stay in the
guest's memory.

**Response:** `200` and

| field | type | |
|---|---|---|
| `loaded` | `[{"name", "version"}]` | the plugins, in the order they were enabled in. Paper's own `spark` passes over another one, which isn't in here |
| `problems` | string[] | what may be wrong with them all the same: each error that one logged meanwhile (many plugins log one at every start), each earlier plugin that would have come after one of these at a start, and what they do that comes too late now (generate land, hear of the chunks and mobs around the spawn, offer a service to plugins that have looked for it, share a command with another plugin, which may get it at a start, or that nothing tells the owner of), and each earlier plugin that is off. A line each, some 50 at most |
| `duration_ms` | integer | how long the server took, without the files' way into the guest. Its main thread stands still for most of it: nobody can play meanwhile |

**Errors.** Whatever isn't `422` has left the server as it was.

- `400 invalid_argument`: a running server can't load these, and would refuse them again. A plugin that
  only has a `paper-plugin.yml`, or a `bootstrapper` or `loader` in it (only a starting server takes
  these), or one whose `plugin.yml` beside it says something else; one whose dependency isn't there; one
  that is loaded already, in any version (nothing is unloaded or replaced); one that defines a permission
  the server has, or that `bukkit.yml` (since Paper 26.4 `config/paper-global.yml`) takes a
  world's generator from; a jar without a `plugin.yml`; a
  file whose `dest` is a directory there. A plugin that says `load: STARTUP` loads, and gets the
  worlds' events after them.
- `501 env_unsupported`: this server can't load any: it isn't Paper or Purpur, is still starting, or has
  too little room left for the files (`vm.run_mib`; a jar counts twice, as Paper may write a second copy).
- `408 timeout`: the guest didn't take the files within 30 s. `500 internal`: they didn't arrive whole.
- `422 plugin_load_failed`, with the end of the log in `details.log_tail`: the server has changed, and
  doesn't have all of the plugins. One didn't load or enable, or the server crashed or wasn't done within
  `timeout_ms`. If it still runs, that is for a look at it: it takes no more plugins and no checkpoint
  (`422 plugin_load_failed`). `reset` it, or start another. The same plugins may load the next time: they
  fail for passing causes too, such as an outage while they download something.

One request at a time: during a load, another one and a checkpoint are `409 in_use`. A `reset` and a `DELETE`
don't wait: they end the load, which is `404` then. The client leaving doesn't end it.

What such a server does otherwise than one that started with the plugins is in
[`guest/load/README.md`](../guest/load/README.md#what-differs-from-a-start-with-the-same-plugins).

#### `POST /v1/instances/{id}/exec`

Runs a Paper console line, or a debug command in the guest. The instance must be live.

**Request (`ExecRequest`, strict).** Send exactly one of these two shapes:

| shape | fields |
|---|---|
| console | `line` (required), `expect?`, `idle_ms?` (default `250`), `timeout_ms?` (default `10000`) |
| shell | `shell: true`, `argv` (required, non-empty), `timeout_ms?` (default `10000`). `expect` and `idle_ms` are refused |

Validation errors are `400 invalid_argument`:

- `line` must be a single console line without control characters. The console splits on `\r` as
  well as `\n`, so a control character could smuggle in a second command.
- `line` together with `argv`, `argv` without `shell: true`, `shell: true` without a non-empty
  `argv`, or an empty body.
- `expect` must be a valid regular expression (Rust `regex` syntax).

**Console semantics.** The line is written to the server console. The response then collects the
log lines logged from that point:

- With `expect`: until an ANSI-stripped line matches the regex. If `timeout_ms` passes first, the
  result is `422 expect_not_matched`, with `details: {expect, lines}` listing the lines seen.
- Without `expect`: until `idle_ms` passes with no new line, or until `timeout_ms`. The first line
  gets 2 s (or `idle_ms`, if longer), as a server just restored can take longer than `idle_ms` to
  answer: a command that logs nothing takes that long. This is always
  `200`, with `matched: false`.

```json
{"line": "lp creategroup x", "expect": "was successfully created", "idle_ms": 250, "timeout_ms": 10000}
```

`200` (`ExecResponse`):

| field | type | |
|---|---|---|
| `matched` | bool | `expect` matched (always `false` without `expect`) |
| `lines` | `[string]` | the collected lines, ANSI-stripped |
| `offset_from` | integer | the log offset when the line was sent |
| `offset_to` | integer | one past the last returned line (a `from` for [logs](#get-v1instancesidlogs)) |

**Shell semantics.** `argv` runs in the guest (no shell is involved unless you run one). A command
still running after `timeout_ms` has its process group killed, and the result is `408 timeout`. A
snapshot built with `debug_exec = false` refuses this with `501 env_unsupported` (remedy: rebuild
with `debug_exec = true`). The recipe's `snapshot.debug_exec` defaults to `true`.

```json
{"shell": true, "argv": ["ls", "/srv"], "timeout_ms": 3000}
```

`200` (`ShellExecResponse`): `{"status": <exit status>, "stdout": "…", "stderr": "…"}`. Large output
is truncated to fit the control channel's frame budget.

A guest control channel that times out is `408 timeout`. A JVM that is no longer running is
`500 guest_crashed`.

#### `GET /v1/instances/{id}/logs`

Streams the instance's Paper log as NDJSON, always, whatever the `Accept` header. The instance must
be live: exited instances are `404`.

| query | default | |
|---|---|---|
| `from` | the snapshot point (the instance's `log_offset`, or `0` if it has none) | byte offset to start at. The default shows only what was logged after the restore. `from=0` shows the log from the server's first boot |
| `follow` | `false` | `false`: send what is in the log now, then end. `true`: keep streaming until the instance ends or the client goes away. After 10 s of silence an empty line is sent |

Each line is a `LogEvent`:

| field | type | |
|---|---|---|
| `offset` | integer | byte offset of this line in the guest's log |
| `next` | integer | where the next line starts (use it as `from` to resume) |
| `text` | string | the line, **ANSI escapes kept** (unlike `exec`) |

```
{"offset":15764,"next":15851,"text":"[10:36:46 INFO]: …"}
{"offset":15851,"next":15930,"text":"[10:36:47 INFO]: …"}

```

The trailing empty line in the example is a keepalive.

#### `DELETE /v1/instances/{id}`

Stops the VM and releases everything (slot, forwarder, hugepage or RAM reservation) before
answering.

| query | default | |
|---|---|---|
| `ignore_missing` | `false` | answer `200` instead of `404` when nothing matches |
| `force` | `false` | stop a volume-backed instance even when its world can't be saved first |

`200` `{"id": "ins_…", "state": "gone"}`. Deleting an exited (`failed` / `crashed`) instance removes
it from the `?all=true` list. With `ignore_missing` and no match, `id` echoes the argument.

A volume-backed instance that is `ready` saves its world first (the guest's `flush`, bounded at
30 s; [how](recipe.md#a-world-that-is-saved-in-another-way)). A save that fails answers `500 flush_failed` and leaves the instance running, unless
`force=true`: then it stops with what its server finished writing (the guest syncs the volume even
when the save fails, so a file the server rewrote, like `server.properties` at every start, isn't
left empty). One whose server is gone already (its JVM exited, its VM ended) has nothing to save
and is deleted. The save keeps the world as it was when it ran, moments before the VM stops
(some seconds and up to 30 where it is [saved in another way](recipe.md#a-world-that-is-saved-in-another-way)): blocks changed in between, and whatever a plugin keeps outside the world (its own files it hasn't
written, an external database), are not promised. Deleting one never deletes its volume: the volume is detached and keeps its data; an
`asleep` instance's record goes, its volume keeps the hibernate snapshot until the next attach.
Only `DELETE /v1/volumes/{id}` removes a world.

#### `POST /v1/instances/{id}/hibernate`

Puts a volume-backed `ready` instance to sleep: its world is saved to the volume and its RAM to a
hibernate snapshot on disk, then the VM exits. While asleep it holds no VM, slot or RAM.

**Request (`HibernateRequest`, strict; an empty body is fine):**

| field | type | default | |
|---|---|---|---|
| `players` | `"refuse"` \| `"kick"` | `"refuse"` | players are those the forwarder carries or the server's own status lists, whichever is more (a network group's proxy connects past the forwarder). `refuse`: any makes it `409 in_use` (players only the server lists get up to 3 s to leave its list first: one who just left), and so does a status that lists no count (nobody can say). They are counted first and again after `prep`, and the server's own count once new connections are held and right before `pause`, so a player who joined meanwhile refuses it too (its clients are let back in). `kick`: after `prep`, `kick @a`, then wait up to 5 s for both counts to reach 0 (the flush saves whatever is left either way) |
| `timeout_ms` | integer | `120000` | the client's budget: what `prep` gets of it (at least 30 s, at most 158 s) and, after that, how long new connections wait (at least 30 s); the daemon finishes a started hibernate even when the client leaves |
| `push` | bool | `false` | once committed, push the snapshot to the [object store](#object-store) in the background (`400` without one). A failed upload is retried, never undoing the hibernate |

A volume that is full, or that [lacks something its server wrote](recipe.md#a-world-that-is-saved-in-another-way), is
`flush_failed` before any phase.

**Phases**, in order: `prep` (GC and dropped caches, left out where the machine has no room for all of the server's memory; a server too busy to finish it in time stays up,
`503 server_busy`), `drain` (only with players to kick), `flush` (new connections wait from here, and
the state is `hibernating`; the guest saves every world, the players, and what belongs to no world
(scoreboards, teams, command storage, boss bars) — the `propel-flush` plugin on Paper and Purpur, `save-all flush`
until `Saved the game` then a `list` as a tick barrier on Fabric; where that isn't
answered, [in another way](recipe.md#a-world-that-is-saved-in-another-way), and the phase's `msg` says why — then `syncfs`es the volume
and drops its caches once more; `flush_failed` leaves the instance `ready`), `pause`, `snapshot` (the VM state and memory are
written, then the VM is killed: never resumed in place; short of RAM for the memory, idle hot tiers
evicted included, it is written to the store's disk like a [checkpoint's](#a-checkpoints-memory),
which takes seconds longer and as much free space again for `compress`; the phase's `msg` and
`stats.staging` say so), `compress` (the memory as a
`propel.chunks/v1` disk tier, zstd level 1, no hot tier), `commit` (the snapshot's `manifest.json`,
then `volume.json`, then the instance's record), and `push` (only with `push` or
`--remote-push-hibernate`: the background upload is queued). The snapshot has `lifecycle: "durable"`,
`fingerprint.disk_mode: "durable-volume"` and the volume's `disk_generation`; the previous one is
removed once this one is committed.

A server that doesn't answer a status ping for 10 s, at any point before `pause`, is
`server_busy` too: what is saved while a server is in the middle of something wakes up just as busy and
can't answer in time, and the wake would have to boot the world instead. Try again later, or `kill` it:
that saves its world alone. One that never answers any (`enable-status = false`: its build had no answer, and it gives none now) is `in_use` at once. The collection it was asked for goes on meanwhile; one of more than a minute
is more than Paper's own watchdog allows, which saves the world and stops the server.

`prep` takes most of the time, and almost all refusals come by its end (a busy server, a
[store](#the-store-lock) a `prune` holds for longer than 30 s or the budget, neither RAM nor disk for
the memory): until then the instance is `ready`, its players play on and others can join, and nobody is
kicked. From `flush` to `pause` it is a few seconds. A failure before `pause` leaves the instance
`ready`; one after it leaves the instance `stopped`, and so does memory that can't be [fetched from the
object store](#object-store) any more at any step: its volume is intact and the next `wake`
cold-boots it. A `kill` (or the daemon's stop) before `pause` calls the hibernate off, which then fails
with `409 durable_ineligible`, and saves the world as always. So does a [wake](#post-v1instancesidwake),
which keeps the instance up: the hibernate fails with `409 in_use`.

**Response:** `200` and the Instance, `state: "asleep"`, `ports: []`, `snapshot` the new hibernate
snapshot, `timings_ms` with `prep` (the caches dropped after the flush included), `flush`, `snapshot`, `compress`, `commit` and `hibernate` (the
whole call), and `drain` (the kick and its wait) when it kicked players. With `Accept: application/x-ndjson`, the phases stream as
`{"event":"progress","phase":"flush"}` lines, then `{"event":"result","instance":{…}}` or
`{"event":"error","error":{…}}`.

#### `POST /v1/instances/{id}/wake`

Brings an `asleep` or `stopped` instance back under the same id: on its previous slot (and host
ports) while that is its [wake-on-join](#wake-on-join) gateway, on any free slot otherwise. Concurrent wakes of one instance share one restore and answer the same Instance; a
wake of a `ready` instance returns it, and calls off a hibernate that hasn't come to its `pause` yet: whoever
wakes it finds it up, whatever was asked before.

**Request (`WakeRequest`, strict; an empty body is fine):**

| field | type | default | |
|---|---|---|---|
| `timeout_ms` | integer | `30000` | the wait for the first SLP answer after a restore (a cold boot gets at least 300 s, and more where the host's free memory is in small pieces) |
| `clock_offset_ms` | integer | the instance's | the guest clock's offset from the host's once awake. The world resumes at host time plus this offset |

The volume's `generation` is advanced (and `volume.json` committed) before the VM is forked. If
the volume's committed hibernate snapshot is eligible at the generation it recorded, the instance
is **restored** from it, its memory paged in on demand from the disk tier through userfaultfd
(`memory_backing: "uffd-4k"`, `timings_ms.step` present). Otherwise (`stopped`, the snapshot
removed, stale or ineligible here) it **cold-boots** from the volume (`memory_backing: "file-4k"`,
no `step`): the world is the one the last flush saved. A restore that fails falls back to a cold
boot. Every cold boot says so in the answer: `cold_boot_reason` is why the saved memory wasn't used, and is
absent after a restore. A wake refused before its VM was forked (no capacity, a daemon shutting down) changes
nothing: an `asleep` instance stays `asleep`, its snapshot still committed. A hibernate snapshot is
never restored onto a volume that moved on: spawning it directly is `409 snapshot_stale` on
`fingerprint.disk_generation`.

#### Wake on join

A volume-backed instance with wake on join (the default) keeps its slot while it has no VM
(`asleep`, or `stopped` with its world on the volume): the slot's forwarder is its gateway
(`wake.gateway`, the game port's `host` address). Without any VM it:

- answers Server List Pings (and pre-1.7 `0xFE` pings) from the server's own status, captured
  when it was last ready and again before each hibernate's pause, with `players.online` 0 and no
  player sample. Nothing is woken;
- wakes the instance on the first login (`Login Start`) whose name the policy admits: the same
  wake as `POST …/wake`, once. Every other login meanwhile joins it (`stats.coalesced`), and all
  are held until the server is ready, then replayed to it unchanged (a transfer's intent
  rewritten to a login), so `online-mode` encryption runs end to end with the real server. While
  it wakes, pings get the status with the MOTD prefixed `starting_motd`;
- sends a login still held after `hold_ms` (a cold boot takes longer) a Login `Disconnect` with
  `cold_boot_message`, and a name the policy refuses one with `You are not whitelisted on this
  server.` (that one wakes nothing). Garbage, a client too slow with its handshake (2 s) and
  connections to the other ports are closed.

A wake that fails gives the gateway back; the next login tries again. A daemon restart brings every
gateway back on its slot (reconcile). At most `--max-asleep` (default 64, up to 256) gateways are
up at once, on slots beyond `--max-instances`: a running instance never waits for an asleep one's
slot, and an instance asleep past the cap has none (`wake.gateway` absent) until its next sleep.
Asleep instances are not work: they don't keep `--idle-exit` from exiting (on macOS and
Windows the daemon then ends, and with it the gateways, until the next `propel-engine` command).

**`WakePolicy`** (strict in `CreateInstanceRequest.wake` and `PUT /v1/instances/{id}/wake`; an Instance's `wake.policy` is read leniently, so a later version's fields don't break a client):

| field | type | default | |
|---|---|---|---|
| `on_join` | bool | `true` | `false`: no gateway; the instance wakes only through `POST …/wake` |
| `hold_ms` | integer | `25000` | `1000..=29000`: how long a waking login is held (the vanilla client times out a silent server at 30 s) |
| `known_players` | `[string]`, optional | anyone | only these names (case-insensitive, at most 10000 player names) wake it; `[]` lets no login wake it (`propel-engine spawn --known-players` refuses an empty file). `Login Start` is unauthenticated: this keeps scanners and bots from waking it, not impostors out (`online-mode` and the server's whitelist decide who plays) |
| `starting_motd` | string, optional | `"Starting… "` | the MOTD prefix while it wakes (≤ 256 characters, no control characters) |
| `cold_boot_message` | string, optional | `"Server is starting up — please reconnect in a moment."` | what a login held past `hold_ms` is told (same limits) |

`PUT` replaces the policy: an asleep instance's gateway takes it at once, a running one's when it
next sleeps. It answers the Instance.

### Volumes

A volume is a persistent world disk: `$PROPEL_HOME/volumes/<vol_id>/` holds `volume.json`
(`propel.volume/v1`, written atomically) and `disk.ext4`, a copy of a snapshot's server image
(`cp --reflink=auto --sparse=always`, grown with `resize2fs` once, at creation). An instance
attached to it mounts it read-write as `/srv/server`. A volume has at most one writer: the
instance holding its lease. Killing or crashing an instance never deletes its volume; only
`DELETE /v1/volumes/{id}` does.

#### `POST /v1/volumes`

**Request (`CreateVolumeRequest`, strict):**

| field | type | default | |
|---|---|---|---|
| `from_snapshot` | string | required | the snapshot whose server image becomes the world (of a [layered](recipe.md#layered-builds) one, the server image of its recipe with every plugin in it, which is made first, once: in some seconds, or as long as a build's bake takes if its plugins need one. Without its recipe on this host that is `400`: build the recipe here, or use a snapshot built with `--no-layers`): a built snapshot, not a hibernate one, nor a checkpoint (`409 durable_ineligible`: its world is in its memory, not its server image) |
| `name` | string | none | `[a-z0-9][a-z0-9._-]{0,62}`, not starting with `vol_`; unique (`409 name_conflict`) |
| `size_mib` | integer | `8192` | the disk's size; at least the image's |

`201` and the [Volume](#volume), `generation: 0`, unattached.

#### `GET /v1/volumes`, `GET /v1/volumes/{id}`

`200` `[Volume]` sorted by id, or one Volume (id, unique id prefix or name).

#### `DELETE /v1/volumes/{id}`

| query | default | |
|---|---|---|
| `force` | `false` | first kill or forget the instance attached to it (live, asleep or stopped) |

Without `force`, an attached volume is `409 in_use`. Removes the volume's directory and every
hibernate snapshot of it. `200` `{"id": "vol_…", "instances_removed": ["ins_…"]}`.

A volume whose `volume.json` can't be read (garbled, a newer schema, or missing while its directory
is there) is left out of `GET /v1/volumes` (the daemon logs it), and while one exists, or the
volumes directory can't be listed, looking a volume up by name or prefix, creating a named one
and `prune --remote` fail closed with `500 internal` naming it: it may be the world that name
means, or pin a snapshot. `DELETE` with its full id and `force=true` removes it (its hibernate snapshots go to the
next `prune`).

### Network groups

Every instance's slot is isolated: its guest opens no connection to the host or another slot. A
network group is the one explicit exception: its **proxies** may open connections to its
**backends'** game port (25565), and nothing else. Backends can't reach the proxy or each other,
and an instance outside the group can't reach either.

Each backend gets a stable **service address** in its proxies' network, `172.16.1.<k>:25565`: `k`
is its place among the request's backends, from 1. It is the same address whatever slot the
backend runs in, so a proxy's snapshot can name it (`[server.velocity.servers] lobby =
"172.16.1.1:25565"`) and every clone of it reaches the backend. The proxy's connections arrive
from its slot's address; on `hvf` from the guest's gateway (`172.16.0.1`), as every client's do.
With Velocity's MODERN forwarding (Propel's default) the backend sees the address Velocity saw:
Propel's forwarder, the host end of the proxy's slot (`10.201.<n>.1`; on `hvf` the gateway again), not
the player's own. A backend also needs Velocity forwarding turned on: Paper's
`config/paper-global.yml` (`proxies.velocity.enabled: true`, `online-mode` as the proxy's, and
`secret` the proxy's `forwarding.secret`), brought by a `[[files]]` entry.

The links between proxies and backends follow the members' VMs: they go up when a member is ready,
come down before its slot goes back to the pool (a kill, a crash, a hibernate), and are made anew when
a member wakes in another slot. A `reset` or `snap` successor takes its predecessor's place in the group. A
backend's zero-kick `reset` has no players to transfer (they come through the proxy); Velocity's
`try` list reconnects them. A proxy's own `reset` kicks its players.

Taking a link down (`DELETE` of the network, or a member's kill, crash, hibernate or `reset`)
also cuts the connections it carried: nothing passes between two slots but a live link's
proxy → backend connections and their replies, so an open session does not outlive its link. A
killed member leaves its network; the other backends keep their service addresses.

On Linux a link is a few firewall rules and routes. On `hvf` it is an entry in the list that the
proxy's own VM process has of whom its guest may reach: the process connects to the backend's, which
hands the connection to its guest. No port of the Mac is opened for it or named in it, a backend's
process isn't told of it, and a server outside any group costs nothing measurable. Three things are its own:

- A proxy whose process doesn't take a change of its list within 10 s is stopped, as nobody could take a
  link from it any more. That is a crash like any other, whose `error` says that this is why.
- A backend has room for 512 connections from proxies, counted apart from the 512 from the Mac itself
  (players who join it directly, pings): neither takes the other's. One more is closed at once.
- A service address whose backend's server has stopped listening, its VM still up, accepts a connection and
  ends it, instead of refusing it.

Networks live as long as the daemon: a restart forgets them (and its start removes any rules a
previous daemon left), so create them again after one. While any network exists, an idle-exit
daemon (`--idle-exit`) stays up, even with all its members asleep.

#### `POST /v1/networks`

```json
{"name": "hub",
 "members": [{"instance": "proxy", "role": "proxy"},
             {"instance": "lobby-1", "role": "backend", "service": "lobby"}]}
```

| field | type | |
|---|---|---|
| `name` | string | `[a-z0-9][a-z0-9._-]{0,62}`, not starting with `net_`; unique (`409 name_conflict`) |
| `members[].instance` | string | an instance id, unique id prefix or name: a running instance, or a volume-backed one that is asleep or stopped (its wake attaches it) |
| `members[].role` | `"proxy"` \| `"backend"` | at least one of each |
| `members[].service` | string | a backend's name in the group (required for a backend, refused for a proxy; unique) |

An instance belongs to at most one network (`409 in_use`). `201` [Network](#network); the links of
the members already ready are up when it returns.

#### `GET /v1/networks`, `GET /v1/networks/{id}`, `DELETE /v1/networks/{id}`

`200` `[Network]` oldest first, or one Network (id, unique id prefix or name). `DELETE` takes the
group's links down (its members keep running) and returns the Network as it was.

### Reserved v0.2 routes

`/v1/proxies` and `/v1/proxies/…` are fixed now and answer every method with
`501 not_implemented` (CLI exit 8):

```json
{"error": {"code": "not_implemented",
           "message": "POST /v1/proxies is not implemented in this build (planned: v0.2)",
           "retryable": false,
           "details": {"feature": "POST /v1/proxies", "available_in": "v0.2"}}}
```

## Objects

### Instance

| field | type | |
|---|---|---|
| `id` | string | `ins_<ULID>` |
| `name` | string \| null | |
| `snapshot` | string | the snapshot id it was restored from |
| `snapshot_name` | string, optional | that snapshot's name, absent for an unnamed snapshot |
| `older_snapshot_reason` | string, optional | only in the answer to a spawn, or a reset into another snapshot, by the snapshot's name: why it isn't the newest one of that name, if that one lost its memory (`the newest w, snp_…, lost its memory, which was only in RAM when the machine went off …`). For people |
| `owner` | string, optional | the spawn's `owner` |
| `state` | string | see [states](#instance-states) |
| `slot` | integer \| null | the network slot (its netns and host-port block) |
| `backend` | `"firecracker"` \| `"gvisor"` \| `"hvf"` | the daemon's [backend](#backends). Open vocabulary |
| `memory_backing` | `"hugetlb-2m"` \| `"uffd-4k"` \| `"file-4k"` \| `"memfd"` | [decided once](#what-memory-is-made-of), at daemon start, but for what `memory_backing_reason` tells (`memfd`: the [gVisor backend](#backends)) |
| `memory_backing_reason` | string, optional | why `memory_backing` isn't the daemon's: the host has the memory, but can't make enough 2 MiB pages of it (`the host could make only 1776 of 2112 2 MiB pages`), or couldn't for the instance's snapshot, or for the server whose place it took. Absent for one that is on `uffd-4k` by design: a volume-backed one, whose wakes have [a way of their own](#post-v1instancesidwake), and one whose memory is paged in from an object store |
| `ports` | `[Port]` | empty until the restore's clock step |
| `clock` | object, optional | present after the clock step |
| `timings_ms` | object | each field optional |
| `pid` | integer \| null | the VM's process (Firecracker, `runsc` on gVisor, `propel-engine vm-host` on `hvf`) |
| `created_at` | string | RFC 3339 UTC, nanoseconds. A [checkpoint](#post-v1instancesidcheckpoint)'s successor keeps its predecessor's (the same server carries on); a reset's is new |
| `error` | error object, optional | present on `failed` and `crashed` |
| `log_offset` | integer, optional | the Paper log offset at the snapshot point. Every line from here was logged after the restore |
| `uffd` | object, optional | present with the `uffd-4k` backing |
| `volume` | string, optional | the attached volume's id |
| `volume_name` | string, optional | that volume's name |
| `cold_boot_reason` | string, optional | volume-backed: why its VM booted the world on the volume rather than restore the server's saved memory (`hibernate snapshot snp_… is not eligible (fingerprint.host_kernel.release)`, `the restore failed: …`, `the instance stopped without a hibernate snapshot`): the world is the one last saved, whatever else the server had in memory is gone. For people. Absent when the memory was restored, on the volume's first start and while there is no VM |
| `transferred` | integer, optional | a zero-kick `reset`'s response only: the players the old instance's console sent `minecraft:transfer` (`transfer` on Fabric and a vanilla jar; a Velocity proxy transfers nobody), and who left for it within 500 ms |
| `cut_off` | object, optional | a `reset`'s response, and a checkpoint's successor: `players`, how many were on the old instance and weren't transferred, or not let in by a new one of [another version](#a-reset-into-another-snapshot), and `why` |
| `wake` | object, optional | volume-backed: `{policy, stats, gateway?}`. `policy` is the [WakePolicy](#wake-on-join); `stats` `{count, last_ms?, coalesced, held_max}` counts the wakes logins started (`last_ms`: the last one, from the login to the server ready), the logins that joined a running wake and the most held at once, since the daemon started or the instance last took its slot (letting it go — `on_join: false`, past `--max-asleep` — zeroes them); `gateway` is the address the gateway answers on while the instance has no VM |

**Port:**

| field | |
|---|---|
| `guest` | the guest port |
| `proto` | `"tcp"` (`"udp"` is reserved). Open vocabulary: clients must accept unknown values |
| `role` | `"game"` on the first port (the Minecraft port), absent on the others. Open vocabulary |
| `host` | `127.0.0.1:<port>`: the daemon's forwarder, on a block of `--port-base` + 20 × slot. Open from the moment the instance is admitted until it is gone (asleep with wake-on-join: open still). Connections made while it is `starting` wait until it is ready |
| `direct` | `10.201.<slot>.2:<port>`: the guest itself, routable on the daemon's host only (on Windows inside the WSL2 distro: the CLI leaves it out). On [`hvf`](#backends) `127.0.0.1:<port>`, a free port of the Mac |

#### Instance states

| state | meaning | listed by `GET /v1/instances` |
|---|---|---|
| `starting` | admitted and restoring, or restored and waiting for its first SLP answer (`wait: "none"` returns this) | yes |
| `ready` | answered an SLP; the forwarder is open | yes |
| `killing` | a kill or a daemon shutdown is releasing it | yes |
| `failed` | never became ready (restore failed, or no SLP answer within `timeout_ms`); `error` says why | only with `?all=true` |
| `crashed` | was ready, then its VM exited or its UFFD handler failed; `error` carries the logs' tails. A server whose JVM exits without the host asking (a crash, an out-of-memory kill, an operator's `/stop`) powers its VM off, so it ends here too, the server's last lines in the tail | only with `?all=true` |
| `hibernating` | volume-backed: a `hibernate` is saving it (still `ready` during its `prep`) | yes |
| `asleep` | volume-backed: hibernated; no VM, slot or RAM; `wake` restores it | yes |
| `waking` | volume-backed: a `wake` is restoring or cold-booting it | yes |
| `stopped` | volume-backed: its VM ended without a hibernate (crash, its server's JVM exiting, daemon restart, a failed hibernate, its snapshot removed); `wake` cold-boots it from the volume | yes |
| `gone` | only in `DELETE` responses | no |

Lifecycle: `starting → ready → killing → (removed)`, `starting → failed`, `ready → crashed`. A
`reset` kills the old instance and returns a new `ready` one. A daemon restart kills every instance:
v0.1 instances never survive a restart (see `reconcile` in Health). Volume-backed instances are
recorded in `$PROPEL_HOME/instances.d`: an `asleep` one survives a restart unchanged, any other
becomes `stopped` and its lease is released. Their lifecycle adds `ready → hibernating → asleep →
waking → ready`, and `stopped → waking`. A failed spawn of `wait: "ready"`
leaves nothing listed (all or nothing). A `wait: "none"` instance that fails later is listed as
`failed`.

**Captured** (`GET /v1/instances?all=true`, one entry; its VM was killed with SIGKILL):

```json
{
  "id": "ins_01M9FRKCYWB56AES4HY2BM66GV",
  "name": null,
  "snapshot": "snp_01M9FRC9K5MJZ5WYC6SNAZ4T7T",
  "state": "crashed",
  "slot": 3,
  "backend": "firecracker",
  "memory_backing": "hugetlb-2m",
  "ports": [
    {"guest": 25565, "proto": "tcp", "role": "game", "host": "127.0.0.1:25660", "direct": "10.201.3.2:25565"},
    {"guest": 8123, "proto": "tcp", "host": "127.0.0.1:25661", "direct": "10.201.3.2:8123"}
  ],
  "clock": {"offset_ms": 0, "target_ns": 1796899190002759504, "guest_wall_delta_ms": -1, "steps": 1,
            "rng_injected": 32, "first_delta_ms": -1.916349, "ur0": "5d1e293b2f303fb7f31b3a6c63201de1"},
  "timings_ms": {"vmm_spawn": 0.679, "load": 20.644, "step": 5.77, "slp": 105.86,
                 "api_to_ready": 386.784611, "load_to_slp": 132.356, "admit": 245.459},
  "pid": 12242,
  "created_at": "2026-12-10T10:39:49.724094742Z",
  "error": {
    "code": "guest_crashed",
    "message": "guest crashed: firecracker exited (signal: 9 (SIGKILL))",
    "retryable": false,
    "details": {
      "log_tail": [
        "fc: 2026-12-10T10:39:49.989719363 [anonymous-instance:fc_vcpu 1] Received a VcpuEvent…",
        "fc: 2026-12-10T10:39:49.990936681 [anonymous-instance:fc_vcpu 0] Received a VcpuEvent…"
      ]
    }
  },
  "log_offset": 5464
}
```

#### `timings_ms`

All values are milliseconds (floats). A field is absent when its step didn't run: for example,
`renew`, `slp`, `api_to_ready` and `load_to_slp` are absent on a `wait: "none"` response.

| field | measures |
|---|---|
| `warm` | making the snapshot's hot tier usable for this spawn (rehydrated from the disk tier, or copied to the other hot-tier kind), plus a re-warm at admission of one evicted while it queued. Absent when it was ready |
| `admit` | from the start of admission to its end: the capacity-gate turn (**including any wait for capacity**), a re-warm of a hot tier evicted while it queued (also in `warm`), the slot lease, and the hugepage or RAM reservation |
| `queued` | waiting only: for a turn or for room, until the admission that succeeded began (in `admit`), and for the room to warm a missing hot tier before it. `0` or close to it when nothing was short. Making room (growing the hugepage pool, evicting a hot tier) counts as work |
| `vmm_spawn` | from the Firecracker fork until its API socket answers |
| `load` | the `PUT /snapshot/load` call |
| `step` | the clock step over vsock (one or two STEP rounds, including entropy injection) |
| `renew` | giving the server's random generators new seeds, so that clones don't share their numbers. Runs while the server is polled, so it overlaps with `slp`. Absent with `inject_entropy: false` |
| `slp` | from the end of the clock step until the server answers an SLP on the `direct` address and `renew` and the metadata push are done |
| `load_to_slp` | the same from sending `PUT /snapshot/load`. This is the warm-restore acceptance metric |
| `api_to_ready` | from the daemon receiving the spawn (or reset) request to ready, measured on `CLOCK_MONOTONIC`. It covers planning, queueing, `admit`, the restore and `slp` (and a zero-kick reset's `drain`) |
| `prep`, `flush`, `snapshot`, `compress`, `commit` | a `hibernate`'s phases |
| `hibernate` | the whole `hibernate` call |
| `drain` | a zero-kick reset's or a kicking `hibernate`'s response only. For a reset: from holding the slot's new connections, through sending the console lines (≤ 500 ms), to the last transferred player gone (≤ 500 ms more; their disconnects end it early) |

#### `clock`

| field | type | |
|---|---|---|
| `offset_ms` | integer | the guest's wall clock minus the host's: the requested `clock_offset_ms`, or how far behind the snapshot's time is |
| `from` | string, optional | `"snapshot"` when the guest goes on from the snapshot's time |
| `target_ns` | integer | the wall-clock time (Unix ns) the last step set the guest to (the guest's own with `from: "snapshot"`) |
| `guest_wall_delta_ms` | integer | the guest's wall clock after the last step, minus the host's wall clock plus the offset at that moment |
| `steps` | integer | `1`, or `2` when the first step landed more than 50 ms off |
| `rng_injected` | integer | bytes of host entropy injected (`32`). `0` with `inject_entropy: false` or when the guest refused the injection |
| `first_delta_ms` | float, optional | how far the guest's wall clock was off after the first step (what decided the second step) |
| `ur0` | string, optional | hex of the guest's first post-restore `getrandom` sample, taken before any injection. It is equal across clones when nothing reseeded the guest's CRNG |

#### `uffd`

Present only with `memory_backing: "uffd-4k"`. These are the native userfaultfd handler's
counters, refreshed while the instance runs.

| field | |
|---|---|
| `demand_faults` | page-fault events served |
| `bytes_copied` | bytes served with `UFFDIO_COPY` |
| `zero_blocks` | 64 KiB blocks served with `UFFDIO_ZEROPAGE`: all-zero in the snapshot, and in no chunk that was to become a huge page (one is copied whole) |
| `huge_chunks` | optional: 2 MiB chunks of memory that are one huge page: a woken server's, and any instance's where KVM is nested under something other than Hyper-V |
| `small_chunks` | optional: those that were to be and are on 4 KiB pages so far, because no huge page was free; they become some while the guest runs, for 5 minutes, as the host has large pieces of memory free. Neither there: huge pages weren't possible at all (before Linux 6.1, or for a restore that isn't served in chunks); the daemon's log says why |
| `eexist` | faults whose block was already (partly) present |
| `eagain` | faults deferred because the kernel answered `EAGAIN` |
| `removes` | `UFFD_EVENT_REMOVE` events (none without a balloon device) |
| `fault_us_p50`, `fault_us_p99` | optional: what a fault waited, from event read to served, in microseconds |
| `disk` | optional: a restore from the local disk tier (`propel.chunks/v1` read in place): its chunk counters, below |
| `remote` | optional: a lazy restore from a remote tier: the same counters |

The chunk counters (`ChunkStats`), so a local and a remote wake compare on one host:

| field | |
|---|---|
| `bytes_before_login` | optional: compressed bytes read before the first player joined (sent `JOINED_AFTER` bytes by the guest) |
| `bytes_total` | compressed bytes read |
| `requests` | chunk reads (Range GETs for `remote`), retries included |
| `retries` | reads repeated after a failed one |
| `chunk_failures` | failed reads: a transport error, a timeout, a frame that failed its sha256 |
| `stalls_over_100ms` | chunk loads that took over 100 ms, also those the server didn't wait for |
| `fault_wait_ms_p50`, `fault_wait_ms_p99` | optional: how long loading a chunk took, in milliseconds, whether the server waited for it or not |
| `prefetch` | `{chunks, useful, wasted}`: chunks loaded before the server asked for them: those it asked for on its last wake, or on a first one those after each it asks for. What became of them isn't known: `useful` and `wasted` are 0 |

### Snapshot

The manifest's own fields (`schema: "propel.snapshot/v1"`, `id`, `name`, `state`, `lifecycle`,
`created_at`, `expires_at`, `max_age_s`, `fingerprint`, `fingerprint_hash`, `guest`, `artifacts`,
`stats`, …) are flattened in at the top level, unchanged. Spec §2.2 defines them. Unknown fields a
newer writer added are preserved. The API adds:

| field | type | |
|---|---|---|
| `eligible` | bool | restorable on this host now |
| `ineligible_reasons` | `[IneligibleReason]` | empty when eligible |
| `cached` | bool, optional | `POST /v1/snapshots` only: an identical eligible snapshot was returned. Omitted when `false` |
| `hot_state` | `"present"` \| `"missing"` \| `"none"` | `missing`: recorded, but its file is gone (a reboot). `none`: evicted, or handed over to a [checkpoint](#a-checkpoints-memory). Either way a spawn re-warms it from the disk tier |
| `bytes` | integer | bytes it occupies (its directory plus its hot file) |
| `last_restored_at` | string, optional | RFC 3339 UTC, nanoseconds (like `created_at`): when an instance restored from it last came up — a spawn, reset or checkpoint once ready, or a wake that restored a hibernate snapshot. Absent when none has (a build is not a restore). Kept across daemon restarts, gone with the snapshot. To evict the least recently used, order by `last_restored_at`, else `created_at`, as the daemon's own hot-tier eviction does |
| `warmup_join` | object, optional | `{required?, problem?, reason?, detail?}`. Absent if there is nothing to say. `required: true`: the recipe itself has `warmup_join = true`. The other three are there together, if the snapshot was made without the [warmup join](recipe.md#the-warmup-join) as no player could log in. `problem`: a sentence for whoever uses `propel-engine` itself, with why, what it costs and how to turn the join off; it names the engine's commands and settings, and its words may change. For a tool that says it in its own words: `reason`, a code: `failed` (the join was tried in this build) or `failed_before` (it wasn't, as it failed in an earlier one and trying again costs too much for now); treat one you don't know as `failed`. And `detail`: what went wrong and nothing else, as `disconnected during login: Members only`, in one line of at most 301 characters, partly in the server's or a plugin's words |
| `layering` | object, optional | how its plugins came into it, below. Absent without plugins, and from an older engine's build |
| `base` | object, optional | it is a [base](recipe.md#layered-builds): `without` and `with` are the names of the plugins that builds load into it and of those that it has. What else is in it is Propel's own. Only [`GET /v1/snapshots?bases=true`](#get-v1snapshots) lists it |
| `lock` | object, optional | `POST /v1/snapshots` only: this resolution's `propel.lock` |
| `lock_changed` | bool, optional | `POST /v1/snapshots` only: write `lock` to `propel.lock`. Omitted when `false` |

**IneligibleReason:** `{field, kind, snapshot?, host?}`. `field` is a dotted manifest path such as
`fingerprint.host_kernel.release` or `artifacts.images[1].path`. `snapshot` and `host` hold the two
values when they differ. `kind` is one of:

| kind | |
|---|---|
| `not_ready` | `state` isn't `ready` |
| `expired` | past `expires_at` |
| `mismatch` | a host property differs from the fingerprint |
| `unsupported` | a value this build can't restore, such as a v0.2 `disk_mode` (→ `unsupported_snapshot`) |
| `image_missing` | a drive image is gone |
| `image_size_mismatch` | a drive image has the wrong size |
| `memory_lost` | memory-only, and its hot file is gone: it can never be restored |
| `host_unknown` | this host's fingerprint can't be known (no Linux host with installed runtime assets) |

A snapshot whose memory is only in an object store other than the daemon's (and not public) is
`mismatch` on `artifacts.mem.tiers.remote.store`, the daemon's store as `host`. An `asleep`
instance whose hibernate snapshot is ineligible for that reason alone (a daemon started without
`--remote-url`) is refused its wake (`invalid_argument`, naming the flag) and stays asleep, rather
than cold-booting without the RAM it slept with.

**`layering`** (feature `snapshots.layers`): `{used, base?, late?, problems?, unwaited?, reason?, detail?, lacked_memory?, next_late?}`. With
`used: true` this is a [layered build](recipe.md#layered-builds): the plugins `late` (their names, in the
order they were enabled in) were loaded into the running server of the snapshot `base`, which may be gone
since. `problems` are the errors that were logged meanwhile, and what else may be otherwise than after a
start (an order that came too late, events around the spawn that a plugin would have heard of, a plugin of the
base that a late one uses and doesn't name, work that one still had running, which comes first), a line each.
Else every plugin started with the server, for the `reason` (a word, see [the list](recipe.md#layered-builds);
expect ones that aren't in it) that `detail` puts in a sentence:

```json
"layering": {"used": true, "base": "snp_01MAKAGPJMXAMDFY902NNYZPTH", "late": ["MyPlugin"]}
"layering": {"used": false, "reason": "no_base", "detail": "there is no snapshot without MyPlugin yet", "next_late": ["MyPlugin"]}
```

`unwaited` are the names of the late plugins that had work running when the snapshot was made, and that nobody waited
for, as their work had no end the last time: the first of `problems` says so too. A build with `force` waits for them.
`lacked_memory: true` means the same as in an [error's `details`](#error-codes): `detail` says to give the server more
memory.

`next_late` are the names of the plugins that the next builds load late: the daemon makes a base without them as
soon as this build is over. It is there only where that is so. `no_base` can come without it (this start has shown
that one of them can't be loaded late), and other reasons and `used: true` can come with it (another base suits the
next builds better). It is never there if the host had no room for that base when the build ended: nobody knows when
there will be some, and the base is made then. Take the names from here, not out of `detail`. Like `reason` it tells
of the build that made the snapshot, so a cached answer (`cached: true`) repeats it. Whether the base is there by
now, `GET /v1/snapshots?bases=true` says. Don't wait for it without an end: a daemon that restarts before has
forgotten it, and the next build says `no_base` again. If the base couldn't be made, that one says `base_not_made`.

**`artifacts.mem.tiers.remote`** (absent unless pushed or pulled): `{state: "pending" | "ready",
store, key_prefix, format, page_bytes, compression, index_sha256, chunks_sha256, bytes, public?,
trusted?}`. `store` is the endpoint and bucket (`https://host/bucket`), or the base URL of a public
pull; `trusted` marks a public pull made with `trust_publisher` (the only public tier that restores).

**Captured** `POST /v1/snapshots` → `201` (a rebuild of a recipe whose image was cached; the
fingerprint hashes and image paths are shortened):

```json
{
  "artifacts": {
    "images": [
      {"bytes": 621805568, "path": "/var/lib/propel/runtime/rootfs/sha256-92b2ce33….ext4", "role": "rootfs", "sha256": "e297aab2…"},
      {"bytes": 576716800, "path": "/var/lib/propel/images/sha256-db93c9ec….ext4", "role": "server", "sha256": "0c7c0d30…"}
    ],
    "mem": {
      "bytes": 2147483648,
      "nonzero_bytes": 1730150400,
      "tiers": {
        "disk": {"bytes": 0, "compression": "zstd-1", "format": "propel.chunks/v1", "index_sha256": "0000…", "page_bytes": 2097152, "state": "pending"},
        "hot": {"kind": "hugetlbfs", "path": "/run/propel/hugetlbfs/snp_01M9FRCN4W4823QYAN6T0J7J6E.mem"}
      }
    },
    "vmstate": {"bytes": 28107, "sha256": "b12cb91a…"}
  },
  "created_at": "2026-12-10T10:36:43.073955977Z",
  "expires_at": "2026-12-17T10:36:43.073955977Z",
  "fingerprint": {
    "arch": "x86_64",
    "assets_hash": "sha256:92b2ce33…",
    "boot_memory": "anon-4k",
    "cpu_fingerprint": "sha256:aa5cc0c7…",
    "disk_generation": null,
    "disk_mode": "ephemeral-overlay",
    "host_kernel": {"release": "7.0.0-1020-azure", "version": "#21-Ubuntu SMP PREEMPT Tue Oct 27 22:34:38 UTC 2026"},
    "memory_mib": 2048,
    "recipe_hash": "sha256:3e97d8c5…",
    "vcpus": 2,
    "vmm": {"name": "firecracker", "sha256": "b33f46cd…", "version": "1.18.0"}
  },
  "fingerprint_hash": "sha256:47cf3a6e…",
  "guest": {
    "debug_exec": true,
    "egress": "none",
    "java_args": ["-Xms1G", "-Xmx1G", "-XX:+UseG1GC", "-javaagent:/opt/propel/propel-guard-agent.jar", "…"],
    "ports": [{"guest": 25565, "proto": "tcp", "role": "game"}],
    "server": {"build": 273, "protocol": 777, "type": "paper", "version": "26.3"}
  },
  "id": "snp_01M9FRCN4W4823QYAN6T0J7J6E",
  "lifecycle": "ephemeral",
  "max_age_s": 604800,
  "name": "lp-demo",
  "schema": "propel.snapshot/v1",
  "state": "ready",
  "stats": {"boot_to_ready_ms": 12382.413, "direct_launch": true, "image": "baked", "settle_ms": 500.069, "snapshot_log_offset": 15764, "…": "…"},
  "eligible": true,
  "ineligible_reasons": [],
  "hot_state": "present",
  "bytes": 2147530954,
  "lock": {
    "plugins": [{"dest": "plugins/LuckPerms-Bukkit-5.5.71.jar", "project": "luckperms", "source": "modrinth", "version": "5.5.71", "…": "…"}],
    "recipe_hash": "sha256:3e97d8c5…",
    "server": {"build": 273, "type": "paper", "version": "26.3", "url": "https://fill-data.papermc.io/v1/objects/…/paper-26.3-273.jar", "sha256": "2279e4e0…"},
    "version": 1
  }
}
```

The disk tier is `pending` in that response because it is compressed in the background after the
commit (Health's `disk_tiers_pending`). That compression runs on 4 threads at the lowest CPU
priority: in a helper process (`propel-engine debug compress`) placed in its own `propel/disk` cgroup
with `cpu.idle = 1`, or, where the daemon can't make that cgroup, on threads at nice 19. It is
paused (`SIGSTOP` / `SIGCONT` for the helper) while any spawn, reset, checkpoint successor or wake
is restoring — except when a request is short of room and evicting idle hot tiers could make
it once their disk tiers are written: those are then finished first (unpaused, at a normal CPU
weight, for up to 20 s) rather than refusing it. `lock_changed` is absent here because the request's lock
matched.

#### A failed disk tier

Where the disk tier can't be written, say because the disk is full, its `state` is `"failed"` and its `error`
says why: `{"state": "failed", "error": "write …/mem.chunks: No space left on device", …}`. The snapshot
restores as before while its hot tier is there, but on Linux that is in RAM: it is lost when the machine goes
off, and on Windows already when the WSL2 distro stops. Health counts them (`disk_tiers_failed`), and `propel-engine snapshots ls` and `propel-engine doctor` show
them.

It is tried again after a `DELETE` or a prune of snapshots (the daemon's own too), by a push of it, for a request short of room, when
the machine is shut down (a checkpoint's) and by the next daemon. The daemon alone knows of the failure: the
`manifest.json` in the store says `pending`.

### Volume

| field | type | |
|---|---|---|
| `id` | string | `vol_<ULID>` |
| `name` | string, optional | |
| `generation` | integer | advanced and committed before every VM that writes the volume is forked. A hibernate snapshot records it (`fingerprint.disk_generation`) and restores only onto it |
| `lease` | `{instance, since}` \| null | the writer: the instance whose VM has it mounted |
| `committed_snapshot` | string \| null | the hibernate snapshot of the last clean sleep (a hint; the generation decides) |
| `cloned_from` | `{snapshot}`, optional | the snapshot it was created from |
| `bytes` | integer | the disk's apparent size |
| `created_at` | string | RFC 3339 UTC |
| `server` | `{type, version}`, optional | the server it holds |
| `instance` | string, optional | the instance it is attached to (live, asleep or stopped) |

### Network

| field | type | |
|---|---|---|
| `id` | string | `net_<ULID>` |
| `name` | string | |
| `members` | `[{instance, role, service?, address?, slot}]` | `address` is a backend's service address (`172.16.1.<k>:25565`); `slot` is the slot the member's VM runs in now, `null` while it has none (its links are down) |
| `created_at` | string | RFC 3339 UTC |

### Health

| field | type | |
|---|---|---|
| `status` | `"ok"` \| `"degraded"` | the v0.1 daemon always reports `ok` |
| `version` | string | |
| `build_id` | string | compare with `propel-engine version --json` |
| `api` | integer | `1` |
| `backend` | `"firecracker"` \| `"gvisor"` \| `"hvf"` | the [backend](#backends) every VM runs on, decided at startup. Open vocabulary |
| `host` | `{arch, env, kernel, cpu, kvm}` | `env`: `bare-metal`, `hyperv-nested`, `kvm-nested`, `other-nested`, `apple-vz-nested`, `arm-nested` |
| `memory_backing` | `{mode, reason, instead?}` | the [backing](#what-memory-is-made-of) restores use, decided at startup. `instead` is what a server or snapshot gets that needs more 2 MiB pages than the pool has: the last one that did couldn't have them, as the host has the memory but not in pieces that large, and it still hasn't (absent otherwise). `reason` is a sentence for people; it also says when KVM is nested and this kernel gives guests only small pages, with which boots and wakes can take minutes (`propel-engine doctor` says what helps) |
| `hugepages` | `{policy, total, free, reserved, baseline}` | the pool of 2 MiB pages, which only `hugetlb-2m` takes from. `policy`: `dynamic` \| `static` (`--hugepages`). `total`: the pool (`nr_hugepages`). `free`: usable now (free minus kernel-reserved). `reserved`: promised to live instances and not yet faulted in. `baseline`: the pool size the daemon returns to |
| `memory` | `{room, available_mib?, promised_mib, short, uncounted?}`, optional | the host's memory and [how servers are counted](#how-servers-are-counted) against it. `room`: `expected` \| `full` (`--room`; always `full` on gVisor). `available_mib`: what the kernel says can still be used, absent on a Mac. `promised_mib`: of that, promised to what runs and not taken yet. `short`: it was below 256 MiB, and hasn't been at 512 since: stop a server, or the kernel may end one. `uncounted`: why the kernel doesn't count each server's memory by itself here, where it doesn't (a container, mostly). Absent from a daemon that predates it |
| `slots` | `{total, used, asleep?}` | the network slots the daemon holds (`--max-instances`, plus the asleep instances' beyond it), those a VM uses, and those kept as [wake-on-join](#wake-on-join) gateways |
| `instances` | integer | live instances |
| `prepares_in_flight` | integer | builds running, `rebuild_stale` rebuilds included |
| `assets` | `{provider, assets_hash, firecracker?, gvisor?}` | the installed runtime: the Firecracker version, on gVisor the runsc release, on `hvf` neither (the VMs are this binary's) |
| `pid` | integer, optional | the daemon's pid |
| `max_instances` | integer, optional | the concurrency cap |
| `max_asleep` | integer, optional | the most wake-on-join gateways at once (`--max-asleep`) |
| `capacity_waiters` | integer, optional | spawns and builds queued for capacity (`wait_capacity_ms`) |
| `disk_tiers_pending` | integer, optional | disk tiers still being written in the background |
| `disk_tiers_failed` | integer, optional | disk tiers that [couldn't be written](#a-failed-disk-tier). Absent from a daemon that predates it |
| `reconcile` | object, optional | what the startup reconcile cleaned up after the previous daemon (below) |
| `remote` | object, optional | the [object store](#object-store), absent without one: `{store, prefix, signed, host_id, pushes_pending, leases}` (`pushes_pending`: background pushes queued or waiting to retry; `leases`: the remote leases this host renews) |
| `features` | `[string]`, optional | the daemon's [capabilities](#capabilities-features), sorted; absent from a daemon that predates them |
| `busy` | boolean, optional | the daemon has work a stop, an upgrade or an uninstall would end: instances, builds, background jobs, network groups, a wake on join or a `snapshots push` / `pull` in progress (what keeps an idle-exit daemon up). Absent from a daemon that predates it: read `instances`, `prepares_in_flight` and the background jobs instead |

The optional fields are always sent by the v0.1 daemon (`features` only when non-empty). They
are optional only so that older clients and daemons stay compatible. The captured example below
predates `features`, `busy` and `memory`.

### How servers are counted

A server starts if there is room for it: 512 MiB of the host's memory stay free, and whatever runs can
still take what it was promised. How much that is for a server depends on what its memory is made of
(`memory_backing`) and on `propel-engine serve --room`:

| a server | `expected` (the default) | `full` |
|---|---|---|
| in ordinary memory (`file-4k`, `uffd-4k`, every wake) | what its start loads + its room to grow: a quarter of its `memory_mib`, at least 256 MiB, never more than what it lacks | all of its `memory_mib` |
| in 2 MiB pages (`hugetlb-2m`), or a gVisor sandbox (`memfd`) | all of it | all of it |

- **What a start loads:** nothing where it maps its snapshot's memory, the data of its stored memory for a
  wake, all of its memory for the first boot of a volume.
- **Once it runs:** what a server has taken is no longer promised to it, as it isn't available any more
  either. When it answers, only its room to grow is left (and what still has to come from an object store),
  until it ends.
- **The snapshot's memory that servers share** (`file-4k`) has places that are still empty, and a server that
  uses one fills it for all. Each server on it is promised a quarter of the snapshot's memory (at least 256 MiB)
  of them, together never more than there are.

**Who gains from `expected`:**

| the host | new servers | woken servers |
|---|---|---|
| bare metal (`file-4k`) | yes | yes |
| a VM, so WSL 2 and most rented servers (`hugetlb-2m`) | no: they count whole | yes |
| a Mac | nothing is refused for lack of memory: it compresses and swaps | the same |

On bare metal, 7 or 8 servers of 2 GiB start one right after the other on a machine of 7 GiB, instead of 2 (IT-26).
It is fewer once the first have run for some minutes, as an idle server then has about 250 MiB of its own. Of woken
ones, 5 start with 8 GiB available instead of 3. The daemon runs 8 at a time unless `--max-instances` allows more:
that is a limit of its own, also when there is memory for more.

**When servers use more than that.** With `expected` more of them run than could use all of their memory at
once. All that were promised room can take it at the same time. If they go on from there:

- Below 512 MiB available nothing new starts. Below 256 MiB `memory.short` is set, `ls` says so, and so does
  the daemon's log: stop a server.
- Stopping and resetting a server need no memory. Nor does hibernating one: it works with as little as
  100 MiB left, and gives the server's memory back.
- If nothing is left, the Linux kernel ends a program: a build first, then the biggest server or another
  program that uses much more, never the daemon (except in some containers, see below). Such a server ends as
  `guest_crashed` with the message `the machine ran out of memory (the kernel ended its VM)`.

**Many busy servers at once**, as tests in CI, use much more than idle ones. Where they need all of their memory,
one may now be ended that would have waited for room before. Count them whole then, `--room full`, or let fewer
run, `--max-instances N`. For the installed service that goes into a file beside its unit, which upgrades leave
alone:

```sh
systemctl cat propel.service | grep ^ExecStart    # the line to repeat, with the flag at its end
sudo systemctl edit propel.service
```

```ini
[Service]
ExecStart=
ExecStart=/usr/local/lib/propel/propel-engine serve --room full
```

`sudo systemctl restart propel.service` then takes it up (it ends the servers that run, their volumes saved).

**In a container** whose main cgroup holds the daemon itself, the kernel doesn't count each server's memory by
itself. A server that it ends for want of memory is then told as any other crash, and hibernating with little
memory left can end the server before it is saved. The daemon's log says so when it starts, `propel-engine doctor` and
`memory.uncounted` too.

In a container that may not lower its own out-of-memory score (`CAP_SYS_RESOURCE`), the kernel may end the daemon, and
all servers with it. The daemon's log says so when it starts.

**`reconcile`** (all integers):

| field | |
|---|---|
| `orphans_killed` | Firecracker (or other) processes still alive in an instance cgroup or directory. `0` when PDEATHSIG did its job |
| `instances_removed` | instance directories of the previous daemon |
| `staging_removed` | `shm/staging/*` and `snapshots/.staging/*` |
| `scratch_removed` | bake scratch (`images/.tmp-*`) and crashed writers' temp files |
| `slots_torn_down` | network slots left behind |
| `hot_files_removed` | hot files without a ready snapshot |
| `disk_tiers_resumed` | pending disk tiers whose compression restarted |
| `leases_released` | volume leases held by an instance the previous daemon lost |
| `instances_stopped` | volume-backed instances that weren't asleep, now `stopped` |

**Captured** (`GET /v1/health` on a fresh daemon):

```json
{
  "status": "ok",
  "version": "0.1.0",
  "build_id": "d4accb949790",
  "api": 1,
  "backend": "firecracker",
  "host": {"arch": "x86_64", "env": "hyperv-nested", "kernel": "7.0.0-1020-azure", "cpu": "AMD EPYC 9V45 96-Core Processor", "kvm": true},
  "memory_backing": {"mode": "hugetlb-2m", "reason": "hugetlbfs available; 2112 2 MiB pages free after growing the pool"},
  "hugepages": {"policy": "dynamic", "total": 0, "free": 0, "reserved": 0, "baseline": 0},
  "slots": {"total": 8, "used": 0},
  "instances": 0,
  "prepares_in_flight": 0,
  "assets": {"provider": "local-build", "assets_hash": "sha256:92b2ce33b4ec91c9546adb718f203348eb2f608a9f4c4698e96329e9522bbb25", "firecracker": "1.18.0"},
  "pid": 2653,
  "max_instances": 8,
  "capacity_waiters": 0,
  "disk_tiers_pending": 0,
  "disk_tiers_failed": 0,
  "reconcile": {"orphans_killed": 0, "instances_removed": 0, "staging_removed": 0, "scratch_removed": 0, "slots_torn_down": 0, "hot_files_removed": 0, "disk_tiers_resumed": 0}
}
```
