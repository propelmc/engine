# M3b notes: `spawn` / `kill` and memory backing

M3b ships what spec §8 lists for it: the §6.2 backing decision per spawn (with the file-4k and
apple-vz-nested guards), the hugetlb-2m hot tier with dynamic pool growth and worst-case
admission, automatic rehydration of an evicted hot tier from the disk tier, the native
userfaultfd handler behind a `PageSource` seam, and `propel spawn | reset | ls | kill | exec |
logs` over the §6.4 restore sequence: eligibility (`snapshot_stale`, `--rebuild-stale`),
`PUT /snapshot/load` with `resume_vm: true`, the two-phase STEP with host entropy, SLP polled at
1 ms, and the slot forwarder held until ready. `kvm-it.yml`'s `restore` job runs IT-2, 3, 4, 7,
8, 9, 10, 11 and 12 (`tests/it/run.sh`) on two GitHub-hosted KVM runners.

## Where the code differs from the spec text

The spec was updated to match each of these:

- **No daemon yet, so every instance has a holder process.** `propel spawn` starts a detached
  `propel debug hold <instance dir>` per instance. It restores the instance, owns everything the
  daemon will own (VM, slot, forwarder, UFFD thread, cgroup, reservation), holds `holder.lock`
  for its whole life and reports the instance as one JSON line. Liveness is "the lock is held",
  so a holder that died is seen at once: its instance lists as `crashed` and `kill` cleans up
  after it. `kill` sends SIGTERM to the holder (after checking `/proc/<pid>/cmdline` names it and
  the instance dir), waits 10 s for the lock, then SIGKILLs it and cleans up.
- **The backing is decided per spawn** from a quick probe (no pool trial), with the same guards;
  `spawn --memory-backing` overrides it. `auto` follows the snapshot's hot tier — hugetlbfs
  means hugetlb-2m, tmpfs uffd-4k — because the build (or `snapshots warm`) put it there by the
  host's measured decision; with no hot tier, that decision is made now, pool trial included.
  The daemon decides once at start.
- **The UFFD handler is one thread per instance** that serves its own faults (64 KiB blocks,
  `UFFDIO_ZEROPAGE` for all-zero ones). There is no shared worker pool.
