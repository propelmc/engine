#!/usr/bin/env python3
"""A plugin that uses real ones, loaded late and started with them: IT-30.

  sudo python3 tests/it/uses.py ENGINE DIR PLUGINS [SERVER …]

ENGINE is the `propel-engine` of a Linux host with a daemon of the system's. The recipes are written to DIR. PLUGINS
is what tests/fixtures/uses/build.sh made: the plugin `Uses`, which its README tells of. By server, a layered build
loads it into one that runs LuckPerms, VaultUnlocked, EssentialsX and WorldEdit from Modrinth, and a whole one starts
all of them. In both the same commands have to say the same: a permission that a group inherits, a payment, a change
of the world that is undone and redone. The last line is JSON: how long the builds took, in seconds.
"""

import json
import os
import re
import sys

from engine import Engine, Player, game, ok
from layers import MODRINTH, Project

# The same versions run on both servers. build.sh compiles against them too.
PLUGINS = {"luckperms": "kDV5uNjT", "worldedit": "YFnqiUlL", "essentialsx": "B0EYVC8h", "vaultunlocked": "PekMzpZA"}
SERVERS = ("paper@26.3#273", "paper@1.21.11")
# mcjoin.py's Minecraft. Elsewhere LuckPerms alone is asked.
WITH_PLAYER = "paper@26.3"
WANT = (
    ("permission Ada", "permission: before false{no}, inherited true{yes}, taken away false{no}"),
    ("payment Payer Payee", "payment: by EssentialsX Economy, paid true, left 70.0 and 30.0, has more false"),
    ("edit", "edit: gold 27, undone 0, redone 27"),
)


def says(p, version, has_player):
    """What the commands say in a server of the last build, which has to be `WANT`."""
    e, name, said = p.e, p.name, []
    server = e.spawn(name, name)
    e.run("exec", name, "uses version", "--expect", f"version {version}")
    ada = Player(game(server), "Ada", "--no-transfer") if has_player else None
    if ada:
        ada.event("play", 1)
    for command, want in WANT:
        what = command.split()[0]
        out = e.run("exec", name, f"uses {command}", "--expect", f"{what}: ", "--timeout", "60s").stdout
        line = re.search(rf"\[Uses\] ({what}: .*)", out)[1].strip()
        want = want.format(no=" (in the game false)" if ada else "", yes=" (in the game true)" if ada else "")
        ok(line == want, f"/uses {command} doesn't say {want!r}", line)
        said.append(line)
    # EssentialsX itself knows of the payment, and not only who made it.
    e.run("exec", name, "essentials:balance Payee", "--expect", "30")
    if ada:
        ada.leave()
    e.run("kill", name)
    return said


def uses(e, scratch, jars, server):
    """The times of one server's builds."""
    p, took = Project(e, scratch, jars, "uses-it", "nat"), {}
    p.recipe = p.recipe.replace(SERVERS[0], server) + "".join(MODRINTH % one for one in PLUGINS.items())
    p.config(None)
    has_player = server.startswith(WITH_PLAYER)

    p.put("Uses", "1")
    p.whole("first_build")
    p.put("Uses", "2")
    took["whole"] = p.whole("no_base")
    p.await_base("Uses")
    p.put("Uses", "3")
    took["layered"] = p.layered("Uses")
    late = says(p, "3", has_player)
    p.whole("disabled", "--no-layers", "--force")
    ok(says(p, "3", has_player) == late, "a whole build says something else than a layered one", late)
    print(f"{server}:", *late, sep="\n    ", flush=True)
    p.clear()
    return took


def main():
    e = Engine(os.path.realpath(sys.argv[1]))
    servers = sys.argv[4:] or SERVERS
    print(json.dumps({"it": "uses", "build_s": {s: uses(e, sys.argv[2], sys.argv[3], s) for s in servers}}))


if __name__ == "__main__":
    main()
