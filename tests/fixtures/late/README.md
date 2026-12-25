# Plugins for running servers

What `tests/it/late.py` (IT-23) and `tests/it/layers.py` (IT-25, and a part of IT-24) load into servers that run already, besides
real plugins:

- `First` starts before the worlds (`load: STARTUP`) and has a command that only Paper's lifecycle event
  registers, `/brig <red|blue>`. It logs the events it gets. It is a Paper plugin as well as Bukkit's.
- `Second` needs `First`. Its commands are in its `plugin.yml`: `/second`, and a `/help` in place of the
  server's. `/second check` logs what of its own the server knows. It logs an error as it is enabled.
- `Mine` is the one that somebody works on: `/mine` logs its version and what its `config.yml` says. It has
  what such a plugin has: handlers, permissions, a recipe, tasks, a channel, and it uses LuckPerms.
- `Lists` writes down all that is registered in its server, and the digests of the files in `plugins/`:
  `/lists FILE`. It is never loaded late.
- `Leans` turns itself off if `Mine` isn't there, which its `plugin.yml` doesn't say. Its code does.
- `Whispers` does the same, and its code doesn't say it either.
- `Quits` turns itself off, whatever else is there.
- `Later` isn't done when it is enabled: something comes 40 ticks later, something else after two seconds.
- `Takes` has `First`'s in its `plugin.yml`, and registers one like `Second`'s itself.
- `Lends` has a class of commands, `/lent`, and `Borrows` and `Begs` each register one of it: its class says
  that it is `Lends`'s.
- `Grabs` puts a command in the place of `Lends`' `/named`, of the same class. The command itself says whose it is.
- `Grafts` puts a `/lent` into the server's own dispatcher, past Bukkit's map of the commands.
- `Rids` takes away the commands `/rid` and `/rob` in its server's first tick, whoever has them: the second one with
  each prefix too.
- `Works` has a task aside for as many seconds as its version says, and `/works` says whether that is done.
- `Both` is a Paper plugin as well as Bukkit's, and nothing else.
- `Plants` adds something to new land, and listens to the chunks that load.
- `Offers` offers a service whose class isn't its own.
- `Drops` listens to the items that spawn, `Hunts` to the creatures.
- `Misses` listens with a class that names one of another plugin, which isn't there.
- `Starts` fails unless it is enabled as the server starts.
- `Breaks` throws as Paper asks it for its commands.
- `Halts` ends the JVM as it is enabled.
- `Hangs` never finishes enabling.
- `Fills` takes all of the heap, unless it is enabled as the server starts.

`build.sh <patched-paper-dir> <out-dir>` compiles them against Paper's own libraries. Each jar
has only its own plugin's classes, as Propel reads in them whom a plugin asks for.
