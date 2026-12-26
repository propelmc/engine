# propel-load-agent

A Java agent that loads plugins into a Paper or Purpur server that runs already.

Starting a server takes most of a build, and only the plugins change between one build and the next.
With this agent a build can restore the same server without those and load them into it, and
`POST /v1/instances/{id}/plugins` can add some to a server that is in use.

It ships on the runtime rootfs as `/opt/propel/propel-load-agent.jar`, and Paper and Purpur start with
it (`-javaagent:…=/run/propel-load.sock`). The host sends the files to guest init (control
`load_plugins`), which puts them into `.propel/late-plugins` in the server's directory and hands the
agent that path. The agent answers a line per plugin and `ok`, or why not (`Answer`), and about which
plugin if it knows. The word it says
that with tells two things: whether the server is still what it was, and whether it is the plugins'
doing. Only both, a refusal, is in the nature of the plugins. They fail for passing causes too: an outage
while they download, or somebody's `/stop`.

## What it does

1. **Checks**, on its own thread, with the server as it was: each jar has a `plugin.yml`, none is loaded
   or there already, whom they `depend` on is there, no permission of theirs is the server's, no world is
   to come from them, no file is to take the place of a directory, and this server has every internal
   that is needed (`Internals`).
2. **Moves** the plugins' files into `plugins/`, then the jars.
3. **Starts them** on the server's thread, by what Paper does at a start and in its order (`LateStart`):
   all constructed, then `onLoad`; those with `load: STARTUP` enabled; the worlds announced to these; the
   others enabled; Bukkit's `/help` as a fallback; the lifecycle event for Brigadier commands; the
   aliases of `commands.yml` (before that event on a Paper up to 1.21.4, as there); the help topics;
   `ServerLoadEvent`; `RegionizedServerInitEvent`, which every newer Paper has. Only the late plugins get
   the events. What a start does after its plugins is taken back before (the fallback `/help`, the
   aliases, the help topics), or a plugin's own command of that name would come second.
4. **Waits** until a whole tick has passed, and checks that all still run, those from before too.

Every requested plugin runs then, or the request has failed. Paper logs why a plugin doesn't load and
goes on; the agent reads that off the log while it works, and answers with it. After a failure the
server has a part of the plugins, and is no use.

