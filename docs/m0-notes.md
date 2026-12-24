# M0 notes — decisions the spec left open

`docs/v0.1-spec.md` is the plan; this file records what M0 had to decide on top of it.

## Error mapping completions (§5.1 / §5.2)

The spec maps most codes. The rows it leaves open are completed in `propel-proto/src/error.rs`
(tested exhaustively):

| code | exit | HTTP | why |
|---|---|---|---|
| `in_use`, `name_conflict` | 2 | 409 | a "fix your invocation" conflict (`--force`, another name) |
| `not_implemented` | 8 | 501 | a feature this build lacks is an unsupported environment |
| `unsupported_snapshot` | 6 | 409 | same family as `snapshot_stale` |
| `version_mismatch` | 3 | 409 | client/daemon build conflict |
| `daemon_unreachable` | 3 | 503 | client-side only; never sent by a daemon |
| `download_failed` | 10 | 503 | retryable infra, like `infra_*` |
| `boot_failed`, `restore_failed`, `guest_crashed`, `step_failed` | 9 | 500 | server-side failure, not the client's fault |
| `server_busy` | 4 | 503 | the server didn't get to something in time; the same request can succeed later |

Retryable: `capacity_exhausted`, `infra_kvm_entry_failed`, `download_failed`, `daemon_unreachable`,
`server_busy`.
Every 503 carries `Retry-After`.

