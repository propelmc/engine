# Propel

A snapshot-native execution runtime for Minecraft servers.

Propel boots a Minecraft server once, captures its full memory and disk state, and restores isolated instances in **60–90 ms**. Roll a live server back in place without kicking connected players, or hibernate a persistent world to **0 MB RAM** and wake it right where players left off.

One static Rust binary (`propel-engine`) and a local HTTP API (`127.0.0.1:7171`), built for plugin development, parallel CI testing, minigame instancing, and serverless hosting. This repository is the engine: people use it through the front door `propel` CLI and its modules, such as Propel Dev; integrations talk to its [HTTP API](docs/api-v1.md).

| | |
|---|---|
| Warm restore (load → Server List Ping) | 60–90 ms |
| First join to Play | 113–145 ms |
| Zero-kick `reset` to Play | ~270 ms |
| Hibernated world | 0 MB guest RAM |
| Restored clock jump (+30d) | 0 timer storms |

Full per-CPU benchmarks: [`docs/acceptance-v0.1.md`](docs/acceptance-v0.1.md).

## Primitives

Propel is built around three primitives: **Snapshots**, **Instances**, and **Volumes**.

A recipe (`propel.toml`):

```toml
[server]
type = "paper@26.3"
eula = true
```

**Ephemeral instances** — isolated clones with exact rollback:

```bash
propel-engine build                        # boot, warm up, snapshot → propel.lock
propel-engine spawn                        # ✓ my-server-1   127.0.0.1:25600   74 ms
propel-engine exec "say hi" --expect hi    # targets the sole running instance automatically
propel-engine reset                        # ⟳ rolled back on the same port · players transferred
propel-engine kill                         # ✓ stopped & discarded
```

**Persistent volumes** — worlds that survive kills, restarts, and hibernation:

```bash
propel-engine spawn --volume smp           # attach a persistent volume (created on first use)
propel-engine sleep smp                    # flush world → save RAM → 0 MB RAM (alias: hibernate)
propel-engine wake smp                     # demand-paged restore, same state
propel-engine kill smp                     # stops the VM; the volume stays intact
propel-engine volumes rm smp               # the only command that deletes a volume
```

**Server variants and proxies** — Paper, Folia, Purpur, Fabric (`fabric@26.3+0.20.1`, with
`mods`), your own jar (`type = "paper"` + `jar`), and Velocity (`velocity@4.3.1`). A network group
lets a proxy reach its backends at stable service addresses, one way only:

```bash
propel-engine network create hub --proxy proxy --backend lobby=lobby-1   # lobby → 172.16.1.1:25565
```

Every command accepts `--json`, and exit codes map stably to API errors ([`docs/api-v1.md`](docs/api-v1.md)).

## How it works

- **Hardware isolation & memory restore:** Each instance runs in a Firecracker KVM microVM (a gVisor sandbox on hosts without KVM, a microVM of Propel's own on macOS with `--backend hvf`) with a network of its own. `spawn` restores guest memory from 2 MiB hugepages (`hugetlbfs`) or demand-pages compressed chunks via `userfaultfd` (on macOS it maps the snapshot's file, copy-on-write), steps the guest wall clock over `vsock`, and reseeds the kernel's and the JVM's random generators before admitting traffic. VMs are never resumed in place; rollback is kill-and-restore.
- **Zero-kick rollbacks:** On `propel-engine reset`, the forwarder holds incoming reconnects, sends vanilla `minecraft:transfer` (1.20.5+), swaps the VM behind the same port, rewrites the reconnect's transfer intent so stock `accepts-transfers=false` servers admit it, and splices clients into the fresh instance.
- **JVM clock-jump & volume safety:** A 130-line JDK 25 bytecode agent moves `java.util.Timer` onto a monotonic clock without modifying Paper or disabling its watchdog. Persistent volumes enforce single-writer `disk_generation` leases and main-thread world flushes (`World#save(true)`), falling back to a clean cold boot if a disk has moved past its snapshot.

## Platforms

**Linux (`x86_64` / `arm64` with `/dev/kvm`):**

```bash
sudo propel-engine setup
propel-engine init my-server --accept-eula && cd my-server && propel-engine build && propel-engine spawn
```

**Linux without KVM (`x86_64` / `arm64`, e.g. most cloud VMs and CI runners without nested virtualization):** the same commands. `setup` installs gVisor instead of Firecracker and the daemon runs each instance in a `runsc` sandbox (checkpoint/restore, ~300–600 ms median warm restores on CI runners, p95 ≈ 1.1 s). There is no page sharing between instances (~1.5 GiB each, and each is admitted at its whole memory), and the clock offset, volumes, `snap` and remote tiers are Firecracker-only. `propel-engine serve --backend gvisor` forces it on a KVM host.

**macOS (Apple silicon):**

```bash
brew install lima
propel-engine setup
propel-engine init my-server --accept-eula && cd my-server && propel-engine build && propel-engine spawn
```

