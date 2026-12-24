# Plugins for running servers

What `tests/it/late.py` loads into servers that run already (IT-23), besides real plugins:

- `First` starts before the worlds (`load: STARTUP`) and has a command that only Paper's lifecycle event
  registers, `/brig <red|blue>`. It logs the events it gets. It is a Paper plugin as well as Bukkit's.
- `Second` needs `First`. Its commands are in its `plugin.yml`: `/second`, and a `/help` in place of the
  server's. `/second check` logs what of its own the server knows. It logs an error as it is enabled.
- `Breaks` throws as Paper asks it for its commands.
- `Halts` ends the JVM as it is enabled.
- `Hangs` never finishes enabling.

`build.sh <patched-paper-dir> <out-dir>` compiles them against Paper's own libraries.
