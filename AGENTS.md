# AGENTS.md

## What This Is

The Propel engine (`propel-engine`) restores disposable Paper Minecraft servers from Firecracker
microVM snapshots. One static Rust binary is both the root daemon (`propel-engine serve`: VMs,
hugepages, UFFD, network slots) and the CLI/HTTP client. Linux hosts without `/dev/kvm` run the
gVisor backend (`runsc` checkpoint/restore) instead. A Mac runs the daemon itself, as its user, with
VMs of `propel-vmhost`; on Windows it runs in a WSL2 distro, behind a bridge.

- `docs/v0.1-spec.md` is the authoritative spec and milestone plan (§8: what each milestone must prove).
- `docs/api-v1.md` (HTTP API), `docs/recipe.md` (`propel.toml`), `docs/developing.md` (layout, builds).
- **Each module's `//!` doc is its reference.** Read it before changing the module, and keep it
  current in the same change.

## Build & Test

```bash
scripts/install-hooks.sh                       # once per clone: pre-commit, commit-msg and pre-push hooks (.githooks/)
scripts/pre-push.sh [--fast|--strict]          # every push gate this host can run: privacy, fmt, clippy ×4, tests, shellcheck
cargo test --workspace                         # all unit + CLI tests
cargo test -p propel-core recipe::             # one module
PROPEL_UPDATE_GOLDEN=1 cargo test -p propel-core   # regenerate golden files (review the diff!)
cargo xtask agent|flush-plugin|renew-agent|load-agent [--check]   # the committed guest jars, rebuilt reproducibly
cargo xtask dist [--target TRIPLE]             # static guest init embedded into propel-engine
PROPEL=… IT=… tests/it/run.sh <build|it2|…|cleanup>       # KVM ITs on Linux as root (`build` first; names in kvm-it.yml)
python3 tests/it/mac.py …/propel-engine        # macOS: the whole of Propel on this Mac's VMs
tests/perf/mac.sh [--only speed|memory]        # this branch against `main`, in turn, on this Mac: speed (20 min), memory (20 min)
sudo "$(cargo test -p propel-core --lib --no-run --message-format=json | jq -r 'select(.profile.test) | .executable')" --ignored   # root-only tests
```