- **`spawn --no-inject-entropy`** turns off the STEP seed, for IT-9's "off" half.
- **Snapshots record where the restore starts:** `stats.snapshot_log_offset` (the Paper log
  offset at the snapshot point, copied into each instance as `log_offset`, so `logs` and IT log
  scans start after the snapshot) and `stats.snapshot_guest_uptime_ms` (the guest's monotonic
  clock just before the pause, for IT-4's nanoTime check).
- **Instances carry more timings:** `load_to_slp` (the acceptance metric), `admit` (slot,
  forwarder, admission and cgroup before the fork) and `warm`; `clock` adds `first_delta_ms` and
  the guest's first post-restore `getrandom` sample `ur0`.

## Decisions M3b made that the spec left open

- **Admission counts promises, not pages.** A hugetlb-2m instance is promised its whole memory in
  2 MiB pages (worst-case private copy-on-write), a uffd-4k one its memory in RAM. What an
  instance still may fault in is its promise minus what it has (anonymous hugepages from
  `/proc/<fc>/numa_maps`, anonymous RAM from `/proc/<fc>/status`). Under `hot.lock` a spawn needs the
  pool (or `MemAvailable − 512 MiB`) to cover its promise plus every live instance's outstanding
  part. Firecracker maps the File backend `MAP_PRIVATE | MAP_NORESERVE`, so the kernel reserves
  nothing for it: without this accounting a burst of spawns could each see a full pool and all
  die faulting later. Pool shrinks (`kill`, hot tier release) keep the outstanding promises.
- **A kill keeps one instance's worth of hugepages.** It hands its reservation back, but the
  pool keeps the departing instance's pages usable for the next spawn instead of shrinking:
  growing the pool by 2 GiB took 250–300 ms of every hugetlb-2m spawn on GHA. At most one
  instance's worth idles after the last kill (and goes back 30 s later, `daemon::keeper`);
  a RAM admission that is short without it and `snapshots rm` / `prune` shrink it.
- **A snapshot a live instance restores from is never removed.** `snapshots rm` refuses it
  (`in_use`; `--force` kills its instances first) and `prune` keeps it with a warning.
- **The hot tier follows the backing.** hugetlb-2m needs it on hugetlbfs and file-4k on tmpfs;
  uffd reads either. A hot tier of the other kind is converted (copied, then the old one
  removed) under the snapshot's warm lock; a missing one is rehydrated from the disk tier with
  every chunk verified (a bad chunk is `restore_failed` naming it).
- **`--rebuild-stale`** rebuilds from the stale snapshot's `recipes/<recipe_hash>/recipe.json`
  and `lock.json` (the hash is re-verified), keeping its name, `max_age` and store.
- **`KVM_EXIT_FAIL_ENTRY` is retried once** on a rebuilt slot, also when the clock step fails
  while Firecracker is still exiting (`fc.log` names it first); `capacity_exhausted` — of the
  slot, the pool, RAM or a hot tier being rehydrated — is waited out only under
  `--wait-capacity`.
- **A spawn holds what it restores from until its holders report.** It keeps `store.lock`
  (shared), so `snapshots rm` / `prune` can't remove the snapshot before the instance records it,
  and the hot tier's warm lock (shared, or exclusive after warming or converting it), so another
  spawn's conversion can't unlink the file before Firecracker or the UFFD handler has mapped it.
- **A slot is skipped when its lock is held or one of its host ports is taken**, as a build's
  boot does; `reset` asks for its own slot and fails if it is gone.

## How the restore ITs work

- **One snapshot** (`tests/it/propel.toml`): Paper 26.3 b273, LuckPerms 5.5.71, PropelProbe,
  `egress = "nat"` with DNS `198.18.0.53`, the probe's `:8123` exposed, and two warmup lines
  (a LuckPerms group, and `probe dns pos.it.test neg.it.test` so the snapshot has a positive and
  a negative lookup behind it).
- **The mock network is on the host**, not in the slot netns: a dummy interface with
  `198.18.0.53` (DNS from `zone.json`, re-read per query; everything outside `it.test` goes to
  1.1.1.1 because the bake resolves through the recipe's nameservers too) and TLS endpoints on
  `.11` / `.12`. A slot reaches it through its NAT route; the test puts an ACCEPT for
  `198.18.0.0/24` ahead of the `PROPEL-INPUT` drop. The zone flips after the build (pos `.10 →
  .14`, neg NXDOMAIN → `.13`), and before each IT-4 restore the leaves are re-issued around the
  restore's target time: the right one valid ±1 h around it, the wrong one expired an hour
  before it.
- **Timer storms** are checked two ways: over each window between samples (excess ≤ 2 runs, min
  gap ≥ 50 ms), and as total runs against the guest's nanoTime since enable, which also catches
  a storm that ended before the first sample.
- **IT-7's steady MSPT** is the median of three 100-tick means taken 10 s after the async chunk
  generation finished; the worst tick is the maximum over every 100-tick window from the bench's
  start. The native baseline runs the same jar, plugins, seed and heap on 2 pinned host CPUs.
- **IT intervals use the guest's or the host's monotonic clock.** The runner's wall clock can be
  stepped mid-test (an Azure runner's moved ~0.9 s back during a 60 s watch), so timer windows
  are guest nanoTime read with the counts, loop deadlines and spawn times `/proc/uptime`, and
  wall time is compared only against a wall clock (IT-4's skew brackets the request with host
  time before and after it).

## Runner findings

- **A full kernel console slows restores.** On Azure's nested KVM every restore makes L1 log two
  `Unhandled WRMSR` lines (DEBUGCTL, `lbrv=0`) at KERN_ERR. They go to the framebuffer console;
  once it is full (~22 VMs in) every line scrolls the whole screen on a host CPU
  (`drm_fb_helper_damage_work hogged CPU`) and load→SLP rises from ~64 ms to ~101 ms for every
  later restore. An A/B with the console quiet removed the step (median 79.0 ms, p95 86.5 ms
  over 50). `propel setup` turns `kvm.report_ignored_msrs` off (and persists it in
  `/etc/modprobe.d`), `doctor` warns while it is on, and IT-2 checks no such line is logged.
- **DRBG state in the heap repeats across clones.** IT-9's clones differ in `/dev/urandom`,
  `NativePRNG` and `UUID.randomUUID()` with entropy injection on and off (their first
  post-restore `getrandom` already differs on x86), but a `SecureRandom.getInstance("DRBG")`
  seeded before the snapshot returns the same bytes in both: its state is heap, not kernel.

## Measured (GHA, 2 lanes per run)

The last full run on each runner family (two lanes each, every IT green; Azure after
`setup --ci` quieted the console):

| metric | Azure (2 lanes) | AWS (2 lanes) |
|---|---|---|
| IT-2 hugetlb-2m load→SLP, 50× | median 71.4 / 51.2 ms, p95 82.2 / 58.2 ms | median 85.0 / 85.3 ms, p95 94.3 / 96.0 ms |
| STEP (hugetlb-2m) | median 6.8 / 4.1 ms, p95 19.3 / 11.1 ms | median 15.4 / 11.3 ms, p95 19.2 / 17.9 ms |
| API→ready (hugetlb-2m) | median 129 / 102 ms, p95 147 / 108 ms | median 132 / 131 ms, p95 145 / 144 ms |
| admission (slot, forwarder, pool, cgroup) | median 48 / 40 ms | median 35 ms |
| IT-8 uffd load→SLP, 20× | median 182.0 / 177.4 ms, p95 192.4 / 188.8 ms; STEP 25 / 21 ms | median 172.5 ms, p95 193.2 ms; STEP 22 ms |
| uffd faults per restore | 3,150–3,500, 195–217 MiB, fault p50 23–29 µs / p99 97–119 µs | 3,380, 210 MiB, p50 19 µs / p99 86 µs |
| IT-11 rehydration (2 GiB, verified) | 1.9 / 1.6 s | 2.3 s |

- **IT-4** 20/20 per lane (+24 h and +30 d, 60 s watches): one STEP each, guest wall within
  22 ms of the target, guest nanoTime 62–113 ms past the snapshot point, no timer burst. Two
  Azure readings sat 0.56 and 0.87 s off the host's wall clock because the host's clock stepped
  (one request measured −860 ms on it).
- **IT-7** hugetlb-2m steady 0.37–0.58 ms vs native 0.39–0.51 ms, worst tick 78–120 ms vs
  165–205 ms native; uffd steady 0.61–0.81 ms, worst 159–377 ms. Chunk generation within 10% of
  native everywhere.
- **IT-3** 10/10 with every snapshot file unchanged; **IT-9** as above; **IT-10** all four stale
  fields exit 6 naming the field, and `--rebuild-stale` rebuilds offline; **IT-11** a bad chunk
  exits 9 naming it; **IT-12** all four backings and both refusals.
- **API→ready meets 120 ms on one Azure lane (102 ms) and misses it by ~10 ms elsewhere.** It
  includes ~35–48 ms of per-spawn admission that the M4 daemon does once (pre-built slots, a
  standing pool).