A request without any plugin loads nothing and is a question: the answer has a line per plugin that is
enabled, one per command that some of them share, and one per plugin with work running aside in Bukkit's
scheduler (`busy`; a thread of its own isn't seen). A build asks before each snapshot that it makes, of a started
server as of one that plugins were loaded into.

Plugins may run and yet have problems. An error that one logged as it loaded is no failure, as many
plugins log one at every start, but it is in the answer. So is an order that came too late: a plugin
that wants to load before one that runs already, or that such a one would have waited for.

Apart from these it says what makes it another server than a start would have (`unlike`), and a build then
starts one instead:

- A plugin takes part in generating land: it adds a `BlockPopulator` to a world, or handles
  `ChunkPopulateEvent`, `AsyncStructureGenerateEvent` or `AsyncStructureSpawnEvent`. The land around the
  spawn is there already.
- A plugin registers a service by a class that isn't from one of the late plugins, Vault's `Economy` for
  one, while plugins run that may have looked for it.
- A plugin has taken a command from one from before that had it without a prefix, so nothing shows this any
  more. A plugin takes nothing from itself: after a `minecraft:reload` all commands of Paper's lifecycle event are
  new ones, for example. But one with its prefix that neither names it nor is of its classes isn't its own.
- Several plugins have registered a command, and nothing tells whose it is now, or somebody took it who hasn't
  registered it. If only one has, and all that is there names it or is of its classes, it is that one's.

What a command says of its plugin goes before its class there: one that names another plugin is that one's.

It lists the other commands that more than one plugin has (`shared`), whose each is, and how each of them came
to it (`Commands`). One plugin gets such a command, and the others have it with their prefix alone
(`/mine:spawn`). So those who want `/spawn` are all that have it with a prefix, and it belongs to the one whose
command is there without as well. The class of a command only tells whose it is if nothing else does: a plugin may
register one of another plugin's class. And Bukkit's map doesn't show all: a plugin may put a command into the
server's own dispatcher (Brigadier) past it, which players and the console then get, so this looks at what the
dispatcher runs. After a load the list has only what the load touched. The rest is as the start
before it left it, which a build has kept with the base (`BaseOf`).

A command that somebody took away is in the list as nobody's: if it is still there with its prefix, or if its plugin
runs and has it in the `plugin.yml`. Of one that a plugin registered by its code alone nothing is left then.

Of two late plugins one may take what the other has put there with no prefix. That is gone once all are there, so
this looks after each of them that it enables.

At a start it may go another way. Of two that registered theirs as Bukkit does, a command's
own name goes before an alias, and else the first one keeps it: the late ones come last here, and at a start the
order of the directory has a part in it, and when a plugin registers its own. The commands of Paper's lifecycle
event come last there and take the place of any other, and here only the late ones' do. The agent can't tell
what a start would do, so it doesn't say. A build asks the servers that it starts too, and keeps what they
answer: one with late plugins is as good if the same plugins get the same commands there, and if none is missing that
a start said something of. EssentialsX and WorldEdit share nine, and a start gives them to the same ones as a late
load of EssentialsX does.

And it names the plugins from before that don't run (`off`): they didn't before either, but may at a start
beside the late ones, for want of which they may have disabled themselves. A build starts the server then.

## What it doesn't load

- A plugin that only has a `paper-plugin.yml`, or a `bootstrapper` or `loader` in it: only a starting
  server loads these. With a `plugin.yml` beside that says the same, the plugin is loaded as Bukkit's.
  The two may differ in what is for people (description, authors, website). Anything else, or anything
  that only one of them can say, such as commands or libraries, is a refusal.
- A plugin whose `plugin.yml` defines a permission that the server has. At a start the plugin's comes
  first and stays; here the server's would.
- A plugin that `bukkit.yml` names as a `generator` or `biome-provider`, or `config/paper-global.yml`, where Paper
  moves that since 26.4: the world is there already.
- A plugin that makes a world in `onLoad`, or with `load: STARTUP` in `onEnable`. A starting server
  doesn't let it either.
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
- A permission of the server's that a plugin adds by its code (`addPermission`) is there already, which
  throws.
- Chunks loaded and mobs spawned around the spawn before the plugins were there. The answer names a plugin
  that handles the events of either.
- Plugins from before don't wait for a late one, whatever its `loadbefore` or their `softdepend` says.
  The answer names such pairs.
- One that is also a Paper plugin is Bukkit's here: it finds the classes of every plugin, and at a start only
  those of the plugins that it names. A build doesn't load such a one late.
- Of two handlers of one event with the same priority, that of the plugin that loaded first is called first. The
  late ones' always come second. The agent doesn't put them where a start would have them, as nothing in the server
  tells where that is. It takes the order in which a start would enable the plugins, which only a start shows, and even
  that doesn't tell all: a plugin may register handlers in `onLoad`, or once more later. Tried on what six starts
  with 22 plugins from Modrinth registered, each of them in turn as the late one: 570 of 846 times its handlers
  belong elsewhere than at the end, and going by the order of enabling, 24 of them were still in a wrong place.
- Between plugins that don't depend on each other the order is that of their file names. At a start it is
  that of the directory, which ext4 lists by the hashes of the names.
- `permissions.yml` was read before these plugins. So it is at a start, unless `config/paper-global.yml`
  sets `load-permissions-yml-before-plugins` to false.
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
with it and writes `SHA256`; `--check` (CI) requires byte identity. Guest init's tests read
`check/answers.txt` too, so both ends know the same words. Bukkit's API is called through the
stubs, Paper's internals by reflection. `check/` has no server: what the agent does to one,
`tests/it` checks on a real one.

What it says of commands (`Commands`) has too many cases for that. `check-commands/check.sh <patched-paper-dir>`
goes through them in seconds, with Paper's own command map and dispatchers and plugins that only register commands;
`kvm-it.yml` runs it too, as it has a patched Paper. A new case belongs there first.