- The pre-push hook runs `pre-push.sh`; don't iterate through GitHub Actions instead. KVM-touching
  changes run on a real KVM host (Linux; from a Mac, `kvm-it.yml` on GitHub's runners, below). Wine is
  no stand-in for `windows.yml` (it lets a directory with an open file be renamed).
- **A change to runtime behaviour** (a guest command, an exit, a refusal, a default, a timing) **is
  grepped for in `tests/it/*.sh`**, and an IT step relying on the old behaviour is updated in the
  same change.
- Re-run only the KVM ITs a change touches: `gh workflow run kvm-it.yml --ref BRANCH -f only="it15w it17"`.
  The full run is for guest payload or boot path changes, and before a release.
- **Tests pin their servers; `newest.yml` doesn't.** Once a week it runs the newest Paper, Purpur, Folia, Fabric and
  Velocity (`tests/it/newest.py`). By hand: `gh workflow run newest.yml --ref BRANCH`, for one of them with
  `-f server=fabric` or `-f server='paper@26.4.1#90'`.
- **Nothing gets slower or bigger unnoticed.** `perf.yml` compares each pull request with `main` on one
  Linux runner: build, build again after a plugin changed (which has to be a layered build), start, reset,
  first join, new chunks, ticks, sleep, wake, and an idle server's own memory and CPU after 1 and 20
  minutes. Hosted Macs run no VMs, so one that touches what a Mac runs has `tests/perf/mac.sh`'s table in
  its description. A price worth paying is said there too, and gets the label `accept-slowdown` (then run
  the job `verdict` again).
- `gh run watch <id>` once per literal id, never in a `for id in $ids` loop (zsh doesn't split it).

## Architecture

Crates (`crates/`); module docs hold the detail.

- **`propel-proto`** — wire types only (serde, serde_json, hex: `xtask/src/policy.rs` checks), as
  it compiles into the guest init: host↔guest contract, vsock 53/52 codecs, API DTOs, `ErrorCode`.
- **`propel-core`** — domain model and the daemon. Pure, portable logic (`recipe`, `lock`,
  `manifest`, `eligibility`, `probe::classify`, `backing::decide`, `checkpoint`, `gvisor`) is
  separate from the daemon's side: `*/host.rs` and `daemon::supervisor` are the same on Linux and
  macOS, `vmm` is what runs a VM on each (`fc`, `uffd` and `gvisor` on Linux). The
  build pipeline runs over the `Hypervisor` and `ImageOps` traits, so unit tests drive it with
  fakes; `daemon::Backend` is every API operation, `daemon::fake` (feature `testkit`) a scripted
  one; `hostmodel` is a seeded chaos run over a simulated host
  (`PROPEL_CHAOS_SEED=… PROPEL_CHAOS_STEPS=… cargo test -p propel-core hostmodel`).
- **`propel-cli`** — clap tree in `cli.rs`; `lib.rs::run` is the whole program with injected
  stdout/stderr and `ctx.rs::Ctx` injects the machine, so CLI tests run in-process against
  `testkit.rs`'s fake-backed daemon (`PROPEL_FAKE_PROBE=<file>` replaces the probe). `mac.rs` is what
  a Mac's own daemon needs, `wsl.rs` the bridge to the one in WSL 2 on Windows, `handshake.rs` what both do
  with a daemon of another build. `--json` prints the API's object unchanged.
- **`propel-vmhost`** — the VM host for macOS on Apple silicon: `propel-engine vm-host` is one VM on
  Hypervisor.framework that boots, pauses, snapshots and restores the guest Firecracker runs on
  Linux, a process per VM (`propel-core`'s `vmm::mac` starts them). All but `hv`, `cpu`, `machine`, `pages` and
  `program` is portable Unix code with unit tests; `crates/propel-cli/tests/vm_host.rs` runs real VMs, and
  `tests/it/mac.py` the whole of Propel on them (hosted CI Macs run none: run both on yours).
- **`propel-guest-init`** — guest PID 1: std + libc + `sha2` + `propel-proto`, no async runtime.
- **`xtask`** — reproducible jars, `dist`, a release's `engine-manifest`.

Gotchas the code won't tell you up front:

- `clippy.toml` bans std's print macros and stdout/stderr locks (a held lock deadlocked the
  daemon: use `logln!` or `run`'s handles), `process::exit` and `File::sync_all` (`fsx::fsync`,
  which propel-core's Unix unit tests skip); an exception is an `#[allow]` with a `reason`.
- The engine dispatches no plugins or modules (the front door `propel` CLI does):
  an unknown subcommand is clap's usage error, and its stable surface is `docs/api-v1.md`'s.
- propel-core and propel-cli also build and test on `x86_64-pc-windows-msvc`: Unix-only tests are
  `#[cfg(unix)]`, file primitives go through `fsx`'s portable shims.

## Invariants

Each is a rule whose violation is a bug; the named module's docs and tests hold the detail.

- **Guard agent sources are byte-identical to Gate B** (`guest/agent/GATE-B.sha256`, checked by
  `xtask agent`). Changing them reopens Gate B.
- **Manifests are forward-compatible:** unknown fields are preserved (`extra`); unknown enum values
  parse as `Other(..)` and make a snapshot ineligible (`unsupported_snapshot`), never a parse error.
- **Recipes are strict:** `deny_unknown_fields` everywhere (`xtask/src/policy.rs` checks), except that
  `Recipe::from_toml` removes a top-level `[dev]`; `eula` is required and never implied.
- **Identity hashes go through `jcs`**, which refuses integers beyond 2^53.
- **A VM is never resumed in place:** pause → snapshot → kill. `PausedVm` has no resume
  (`tests/typestate.rs` compile-fail cases), and the string for Firecracker's in-place resume
  state must not appear in the codebase.
- **A snapshot is visible only once its `manifest.json` exists,** written last (temp + rename) and
  removed first; everything before the commit is owned by a guard. Remotely too: the manifest is
  uploaded last, objects are never rewritten, and a manifest under another snapshot's id is refused.
- **A server that plugins failed to load into never becomes a snapshot:** once a load has changed it
  and come to nothing (`late_plugins::LoadError::changed`), only a reset or its end is left.
- **The bake key is the image content** (server, artifacts, properties, the files the bake writes,
  the whole `launch.json`, `assets_hash`, baked vs first-started). VM shape (but for the JVM
  arguments it sets: default heap, chunk workers), extra ports and snapshot steps stay out: changing them
  re-snapshots, never re-bakes.
- **Runtime inputs are pinned by sha256** in `assets/assets.lock.toml`; a mismatch is
  `download_failed` with the file discarded. Changing a pin, the guest payload or `rootfs_build`
  changes `assets_hash`, invalidating every snapshot built on the old one. (`[e2fsprogs]`, a Mac's
  disk programs, is in no hash.)
- **GPL programs are never part of Propel's binary:** a Mac's e2fsprogs are built by
  `third_party/e2fsprogs`, published in a release of their own with their source, licences and recipe
  beside them (`e2fsprogs.yml`), downloaded by `setup` and run as processes. Every run goes through
  `tool::e2fs`, which empties the environment.
- **The backend never changes a Firecracker host:** `auto` picks Firecracker wherever KVM works and
  its `assets_hash` is unaffected by gVisor. A snapshot restores only on its own backend
  (`fingerprint.vmm.name`); `runsc checkpoint` never runs with `--leave-running`.
- **`auto` takes `file-4k` on bare metal alone,** where the kernel puts tmpfs files into 2 MiB pages, also
  when asked (Linux 6.1). Never in a VM: each small page costs a nested host dearly. Asked for, it is allowed on
  `kvm-nested` without Hyper-V remote TLB flush (else 10–44 s TLB-flush stalls [CF]). hugetlb-2m stays the
  backing in VMs; there is no `uffd-2m`. On macOS (`hvf`) `file-4k` is the only one: a restore maps the
  snapshot's file.
- **How much a server counts with is decided in one place** (`room.rs`, for `serve --room`): in ordinary memory
  what its start loads and a quarter to grow, in 2 MiB pages and sandboxes all of it. What must hold is that all that
  runs can take what it was counted with at once; `hostmodel` checks it. A new way to use memory is promised first.
- **A hot file that servers map (`file-4k`) counts whole until it is written,** and then its holes, for each server
  on it as much as it may grow by (`room::of_holes`): a server that touches one fills it, a read too. So a dump gives
  back what it filled (`hot::Mapped`). The tmpfs has all of the RAM: on a full one that kills the VM.
- **A dump never loads memory** that the VM hasn't: nobody is promised that. The dump gets zeros there, and what
  belongs there is copied from its source afterwards (`uffd::unloaded`).
- **Out of memory, the kernel ends builds and helpers first, then servers, never the daemon:** whatever the daemon
  starts that may take much memory says what it is (`oom::Who`), or it had the daemon's -1000. That the kernel did it is
  read from the VM's cgroup, never guessed from the signal.
- **Guest memory that is ordinary memory gets its 2 MiB pages one way** (`thp::Huge`: a cold boot, a
  wake, `uffd-4k` on nested hosts but Hyper-V's), before the guest touches it: afterwards costs more
  than it saves.
- **Every Firecracker (and foreground `runsc`) is forked on an `fc-spawner` thread:** PDEATHSIG
  fires when the forking *thread* exits. The pre-exec hook never allocates.
- **Guest identity is fixed** (`172.16.0.2`, `06:00:AC:10:00:02`, CID 3, `tap0`); isolation is one
  netns per VM (on `hvf` one process per VM, which is its whole network), and the vsock socket is the
  relative `v.sock` in the instance dir.
- **A guest never opens a connection to the host or another slot,** whatever its egress; `nat`
  reaches the public internet only (`propel_proto::egress::NAT_BLOCKED`). The one exception is a network
  group's proxy → its backends' game port, one way, through the service address (`net::groups`: rules
  on Linux, on `hvf` a list in the proxy's own VM process); its links come down before a member's slot
  returns to the pool.
- **Admission before fork:** a spawn admits its worst case under `hot.lock` (every hugepage pool
  writer holds it); a build, hibernate or checkpoint admits everything it will need before it acts,
  and a refusal leaves the instance `ready`. Growing the pool never takes RAM promised to 4 KiB
  guests or sandboxes, and grown pages are recorded before the kernel is asked. A reset's or
  checkpoint's successor takes over its predecessor's held room, its RAM unchecked: it was there.
- **A request waiting in the gate holds nothing the head of the queue needs** (`daemon::gate`): no
  room (a build waits before each VM's admission), no hot-tier pin, and its `queued` record uses no
  tier (`instance::hot_users_in`). The exception waits outside the queue and goes before it: a
  finished build's hot tier, which holds its VM's room and its dump (`Gate::insist`).
- **Propel's own cache never refuses a start or a request:** its hot files' pages count towards the
  need; short of room, the least recently used (`snapshots::last_used`: last restored, else
  created) idle hot tier whose disk tier is ready is evicted (never a hot-only one, never one in
  use), first rushing pending disk tiers when that could cover it. A checkpoint takes over its
  parent's tier (its disk tier ready) rather than be refused.
- **Nor does it take RAM the host's other programs need** (`daemon::keeper`): idle hot tiers go when
  unused, when the host is short, beyond their share of its RAM, when a client no longer needs
  one (`cool`, never one in use), and at shutdown. Only a request that needs the room, a `cool` or
  a shutdown drops one whose last instance just ended: a reload would restore it next. On disk
  (`HotKind::Disk`, macOS) they take no such RAM: neither a share nor a shutdown drops them, and what
  they go short of is the disk.
- **Idle exit never cuts work short** (`daemon::busy_with`).
- **What is in use is never removed:** a snapshot a live instance restores from, a committed
  hibernate snapshot a volume or `asleep` instance names (and every hibernate snapshot while volumes
  can't be fully listed), a leased remote snapshot. `rm` says `in_use`
  (`--force` kills or stops the holders first); `prune` and `prune --remote` keep them.
- **`store.lock`: requests sharing it wait (bounded, `store::STORE_WAIT`); a request taking it
  alone (`rm`, `prune`, `warm`, `volumes rm`) tries once, never waits** (`Store::lock_exclusive`;
  only the daemon's own cleanup is waited for, `Inner::lock_alone`),
  and background work never waits for it either.
- **A volume is deleted only by `volumes rm` / `DELETE /v1/volumes/{id}`;** a kill, crash, failed
  hibernate or forced snapshot removal detaches or stops, never deletes. `reset`, `snap`, Folia
  and Velocity refuse a volume (`durable_ineligible`).
- **Advance before write:** a VM that writes a volume forks only after `volume.lock`, `generation +=
  1`, the lease and `volume.json` are committed. A hibernate snapshot restores only onto its own
  generation, else the volume cold-boots.
- **A hibernate does what is slow or may refuse it while `ready`** (`prep`, the store, room for its
  dump), then holds clients and flushes: nearly all refusals come before any player is touched. Until the
  pause a kill, a shutdown (which flush themselves) or a wake calls it off (`Ctl::call_off`).
- **A hibernate commits in order** (manifest → `volume.json` → record, under a shared `store.lock`
  taken before the pause; the superseded snapshot removed only after). A failure before the pause
  leaves `ready`, after it `stopped` with the volume intact; a refused wake stays `asleep`.
- **A busy server's memory is never saved** (`vm::settle`, the one rule for hibernates and checkpoints):
  one that doesn't finish `prep` or answer a status ping in time runs on, and the caller gets
  `server_busy`. Saved, it would wake too busy to answer.
- **A checkpoint admits one memory plan before it drains** (`checkpoint::admit`, which the host model
  runs too) and pauses only at 0 players online; the gate turn is never held across the guest-paced
  drain, capture or fill. Refused before the pause, the VM is handed back `ready`; failed after it,
  the instance is `failed` and its staging is removed.
- **A build and a hibernate admit their dump through `staging::admit`** (the host model runs it
  too): RAM first, idle hot tiers evicted, else the store's disk; a hibernate decides before the pause.
- **A layered snapshot is what a whole build would have made**, or the build goes whole, or whoever builds
  is told what differs (`build::layered`, `layers::choose`). Late plugins go through every step after a start,
  and what didn't work is remembered in one table with one end (`layers::Record`).
- **What knows the inside of a server** (Minecraft's protocol, Paper's internals) **only makes things faster or
  nicer:** it checks first whether it fits, falls back by itself, and says so (`build::warmup_join`). A server
  software or version that Propel doesn't know has to run without it.
- **Nobody waits for a base to be made**, unless that is the quicker way to their own build, and whoever
  waits for its end, or for a lock that it holds, doesn't wait long (`daemon::bases`, `behind::up_front`).
- **An unused base goes before anything of the user's**, whatever runs short. `snapshots::drop_a_base` and a
  prune remove one for room, and `layers::surplus` alone says which.
- **An image that goes to other stores is named by its content** (`Store::content_key`), never by a bake key:
  a build would take it for its own.
- **A hot file is written only while no VM maps it:** a parent's handed to its checkpoint
  (`snapshots::rehome_take`) only once that VM is gone, and until then it can go back.
- **A zero-kick reset never idles a gate it handed off** (`daemon::handoff`): the gate is drained
  before `minecraft:transfer` and handed off, a failure idles it, and no supervisor, pool or
  instance lock is held while sending or waiting. A login is a player only after its guest sent it
  bytes, and only a valid player name and host ever reach the console.
- **A wake-on-join gateway never wakes for a ping, garbage or a refused name;** a held login is
  replayed or sent a Login `Disconnect`, never silently closed. Asleep instances are never `busy`.
- **A killed instance stays killed:** a reset's or checkpoint's successor is refused once its
  predecessor was killed.
- **A manifest never names a host path** (`eligibility::image_path_problem`; a pull rewrites them,
  `confine_images`). A URL snapshot is pulled only with `--trust-publisher`, recorded locally, and
  an untrusted one is never pushed.
- **Memory is never restored unverified:** every chunk is checked against `mem.index.json`, and
  only the daemon's own re-warm trusts an image stamp. A remote failure before the fork starts
  nothing; after it, the VM is killed (`stopped` for a durable instance, else `crashed`).
  Credentials come only from the daemon's environment, never a manifest.
- **No clone shares its siblings' random numbers, and no seeded generator loses its seed**
  (`guest/renew/README.md`); a failure is logged, never fatal.
- **Metadata is pushed, never pulled** (`mds_set` over vsock 52, after STEP, before ready); a
  failed push fails the restore, and versions only grow.
- **Root never runs a binary a user can replace:** `propel.service`'s `ExecStart` names a root-owned,
  root-only-writable binary directly in a root-only system directory, else setup's root-owned
  copy in `/usr/local/lib/propel`, which is Propel's alone (`setup::trusted_exe`, `daemon_exe`).
- **`uninstall --purge` removes only the daemon's own directories** (`setup::STATE_DIR`,
  `RUNTIME_DIR`), never storage it didn't create (`setup::purgeable`); the WSL distro, which holds
  the data, is deleted only with `--purge`. On macOS, where they are the user's own
  directories, only what has a name of Propel's goes (`store::data`).
- **`connect` prints the token's file, never the token** (`connect.rs`).
- **A bridge never trusts its VM's downloads or shells:** pinned rootfs, the piped daemon checked
  in the distro, argv via `--exec`, `wsl.exe` by full path, an owner-only API token; bridged
  clients drop `direct` addresses.
- **Recipe destinations read the same on every host:** `normalize_dest` splits on `/` only and
  refuses `\`.
- **Every error is a `PropelError`** with a stable `ErrorCode`; exit code and HTTP status come from
  the code, never ad hoc.

## Keeping This File Short

It is loaded into every agent session. Describe a module in its `//!` doc (every non-test source
starts with one; `xtask/src/policy.rs` checks), not here; add an invariant only for a rule whose
violation is a bug, in one or two lines naming where it lives. A rule a machine can check belongs
in `clippy.toml`, `xtask/src/policy.rs` or a hook, with only a pointer here.

## Public-Repo Privacy Hygiene

This repository and its full history are public. Tracked files and commits must never contain:

- local home directories (a macOS `Users`, real Linux or Windows `C:\Users` home; fixtures like `/home/u` are fine);
- real names or private personal email addresses (configure your public or GitHub noreply identity via repo-local `git config`);
- references to private notes or unpublished research by path or filename (cite results inline,
  e.g. "[CF] 44–100 ms").

`scripts/privacy-check.sh` runs in the pre-commit hook and CI's `privacy` job.

## Commit Convention

[Conventional Commits](https://www.conventionalcommits.org/): `<type>[(scope)][!]: <description>`,
types as in `scripts/check-commit-msg.sh`, which the commit-msg hook and the `pr-title` workflow
(a PR title is its squash commit) run.

**The subject says literally what the commit changes**, and so does a PR's title: a verb first (add,
remove, fix, rename, reduce), then the command, setting or part that changed, in at most 72
characters. Someone who doesn't know the reason must still see what was done. The problem behind it,
what users notice and what was measured go into the body.

| Not | But |
|---|---|
| `fix: a server with 1 GiB gets through its first start` | `fix: reduce memory use of Minecraft servers below 1536 MiB` |
| `feat: a build loads the plugins that changed into a running server` | `feat(build): reuse a base snapshot and load only changed plugins` |

## Testing Standards

**Aim for 100% coverage on every new module.** Before claiming completion, walk every public
function, error branch and edge case and verify a test exercises it; anything untested needs a
written reason (e.g. "thin clap wrapper around tested logic"). "The tests cover the core" is a
smell: list what's not covered and decide explicitly. CI fails a PR whose new module covers
under 90% of its lines (`cargo xtask coverage-gate`) unless `xtask/coverage-exempt.txt` lists
it with the reason (e.g. only the KVM ITs reach it).

**External-API clients are tested against captured real responses:** the happy path's fixture
is a real `curl` of the live endpoint, verbatim, in a golden test per endpoint named as the source
of truth (`parses real Modrinth response shape`). Hand-rolled ones test your assumptions in
lockstep with the parser (a Modrinth parser once required `hashes.sha256`, which real responses
never carry); they're fine for edge cases and errors.
