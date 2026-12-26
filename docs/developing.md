# Developing Propel, Propel on macOS & Windows & Known Limitations

Licensed under the Apache License, Version 2.0 (see ../LICENSE-APACHE).

## Repository layout

| Path | What |
|---|---|
| `crates/propel-proto` | Wire types shared by host and guest: host↔guest contract, vsock STEP + control codecs, HTTP API v1 DTOs, error codes |
| `crates/propel-core` | Recipe / lock / manifest schemas, host probe and memory-backing decision, runtime assets, boot/build/restore/volume stacks, `propel-engine serve` daemon |
| `crates/propel-cli` | The `propel-engine` binary, including what a Mac's own daemon needs and the bridge to WSL 2 on Windows |
| `crates/propel-vmhost` | The VM host for macOS on Apple silicon (`propel-engine vm-host`): one VM per process on Hypervisor.framework, snapshots shared copy-on-write |
| `crates/propel-guest-init` | Guest PID 1 (static musl): mounts, networking, STEP and control servers, JVM lifecycle |
| `assets/assets.lock.toml` | Pinned runtime inputs (Firecracker, guest kernel, Temurin JDK, DejaVu fonts, Debian base layer, macOS' e2fsprogs by SHA-256) |
| `guest/` | Guest rootfs files, the Gate B guard agent (verbatim sources + committed jar), the durable-mode flush plugin, the [random renewal agent](../guest/renew/README.md), and the [plugin load agent](../guest/load/README.md) |
| `third_party/e2fsprogs` | The disk programs `setup` brings to a Mac: which source, what builds it, and the notice that goes with it |
| `wsl/` | The script that installs the daemon in the Windows distro |
| `examples/` | [`junit-ci`](../examples/junit-ci) (JUnit 5 adapter) and [`api-demo`](../examples/api-demo) (curl + CLI) |
| `.github/actions/setup-engine` | GitHub Action for KVM runners (engine CI, HTTP API integrators) |
| `tests/it/` | KVM integration suite (`kvm-it.yml`, `kvm-acceptance.yml` and `late-plugins.yml`); `newest.py`, the newest version of each server once a week (`newest.yml`); `mac.py`, the same for macOS, is run by hand on a Mac |
| `tests/perf/` | Two builds of the engine in turn on one machine, and what got slower or bigger: `compare.py`, by `perf.yml` on a Linux runner for each pull request and by `mac.sh` on a Mac |
| `xtask/` | `cargo xtask agent`, `flush-plugin`, `renew-agent`, `load-agent`, `dist`, `engine-manifest` |

## Building & testing from source

```bash
scripts/install-hooks.sh                    # once per clone: the git hooks in .githooks/ (below)
scripts/pre-push.sh                         # what CI checks on a push: privacy, fmt, clippy (+ cross targets), tests, shellcheck
cargo test --workspace
cargo run -p propel-cli -- doctor           # what this host supports, with a fix under every failure
cargo xtask dist                            # static guest init + propel-engine with it embedded → target/dist/<triple>/
sudo target/dist/<triple>/propel-engine setup  # Linux: install runtime assets and the daemon from that build
cargo xtask agent --check                   # verify the guard agent jar rebuilds byte-identically
cargo xtask flush-plugin --check            # verify the durable-mode flush plugin jar rebuilds too
cargo xtask renew-agent --check             # the same for the random renewal agent, and try it out in its JDK
cargo xtask load-agent --check              # and for the agent that loads plugins into a running server
```

On macOS (with `cargo-zigbuild` and `zig`, for the guest init):

```bash
cargo xtask dist --target aarch64-apple-darwin   # propel-engine with the guest init embedded, signed
python3 tests/it/mac.py target/dist/aarch64-apple-darwin/propel-engine   # all of Propel on this Mac's VMs
                                                 #   (--late-plugins DIR: with the plugins of tests/fixtures/late)
```

`dist` signs the binary (ad hoc, with `crates/propel-vmhost/entitlements.plist`): without that entitlement macOS lets no process make a VM, so what `cargo build` or `cargo test` leaves can't run one by itself (`crates/propel-cli/tests/vm_host.rs` signs a copy). `mac.py` keeps its own home in `/tmp/propel-it-mac` (one test copies it to a small disk image, to fill that); its last line is what it measured. Run it, and `vm_host.rs`, before a change to `propel-vmhost`, `vmm/mac.rs` or `mac.rs` goes in: hosted CI Macs can't run VMs.

The Linux side needs a Linux host with KVM, which a Mac isn't. From one, push the branch and have GitHub's KVM runners run the integration tests it touches (the names are in `kvm-it.yml`), or run `tests/it/run.sh` on a Linux machine of your own:

```bash
gh workflow run kvm-it.yml --ref BRANCH -f only="it15w it17"
```

### The Mac's e2fsprogs

Servers' disks are made and checked by `mke2fs`, `debugfs`, `e2fsck`, `resize2fs` and `dumpe2fs`. Linux has them; `setup` on a Mac downloads them, as the `[e2fsprogs]` of `assets.lock.toml` says, from a release of this repository that has nothing else in it. Where that can't be had, installed ones (`brew install e2fsprogs`) are used instead, and `setup` says so; run again, it tries again, and so does the next version of Propel. `propel-engine doctor` and `version` say which are in use, and `doctor` warns while they aren't the pinned ones. The tests that need them are skipped where there are none: to run them on the pinned ones, unpack the archive and put its directory in front of `PATH`.

They are built once per version, not with every engine release. To take a newer e2fsprogs:

1. Change `third_party/e2fsprogs/pin.env` (the sha256 is in the signed `sha256sums.asc` on kernel.org; check the `.tar.sign` too) and the version in `NOTICE` beside it. To build the same version in another way, raise `REVISION` instead.
2. In `[e2fsprogs]` of `assets.lock.toml` change version, URL and `strip` to match (a test compares them). Build an archive on your Mac (`third_party/e2fsprogs/build.sh DIR`, ~30 s, prints its path), pin its sha256, and run `mac.py --e2fsprogs ARCHIVE` with it. The guest reads what `mke2fs` makes: compare `dumpe2fs -h` of an image of the old one with the new one's.
3. Open a pull request. `e2fsprogs.yml` builds the files and leaves them as an artifact; pin the archive's sha256 from there, as another Xcode makes other bytes.
4. After the merge run `e2fsprogs.yml` with `draft`, which only `main` does: it makes a draft release if it built the very archive that is pinned. Publish it before an engine that pins it is released: `release.yml` starts by downloading the pinned URL as a user would, and makes no draft of an engine while it isn't there or has another sha256. It is a prerelease and stays one: the installers download the engine from `releases/latest`, which this must never become.

An engine with another pin installs those programs with its other assets, before its first daemon starts. No `assets_hash` covers them, so snapshots stay valid.

e2fsprogs is under the GPL, version 2, and Propel isn't: that is why the programs aren't in Propel's binary, and why their release has the unmodified source, `build.sh`, `pin.env` and the licences beside them. Whoever mirrors the programs has to mirror all of it.

On Windows the client is built from the Linux daemon it embeds: build the `x86_64-unknown-linux-musl` dist on Linux (the guest init only builds there), then hand it over with the same build id:

```bash
cargo xtask dist --target x86_64-unknown-linux-musl                     # on Linux
PROPEL_LINUX_X86_64=path/to/propel-engine PROPEL_BUILD_ID=<the same id> \
  cargo xtask dist --target x86_64-pc-windows-msvc                      # on Windows → propel-engine.exe
cargo test --workspace --exclude propel-guest-init                      # on Windows
```

From Linux, `cargo-zigbuild clippy --workspace --exclude propel-guest-init --all-targets --target x86_64-pc-windows-gnu -- -D warnings` cross-checks the Windows build (`windows.yml` runs the tests on `windows-latest`).

`scripts/pre-push.sh` runs the checks CI runs on a push, as far as the host can: install `cargo-zigbuild`, `zig`, `shellcheck` and the rustup targets `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl` and `x86_64-pc-windows-gnu` for the cross-target clippy, or pass `--fast` to skip it (`--strict` fails on anything skipped). `scripts/install-hooks.sh` sets `core.hooksPath` to `.githooks/`: before a commit, the privacy check and (when it stages Rust) rustfmt; its message must be a [Conventional Commit](https://www.conventionalcommits.org/) (`scripts/check-commit-msg.sh`, which CI also runs on PR titles); before a push, `pre-push.sh --hook`, which skips the Rust checks when the push changes nothing cargo builds or tests (docs, workflows, scripts). Its header lists what it checks and what it doesn't; `PROPEL_PRE_PUSH_FAST=1` drops the cross-target clippy, and `git push --no-verify` skips the hook once. On Windows the hooks run in Git Bash, and `windows.yml` runs `pre-push.sh` itself. The KVM integration tests aren't in it: run them on a KVM host (`tests/it/run.sh`), or dispatch the affected ones with `gh workflow run kvm-it.yml --ref BRANCH -f only="it15w it17"`.

No JDK is needed for `cargo build`: the jars in `guest/` are committed, each verified against its `SHA256` at build time. Architecture lives in each module's `//!` doc; [`AGENTS.md`](../AGENTS.md) lists the invariants.

Without systemd on Linux, running `propel-engine` as root automatically starts a session daemon (`propel-engine serve --session --idle-exit 10m`).

## Binary, modules and releases

The binary is `propel-engine`: the daemon, the bridge to WSL 2 and an internal CLI. People reach it through the front door `propel` (`propelmc/propel`), which installs modules such as Propel Dev and dispatches `propel <module> …` to them; the engine has no module dispatch of its own, and an unknown subcommand is a usage error (exit 2). Its stable machine contract is the HTTP API and the few CLI invocations [`docs/api-v1.md`](api-v1.md#machine-cli) lists.

A `v*` tag runs `release.yml`: the four `propel-engine-<target>` binaries, `engine.json` (the manifest the front door installs from: version, build id, API version, each target's file and sha256, written and checked by `cargo xtask engine-manifest`), `SHA256SUMS`, and minisign signatures of both (`engine.json.minisig`, `SHA256SUMS.minisig`, by the `MINISIGN_SECRET_KEY` secret, with `MINISIGN_PASSWORD` if the key has one, and checked against the committed `.github/minisign.pub`), in a draft release a maintainer publishes. A tag fails before anything is built while the secret or `.github/minisign.pub` is missing, or while the [Mac's e2fsprogs](#the-macs-e2fsprogs) that this engine pins aren't published.

## Propel on macOS

The daemon runs on the Mac as you, and each server is a VM of its own on Hypervisor.framework: any Apple silicon, macOS 15 or later. `propel-engine doctor` says whether a Mac can. Everything is under `~/.propel`: `runtime` (the guest's kernel and root filesystem, and the [programs that make disks](#the-macs-e2fsprogs)), `images`, `snapshots`, `volumes`, `hot` and `run` (the API socket, logs in `propel-serve.log`). `propel-engine uninstall` removes the runtime, `--purge` the rest. Run nothing with `sudo`: it is refused, as you couldn't use or remove what root made there.

- **The daemon** isn't a service: the first command starts it (~25 ms), it ends after 10 minutes with no request and nothing running, and one of another build is replaced once it is idle. It listens on its socket only. A server asleep with wake-on-join keeps no daemon up.
- **Memory:** servers map their snapshot's memory file copy-on-write, so what they only read is there once, in the file cache; a server that runs on its own adds what it writes. Nothing is set aside or refused for lack of RAM: like any other program's, a server's memory is macOS' to compress and swap. `footprint` and Activity Monitor don't count a VM's guest memory; `proc_pid_rusage` (`ri_phys_footprint`) does.
- **Disk:** a snapshot has its memory twice, compressed (~190 MB for Paper) and as the file servers map (`hot`, ~900 MB). The second goes when no server has run from it for three days, when the disk is nearly full or something else needs the room, or when a client says it is done with it, and is made again from the first when needed (~0.6 s). Taking a snapshot reserves the whole memory's size first, 2 GiB for Paper, and gives back what stays empty.
- **Time Machine** backs up `volumes` and leaves out the rest: snapshots, images, the runtime, `hot` and `run`. A build makes those again, but not a snapshot you took of a running server: what a world holds that you want to keep belongs in a volume.
- **Sleep:** servers stop with the Mac; their clocks are set right when it wakes.
- **Ports:** a running server has its ports on `127.0.0.1`, the first one's from 25600 on, the next one's from 25620 on, and so on. They are open only while it runs, or sleeps with wake-on-join. A place whose ports another program holds is passed over.

### The Lima VM of earlier versions

Up to version 0.3 the daemon ran in a Linux VM that Propel made with Lima (`propel-vm`, under `~/.propel/lima`). Nothing uses it any more, and nothing is taken over from it: snapshots are made again by a build, but a world in one of its volumes is only there. While the VM is there, `propel-engine setup`, `doctor` and `uninstall` say so, with the commands below. None of them changes it, not even `uninstall --purge`.

Its servers may still run, and nothing of this version sees or ends them. This stops them and the VM, and saves the worlds in its volumes first (the world of a server without a volume ends with the server, as always):

```bash
LIMA_HOME=~/.propel/lima sh -ec 'limactl shell --workdir / propel-vm sudo systemctl stop propel.socket propel.service; limactl stop propel-vm'
```

`limactl stop` alone isn't enough: Lima ends the VM after a few seconds, whether the worlds are saved or not.

To keep a world, copy its volume out. The daemon is stopped for that, so that nothing writes to it and the VM doesn't switch itself off meanwhile:

```bash
export LIMA_HOME=~/.propel/lima
limactl start propel-vm
in_vm() { limactl shell --workdir / propel-vm sudo sh -ec "$1"; }
in_vm 'systemctl stop propel.socket propel.service'
in_vm 'grep -H "\"name\"" /var/lib/propel/volumes/*/volume.json'   # which vol_… it is
in_vm 'mount -o loop,ro /var/lib/propel/volumes/vol_…/disk.ext4 /mnt; tar -C /mnt -c .; umount /mnt' > world.tar && tar -tf world.tar
```

The archive has the server's whole directory. Look for `world/level.dat` in the list, and for `world_nether` and `world_the_end`, which some servers keep beside it. A recipe whose `[world]` names the unpacked `world` builds a snapshot with that world, and `propel-engine spawn --volume NAME` starts a new volume from it. `[world]` takes one directory: the other two, if there are any, are in the archive only.

This deletes the VM **with every world and snapshot in it**, and what Propel 0.3 kept beside it:

```bash
sh -ec 'cd "$0"; ! command -v limactl >/dev/null || LIMA_HOME=$0 limactl delete --force propel-vm; rm -rf propel-vm propel-vm.yaml .propel-bridge.lock ../bin/propel-linux-aarch64; ls | grep -qv "^_" || rm -rf _*; cd ..; rmdir lima 2>/dev/null || :' ~/.propel/lima
```

If `limactl` can't delete the VM, all of it stays. Another VM in the same directory stays too, with the `_config` that Lima keeps there for all of them.

## Windows distro tuning (`propel-engine vm`)

On Windows 11, Propel imports its own WSL 2 distro (`propel`: Canonical's Ubuntu 24.04 WSL rootfs, pinned by SHA-256, cached in `%LOCALAPPDATA%\propel\cache`, its disk in `%LOCALAPPDATA%\propel\wsl`), turns systemd on in its `/etc/wsl.conf`, pipes the embedded Linux daemon in over `wsl.exe`'s stdin and runs `propel-engine setup` there (Firecracker when the distro has `/dev/kvm`, else gVisor). Commands talk to the daemon's TCP listener on `127.0.0.1:7171` (WSL's localhost forwarding) with the token mirrored to `%LOCALAPPDATA%\propel\api-token`. WSL stops a distro nothing holds, so starting it spawns a detached `wsl.exe` session that starts the daemon and lasts exactly as long as it runs: after 15 minutes idle the daemon exits and the distro stops with it. `propel-engine ls`, `propel-engine kill`, and `propel-engine ping` never wake a stopped distro.

- `nestedVirtualization=true` under `[wsl2]` in `%UserProfile%\.wslconfig`, then `wsl --shutdown` — Firecracker instead of gVisor (`propel-engine doctor` shows which runs)
- `memory=12GB` / `processors=8` in the same section — WSL 2 sizes the VM all its distros share
- `propel-engine vm config --idle-timeout 2h` (or `off`) — change when the distro stops
- `propel-engine vm stop` / `start` / `status` / `shell` — `wsl --terminate propel` and friends, through the bridge
- `propel-engine vm destroy --force` — `wsl --unregister propel` (every snapshot and volume in it) and its directory

## Known limitations (pre-release)

- **Some random generators still repeat across clones:** A restore gives the JVM's generators new seeds (`Random`, `SecureRandom`, `ThreadLocalRandom`, Paper's own; verified in IT-9), and leaves alone those that were given a seed. Not reached are a `SplittableRandom` or another `RandomGenerator` held since before the snapshot, a virtual thread parked then, and Fabric's worlds ([`guest/renew`](../guest/renew/README.md)).
- **In-flight spawn cancellation:** Disconnecting an HTTP client mid-`POST /v1/instances` does not cancel the in-flight spawn; pass a `name` or run `propel-engine kill --all` at the end of CI jobs.
- **Admission queuing:** Concurrent spawns are admitted sequentially; 4 parallel JUnit tests (8 servers) measured `api_to_ready` p50 560.9 ms / p95 674.7 ms on AWS.
- **CPU SKU variance:** Warm restores measure 60–90 ms median across typical AWS and Azure GHA runners, up to ~120 ms on slower Azure Xeon Platinum 8573C runners ([`docs/acceptance-v0.1.md`](acceptance-v0.1.md)).
- **Windows is a preview:** the WSL 2 bridge is tested in CI against a scripted `wsl.exe` and a fake daemon (hosted Windows runners have no WSL 2); its run on real Windows 11 hardware (setup, Firecracker under nested virtualization, idle stop; spec §7.3's M-WSL row) is still pending.
- **Windows is single-user:** the client reaches its daemon on `127.0.0.1:7171`, which on a PC shared by several Windows users any of them can bind while the `propel` distro is stopped (and so receive the API token). Use it on your own PC. Windows on Arm isn't supported (its WSL 2 runs arm64 Linux).
- **Recipes use `/`:** `files[].dest` and `seed_files[].dest` are paths in the Linux server dir, `/`-separated on every host (a `\` is refused, even on Windows). Git for Windows may check text files out with CRLF line ends, which changes their hashes (and `propel.lock`) from a Linux checkout's: a `.gitattributes` with `* -text` (or `eol=lf`) next to a recipe keeps them identical.
- **Scope:** Snapshots are host-local (cross-host migration and remote S3/R2 paging are planned next). Only volume-backed instances survive daemon restarts.
