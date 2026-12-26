# Recipe reference: `propel.toml` and `propel.lock`

A recipe (`propel.toml`) describes one Paper server: the server jar, plugins, files, an optional
world, the VM shape, the JVM, the guest network and how the snapshot is taken. `propel-engine build`
resolves it into exact, hashed inputs. It records them in `propel.lock` next to the recipe,
bakes a server image and snapshots the running server.

Licensed under the Apache License, Version 2.0 (see ../LICENSE-APACHE).

- [Minimal recipe](#minimal-recipe)
- [Annotated example](#annotated-example)
- [Parsing rules](#parsing-rules)
- [Field reference](#field-reference)
- [Plugin shorthand](#plugin-shorthand)
- [Value syntax](#value-syntax)
- [Derived values and defaults](#derived-values-and-defaults)
- [How inputs are resolved](#how-inputs-are-resolved)
- [`propel.lock`](#propellock)
- [`recipe_hash`](#recipe_hash)
- [Bake cache and snapshot cache](#bake-cache-and-snapshot-cache)
- [`propel-engine build` options](#propel-build-options)
- [`propel-engine init`](#propel-init)

## Minimal recipe

```toml
[server]
type = "paper@26.3"
eula = true
```

This builds Paper 26.3 at its newest stable build. Every other field has a default.
`type = "paper@26.3#273"` pins build 273 instead.

The other servers are one `type` away: `"folia@26.3"`, `"purpur@26.3"`, `"fabric@26.3"` (with
`+<loader>` to pin Fabric's loader), and `"velocity@4.3.1"`, the proxy, which takes no `eula`.
Bring your own jar with a bare `type` (`"paper"`, `"vanilla"` or `"velocity"`) and `jar` or `url`;
see [`[server]`](#server).

## Annotated example

Every section and field, with the default or an example value:

```toml
schema = 1                      # must be 1 (the default)
name   = "lp-demo"              # default snapshot name; optional

[server]
type    = "paper@26.3#273"      # <software>@<version>[#<build>]; "paper@26.3": newest stable
sha256  = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364"  # optional pin
eula    = true                  # required; never implied

[server.properties]             # merged over online-mode=false, white-list=false, enable-rcon=false
"view-distance" = 6
"level-name"    = "world"       # the default; the [world] is extracted here

[[plugins]]                     # a Modrinth version
source  = "modrinth"
project = "luckperms"
version = "5.5.71"

[[plugins]]                     # a URL with its sha256
source = "url"
url    = "https://example.org/Foo-1.2.jar"
sha256 = "<64 lowercase hex: the jar's sha256>"

[[plugins]]                     # a local .jar, or a directory of *.jar
source = "path"
path   = "build/libs/my-plugin.jar"

[[files]]                       # copied into the server directory before the bake
src  = "test/LuckPerms/config.yml"
dest = "plugins/LuckPerms/config.yml"

[world]                         # optional
path = "fixtures/world"         # a directory, packed and extracted as <level-name>/

[vm]
memory_mib = 2048
vcpus      = 4
run_mib    = 768                # guest /run tmpfs cap (overlay upper layer + Paper log)
tmp_mib    = 256                # guest /tmp tmpfs cap

[java]
heap = "1G"                     # default: memory_mib / 2; the largest size of the heap (-Xmx)
args = []                       # extra JVM flags, validated

[network]
ports  = [8123]                 # extra guest ports exposed (at most 19)
egress = "none"                 # "none" | "nat"
dns    = ["1.1.1.1"]            # used only when egress = "nat"

[snapshot]
ready      = "slp"              # "slp" | "log:<regex>"
warmup     = [ { line = "lp creategroup base", expect = "successfully created", timeout = "10s" } ]
settle     = "500ms"            # default: "3s" without warmup_join, and for all but Paper and Purpur
warmup_join = true              # default: on unless online-mode or white-list is on, and then a build may do without
prep       = true
# bake     = true               # true: never a single-boot build; false: one despite plugins
# layers   = false              # false: every plugin starts with the server, also when only one changed
max_age    = "7d"
debug_exec = true
```

The repository has real recipes in `examples/junit-ci/propel.toml`,
`examples/api-demo/propel.toml` and `tests/it/propel.toml`.

## Parsing rules

**Strict keys.** Every table rejects unknown keys (`deny_unknown_fields`), including the top level,
`[server]`, each `[[plugins]]` entry, `[[files]]`, `[world]`, `[vm]`, `[java]`, `[network]`,
`[snapshot]` and each warmup step. A typo is an error, never a key that is silently ignored (only a
top-level [`[dev]` table](#top-level) is):

```text
$ propel-engine build
error[recipe_invalid]: invalid recipe ./propel.toml: unknown field `settel`, expected one of `ready`, `warmup`, `settle`, `prep`, `max_age`, `debug_exec`, `warmup_join`, `bake`, `layers` (at byte 99)
```

A recipe that uses a [shorthand form](#plugin-shorthand) is rewritten before it is parsed. Its
errors therefore have no `(at byte N)`, but they still name the field.

**Every recipe problem is `recipe_invalid`**, with exit code 2 (HTTP 422 from the API). Parse
errors stop at the first problem. Validation collects every problem and reports them all at once:

```text
error[recipe_invalid]: invalid recipe ./propel.toml: java.args[0] "-Xmx2G": set the heap with java.heap; ...
  - java.args[0] "-Xmx2G": set the heap with java.heap
  - java.args[1] "-XX:+UseZGC": ZGC is not supported in v0.1 (OOM at -Xmx3G in 4 GiB, 2x G1 MSPT); use the default G1
  - network.ports: 25565 is not allowed (the game port is always exposed)
```

**The EULA is never implied.** If `[server]` has no `eula` key, parsing fails with:

```text
server.eula: missing — Propel never implies the Minecraft EULA; accept it (https://aka.ms/MinecraftEULA) by adding `eula = true` under [server]
```

`eula = false` parses, and `propel-engine init` writes it unless you pass `--accept-eula`. `propel-engine build`
refuses it (`server.eula: must be true …`) and reports that problem first. Accepting the EULA is
what lets Propel write `eula=true` into the server directory.

`propel-engine build` checks all of this on the client before it contacts the daemon. It also checks that
every `path` plugin exists and that `--name` is valid.

## Field reference

All relative paths in a recipe (`plugins[].path`, `files[].src`, `world.path`) are relative to the
directory that holds `propel.toml`. They must stay inside it. Lexically, a path may not be absolute
and may not contain `..`. After symlinks are resolved, a path that leads outside the directory is
also refused (`… resolves to … through a symlink, outside the recipe directory; copy it in`).

### Top level

| Key | Type | Default | Rules |
|---|---|---|---|
| `schema` | integer | `1` | Must be `1`. |
| `name` | string | none | The default snapshot name (`--name` overrides it). Must match `[a-z0-9][a-z0-9._-]{0,62}` and must not start with `snp_`, the snapshot id prefix. Not part of `recipe_hash`. |
| `server` | table | required | See [`[server]`](#server). |
| `plugins` | array of tables | `[]` | See [`[[plugins]]`](#plugins). It also takes [strings](#plugin-shorthand). Paper, Purpur, Folia and Velocity only. |
| `mods` | array of tables | `[]` | Fabric only: the same tables as `plugins`, installed as `mods/<file name>`; see [`[[mods]]`](#mods). |
| `files` | array of tables | `[]` | See [`[[files]]`](#files). |
| `world` | table | none | See [`[world]`](#world). |
| `vm` | table | defaults | See [`[vm]`](#vm). |
| `java` | table | defaults | See [`[java]`](#java). |
| `network` | table | defaults | See [`[network]`](#network). |
| `snapshot` | table | defaults | See [`[snapshot]`](#snapshot). |

A top-level `[dev]` table is ignored, whatever is in it: it holds a plugin project's settings for its
development tools and changes neither the snapshot nor `propel.lock`.

### `[server]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `type` | string | **required** | A managed server, `"<software>@<version>[#<build>]"` (Fabric: `[+<loader>]`), or a bare `"paper"`, `"vanilla"` or `"velocity"` with `jar` or `url`; see below. |
| `jar` | string | none | A custom jar: a file inside the recipe directory, uploaded like any local input. Only with a bare `type`. |
| `url` | string | none | A custom jar from `http(s)`, with `sha256` required. Only with a bare `type`; not with `jar`. |
| `sha256` | string | none | 64 lowercase hex characters. A pin on a managed server (the resolved jar must be exactly this), required with `url`, checked against `jar`. For Purpur and Fabric, which publish no sha256, it is the only one there is. |
| `installer` | string | the newest stable | Fabric only: the server launcher's installer version (e.g. `"1.1.2"`). |
| `seed_files` | array of tables | `[]` | A custom jar only: `{ dest, url, sha256 }` files downloaded and verified on the host, placed at `dest` (a relative path in the server directory) before the first start, so a Paperclip jar finds its vanilla jar in `cache/` and bakes offline. `dest` must not be a path Propel writes. |
| `eula` | boolean | **required** for Minecraft servers | Must be present, and `propel-engine build` requires `true`. Refused for Velocity, which has no EULA. |
| `properties` | table | `{}` | `server.properties` entries; see below. Minecraft servers only (refused for Velocity). |
| `velocity` | table | `{}` | `[server.velocity]`: Velocity only; see below. |
| `plugins` | array | — | Shorthand: moved to the top-level `plugins`; see [Plugin shorthand](#plugin-shorthand). |
| `mods` | array | — | Shorthand: moved to the top-level `mods`. |

#### `type`

| Part | Rules |
|---|---|
| software | Before the `@`: `paper`, `folia`, `purpur`, `fabric` or `velocity` (managed), or a bare `paper`, `vanilla` or `velocity` with `jar`/`url`. Any other name parses but fails validation, naming the supported ones. |
| version | Between the `@` and any `#`/`+`: as the upstream API names it, only `A-Z a-z 0-9 . _ -` (Minecraft `26.3`; Velocity's own versions, `4.3.1`). |
| build | After an optional `#` (not Fabric): an integer ≥ 1 (at most 2^32 − 1). Without it, the newest build in the release channel at resolution time (`propel.lock` then keeps it). |
| loader | After an optional `+` (Fabric only): a Fabric loader version (`0.20.1`). Without it, the newest stable loader for that game version. |

| `type` | Server | resolved from |
|---|---|---|
| `"paper@26.3"`, `"paper@26.3#273"` | Paper | Fill v3 (`STABLE` builds) |
| `"folia@26.3"` | Folia | Fill v3 (`STABLE` builds) |
| `"purpur@26.3"`, `"purpur@26.3#2662"` | Purpur | Purpur API v2 (successful builds only) |
| `"fabric@26.3"`, `"fabric@26.3+0.20.1"` | Fabric (vanilla + Fabric loader) | Fabric Meta, Fabric Maven, Mojang |
| `"velocity@4.3.1"`, `"velocity@4.3.1#45"` | Velocity (proxy) | Fill v3 (`STABLE` or `RECOMMENDED` builds; never `BETA`) |
| `"paper"` / `"vanilla"` / `"velocity"` + `jar` or `url` | your jar, run as that kind | the recipe directory, or the URL checked against `sha256` |
| `"paper"` (without `jar` or `url`), `"paper@"`, `"@26.3"`, `"paper@26.3#"`, `"paper@26.3#0"`, `"paper@26.3#x"`, `"fabric@26.3#5"` | parse or validation error (`recipe_invalid`), naming the missing or bad part |

A custom jar runs as the kind its `type` names: `paper` for Paper and its forks (a Paperclip jar
patches on the first start), `vanilla` for Mojang's server jar, `velocity` for a proxy.

The keys of earlier pre-releases, `paper = "26.3#273"` and the separate `version` and `build`,
are refused with the replacement spelled out:
`server.paper: no longer supported; the server is one string now: type = "paper@26.3#273"`.

#### What each server needs

| | Paper, Purpur | Folia | Fabric | Velocity |
|---|---|---|---|---|
| `eula` | required | required | required | refused |
| `[server.properties]` | yes | yes | yes | refused (`[server.velocity]`) |
| `plugins` | yes | only plugins whose `plugin.yml` or `paper-plugin.yml` says `folia-supported: true` (as Folia reads it: `true` in any case, quoted or not, or YAML 1.1's plain `yes`/`on`; else `recipe_invalid`: Folia would skip them silently) | refused (`mods`) | yes (Velocity plugins) |
| `mods` | refused | refused | yes | refused |
| bake egress | none: Paperclip's vanilla jar is seeded from the jar's own download context; `nat` with any plugin (many fetch their libraries on first start) | none (same; `nat` with a plugin) | `nat`: Fabric's launcher downloads the game and its libraries, which are verified against the lock after the bake | none; `nat` with a plugin |
| ready | SLP and `Done (` | SLP and `Done (` | SLP and `Done (` (no Paper timing) | SLP and `Done (` |
| `warmup_join` | as configured | as configured | as configured | always off (a proxy has no world) |
| volumes (`spawn --volume`) | yes (the flush plugin, else [as below](#a-world-that-is-saved-in-another-way)) | refused, `durable_ineligible` (Folia has no save to trust) | yes (`save-all flush`, then `Saved the game` and one more tick) | refused, `durable_ineligible` (stateless) |
| zero-kick `reset` / `snap` | transfers the players (`minecraft:transfer`) | transfers the players | transfers the players (plain `transfer`: vanilla has no namespaced commands) | no transfer: its players are cut off, and the answer says so |

#### `[server.velocity]`

Velocity's `velocity.toml` is generated by Propel: the document Velocity 4.3.1 writes on its first
start, with Propel's defaults for a proxy behind its forwarder, and this table merged over it
(tables key by key, anything else replaced). Propel's defaults:

- `online-mode = false` (set it `true` here to authenticate players);
- `player-info-forwarding-mode = "MODERN"`, so a backend sees the address the proxy saw (Propel's
  forwarder, not the player's own);
- `forwarding-secret-file = "forwarding.secret"`: the file `forwarding_secret_file` names in this
  table (a file in the recipe directory, uploaded as a blob) becomes the proxy's
  `forwarding.secret`; without it, Velocity generates one at the bake;
- `[servers]` with `try = []` and `[forced-hosts]` emptied;
- `[advanced] login-ratelimit = 0`: every client reaches the proxy from the forwarder's one
  address.

`bind`, `forwarding-secret-file`, `forwarding-secret` and `config-version` are Propel's and are
refused here; `try` belongs under `[server.velocity.servers]`. A backend is named by its
[network group](api-v1.md#network-groups) service address:

```toml
[server]
type = "velocity@4.3.1"

[server.velocity]
forwarding_secret_file = "forwarding.secret"

[server.velocity.servers]
lobby = "172.16.1.1:25565"   # the network group's first backend
try = ["lobby"]
```

The merged document is part of the resolved recipe, so a change to it is a new image.

#### `[server.properties]`

The values are merged over Propel's defaults: `online-mode = false`, `white-list = false` and
`enable-rcon = false`. Paper 26.3 ships `white-list=true`.

| Rule | Detail |
|---|---|
| Value types | Boolean, integer or string. A float, array, table or date is a parse error. |
| Integer range | \|n\| ≤ 2^53 − 1, because the resolved recipe is hashed with JCS. |
| `server-port` | Not allowed. The guest's game port is always 25565, and Propel writes `server-port=25565` itself. |
| `level-name` | Default `"world"`. Must be a single directory name: no `/`, not `.` or `..`, and not empty. It must not be one of `plugins`, `paper.jar`, `eula.txt`, `server.properties`, `bukkit.yml`, `.propel`, `logs`, `libraries`, `versions`, `cache` or `config`. |

The baked `server.properties` contains `server-port=25565` and then every merged property in
key order.

#### `bukkit.yml`

Unless a `[[files]]` entry brings its own `bukkit.yml`, the bake writes one that only turns off
the login throttle, and Paper fills in the rest of its defaults on the first start:

```yaml
settings:
  connection-throttle: -1
```

Bukkit's default throttle (4 s per IP) kicks the second of two logins from one address. Every
player of a Propel server comes from the same forwarder address, so with the default a reconnect
or a second player is kicked with `Connection throttled! Please wait before reconnecting.` A
recipe's own `bukkit.yml` replaces this file whole; a `[[files]]` destination inside
`bukkit.yml/` is refused. The default's sha256 is part of the resolved recipe (`defaults`), so a
Propel whose default differs never reuses a snapshot baked with another one.

### `[[plugins]]`

Each entry is tagged by `source`. The source decides which other keys are allowed, and no other
keys are accepted. Every plugin is installed as `plugins/<file name>`.

| `source` | Keys | Rules |
|---|---|---|
| `"modrinth"` | `project`, `version` (both required strings) | `project` is a Modrinth project id or slug: 1 to 64 characters from `A-Z a-z 0-9 _ -`. `version` is an exact version; see [Modrinth](#modrinth). Both must be non-empty. |
| `"url"` | `url`, `sha256` (both required) | `url` must start with `http://` or `https://`. Its last path segment, before any `?` or `#`, must be a jar file name made only of `A-Z a-z 0-9 . _ + -`, and that name is what the plugin is installed as. `sha256` is required: 64 lowercase hex characters, checked against the download. |
| `"path"` | `path` (required string) | A single `.jar` file, or a directory. For a directory, every `*.jar` directly inside it is included: not recursive, sorted by name, case-insensitive extension, hidden files skipped. A directory with no jars is an error, and so is a file that is not a `.jar`. |

Any other `source`, such as `"hangar"`, is a parse error.

### `[[mods]]`

Fabric only. The same tables (and the same [shorthand](#plugin-shorthand)) as `[[plugins]]`;
every mod is installed as `mods/<file name>`. A Modrinth mod is matched for the `fabric` loader
and the server's game version.

### `[[files]]`

Files copied into the server directory before the bake, so plugins see them on the first start.

| Key | Type | Default | Rules |
|---|---|---|---|
| `src` | string | required | A regular file inside the recipe directory (not a directory). Non-empty. |
| `dest` | string | required | A relative path inside the server directory. It is normalized (`./a//b/` becomes `a/b`) before it is compared or hashed. It must not be empty, absolute, or contain `..`. It must not be `paper.jar`, `eula.txt`, `server.properties` or `.propel`, or lie under any of those. Two entries may not share a normalized `dest`. |
| `if_missing` | bool | `false` | Copy the file only when the server has nothing at `dest` yet. This is for tools that carry a server's data from one snapshot to the next, such as `propel dev`: the server's own copy is kept. It changes nothing in a Propel build, which always starts from an empty directory. Not part of `recipe_hash`. Propel up to 0.2.0 refuses the key. |

At resolution time, no two inputs may write the same path or write inside one another. For example,
a `[[files]]` entry cannot have the same `dest` as a plugin jar, cannot be named `plugins` while
plugins exist, and cannot lie inside the world directory.

### `[world]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `path` | string | required | A directory inside the recipe directory, containing only regular files and directories (a symlink anywhere in it is refused). It is packed as a deterministic tar and extracted as `<level-name>/` in the server directory. |

The tar is deterministic: entries are in byte order of their relative paths, with mtime 0,
uid/gid 0 and no owner names. Directories get mode 0755. Files get 0755 if they are
owner-executable and 0644 otherwise. The same tree always yields the same bytes, so the world's
sha256 changes only when its content does.

### `[vm]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `memory_mib` | integer | `2048` | Even, in 512..=262144. [How much a server needs](#how-much-memory). Guest memory, and the working set `--memory-backing auto` sizes for. On macOS at most 63488. |
| `vcpus` | integer | `4` | 1..=64, on Firecracker 1..=32. How many of the host's CPUs a server may use at once: they aren't set aside for it, and may be more than the host has. Paper gets `vcpus` − 1 chunk workers, at least 3. |
| `run_mib` | integer | `768` | ≥ 64. Size cap of the guest's `/run` tmpfs, which holds the overlay upper layer and the Paper log. |
| `tmp_mib` | integer | `256` | ≥ 16. Size cap of the guest's `/tmp` tmpfs. |

#### How much memory

| `memory_mib` | What Paper 1.21.4, 1.21.11 and 26.3 did with it |
|---|---|
| 768 | None got through its first start. |
| 1024 | Without plugins, all did, and ticked in time for one player who walks. With one who jumps far every few seconds each of them stuttered, 26.3 the most; there `view-distance = 6` cured it. |
| 1280 | All started with LuckPerms, ViaVersion and EssentialsX too. |
| 2048 | The default. |

This was measured on Linux with one player. Not measured with less than the default: more players, Fabric,
vanilla and Folia servers, macOS and gVisor.

Beside its heap a Minecraft server's JVM takes some 340 MiB, whatever the size of the heap, and what it writes
to its disk is in the same memory. So a server with less than 1536 MiB, a proxy excepted, is set up as a small
one: its heap is a little smaller (480 MiB of 1 GiB), starts small, and its objects take less room
(`-XX:+UseCompactObjectHeaders`). `java.heap` still sets the largest size of the heap, and `java.args` come
last: should a plugin break that reads the JVM's objects by fixed offsets, `args = ["-XX:-UseCompactObjectHeaders"]`
gives it the usual ones.

A server that has too little fails its build with `boot_failed`, usually within two minutes, and the message
says so:

```
the server ran out of memory: it has 512 MiB; set a larger `memory_mib` under [vm] in propel.toml
```

Where it says `its Java heap (-Xmx480M) is full` instead of what the server has, a larger `java.heap` can help
too. If the server ran on with a full heap, or with hardly any memory left, and the build failed at something else,
that stays the message, and the lack is named after it.

A build that passes with hardly any memory left says `short of memory: ` and how much: a server started from
that snapshot is likely to end soon after somebody joins.
Paper 26.3 with LuckPerms, ViaVersion and EssentialsX in 1 GiB is such a server: with some 10 MiB left it does
little but read its files again and again.

### `[java]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `heap` | string | `memory_mib / 2`, in a [small server](#how-much-memory) 15/32 of it | A size such as `"1G"` or `"1536M"`; see [Sizes](#sizes). It sets `-Xmx` and, but in a small server and on [`hvf`](api-v1.md#backends), `-Xms`, and must be smaller than `vm.memory_mib`. |
| `args` | array of strings | `[]` | Extra JVM flags, appended after Propel's own. Validated as listed below. |

Each entry of `java.args` must start with `-`; it is then trimmed and refused if it matches one of these rules:

| Refused argument | Match | Reason given |
|---|---|---|
| anything not starting with `-` (an empty string, a leading space, a bare word) | checked before trimming | Not a JVM option: `java <args> -jar paper.jar` would read it as the main class. |
| `-XX:+UseZGC` | exact | ZGC is not supported in v0.1 (OOM at `-Xmx3G` in 4 GiB, 2x G1 MSPT); use the default G1. |
| `-XX:+AlwaysPreTouch` | exact | Pulls the whole heap back in on every restore. |
| `-XX:G1PeriodicGCInterval…` | prefix | Pulls the whole heap back in on wake. |
| `-Xms…`, `-Xmx…`, `-XX:MaxHeapSize=…`, `-XX:InitialHeapSize=…`, `-XX:MinHeapSize=…` | prefix | Set the heap with `java.heap`. |
| `-javaagent:…` whose value contains `propel-guard-agent`, `propel-renew-agent` or `propel-load-agent` | prefix + substring | Propel always installs its own agents; a second copy does the same work again. |
| `-Djava.security.properties=…` | prefix | Propel owns `java.security.properties` (the DNS cache TTL override). |
| `-XX:+UseSerialGC…`, `-XX:+UseParallelGC…`, `-XX:+UseShenandoahGC…` | prefix | Only G1 is measured for snapshot/restore in v0.1. |

Anything else is passed through unchanged. See
[Derived values and defaults](#derived-values-and-defaults) for the full argument list.

**Fonts.** Java can draw text in the server: a TTF that a plugin brings loads
(`Font.createFont`), and the guest has DejaVu Sans, Sans Mono and Serif for the logical fonts
(`Font.SANS_SERIF`, …) and for any name it doesn't know, such as `Arial`. Characters that these
lack (Chinese, Japanese, most emoji) need a font of the plugin's own. To choose the fonts
yourself, bring a `fontconfig.properties` with [`[[files]]`](#files) and name it:
`args = ["-Dsun.awt.fontconfig=/srv/server/fontconfig.properties"]`.

### `[network]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `ports` | array of integers | `[]` | Extra guest ports to expose, in addition to the game port 25565, which is always exposed. At most 19 (a network slot has 20 host ports). Port 0 and 25565 are not allowed, and duplicates are refused. The daemon forwards them on `127.0.0.1` (TCP only in v0.1). |
| `egress` | `"none"` or `"nat"` | `"none"` | `none` gives an offline guest, whose resolver is a dead local nameserver that fails on the first try. `nat` routes outbound connections through the host to the public internet only: link-local addresses (cloud metadata services such as `169.254.169.254`), Azure's WireServer (`168.63.129.16`), the RFC 1918 private ranges (the LAN, Docker bridges, a VPC), carrier-grade NAT (`100.64.0.0/10`), loopback, `0.0.0.0/8`, `192.0.0.0/24`, multicast and `240.0.0.0/4` are dropped. In either mode the guest can never open a connection to the host or to another slot. Any other value parses but fails validation. |
| `dns` | array of strings | `[]` | IPv4 addresses only (the guest network is IPv4-only); names, IPv6 addresses and private, link-local or loopback addresses (which `nat` egress never reaches, below) are refused. Used only when `egress = "nat"`, where an empty list means `["1.1.1.1"]`. With `egress = "none"` it is ignored and does not affect any hash. |

The bake boot has egress unless the server needs nothing from the network: a Paperclip whose
vanilla jar is seeded, a `vanilla` custom jar and Velocity bake offline when the recipe has no plugins (a plugin may fetch
its libraries on its first start, as LuckPerms does; a `plugins/*.jar` placed by `[[files]]` or `seed_files` counts as one); Fabric and an unseeded custom Paper jar
always bake online (the table above). An online bake uses the recipe's `dns`, or `1.1.1.1` and
`8.8.8.8` if the recipe has none. The snapshot boot and every restore use
the recipe's `egress`.

### `[snapshot]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `ready` | string | `"slp"` | When the snapshot boot counts as ready. `"slp"`: a real Server List Ping from the host succeeds. `"log:<regex>"`: a line of the Paper log (ANSI-stripped) matches the regex, which must be non-empty and valid Rust `regex` syntax. With both the server also has to be up, which its `Done (` line says; for a server software that logs none, see [below](#a-server-without-a-done-line). The boot has 300 s to become ready. |
| `warmup` | array of tables | `[]` | Console commands run in order after ready; see below. |
| `settle` | duration | see rules | How long to wait after the warmup (and the warmup join) and before `prep`. Default: `"500ms"` for Paper and Purpur with `warmup_join`, whose build has done most of what there is to wait for; `"3s"` otherwise. `"0s"` is allowed. |
| `warmup_join` | boolean | see rules | Logs a player in once before the snapshot; see below. Default: on unless `online-mode` or `white-list` is `true`, and a build where that fails does without. With `true` it fails. `true` with `online-mode = true` is a validation error. |
| `prep` | boolean | `true` | Run `GC.run` and `drop_caches` in the guest before the pause. Without it the guest's kernel also boots without `init_on_free=1`, which only `prep` needs (except with nested KVM that isn't Hyper-V, on a host with too little memory free in large pieces: a start is quicker with it there): 1.6–4 s sooner, for a disk tier that compresses less well. |
| `bake` | boolean | Propel decides | `true`: always start the server once before the snapshot's own start, also where a [single-boot build](#single-boot-builds) would do without: for a plugin that prepares something as the first start ends. `false`: a single-boot build also with plugins that get no egress, for ones that download nothing on their first start. Where a single boot is impossible for another reason (no patched Paperclip, `vm.run_mib` too small), the server is baked all the same, without egress where the server itself needs none. |
| `layers` | boolean | `true` | `false`: no [layered build](#layered-builds), so every plugin starts with the server. It says how to build, not what, so it is in no hash; but a layered snapshot that is there isn't used then. |
| `max_age` | duration | `"7d"` | The snapshot's lifetime. It expires at creation + `max_age`, and an expired snapshot is not eligible for restore; the daemon removes it 3 days later. Must be at least `1m`. `--max-age` overrides it. |
| `debug_exec` | boolean | `true` | Enables the guest control channel's `exec` operation (a root shell in the guest, used by `propel-engine exec --shell`). It is written into `launch.json`. |

Each `snapshot.warmup` entry:

| Key | Type | Default | Rules |
|---|---|---|---|
| `line` | string | required | One console line: not blank, no newline. |
| `expect` | string | none | A regex (Rust `regex` syntax) matched against the ANSI-stripped log lines the command produces. If nothing matches within `timeout`, the build fails with `expect_not_matched` (exit 4). Without `expect`, the step ends after 250 ms with no new log line (2 s while there was none at all), or at `timeout`. |
| `timeout` | duration | `"10s"` | Must be greater than 0. |

#### A server without a `Done (` line

Paper, its forks, Fabric, vanilla and Velocity log `Done (12.345s)!` once they are up, and a build goes on at
that moment. Another server software may say it in other words. A build of one goes on

- once the server has answered every status ping for 5 s;
- or, if it answers none (`enable-status = false`), once it logged the line of `ready = "log:<regex>"` and then
  nothing for 30 s, at the latest 2 minutes after the line. So such a server needs that line in its recipe.

The line alone isn't enough, as a plugin may say that it is ready long before its server is. The build says what it
went by: ``this server logs no `Done (` line, and counts as up because it answered status pings for 5 s``. The first
start of a [bake](#bake-cache-the-server-image) waits for the same, but not for the line of `ready` if the server is up without it.

Where the build got no answer to a ping, a start from the snapshot doesn't wait for one: the server counts as ready
once its port takes a connection. A volume's world that is booted waits for the line of `ready`, as the build did.
Nobody can count such a server's players, so it can't be put to sleep and no checkpoint is taken of it (`in_use`).

#### A world that is saved in another way

Before a server with a volume sleeps or stops, Propel has it save its world and waits until that is done. Paper and
Purpur say so through Propel's `propel-flush` plugin, Fabric and vanilla with `Saved the game`. Without that answer
Propel says `save-all flush` on the console: at once if the server doesn't know the plugin's command, else after a
third of the time (20 s before a sleep, 10 s before a stop), and only if the server answers `list` then. One that
doesn't may still be saving, and a second save right behind the first could take so long that Paper's watchdog ends
the server. The world then counts as saved

- on Paper and Purpur, once the server says `Saved the game` and none of its worlds' files changes for 5 s;
- on a server software that says it in other words (or if that word doesn't come), once the same `level.dat` was
  written anew for each of two `save-all flush` in a row, and none of the worlds' files changed for 5 s after either.

On Fabric and vanilla its answer to `list` has to follow; where a mod has made something else of that answer, no
file of its worlds may change for 5 s instead.

On Paper and Purpur the server has to answer `minecraft:list` after its word too. With an error in the server's log
since `save-all flush` the world doesn't count as saved, whatever the error is about. A world is a directory with a
`level.dat`, at most three levels below the server's (`worlds/survival/nether`).

A server that is stopped this way loses what happened since: on Paper and Purpur what came after its `Saved the
game`, at least the last 5 s and longer if its files went on changing; on another one what came after it was first
asked. One that sleeps doesn't, as its memory has it, unless it can't be woken from that. What is said about the
save says how long ago the world was as it is on the volume.

Whatever the server or the plugin says, a world isn't saved if its volume may lack something that the server wrote. A
server doesn't write that again (a scoreboard counts as saved before it is written), so no later save counts either, not
even with room again, until the server is started anew. That is so

- if the server logged, at any time, that a write failed. Minecraft's own words for its world count whatever the reason
  is (`Failed to write chunk data`, `Failed to store chunk`, `Could not save data`), and so does an exception with the
  system's (`Input/output error`, `Too many open files` for a file). What a plugin says in a message of its own, as that
  an upload is too large, doesn't. `No space left on device` counts if the volume had less than
  16 MiB free just then: with more, or if the file it names isn't on the volume, it is about another place, as a full
  `/tmp`. `Read-only file system` counts if the volume is read-only;
- if less than 1 MiB of the volume was free at any moment of a save;
- if the volume's disk didn't take something, as when the machine's own disk is full.

What a player writes in the chat never counts. In a log whose format Propel doesn't know, only a line that begins as an
exception does.

What is known by then is asked for first, before players are kicked and the server is told to save. So is whether the
volume is full: then make room on it and try again. Nothing is lost by that alone.

If nothing shows that the world is saved, it isn't put to sleep or stopped: `flush_failed`, and the server goes on
running. The error says which server it is, why, and since when something may be missing. Where nothing is lost, trying
again may help. But if the server hasn't answered by the end of the time, it may still be saving: until it answers (for
two minutes at most), another sleep or stop is refused at once, as two slow saves in a row can make Paper's watchdog end
the server. `kill --force` has the server save what it can, stops it all the same, and a new start goes on from there.

If it was saved in another way than usual, `propel-engine hibernate` and the daemon's log say why and by what.

#### The warmup join

A virgin Paper's first login is slow: the login, configuration and chunk-sending code runs
interpreted, and the first player pays for its class loading and JIT (5–6 s from the handshake
to the first Play packet on a CI runner). With `warmup_join` the build pays it instead, and every
restore inherits a JVM that has served a login. After the `warmup` commands, the host:

1. reads the server's protocol from a Server List Ping (never a hard-coded one); a server older
   than Minecraft 1.20.5 (protocol 766) has no configuration phase to warm, so the join is
   skipped with a progress note;
2. logs in as the offline player `PropelWarmup`: Handshake → Login Start → Set Compression →
   Login Success → Login Acknowledged → configuration (Known Packs echoed, a server resource
   pack (`resource-pack`) reported loaded without downloading it, keep-alives answered, Finish
   Configuration acknowledged) → Play, where it stays until the server has sent it 65 chunks (49 with
   a `view-distance` of 2, which has no more), at least 1 s and at most 3 s; on Fabric and vanilla
   just 1 s. The whole join has 20 s. Then, while the player is still there, Paper and Purpur are told to
   keep the chunks around it and around the spawn loaded once it has left (see below), for which they
   have 5 s;
3. waits up to 10 s for Paper's `PropelWarmup left the game`, the line Paper logs once it has
   saved the player;
4. runs 300 ticks as fast as the server can (`tick sprint 300`), then `save-all flush`. Paper unloads
   and saves a player's chunks 10 s after it left; this way that is done once, in the build, and not by
   every restored server, in CPU time and memory of its own. A server without these commands (Folia)
   goes on without them, and so does one that takes longer than 20 s for its ticks or 60 s for its save;
   the build says so. With a `delay-chunk-unloads-by` above 15 s (Paper's world settings) the chunks stay
   loaded, and each restored server unloads them itself;
5. asks the guest to delete what the player left: `<uuid>.dat` and `.dat_old` in
   `<level-name>/players/data/`, `<uuid>.json` in `players/stats/` and `players/advancements/`
   (Paper 26.3's layout; the older `playerdata/`, `stats/` and `advancements/` too), and the
   player's entry in `usercache.json`;

and then settles and preps as usual, so a freshly restored server has no `PropelWarmup` player
file and no `usercache.json` entry. Paper's in-memory user cache still holds the name, though: a
restored server that saves `usercache.json` again (on a graceful stop, or when it caches another
player's profile) may write back a harmless `PropelWarmup` name → UUID line, never a player file.

**If the player can't join**, the build goes on without it. It says so when it is done, with the reason (what the
server said, if it kicked the player) and the price: the first player on each server started from the snapshot
waits some seconds longer. The snapshot says it too ([`warmup_join`](api-v1.md#snapshots),
`propel-engine snapshots inspect`). This is for a plugin or a proxy setting that keeps strangers out, and for a
Minecraft version whose login Propel doesn't know yet. `warmup_join = false` does without from the start, and
nothing is said.

- Nothing of the player is left. If the server itself ended the connection before the player was in the world, and
  still answers, the build goes on with it. After anything else (no answer in time, a login that Propel doesn't
  understand, a player that doesn't leave) the server is started again, and nobody joins it. What the first one
  logged of the join is at the end of the snapshot's `boot.log`, and in the daemon's log. A bake that keeps its world
  starts over in the same way, and the server that is started for the snapshot then tries the join itself: a login
  that is never answered costs such a build its 20 s twice, besides the two starts.
- A server that ended meanwhile, doesn't answer any more, or logged that its main thread stood still for 10 s or
  more during the join (Paper's "The server has not responded for …") fails the build with `boot_failed`. The
  daemon's log and the error's `log_tail` (`--json`) have what it logged since the join began, with Paper's dump of
  what that thread was at.
- `warmup_join = true` in the recipe asks for the join: whatever goes wrong with it fails the build in the same
  way, and a snapshot that was made without it is not taken for such a recipe.

Paper lets a player in once the chunks around its spawn are loaded, and looks at them only once a tick, so
the build leaves those loaded in the snapshot: the 9 × 9 chunks around the first world's spawn, and the
7 × 7 around `PropelWarmup`, in case a plugin sent it elsewhere. On a restored server the first player joins
as fast as the second. They are loaded, but not ticked, so nothing in them moves or grows, and a server that nobody
joins doesn't write to their memory. Ten seconds after the first player has come, Paper has them back and
unloads them like any others. Until then plugins find them among the world's loaded chunks. If they can't be
kept (a Paper build whose chunk system Propel doesn't know, a server that is busy), the build says so and
goes on: the first player then waits a few ticks for them.

The world is 300 ticks (15 s) older for step 4. They run in a world that a `warmup` line froze
(`tick freeze`) too, which stays frozen afterwards; they take the place of a `tick sprint` that a
`warmup` line left running; and mobs, plugin timers and whatever else the `warmup` lines set going move
on by as much. A snapshot that must hold the exact moment after its `warmup` lines needs
`warmup_join = false`.
The join is an offline login, so an `online-mode` server refuses it, and a white-list would kick
it: both turn the default off. `warmup_join = true` with `white-list = true` is accepted, but the
build fails unless the whitelist admits the player: bring a `whitelist.json` through
`[[files]]` that lists `PropelWarmup` with its offline UUID,
`eb5abcb6-ece6-3229-9839-f210e856f29f`. A backend behind Velocity's modern forwarding
(`proxies.velocity.enabled` in `config/paper-global.yml`) refuses every direct login: it is built without the
join, and `warmup_join = false` in its recipe saves the remark.

#### Plugin startup runs at the build, never at a restore

A plugin's `onEnable()`, and every task it starts with the server, runs in the build's snapshot
boot, whose memory the snapshot captures (and, when the build bakes, first in the bake boot, of
which only what it wrote to disk is kept). A `spawn` or `reset` restores the snapshot boot's
memory, so nothing in it runs again, and every clone resumes with what it left (a timer keeps its
schedule, a connection made then is long gone). In a [layered build](#layered-builds) a plugin that
changed starts in a server that runs already, whose worlds and other plugins are there; what else is
different is listed there. Work each instance does for itself starts after the restore:

- from the host, a console command once the instance is ready:
  `propel-engine exec INSTANCE "LINE" --expect REGEX`;
- from the plugin, a long poll on the guest's metadata service
  (`http://127.0.0.1:7172/v1/metadata?wait=0`, repeated while it times out at version 0;
  [API](api-v1.md#metadata-service)), which answers once the daemon pushed this instance's
  metadata, before it is reported ready;
- or on a player's join.

Each restore gives the guest kernel and the JVM's random generators new seeds, unless the spawn
sets `inject_entropy: false` ([API](api-v1.md#post-v1instances)); a `reset` keeps the spawn's
choice. So every clone draws its own entity UUIDs, `Math.random()` and unseeded `new Random()`.
Two things repeat in every clone: what was drawn before the snapshot, such as a value a plugin
picked in `onEnable` or a list it shuffled then, and what a generator given a seed draws, which is
meant to repeat. The renew agent's [What is not](../guest/renew/README.md#what-is-not) lists the
rest.

A plugin that downloads nothing on its first start (no `libraries:` in its `plugin.yml`, no
downloader of its own as LuckPerms has) needs no bake boot: `snapshot.bake = false` builds it in a
[single boot](#single-boot-builds) where one is possible.

## Plugin shorthand

The shorthand is rewritten into the full schema before parsing. Validation, `recipe_hash` and the
lock all see the same structure, so a shorthand recipe and its full form hash identically.

`plugins` can be given as a list under `[server]` or at the top level, but not both. Each string
entry is expanded:

| String | Becomes |
|---|---|
| `"modrinth:<project>@<version>"` | `{ source = "modrinth", project, version }`; the split is at the first `@`, and both parts must be non-empty. |
| `"http://…"` or `"https://…"` | Refused: a URL plugin needs its sha256, so use a `[[plugins]]` table with `source = "url"`. |
| `"<scheme>:…"` (a scheme of two or more characters, e.g. `hangar:`) | Refused as an unknown source. |
| anything else (non-blank) | `{ source = "path", path = "…" }`. A single-letter prefix such as `C:x.jar` counts as a path. |

Strings and inline tables can be mixed in one top-level array:

```toml
plugins = ["./plugins", "modrinth:luckperms@5.5.71",
           { source = "url", url = "https://example.org/Foo-1.2.jar", sha256 = "<64 hex>" }]

[server]
type = "paper@26.3#273"
eula = true
```

## Value syntax

### Durations

`settle`, `max_age`, `warmup[].timeout` and `--max-age` take a string made of one or more
`<integer><unit>` parts. The units are `d`, `h`, `m`, `s` and `ms`. Parts must be in descending
order with no repeated unit, and there are no spaces, signs or fractions.

| Valid | Invalid |
|---|---|
| `"250ms"`, `"20s"`, `"90s"`, `"1m30s"`, `"7d"`, `"1d2h3m4s5ms"`, `"0s"` | `"10"`, `"1.5s"`, `"-1s"`, `"1s1m"`, `"1s1s"`, `" 1s"`, `20` (not a string) |

Durations are stored in milliseconds and must not exceed 2^53 − 1 ms (`… is too long`).
Different spellings of the same duration (`"90s"` and `"1m30s"`) are the same value and hash the
same.

### Sizes

`java.heap` is a string: a positive integer followed by `G` or `M` (either case), e.g. `"1G"`,
`"1536M"`, `"512m"`. A bare number (`"1024"`), `"0G"`, `"1T"` or a size beyond 2^32 − 1 MiB is
refused. It is stored in MiB, so `"1G"` and `"1024M"` are the same value.

### Digests

Fields named `sha256` take 64 lowercase hex characters. `sha512` in the lock takes 128.
`recipe_hash` is written `sha256:<64 lowercase hex>`.

## Derived values and defaults

| Value | Derived as |
|---|---|
| Heap | `java.heap`, or `vm.memory_mib / 2` (integer division), or 15/32 of it in a [small server](#how-much-memory). The default recipe gets a 1 GiB heap in a 2 GiB guest. |
| JVM arguments | `-Xms<heap> -Xmx<heap> -XX:+UseG1GC -javaagent:/opt/propel/propel-guard-agent.jar -javaagent:/opt/propel/propel-renew-agent.jar=/run/propel-renew.sock -javaagent:/opt/propel/propel-load-agent.jar=/run/propel-load.sock -Dsun.net.inetaddr.ttl=0 -Djava.security.properties=/opt/propel/java.security.override -DPaper.WorkerThreadCount=<vcpus − 1, at least 3> -XX:CICompilerCount=2 -XX:-G1UseAdaptiveIHOP -XX:InitiatingHeapOccupancyPercent=85 -XX:MaxNewSize=<an eighth of the heap, at least 128M>`, then `java.args`. Only Paper and Purpur have the [load agent](../guest/load/README.md). `CICompilerCount` is only set for up to 4 CPUs: with 4 the JVM would take a third compiler thread, and servers of a snapshot built with that tick slower. The heap is written in the largest exact unit (`1G`, `1536M`). The last three keep an idle server from going through its whole heap, each page of which would become its own. On [`hvf`](api-v1.md#backends), where a server costs only the memory it uses, and in a [small server](#how-much-memory), `-Xms` is at most `192M`, and before `-XX:-G1UseAdaptiveIHOP` come `-XX:MinHeapFreeRatio=20 -XX:MaxHeapFreeRatio=40 -XX:+UnlockExperimentalVMOptions -XX:TrimNativeHeapInterval=3000`, in a small server also `-XX:+UseCompactObjectHeaders`. |
| Server command | `java <args> -jar paper.jar --nogui` in the server directory. |
| `server.properties` | Propel's defaults merged with `[server.properties]`, plus `server-port=25565`. |
| `eula.txt` | `eula=true`. |
| `bukkit.yml` | The [default](#bukkityml) (`connection-throttle: -1`) unless a `[[files]]` entry brings one. |
| `snapshot.warmup_join` | On unless `online-mode` or `white-list` is `true` (Paper's reading: `true` in any case, after leading whitespace). |
| `dns` | `["1.1.1.1"]` for `egress = "nat"` without `dns`; empty for `egress = "none"`. |
| World location | `<level-name>/`, default `world/`. |

The baked server image carries `.propel/launch.json` (schema `propel.launch/v1`), which guest init
reads at boot. It contains the full JVM argument list, the jar (`paper.jar`) and its arguments
(`--nogui`) — or, for a Paperclip Propel patched on the host, `direct`: the main class and its
class path (`versions/…`, `libraries/…`), started with `-cp` instead of `-jar` — the network (`egress` and the IPv4 `dns` list), `vm.run_mib` / `vm.tmp_mib`, and
`debug_exec`.

## How inputs are resolved

`propel-engine build` turns every input into a content-addressed blob verified by sha256.

| Input | Resolution |
|---|---|
| Paper, Folia | PaperMC Fill v3. A pinned build is fetched directly. A version without `#<build>` takes the newest build in the `STABLE` channel; if the version has none yet, the error tells you to pin one (`type = "paper@<v>#<build>"`). The jar is verified against Fill's sha256 and, if set, against `server.sha256`. Its vanilla jar (named with its sha256 in the jar's `META-INF/download-context`) is downloaded on the host and seeded into `cache/`, so the bake runs without egress unless a plugin needs it. |
| Velocity | Fill v3 as above; a version without `#<build>` takes the newest `STABLE` or `RECOMMENDED` build (`BETA` builds are never picked). |
| Purpur | Purpur API v2. Only `SUCCESS` builds count; the newest one without `#<build>`. Purpur publishes an md5 only: it is checked on download, and the sha256 Propel computes is pinned in the lock (trust on first use; pin `server.sha256` to choose). The vanilla jar is seeded as for Paper. |
| Fabric | Fabric Meta v2 picks the loader (the newest stable without `+<loader>`) and the installer; the server launcher comes from the Meta `server/jar` endpoint, which publishes no checksum (trust on first use, then the lock), and each library's sha256 from Fabric Maven's `.sha256` files. Mojang's version manifest gives the vanilla jar's sha1, checked on download. The launcher downloads the game and libraries at the bake; after it, every library and the vanilla jar in the image is checked against the lock (`download_failed` on a mismatch). |
| Custom jar | `jar`: hashed from the recipe directory like a path plugin. `url`: downloaded and checked against `sha256`. `seed_files`: downloaded and checked against their `sha256`. |
| Modrinth | Modrinth v2, filtered to the server's loaders: `paper`, `bukkit`, `spigot`, `folia` and `purpur` for Paper and Purpur, `folia` for Folia, `velocity` for Velocity, `fabric` (and the game version) for Fabric mods. See [Modrinth](#modrinth). |
| URL | Downloaded and checked against the recipe's `sha256`. |
| Path, files, world | Hashed from the local tree on every build. The client hashes them, uploads only the blobs the daemon lacks (it asks with `HEAD /v1/blobs/…` first), and sends their digests with the request. The daemon never reads your directory. |

A pinned server build is asked for once. After its jar is downloaded and verified, the store
records the build, and a recipe that pins it again (`paper@26.3#273`, `purpur@26.2#2618`, or
`fabric@26.3+0.20.1` with its `installer`) resolves from that record: no API call, no download,
and the same lock, with or without a network or a `propel.lock` (`--locked` still needs the
lock). `server.sha256` must match the recorded build as it must match the API's. A version
without `#<build>` still asks its API for the newest build, and downloads only a jar the store
lacks: Purpur's is matched by build and md5, Mojang's vanilla jar by its sha1. A Fabric bake whose
downloads fail their check drops the record, so the next build asks again.

Downloads are retried. A digest mismatch is `download_failed` (exit 10), and the file is
discarded. A Paper version or build that Fill does not have, or a Modrinth project or version that
does not exist, is `recipe_invalid`.

### Modrinth

`version` is matched against the project's versions for the server loaders. An exact
`version_number` or version id match wins. Otherwise a leading `v` and a `-<loader>` or
`+<loader>` suffix are ignored, so `5.5.71` matches LuckPerms' `v5.5.71-bukkit`. The match must be
unique: zero matches list the newest versions, and several are reported as ambiguous. The version's
primary file, or its only file, must be a `.jar`. It is verified by size and sha512, because
Modrinth publishes no sha256. Propel computes the sha256 on download and records both digests in
the lock. A jar whose sha512 the store already has is not downloaded again.

## `propel.lock`

`propel-engine build` writes `propel.lock` in the same directory as the recipe. It records exactly what
resolution found, so the same inputs, and the same `recipe_hash`, can be rebuilt without asking
Fill or Modrinth again. Commit it.

This lock is real. It is for a recipe with `type = "paper@26.3#273"` and
`plugins = ["modrinth:luckperms@5.5.71"]`:

```toml
# Generated by `propel-engine build`. Do not edit; commit it for reproducible builds.
version = 1
recipe_hash = "sha256:3e97d8c583b858f30ea2a66ba9f266d3aaa496d3a8ae8061ce6a924f67be902e"

[server]
type = "paper"
version = "26.3"
build = 273
url = "https://fill-data.papermc.io/v1/objects/2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364/paper-26.3-273.jar"
sha256 = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364"

[[plugins]]
source = "modrinth"
project = "luckperms"
version = "5.5.71"
version_id = "b0mk8uS6"
url = "https://cdn.modrinth.com/data/Vebnzrzj/versions/b0mk8uS6/LuckPerms-Bukkit-5.5.71.jar"
sha512 = "188a91f0a543d23bfda32385fca6db63d61e49c8a422bd452a260bd9cbc6a7d7fe45071199e9fca8f3ce43c2b41ee84fd315bd15464577028ff3951a7d4fab27"
dest = "plugins/LuckPerms-Bukkit-5.5.71.jar"
sha256 = "49cecb66fa1fd22a133039a490e9c1e5095a238e7cd66eb9d2a16fe6c897550d"
```

### Format

The lock is TOML and strict: unknown keys are errors. A missing `version` or a version other than 1
is refused (`lock version N is not supported`). Lock errors are `recipe_invalid` and name the lock
file.

| Key | Content |
|---|---|
| `version` | `1`. |
| `recipe_hash` | `sha256:<hex>` of the resolved recipe; see [`recipe_hash`](#recipe_hash). |
| `[server]` | `type`, `version`, `build` (the resolved number; none for Fabric), `loader` and `installer` (Fabric), `jar` (a custom jar's recipe path), `url` (where the jar came from; none for a local `jar`), `md5` (Purpur's), `sha256` (the jar that runs: Fabric's server launcher). |
| `[server.vanilla]` | The vanilla server jar: `url`, `sha1` (Mojang's, Fabric) and `sha256`. A Paperclip's is seeded into `cache/`; Fabric's is checked after the bake. |
| `[[server.libraries]]` | Fabric: `name` (Maven coordinates) and `sha256` of every library the launcher downloads, checked after the bake. |
| `[[mods]]` | As `[[plugins]]`, for Fabric's `mods/`. |
| `[secret]` | Velocity's `forwarding_secret_file`: `path`, `sha256`. The digest of a short secret can be guessed offline, so if the lock is published, make the secret long and random (as the one Velocity generates when no file is given). |
| `[[plugins]]`, `source = "modrinth"` | `project`, `version` (as in the recipe), `version_id`, `url`, `sha512` (from Modrinth), `dest`, `sha256` (computed), and `loader` / `game_version`: what Modrinth was asked for (`folia`, `velocity`, or `fabric` with the game version for `mods`; absent for the Paper family's plugins). A pin locked for another loader or game version is resolved again (refused with `--locked`). |
| `[[plugins]]`, `source = "url"` | `url`, `dest`, `sha256`. |
| `[[plugins]]`, `source = "path"` | `path` (as in the recipe), `dest`, `sha256`. A directory path has one entry per jar. |
| `[[files]]` | `src`, `dest` (normalized), `sha256`. |
| `[world]` | `path`, `sha256` (of the deterministic tar). |

Plugins and files are sorted by `dest`. Reordering them in the recipe changes nothing in the lock.

### When the lock pins inputs

The lock works like `Cargo.lock` for the remote inputs:

- **Managed servers:** the locked server is reused when the software and version match, the
  recipe names no build (or loader) or the locked one, and any `server.sha256` pin matches. So
  `"paper@26.3"` stays on the locked build until you delete the lock, or pin a different build.
  A Fabric lock's libraries are what the bake is checked against.
- **Modrinth:** a locked entry is reused when `project` and `version` match. The blob is fetched
  from the locked URL if it is missing, and checked against the locked sha256 and sha512.
- **URL plugins** are pinned by the recipe's own `sha256`.
- **Path plugins, files and the world** are always hashed again from the local tree. Their lock
  entries record what was built.

Lock entries for inputs the recipe no longer has are dropped, and new inputs are resolved.

### When the lock is written

The daemon returns the resolved lock with every build result, including cached ones. The client
writes it atomically next to the recipe, with mode 0644, when it differs from the existing lock or
when there was none. Differences are compared in canonical order. An unchanged lock is not
rewritten, and a failed build writes nothing. When `propel-engine build` runs as root, the lock is given to
the owner of the recipe directory. If that fails, the build prints a warning with the `chown`
command to run.

### `--locked`

`propel-engine build --locked` builds exactly what the committed lock records. It fails with
`recipe_invalid` (exit 2) against `propel.lock` in these cases:

- there is no `propel.lock`;
- a Paper build or Modrinth version the recipe asks for is not in the lock;
- the resolved lock would differ in any way: a local jar, file or world whose hash changed, an
  input added or removed, or a different `recipe_hash`.

The message names the first difference and ends with `(run \`propel-engine build\` without --locked to
update it)`. The lock includes `recipe_hash`, so under `--locked` any recipe edit that changes the
hash fails until the lock is updated. That includes edits such as `vm.vcpus` or
`snapshot.settle`, and an engine release that changes a default the recipe leaves out.

## `recipe_hash`

Resolution produces a **resolved recipe**: a fully explicit description of the server with every
default applied. Its hash identifies the recipe:

```text
recipe_hash = sha256(JCS(resolved recipe))
```

JCS is the RFC 8785 JSON Canonicalization Scheme. It treats numbers as IEEE-754 doubles, so Propel
refuses any integer beyond 2^53 − 1 instead of letting it round. That is why property integers and
durations have that limit. The daemon stores the canonical JSON as `recipes/<recipe_hash>/recipe.json`,
next to the lock it came from.

The resolved recipe contains:

| Part | Content |
|---|---|
| `recipe_schema` | `1` |
| `server` | `type`, `version`, the resolved `build` number and the jar's `sha256` |
| `artifacts` | Every input as `{role, dest, sha256}`: the server jar (`paper.jar`), each plugin jar, each file and the world (`<level-name>`), sorted by `dest` |
| `properties` | The merged `server.properties`, defaults included |
| `defaults` | The sha256 of each default file the bake writes (`bukkit.yml` unless an input brings one); absent when there is none |
| `vm` | `memory_mib`, `vcpus`, `run_mib`, `tmp_mib` |
| `java` | `heap_mib` and the complete JVM argument list |
| `network` | `ports`, `egress`, and `dns` (empty unless `egress = "nat"`, then defaulted) |
| `snapshot` | `ready`, `warmup` (`line`, `expect`, `timeout_ms`), `settle_ms`, `warmup_join` (only when on), `bake` (only when the recipe sets it), `prep`, `max_age_s`, `debug_exec` |

**These do not change `recipe_hash`:**

- the recipe `name`, so renaming does not invalidate a snapshot;
- TOML formatting, comments and key order;
- a `[dev]` table;
- plugin shorthand versus the full spelling;
- the declaration order of plugins and files;
- a file's `if_missing`;
- how a `dest` is spelled (`./a` and `a`);
- how a duration or heap is spelled (`"90s"` and `"1m30s"`; `"1G"` and `"1024M"`);
- `"paper@26.3"` versus pinning the build it resolved to (`"paper@26.3#273"`);
- adding a `server.sha256` pin for the same jar;
- the URL or source a jar was fetched from, when the jar and its file name are the same;
- setting a property to the value Propel's defaults already give it;
- `network.dns` while `egress = "none"`.

**Everything else changes it.** That includes any input's content, a plugin's file name, any
property, any `[vm]`, `[java]` or `[network]` value, and any `[snapshot]` value. List order is
kept for `network.ports`, `java.args` and `snapshot.warmup`, so reordering those changes the hash.

## Bake cache and snapshot cache

A build has two expensive steps, and each has its own cache.

### Bake cache: the server image

The bake assembles the server directory (`paper.jar`, `plugins/`, `[[files]]`, the world,
the default [`bukkit.yml`](#bukkityml) unless a `[[files]]` entry brings one, `eula.txt`,
`server.properties` and `.propel/launch.json`). It packs the directory into an ext4
image and boots it once in bake mode so Paperclip can patch the server. The image is
content-addressed by the **bake key**:

```text
bake_key = sha256(JCS(server content) ‖ assets_hash)
```

`assets_hash` contributes its 32 raw bytes. The server content is the part of the resolved recipe
that ends up inside the image: `recipe_schema`, `server`, `artifacts`, `properties`, the default
files the bake writes (`defaults`: path → content), and the whole `launch.json`. `launch.json` holds the JVM arguments (and so the heap), `egress` and `dns`,
`run_mib` / `tmp_mib`, and `debug_exec`. The image is stored as `images/sha256-<key>.ext4`. A build
whose key already has an image reuses it, and concurrent builds of one key bake it only once.
`assets_hash` covers Propel's pinned runtime inputs and guest payload, so a Propel release that
changes them re-bakes everything. The image of a [base](#layered-builds) is named by its own content
instead, `images/base-<sha256>.ext4`: snapshots made of the base take it to other stores, where no build may
take it for its own.

### Patched once, started directly

Paper, Folia and Purpur ship as a Paperclip: a jar that patches the vanilla server on its first
start. Propel applies those patches on the host instead, once per (server jar, vanilla jar) pair,
checking every file against the sha256 the Paperclip lists, and keeps the result in
`patched/`. The image then holds the patched server and its libraries, and the JVM starts the
server's main class directly. A Paperclip Propel can't read or patch exactly is used as before
(the build says why: `direct launch unavailable (…)`).

### Single-boot builds

With the server patched, Propel skips the bake boot when nothing needs it: no plugins at all
(any plugin may download libraries on its first start, which the bake does with egress `nat`; a
`plugins/*.jar` placed by `[[files]]` or `seed_files` counts) unless the recipe's own egress is
`"nat"`, so the snapshot boot can, and `vm.run_mib` ≥ 256 MiB for what a first start writes. `snapshot.bake = false` goes single-boot with plugins all the same (they get no egress on their first start), and `snapshot.bake = true` asks for the bake boot. The image is packed as is, and the
snapshot boot is the server's first start (world generation included); the build reads `single
boot: no bake`, and the snapshot's `stats.image` is `first_start` (`baked` otherwise). Such an
image has a bake key of its own.

### Layered builds

When only a few plugins changed since the last build of a server, Propel doesn't start the whole server
again. It restores a *base*, a snapshot of the server without these plugins, loads them into it while it
runs, and makes the new snapshot of that: some 5 s instead of 30 for Paper 26.3 with a few plugins on a cloud
machine with 4 CPUs. This needs nothing in the recipe, and works for Paper and Purpur on every backend but
gVisor.

- **The first build with a change makes no use of it.** Its server starts as always. Afterwards, once no
  build has run for two seconds, the daemon makes a base without the plugins that changed, in the
  background and behind everything else that runs. A plugin that changed in one of the last five builds
  stays out of the bases, and so does whatever comes after it: who names it in `depend` or `softdepend`, is
  named in its `loadbefore`, or has code that asks for it (a class that calls `getPlugin` or
  `isPluginEnabled` and has its name, one that uses its classes, or a string with the name of one).
- **A plugin is its jar and its files.** A changed `plugins/X/config.yml` loads `X` anew, with the new
  file. Anything else that changes makes it another server, which starts from the beginning: `server.properties`,
  a file outside `plugins/`, a file in `plugins/` that is in no plugin's folder, the memory.
- **Everything that comes after a start comes after the plugins too**, as in any build: the warmup commands,
  the warmup join with its ticks and its save, `settle`. At least three seconds lie between the last plugin's
  `onEnable` and the snapshot. If one of them still has work running aside then (`runTaskAsynchronously` and the
  like), the build waits for it, up to ten seconds after they were loaded. If that wasn't enough, the next builds
  don't wait for that version of the plugin, until an hour has passed (then two, and so on, as below), and if
  another version is like that too, for none of its versions. Whichever is at work when the snapshot is made is
  named first of all problems, as the snapshot may have half of what it does, and so is that nobody waited for it.
  `build --force` waits again. It doesn't see threads that a plugin starts itself, nor the tasks of Paper's own
  `getAsyncScheduler()`.
  `--fail-on-log` looks at what a start logs until it is ready: the lines of the base's start, and those of the
  plugins as they load.
- **With warmup commands the base is from before them**, taken as soon as its server was ready: they may be
  about the plugins, or about the world from its first moment on. So the first visit of a player to a cold
  server is in each layered build then, which takes some seconds longer.
- **Recipes that differ in their plugins alone share a server**, as those of two branches do: a build of one
  doesn't count what the other has as changed, nor take its base away.
- **A [small server](#how-much-memory) is built like this too.** It has as much memory left as after a start:
  Paper 26.3 with a few tiny plugins some 100 MiB or more of its 1 GiB, and with LuckPerms, ViaVersion and
  EssentialsX 160 MiB or more of 1280 MiB. If there is too little for what is loaded late, the build is whole
  (`short_of_memory`).

The server is to be the one that a start would have given. So a build is whole where that is in doubt,
or where the running server or its log show that it isn't:

| `reason` | Why every plugin started with the server |
|---|---|
| `first_build` | This server wasn't built before. |
| `no_base` | No base goes with these plugins. One is made after this build if that helps the next ones: if a plugin changed, and nothing else. |
| `base_not_made` | There is none, as making one failed, or as its start logs what `--fail-on-log` looks for; `detail` says what was seen. |
| `no_room` | There is none, and no room to make one: the disk is nearly full, or the host is short of memory (it takes twice the server's). It is made once there is. Or there was one, and it went meanwhile, to make room for this very build for example. |
| `needs_start` | A plugin that changed only works if it starts with the server: it has a `paper-plugin.yml`, beside a `plugin.yml` too, as a start takes it by that, or `load: STARTUP` (a server that somebody uses [takes both](api-v1.md#post-v1instancesidplugins)), or a file that a running server can't take. Or it was loaded and came too late: it takes part in generating land (a `BlockPopulator`, or a handler of `ChunkPopulateEvent`, `AsyncStructureGenerateEvent` or `AsyncStructureSpawnEvent`), or offers other plugins a service that isn't its own, as an economy plugin does for Vault. Or it shares a command with another plugin ([see below](#commands-that-two-plugins-have)). |
| `needs_bake` | A plugin that changed comes from Modrinth or a URL, or names `libraries`: on its first start it may download something, and only the bake has the net for it. Or it was loaded, and the log shows that somebody but the server itself looked for a network. With `egress = "nat"` or `snapshot.bake = false` neither applies. Or the recipe has `snapshot.bake = true`. |
| `load_failed` | The plugins didn't load into the running server, one was off before the snapshot, or one logged as it loaded what `--fail-on-log` looks for. |
| `refused` | The server refused to load them, for example as one that they need isn't there. |
| `warmup_failed` | The plugins loaded, but then a warmup command or the player's visit failed. If the visit fails after the start too, it is not the plugins' doing, and for as long as below no build is whole for that. The next ones that load plugins late still try it, so they have it as soon as it works, and go on without it and say so if the server turns the player away at once. If the failure cost a wait or another start of the server, they don't try. A failure meanwhile makes it last no longer. |
| `short_of_memory` | The server had too little memory, or a full heap, once it got the plugins; `detail` says which. No plugin is held back for that, but it isn't tried again for a while. [How much a server needs](#how-much-memory). |
| `plugin_off` | A plugin was off after the last start, as one that turns itself off for want of a setting. Only a start shows whether it still is, beside what changed. So every build is whole until it runs, another version of it comes, or it goes; `detail` names it. |
| `failed_before` | A plugin didn't do when it was loaded into a running server before. It is in the base from then on; `detail` says what was seen. |
| `base_failed` | The base couldn't be restored, its server didn't answer, or its start had logged what `--fail-on-log` looks for. Or one of its plugins was off once the late ones were loaded, or before the snapshot. |
| `snapshot_failed` | The plugins run, but the host couldn't make a snapshot of that server. Or its garbage collection took longer than 10 s, as it does where KVM is nested and the host's free memory is in small pieces: a start is quicker then. |
| `too_big` | The plugins that changed have more than 128 MiB or 500 files. |
| `plugin_files` | A file in `plugins/` changed that is in no plugin's folder. |
| `update_folder` | There is a `plugins/update/`, which only a starting server looks at. |
| `unclear_plugin` | There is a jar whose plugin can't be told. |
| `ready_log` | `snapshot.ready` waits for a line of the log, which only a start may write. |
| `java_args` | `java.args` names a file in `plugins/`. |
| `server_files` | The recipe has a `permissions.yml` or `help.yml`, which a server reads only once. |
| `server_type` | It isn't Paper or Purpur, or it says itself that it takes no plugins once it runs. |
| `backend` | This host can't restore a server for a build. |
| `disabled` | `snapshot.layers = false`, or `--no-layers`. |

The build says so in a line (`whole build: …`), and the snapshot in [`layering`](api-v1.md#snapshots):
which plugins were loaded late, into which base, and what of them may be otherwise than after a start: the
errors that they logged, an order that came too late.
`propel-engine snapshots inspect` shows it.

**What didn't work is tried again**, after an hour, then after two if it still doesn't, and so on, once a day
at the latest. Until then the plugin is in the base, or there is none. The first time that a plugin fails,
only that version of it is held back. The second time in a row it is the plugin, whatever its version, and so
it is at once if the server refused it, wasn't done with it in time or was told that it came too late. If that
was between it and another plugin, as with [a command that both have](#commands-that-two-plugins-have), it doesn't
hold without the other one, be that gone or not in another recipe of the server. Another version of that one gets a
try, and if that doesn't work either, no more do. If the plugin fails by itself after that, it is the first time.
What works is forgotten again, and what was between two plugins once they work together. So is everything about the
server with `build --force`. Nothing is held against a plugin that a start didn't have running either, or when it was
the host that had no room or failed. Nor is it when the server ended for lack of memory, or lacked it in the step
that failed. But if it got the plugins in spite of that, what goes wrong later is theirs, unless it only took too
long.

What is different, and only told if it can be seen:

- **Worlds, commands and the other plugins are there before a late plugin**, as after any [load into a
  running server](api-v1.md#post-v1instancesidplugins). It didn't hear of the chunks and mobs around the
  spawn; the build names a plugin that listens to those events.
- **The plugins in the base were up before it.** One that looks for others once, as the server has started
  (`ServerLoadEvent`, its first tick), doesn't find a late one, unless its `plugin.yml` or its code names it:
  then it is late too, and comes after it. One that turns itself off for want of another needs neither: Propel
  sees that when it makes the base, and leaves both out of the next. The other way round, a late plugin whose
  code asks for one of the base finds it, though a start might not have had it yet; the build says so. Code can
  name a plugin in ways that Propel doesn't see: by a name that it puts together as it runs, by that of a class
  otherwise than as `com.example.Thing` (with slashes, as the array `[Lcom.example.Thing;`, or `Thing` in lower
  case), or by one that a class hands on, as in `new Hook("Vault")`, whose base class then looks for the plugin.
  Name such a plugin in your `softdepend`.
- **Handlers of one event with the same priority** run in the order in which their plugins came up, so a late
  plugin's come after those of all others. At a start the [names of the jars](#the-order-in-which-plugins-start)
  decide, so there they may come before. The build doesn't say so, as it is like that with nearly every plugin and
  hardly one minds. If it matters whether yours or EssentialsX hears of a message first, name EssentialsX in your
  `softdepend`: yours comes after it then, however the server was built. With `loadbefore` it comes before it: the
  other one is loaded late too then. Or give your handler another priority. Of the plugins in the base, too, another
  one may come first at a start if a late plugin names one of them, as [that one then starts
  earlier](#the-order-in-which-plugins-start).
- **A late plugin has run for some three seconds** when the snapshot is made, and for about ten after a start. What
  it does by the clock and later than that comes in each server that is made of the snapshot, as EssentialsX
  writes down every five seconds who was there. What goes by ticks has had its 300 in both.
- **Some more ticks pass before the first warmup command**, those in which the plugins load. A recipe that
  stops the clock or the mobs by its first command gets a world that is a few seconds older.
- **A plugin from the recipe's own directory has no network and one start.** A build that bakes gives it both a
  network, whatever the recipe's `egress`, and a second start: what it only writes as the server stops, or
  prepares on its first start for the next, isn't there. If it looks for a network and logs that there is
  none, the build is whole.
- **The server's files may have less free room.** What the last bake didn't write, the late plugins' jars and
  the world of a server that has no others among it, lies in the memory that `vm.run_mib` sets aside for changes,
  as after a [single-boot build](#single-boot-builds).

If a plugin doesn't bear one of these, set `snapshot.layers = false`.

Propel keeps at most two bases, whichever servers they are of. A newer one takes the place of one with the
same plugins, in whichever versions, and without the same. One that no build used for three days goes, and
when the disk runs short they all go before anything of yours does, but for one that a build is using. They
take no memory while none does. `propel-engine snapshots ls --bases` lists them. No snapshot needs its base
once it is made, and a base is never pushed to another host, whose builds make their own.

A layered snapshot has the server image of its base. A volume made of it gets one with every plugin, which
is made when it is first needed. A `snapshots push` uploads the base's image with the snapshot; to make a
volume of it on another host, build the recipe there first, or push a snapshot that was built with
`--no-layers`.

#### Commands that two plugins have

If two plugins register `/spawn`, one of them gets it, and the other one has it as `/itsname:spawn` alone. Which one
depends on how both register it and which comes first, so a late plugin may end up with a command that it wouldn't
have after a start, or without one that it would. Only a start shows that. So the first build of a set of plugins in
which a late one shares a command is whole (`needs_start`). Propel remembers which plugin got what, and the next
builds are layered as long as a late load gives the same ones the same. EssentialsX and WorldEdit share nine
commands, for example, and get the same ones either way.

If it goes another way, the late plugin belongs into the base, as long as the other one is there, and builds are
layered again once there is one with it. The build stays whole, too, if a late plugin takes a command that nobody
can tell the owner of, as after one that adds it to Minecraft's own dispatcher. And it does if the last start knew
of something about a late plugin's command that doesn't show now: a plugin in the base may take commands away in the
server's first tick, and that is over when the late one comes. If the start that follows says the same again, the
late plugin belongs into the base, too.

Two plugins in the base may share a command as well. A late one doesn't touch it, but a start may give it to the other
of the two if the late one names one of them: that one then [starts earlier](#the-order-in-which-plugins-start). Propel
compares this with the last start too, and builds whole if it differs, or if no start has had these plugins yet.

Three cases stay open. A plugin that no start had beside the others yet may lose a command like that, and Propel
learns of it with the next whole build. If the command goes with the prefix as well (`/itsname:spawn`), a start only
shows it if the `plugin.yml` has it under `commands`, and not if the plugin registers it by its code alone. And a
plugin may put its command into Bukkit's map itself, without its prefix, and only if nobody has the name yet: at a
start the names of the jars decide who comes first, a late plugin never does, and nothing says that it wanted the
name.

### The order in which plugins start

A server starts a plugin after those that its `plugin.yml` names. Else Paper goes by the order in which the directory
lists the jars. That looks random, but it only depends on the jars' names and on which plugins name which: each build
of a recipe has the same order. A jar with another name, as a new version often has, may come up elsewhere, and so may
others beside a plugin that names them. On another server the disk decides, so don't rely on it: name the plugins that
yours has to come after or before (`softdepend`, `loadbefore`).

Server images that an engine up to 0.3.1 made, and volumes made of them, keep the order that they have. On the gVisor
backend the server's files are in a directory of the host, whose disk decides.

### One world per recipe

Unless the recipe sets `level-seed` or brings its own `[world]`, every image's `server.properties`
pins a `level-seed`. It is derived from the server, its properties and its files, but from nothing in
`plugins/`. So all of these have the same world: a baked image and a single-boot one, a build with
other plugins or other settings for them, and a volume created from the snapshot, on its first start.

### Base world cache

A Paper-family bake keeps the world it generated (with `warmup_join`, after one join loaded the
spawn chunks; players' files and the session lock dropped) in `worlds/`, keyed by everything that
shapes a fresh world except the plugins: what the [seed](#one-world-per-recipe) is derived from, and
`assets_hash`. A later build of the same key — a plugin added or updated — starts from that world
instead of generating one, a single-boot one too. A world is neither kept nor reused when the recipe
brings its own `[world]`, has mods, or has a plugin that may shape the world before it exists
(`load: STARTUP`, or a Paper plugin's `bootstrapper`), and it is reused only while every plugin it ran
with is still in the recipe, with the same files in `plugins/` — exactly those plugins, for a
pre-joined world, whose joined chunks were generated with every plugin enabled (a plugin added since
may populate new chunks). `snapshots prune` removes patched servers and worlds that no remaining
snapshot's recipe would reuse, once past its grace (10 minutes by default), and the daemon removes
them by itself after 3 days.

### What re-bakes and what only re-snapshots

| Change | Re-bake | New snapshot |
|---|---|---|
| any plugin, its files or its file name | yes, but for a [layered build](#layered-builds), which bakes nothing | yes |
| Paper version or build, any other file or world content, a `dest`, `level-name` or any other property | yes | yes |
| `java.heap`, `java.args` | yes | yes |
| `vm.memory_mib` when `java.heap` is not set (the default heap changes the JVM args) | yes | yes |
| `network.egress`, `network.dns` (with `nat`) | yes | yes |
| `vm.run_mib`, `vm.tmp_mib`, `snapshot.debug_exec` | yes | yes |
| Propel's runtime assets (`assets_hash`) | yes | yes |
| `snapshot.bake` | when it changes whether the build is [single-boot](#single-boot-builds), or the bake's egress | yes |
| `vm.vcpus` when it changes the number of chunk workers (above 4 CPUs) | yes | yes |
| `vm.memory_mib` when `java.heap` is set, `vm.vcpus` up to 4 | no | yes |
| `network.ports` | no | yes |
| `snapshot.ready`, `warmup`, `settle`, `warmup_join`, `prep`, `max_age` | no | yes |
| `snapshot.layers` | no | only to `false`, when the snapshot that is there is a layered one |
| `name`, formatting, order, the spellings listed under [`recipe_hash`](#recipe_hash) | no | no (but see the name rule below) |

### Snapshot cache: `cached: true`

Every build resolves first. Then, unless `--force` is given, it looks for an existing snapshot that
meets all of these conditions:

- it has the same **fingerprint hash**: the same `recipe_hash`, `assets_hash`, `memory_mib` and
  `vcpus`, and the same host (Firecracker version, host kernel, CPU fingerprint, architecture);
- it has the same snapshot name (`--name`, or the recipe's `name`) and the same `max_age`
  (`--max-age`, or the recipe's);
- it is `ready` and still eligible for restore on this host, which means not expired.

If one exists, the build returns it without booting anything, and its name means that one from then on,
also where another recipe was built under it since. The result has `cached: true`, and
the human output reads `snp_… (name) is up to date (cached; --force rebuilds)`. If that snapshot
was built with `--store memory` and this build asks for `--store disk`, its disk tier is written.

`--force` skips this check and takes a new snapshot. It still reuses a baked image with the same
bake key, so `--force` re-snapshots but does not re-bake.

## `propel-engine build` options

```text
propel-engine build [RECIPE] [--name NAME] [--locked] [--force] [--store disk|memory] [--max-age DUR]
                     [--wait-capacity DUR] [--no-layers]
```

| Option | Effect |
|---|---|
| `RECIPE` / `--recipe PATH` | A recipe file, or a directory that contains `propel.toml`. Default: `./propel.toml`. The lock is read from and written to the recipe's directory. |
| `--name NAME` | The snapshot name, overriding `name`. Same rules as `name`; a bad name is `invalid_argument`. |
| `--locked` | Fail if resolution would change `propel.lock`; see [`--locked`](#--locked). |
| `--force` | Take a new snapshot even if an identical eligible one exists. |
| `--store disk` (default) or `memory` | `disk` also writes the compressed disk tier, which survives a reboot. `memory` keeps only the hot tier, which is lost when the host reboots. |
| `--max-age DUR` | Overrides `snapshot.max_age` for this snapshot. At least `1m`. It does not change `recipe_hash`, but it is part of the snapshot cache match. |
| `--wait-capacity DUR` | When there isn't room yet to boot the build's VMs (the bake's, then the snapshot's: the guest's memory, and as much again for its staging copy unless that goes to disk), wait for it, queued in turn with spawns, for up to `DUR` in all, saying once for each VM what it waits for. Without it the build fails at once with exit 7 (`capacity_exhausted`), as it does when another request is already queued for room. |
| `--no-layers` | No [layered build](#layered-builds), as with `snapshot.layers = false`: a layered snapshot that is there isn't used, but built again. |

With `--json`, the build prints the API's snapshot object. That object includes `cached`, `lock`
and `lock_changed`.

## `propel-engine init`

`propel-engine init [DIR] [--paper VERSION] [--name NAME] [--accept-eula] [--force]` writes a starter
`propel.toml`:

- the snapshot `name` comes from `--name`, or is derived from the directory name;
- the server is `type = "paper@26.3"` (`--paper` picks another version), its newest stable build;
- `[vm]`, `[network]` and `[snapshot]` show the defaults: `memory_mib = 2048`, `vcpus = 4`,
  `egress = "none"`, `ready = "slp"`, and `settle` and `warmup_join = false` as comments;
- `[server.properties]` and the `path` and `modrinth` plugin forms are included as comments;
- `eula = false` is written unless `--accept-eula` is given, and `propel-engine build` refuses the recipe
  until you set it to `true`;
- an existing `propel.toml` is overwritten only with `--force`.
