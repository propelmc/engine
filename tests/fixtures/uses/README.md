# A plugin that uses others

`Uses` is what `tests/it/uses.py` (IT-30) loads late into a server with LuckPerms, VaultUnlocked, EssentialsX and
WorldEdit, and starts with them in a whole build. It does something with each and logs what came of it:

- `/uses permission PLAYER`: a group in LuckPerms may do something, another one inherits that, and the player is in
  the second one. Then the first may no more. If the player is there, the server is asked too.
- `/uses payment FROM TO`: a payment through Vault's economy, which EssentialsX offers.
- `/uses edit`: a change with WorldEdit, undone and redone. The blocks are counted in the server's own world.

`build.sh <patched-paper-dir> <out-dir>` compiles it against Paper's own libraries and these plugins, which it
downloads from Modrinth, checks by their sha256 and removes again. Nothing of theirs is in this repository, nor in the jar.
