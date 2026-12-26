# propel-flush

The Paper/Purpur plugin through which a server with a volume is saved, before it sleeps and before it
is stopped: `propel:flush <nonce>` on the console → `minecraft:save-all flush` on the main thread →
`[PropelFlush] done <nonce> ms=<n>`. It ships on the runtime rootfs at `/opt/propel/propel-flush.jar`,
and guest init links it into `plugins/` only in `propel.mode=durable`, so ephemeral images never
contain it.

- **Why `save-all flush`**: scoreboards, teams, command storage and boss bars belong to the server, and
  Bukkit has no method that writes them. `World#save(true)` for every world leaves them out (all of
  them since Minecraft 26, scoreboards and teams on 1.21.11 too), and before Paper 1.21.4 there is only
  `World#save()`, which returns while chunks are still being written.
- **Why it waits for the answer**: a command sent from within a command only runs once that one has
  returned, so `Bukkit.dispatchCommand` comes back before anything is saved. The plugin sends it as
  `Bukkit.createCommandSender`, which hands it the answers, and says `done` when the save reports
  success, `failed <nonce>: <why>` when it reports a failure.
- **Without the command or that method**, or if the server drops the command, it saves every world with
  `World#save(true)` or `World#save()` and the players with `Bukkit.savePlayers()`.

`cargo xtask flush-plugin` builds `guest/propel-flush.jar` reproducibly with the pinned Temurin
(`guest/agent/jdk.toml`), against the compile-only stubs in `stubs/` (never packaged), and writes
`SHA256`; `--check` (CI) rebuilds it and requires byte identity.