On macOS, Propel manages an Ubuntu 24.04 Lima VM automatically: it starts on demand, powers off after 15 minutes idle, and upgrades itself when idle. While it is awake it holds `127.0.0.1:7171` and `127.0.0.1:25600–25759` on the Mac (loopback only: the default 8 instance slots × 20 ports, bound up front so a restore is reachable at once; a connection to an empty slot is closed immediately), plus a further 20-port block, up to `127.0.0.1:27039`, for each instance asleep with wake-on-join. Nested virtualization adds latency (~400 ms warm restores). M1/M2 Macs lack nested KVM: their VM runs the gVisor backend instead (unmeasured there).

**macOS without that VM — preview:**

```bash
propel-engine setup --backend hvf
```

Nothing has to be installed first. Propel then runs on the Mac itself, without Lima and without root: each server is a small VM of its own on Apple's Hypervisor.framework (any Apple silicon, macOS 15 or later), and servers from the same snapshot share its memory. On an M3 Pro a warm restore takes ~35 ms, an idle Paper server ~360 MB of its own, and a command that finds no daemon starts one in ~25 ms; the daemon ends after 10 minutes unused. Network groups and remote tiers aren't there yet. It keeps its snapshots and volumes apart from the Lima VM's, which stays as it is until you remove it.

**Windows 11 (`x86_64`, WSL 2) — preview:**

```powershell
wsl --install --no-distribution   # once, as administrator, then reboot (skip if WSL 2 is installed)
propel-engine setup
propel-engine init my-server --accept-eula; cd my-server; propel-engine build; propel-engine spawn
```

On Windows, Propel imports its own WSL 2 distro (`propel`, a pinned Ubuntu 24.04 rootfs under `%LOCALAPPDATA%\propel`) and runs the daemon there; the client talks to it on `127.0.0.1:7171`. The distro starts on demand, stops after 15 minutes idle, and its daemon upgrades itself when idle. With nested virtualization in WSL 2 (`nestedVirtualization=true` under `[wsl2]` in `%UserProfile%\.wslconfig`) instances run on Firecracker; without it (and on Windows 10) on gVisor. Its memory is WSL's (`memory=` in the same file). Get `propel-engine.exe` from a release (`propel-engine-x86_64-pc-windows-msvc.exe`, renamed to `propel-engine.exe` somewhere on your `PATH`). The Windows client is built and tested in CI against a scripted `wsl.exe`; its run on real Windows 11 hardware is still pending, so treat it as a preview. It's meant for a single-user PC, and Windows on Arm isn't supported.

## CI, tests & API

- **GitHub Actions:** [`setup-engine`](.github/actions/setup-engine) installs and starts the engine on stock `ubuntu-latest` KVM runners:
  ```yaml
  - uses: propelmc/engine/.github/actions/setup-engine@v0.3.1
    with:
      version: v0.3.1
  - run: propel-engine build && propel-engine spawn --json
  ```
- **JUnit 5:** [`examples/junit-ci`](examples/junit-ci) — `@PropelTest` adapter giving each test an isolated server in parallel.
- **HTTP & Unix API:** `127.0.0.1:7171` (bearer token) and `/run/propel/propel.sock` (with `--backend hvf`, `~/.propel/run/propel.sock` alone) — see [`examples/api-demo`](examples/api-demo) and [`docs/api-v1.md`](docs/api-v1.md). `propel-engine connect --json` tells a client where the daemon is (starting it unless `--no-start`), which file holds its token, and which [features](docs/api-v1.md#capabilities-features) it offers.
- **Uninstall:** `sudo propel-engine uninstall` (Linux) or `propel-engine uninstall` (macOS, Windows) reverses `setup`; `--purge` also deletes the snapshots, images and volumes (on Windows and macOS the VM that holds them too, which plain `uninstall` keeps).

## Documentation

| Document | Contents |
|---|---|
| [`docs/recipe.md`](docs/recipe.md) | `propel.toml`, `propel.lock`, plugins, worlds, JVM & warmup options |
| [`docs/api-v1.md`](docs/api-v1.md) | HTTP & Unix API v1 reference, NDJSON streams, error codes |
| [`docs/acceptance-v0.1.md`](docs/acceptance-v0.1.md) | Multi-runner benchmarks, CPU breakdown, integration suite |
| [`docs/developing.md`](docs/developing.md) | Repository layout, building from source, macOS & Windows VM settings, limitations |
| [`docs/v0.1-spec.md`](docs/v0.1-spec.md) | Architecture specification and milestone gates |

## License

Dual-licensed open core:

- **Engine, daemon, CLI, guest init, guard agent, build tooling:** [AGPL-3.0-only](LICENSE) (commercial licenses available)
- **Wire protocol (`propel-proto`), docs, specs, examples, GitHub Action:** [Apache-2.0](LICENSE-APACHE)

On macOS, `setup --backend hvf` downloads five programs of [e2fsprogs](https://e2fsprogs.sourceforge.net), which Propel runs to make its servers' disks. They are not a part of Propel and under the GPL, version 2: their source, their licences and what builds them are beside them in a release of their own ([`third_party/e2fsprogs`](third_party/e2fsprogs)).

Communicating with Propel over its HTTP API or CLI does not make your code a derivative work.
