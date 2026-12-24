# propel-load-agent

A Java agent that loads plugins into a Paper or Purpur server that runs already.

Starting a server takes most of a build, and only the plugins change between one build and the next.
With this agent a build can restore the same server without plugins and load them into it, and
`POST /v1/instances/{id}/plugins` can add some to a server that is in use.

It ships on the runtime rootfs as `/opt/propel/propel-load-agent.jar`, and Paper and Purpur start with
it (`-javaagent:…=/run/propel-load.sock`). The host sends the files to guest init (control
`load_plugins`), which puts them into `.propel/late-plugins` in the server's directory and hands the
agent that path. The agent answers a line per plugin and `ok`, or why not: `refused` when nothing was
in place yet, else `failed`.

## What it does

1. **Checks**, on its own thread, with the server as it was: each jar has a `plugin.yml`, none is loaded
   or there already, whom they `depend` on is there, and this server has every internal that is needed
   (`Internals`). What fails here is refused.
2. **Moves** the plugins' files into `plugins/`, then the jars.
3. **Starts them** on the server's thread, by what Paper does at a start and in its order (`LateStart`):
   all constructed, then `onLoad`; those with `load: STARTUP` enabled; the worlds announced to these; the
   others enabled; Bukkit's `/help` as a fallback; the lifecycle event for Brigadier commands; the
   aliases of `commands.yml`; the help topics; `ServerLoadEvent`. Only the late plugins get the events.
   What a start does after its plugins is taken back before (the fallback `/help`, the aliases, the help
   topics), or a plugin's own command of that name would come second.
4. **Waits** until a whole tick has passed, and checks that all still run.

Every requested plugin runs then, or the request has failed. Paper logs why a plugin doesn't load and
goes on; the agent reads that off the log while it works, and answers with it. After a failure the
server has a part of the plugins, and is no use.

## What it doesn't load

- A plugin that only has a `paper-plugin.yml`, or a `bootstrapper` or `loader` in it: only a starting
  server loads these. With a `plugin.yml` beside that says the same, the plugin is loaded as Bukkit's.
- Another version of a plugin that is loaded. Nothing is unloaded either.
- Paper's own `spark`: like a start, it passes the plugin over, which the answer then leaves out.
- Anything into Folia, whose plugin manager refuses, or into Fabric, Vanilla and Velocity.

## What differs from a start with the same plugins

Compared on Paper 26.3 and 1.21.11 with 17 plugins from Modrinth, among them LuckPerms, WorldEdit,
WorldGuard, EssentialsX, ViaVersion, Skript and BlueMap: enabled plugins, commands and their tab
completion, permissions, help, listeners, services and pending tasks are the same. What isn't:

- Worlds are there in `onLoad` and in a `STARTUP` plugin's `onEnable`, where a start has none yet.
  `WorldInitEvent` and `WorldLoadEvent` follow, but don't change how a world generates any more. A plugin
  may take it for a reload: WorldEdit logs that it does, and works.
- The server's own startup is over: plugins see its uptime, its tick count, and `config/` files that
  exist. Events of a start other than the above are missed.
- Between plugins that don't depend on each other the order is that of their file names. At a start it
  is that of the directory, which is no particular one.
- `permissions.yml` was read before these plugins, not after.
- Aliases in `commands.yml` for a late plugin's command work, but the start before has logged that it
  could not register them.
- On a Paper that remaps plugins (up to 1.21.11), the copies are in `plugins/.paper-remapped/unknown-origin`.
- The server's thread stands still while plugins load, with the watchdog off, as at a start. `spark`
  may log that it waited in vain.

## What it costs

Until it is asked: one thread that waits in `accept`, and no class is changed. If the agent can't
install itself, the server runs all the same and its log says so.

## Building

`cargo xtask load-agent` builds `guest/propel-load-agent.jar` reproducibly with the pinned Temurin
(`guest/agent/jdk.toml`), against the compile-only stubs in `stubs/` (never packaged), runs `check/`
with it and writes `SHA256`; `--check` (CI) requires byte identity. Bukkit's API is called through the
stubs, Paper's internals by reflection. `check/` has no server: what the agent does to one,
`tests/it` checks on a real one.