Stale/unsupported `details` carry `mismatch: [field…]` (the spec's key) plus `reasons:
[{field, kind, snapshot, host}]`, because several fields can fail at once.

## Wire formats

- **STEP** is the Gate B wire exactly as in spec §4.4: `STEP <ns> <seedhex|->` →
  `READY rc=… ur1=…` / `ERR …`. Golden tests are byte-for-byte reconstructions of recorded Gate B
  replies (the 30-day guard run and a clone run).
- **Control NDJSON** decodes in two stages, so an unknown op from a newer host is answered
  `unsupported` with its request id instead of an anonymous parse failure.
- **`propel.chunks/v1`**: each entry's `sha256` covers the *compressed* frame, so a chunk fetched
  by range is verified before decompression. The index also records `format`, `compression` and
  `total_bytes`, and `mem.index.json` is written as JCS so `index_sha256` is stable.

## Schemas

- **Manifest** `artifacts.images[*]` gains `bytes`: eligibility rule 5 compares the size.
- **Manifest reads preserve unknown fields** (`extra`, on the manifest and the fingerprint), and
  v0.2 enum values parse as `Other(..)`, which keeps `fingerprint_hash` verifiable for snapshots
  written by a newer Propel.
- **`recipe_hash` excludes the recipe `name`** (renaming must not invalidate a snapshot) and the
  declaration order of plugins and files (artifacts are sorted by `dest`). DNS is hashed only when
  `egress = "nat"`, defaulting to `1.1.1.1`.
- **`propel.lock`** is TOML: `version = 1`, `recipe_hash`, `[server]` (build, url, sha256), and
  `[[plugins]]`/`[[files]]`/`[world]` entries carrying every resolved digest. A `path` directory
  expands to one entry per jar. Modrinth entries record `sha512` as published plus the sha256 Propel
  computes.
- **Java args validator**: an arbitrary `-javaagent` can't be inspected for what it targets, so the
  validator rejects a second copy of the guard agent, plus `-Xms`/`-Xmx` (use `java.heap`),
  `-Djava.security.properties=` (Propel's) and non-G1 collectors, on top of the spec's list.

## Guard agent build

`cargo xtask agent` builds with **Temurin 25.0.5.1+2**, the guest runtime, pinned in
`guest/agent/jdk.toml`, downloaded and sha256-verified. The jar has to be byte-reproducible across
machines, so the build:
- lists entries explicitly in sorted order (directory traversal order differs between filesystems);
- stores entries uncompressed (`--no-compress`), because deflate output depends on the zlib the JDK
  links;
- stamps every entry `--date=2026-01-01T00:00:00Z`.

Committed jar sha256 `51b18f65b2d1282e2ef69548a6cd111e4bbe2d3d2e7935b4b881055f8ffe266b`.
The jar loads on that JDK and logs `rewrote sites=8 {java/util/Timer=6, java/util/TimerTask=1,
java/util/TimerThread=1}`, the Gate B signature. CI `agent-repro` rebuilds it on Linux and requires
byte identity. `guest/agent/GATE-B.sha256` pins the three source files.

## CLI

- Commands that later milestones implement exit 8 (`not_implemented`), with
  `details.available_in` naming the milestone.
- `propel build` already does the checks that need no daemon: it parses and validates the recipe,
  requires the EULA, and expands `path` plugins.
- `propel version` reports `guest_init_sha256: null` for a dev build that embeds the stub.

## CI

- `musl` runs `cargo xtask dist` under `cargo zigbuild` for both arches, checks that both binaries
  are static, and on x86_64 runs `propel version --json` to check the embedded digests.

## Coverage audit (M0)

CI `test` reports line coverage (`cargo llvm-cov`). Lines left uncovered, each on purpose:

| where | why |
|---|---|
| `propel-guest-init` `main` | the PID-1 reap loop runs only as a guest's PID 1; the stub is replaced in M2 (the banner is tested) |
| `embedded.rs` / `propel version` real-init branch | only one of stub / real init exists per build; the CI `musl` job re-runs the core + CLI tests with `PROPEL_GUEST_INIT` set |
| `Host::platform_default` macOS arm, `Arch::host` | per-platform `cfg!` branches; the `darwin` job runs the macOS side |
| `xtask` subcommand bodies | covered end-to-end by CI (`agent-repro` runs `agent --check`, `musl` runs `dist` for both arches); the helpers have unit tests |
| `panic!()` arms of `let … else` in tests | test scaffolding |

## T1 — private-repo runner probe (2026-12-09)

`runner-probe.yml`, three `ubuntu-latest` copies plus `ubuntu-24.04-arm`, run twice (runs
48306458603 and 48307614490). Each sample comes from that job's own log via
`gh api repos/<repo>/actions/jobs/<id>/logs`. Don't use `gh run view --log --job`: for matrix jobs
that share a name prefix it returns the same job's log every time.

The x64 samples (six of them):

| CPU | host | kernel | Hyper-V `0x40000004` EAX | 5248-page trial → granted |
|---|---|---|---|---|
| AMD EPYC 9V74 | Azure | 7.0.0-1020-azure | `0x140c2c`, bit 2 = 1 | 3496 |
| AMD EPYC 7763 | Azure | 7.0.0-1020-azure | `0x140c2c`, bit 2 = 1 | 3498 |
| Intel Xeon 6975P-C | AWS EC2 (`virt=amazon`) | 7.0.0-1018-aws | n/a (KVM host, no Hyper-V leaf) | 3483 |
| Intel Xeon Platinum 8370C | Azure | 7.0.0-1020-azure | `0x1e4e24`, bit 2 = 1 | 3567 |
| AMD EPYC 7763 | Azure | 7.0.0-1020-azure | `0x140c2c`, bit 2 = 1 | 3331 |
| AMD EPYC 9V74 | Azure | 7.0.0-1020-azure | `0x140c2c`, bit 2 = 1 | 3316 |

What every x64 sample shares:

| | private `ubuntu-latest` | public `paperplane` baseline [C] |
|---|---|---|
| vCPUs | **2** | 4 |
| RAM | **7.6–7.7 GiB** (MemTotal ≈ 8,122,092 kB) | 16 GiB |
| host mix | Azure (AMD and Intel) and AWS, the same mix as public | Azure AMD/Intel + AWS |
| `/dev/kvm` | present, `crw-rw---- root:kvm`, `KVM_GET_API_VERSION = 12` as root. The runner user isn't in `kvm`, so a udev rule is needed, as planned | same |
| nesting | Azure `kvm_amd.nested=1` (`Hyper-V: Nested features: 0x4a0000`); AWS `kvm_intel.nested=Y` | same |
| Hyper-V remote-TLB-flush hint | bit 2 is set on every Azure sample. That is the [CF] stall trigger, so hugetlb-2m stays mandatory there | — |
| 2 MiB hugepages | present and THP is `madvise`. Asking for 2048 pages gets all 2048; asking for 5248 gets **3316–3567** (a 6.5–7.0 GiB ceiling) | 10 GiB pool is feasible |
| OS | Ubuntu 26.04.1, sudo-rs 0.2.13, cgroup2 | same family |
| userfaultfd | `/dev/userfaultfd` is root-only and `unprivileged_userfaultfd=0`. That's fine: the daemon runs as root | — |

`ubuntu-24.04-arm` (Azure Neoverse-N2, 2 vCPU, 7.7 GiB, Ubuntu 24.04.5, 7.0.0-1020-azure) has **no
`/dev/kvm`** and no kvm modules. Asking it for 5248 pages got 3089. An arm64 KVM lane needs
different hardware, wherever the repo lives.

**Verdict:** KVM works on every private x64 runner, Azure and AWS alike, but each runner is half
the size of a public one. That shape is too small for the §7 suite as written:
- `spawn --count 4` (IT-5) needs about 5,248 pages; the most any runner granted is ~3,567.
- A 2-vCPU guest takes every host vCPU, so the IT-7 MSPT and latency gates can't be compared with
  the 4-vCPU baseline.
- The realistic ceiling is one hot snapshot plus two instances.

Per T1 this is the "bottleneck" branch: **decide on licensing or going public before M2's KVM
integration suite**, instead of paying for self-hosted runners. Larger hosted runners are another
option, but nobody has measured them, so their nested-KVM support is unverified.

**Outcome:** go public under open-core licensing (AGPL-3.0 engine, Apache-2.0 protocol and docs;
see `README.md`), which puts CI back on the 4 vCPU / 16 GiB public `ubuntu-latest` shape.
