#!/usr/bin/env python3
"""Plugins loaded into Paper servers that run (`POST /v1/instances/{id}/plugins`, guest/load).

  sudo python3 tests/it/late.py ENGINE DIR PLUGINS [SERVER …]

ENGINE is the `propel-engine` of a Linux host with a daemon of the system's; on a Mac, mac.py runs
the same. The recipes are written to DIR. Four real plugins come from Modrinth: for a SERVER that isn't one of
those here (`purpur@26.3`), their newest releases. PLUGINS is what tests/fixtures/late/build.sh made:
plugins that say what the server did with them, and some that break, halt or hang. The last line is
JSON: what each load took, in ms.
"""

import hashlib
import io
import json
import os
import sys
import time
import zipfile

from engine import Engine, ok, plugin_releases, until

# By server: a build of Paper's, and the versions of the plugins for it, by their ids.
PLUGINS = ("chunky", "essentialsx", "essentialsx-chat-module", "vaultunlocked")
SERVERS = {
    "paper@26.3#273": dict(zip(PLUGINS, ("5DNJikGG", "B0EYVC8h", "z6rp0f2m", "PekMzpZA"))),
    "paper@1.21.11": dict(zip(PLUGINS, ("P3y2MXnd", "B0EYVC8h", "z6rp0f2m", "PekMzpZA"))),
    "paper@1.21.4": dict(zip(PLUGINS, ("SmZRkQyR", "SKQwLLoQ", "mLVD9CNS", "PekMzpZA"))),
}
# Papers from before `RegionizedServerInitEvent`.
WITHOUT_REGIONS = {"paper@1.21.4"}
RECIPE = '[server]\ntype = "%s"\neula = true\n' + "".join(
    f'\n[[files]]\nsrc = "{f}"\ndest = "{f}"\n' for f in ("commands.yml", "bukkit.yml")
)
# A world that isn't there, by a plugin that never came.
BUKKIT = "settings:\n  connection-throttle: -1\nworlds:\n  elsewhere:\n    generator: Makes:hills\n"
# Aliases for each other, and for commands that only come with late plugins.
COMMANDS = """command-block-overrides: []
ignore-vanilla-permissions: false
aliases:
  tele:
  - tp $1-
  tp:
  - minecraft:tp $1-
  pregen:
  - chunky $1-
  also:
  - second $1-
"""


def jar(name, extra="", paper=None):
    """A plugin whose class isn't there. With `paper` it is a Paper plugin too, which says that besides."""
    yml = f"name: {name}\nversion: '1'\nmain: it.Missing\napi-version: '1.21'\n"
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as z:
        z.writestr("plugin.yml", yml + extra)
        if paper is not None:
            z.writestr("paper-plugin.yml", yml + paper)
    return out.getvalue()


def upload(e, body):
    sha = hashlib.sha256(body).hexdigest()
    status, got = e.api("POST", "/blobs", body, {"Propel-Sha256": sha})
    ok(status == 201, "upload", got)
    return sha


def load(e, name, jars, files=(), timeout_ms=60000):
    body = {"plugins": jars, "files": list(files), "timeout_ms": timeout_ms}
    return e.api("POST", f"/instances/{name}/plugins", body)


def loaded(e, name, jars, files=(), problems=()):
    """The names of what was loaded and the time it took. `problems` are all that the answer lists."""
    status, got = load(e, name, jars, files)
    ok(status == 200, f"load into {name}", got)
    ok(sorted(got["problems"]) == sorted(problems), f"problems of {name}", got["problems"])
    return [p["name"] for p in got["loaded"]], got["duration_ms"]


def refused(answer, status, code, why):
    """`answer` is that error; its details."""
    got, body = answer
    error = body.get("error", {})
    ok(got == status and error.get("code") == code and why in error.get("message", ""), f"not {code}: {why}", answer)
    return error.get("details") or {}


def says(e, name, line, expect):
    e.run("exec", name, line, "--expect", expect)


def serves(e, name):
    """All of the plugins' commands work in server `name`."""
    says(e, name, "plugins", "EssentialsChat")
    says(e, name, "chunky radius 100", "[Rr]adius")
    says(e, name, "pregen radius 200", "[Rr]adius changed to 200")
    says(e, name, "essentials version", "EssentialsX")
    says(e, name, "bukkit:help Essentials", "/")
    says(e, name, "minecraft:help chunky", "chunky")


def build(e, server, scratch):
    """The snapshot of a server without plugins; its name."""
    name = "late-it-" + server.split("@")[1].split("#")[0].replace(".", "-")
    d = os.path.join(scratch, name)
    os.makedirs(d, exist_ok=True)
    for file, text in (("propel.toml", RECIPE % server), ("commands.yml", COMMANDS), ("bukkit.yml", BUKKIT)):
        with open(os.path.join(d, file), "w") as f:
            f.write(text)
    e.run("build", d, "--name", name, timeout=900)
    return name


def fails(e, name, jars, why, log, timeout_ms=60000):
    """Loading `jars` into `name` fails, with `log` among the last lines, and nothing comes of that server
    but a new one."""
    details = refused(load(e, name, jars, timeout_ms=timeout_ms), 422, "plugin_load_failed", why)
    ok(any(log in line for line in details.get("log_tail", [])), f"not in the log: {log}", details)
    refused(e.api("POST", f"/instances/{name}/checkpoint"), 422, "plugin_load_failed", why)
    refused(load(e, name, jars), 422, "plugin_load_failed", why)
    e.run("reset", name)


def own(e, server, base, plugins):
    """The fixture's plugins find in a running server what a start gives them."""
    first, second, takes, lends, grabs, plants, offers, drops, hunts, misses, breaks, halts, hangs = (
        {"sha256": upload(e, open(os.path.join(plugins, f"{name}.jar"), "rb").read()), "file_name": f"{name}.jar"}
        for name in ("First", "Second", "Takes", "Lends", "Grabs", "Plants", "Offers", "Drops", "Hunts", "Misses", "Breaks",
                     "Halts", "Hangs")
    )
    e.spawn(base, "own")
    names, ms = loaded(e, "own", [second, first], problems=["[Second] no database, going on without"])
    ok(names == ["First", "Second"], "their order", names)
    log = e.run("logs", "own").stdout
    events = ["init of world", "load of world", "server load STARTUP", "a tick later"]
    if server not in WITHOUT_REGIONS:
        events.append("regions are there")
    for line in events:
        ok(log.count(f"[First] {line}\n") == 1, f"not once: {line}", log[-3000:])
    says(e, "own", "brig red", "brig red")
    says(e, "own", "br blue", "brig blue")
    says(e, "own", "second a b", "second a b")
    says(e, "own", "also a b", "second a b")
    says(e, "own", "help me", "help me")
    got = e.run("exec", "own", "second check", "--expect", "after First true").stdout
    aliases = "aliases FormattedCommandAlias FormattedCommandAlias"
    for line in ("tab [one, two]", "tab of brig [blue, red]", "permission op", "topics true true", aliases):
        ok(line in got, line, got)
    # They run, and came too late for what they do. An item is neither land nor a mob.
    unheard = "%s didn't hear of the land around the spawn, nor of the mobs there"
    loaded(e, "own", [plants, offers, drops, hunts, misses], problems=[
        "Offers offers Runnable to plugins that have looked for it already",
        "Plants adds something to new land in world, and the land around the spawn is there already",
        *(unheard % name for name in ("Plants", "Hunts", "Misses")),
    ])
    # At a start First's would come last and stay, as its commands are Paper's kind. Here whichever comes last
    # has it. Whose /second it would be there depends on the directory.
    shares = "of %s and Takes, %s gets the command /%s: at a start it may be another"
    loaded(e, "own", [takes], problems=[
        shares % ("First", "Takes", "brig"),
        shares % ("Second", "Second", "second"),
    ])
    says(e, "own", "brig red", "not First's brig")
    says(e, "own", "second a", "second a")
    says(e, "own", "takes:second a", "not Second's takes:second")
    e.run("reset", "own")
    loaded(e, "own", [takes])
    says(e, "own", "brig red", "not First's brig")
    loaded(e, "own", [first], problems=[shares % ("First", "First", "brig")])
    says(e, "own", "brig red", "brig red")
    e.run("reset", "own")
    # What a command says of itself goes before its class, which is that of the one that had it.
    loaded(e, "own", [lends])
    loaded(e, "own", [grabs], problems=["nothing tells whose the command /named is, which Lends registered"])
    e.run("reset", "own")
    fails(e, "own", [breaks], "no commands today", "no commands today")
    fails(e, "own", [first, hangs], "after 1.5s", "Enabling Hangs", timeout_ms=1500)
    # The answer gets out before the VM goes, which is gone for good.
    details = refused(load(e, "own", [halts]), 422, "plugin_load_failed", "exited with 7")
    ok(any("that was it" in line for line in details["log_tail"]), "the log of one that halts", details)
    until(lambda: (e.get("own") or {}).get("state") != "ready", "the server is gone")
    e.run("kill", "own", code=None)
    return ms


def late(e, server, scratch, plugins=None):
    """All of it on `server`, whose recipe is written to the directory `scratch`."""
    base = build(e, server, scratch)
    versions = SERVERS.get(server) or {p: plugin_releases(p, server)[0][0] for p in PLUGINS}
    want = [f"modrinth:{p}@{v}" for p, v in versions.items()]
    status, got = e.api("POST", "/plugins/resolve", {"server_type": server.split("#")[0], "plugins": want})
    ok(status == 200, "resolve", got)
    chunky, essentials, chat, vault = ({"sha256": p["sha256"], "file_name": p["filename"]} for p in got["plugins"])

    def made(name, *ymls):
        return {"sha256": upload(e, jar(name, *ymls)), "file_name": f"{name}.jar"}

    took = {}

    # Refused, the server is as it was.
    e.spawn(base, "late")
    refused(load(e, "late", [chat]), 400, "invalid_argument", "Essentials")
    refused(load(e, "late", [chunky, made("Needs", "depend: [Nobody]\n")]), 400, "invalid_argument", "Nobody")
    refused(load(e, "late", [{**chunky, "sha256": "0" * 64}]), 404, "not_found", "blob")
    for name, why, *ymls in (
        ("Makes", "make a world"),
        ("Hides", "bukkit.command.plugins", "permissions: {bukkit.command.plugins: {default: false}}\n"),
        ("Other", "commands", "commands: {other: {}}\n", ""),
        ("Needy", "dependencies", "softdepend: [Chunky]\n", "dependencies: {server: {Chunky: {required: true}}}\n"),
    ):
        refused(load(e, "late", [made(name, *ymls)]), 400, "invalid_argument", why)
    ok("hunky" not in e.run("exec", "late", "plugins").stdout, "a refusal left a plugin")

    # Loaded, in the order they need, with a file.
    file = {"sha256": upload(e, b"hello\n"), "dest": "plugins/Chunky/more/notes.txt"}
    names, took["three"] = loaded(e, "late", [chat, chunky, essentials], [file])
    ok(sorted(names) == ["Chunky", "Essentials", "EssentialsChat"], "what was loaded", names)
    ok(names.index("Essentials") < names.index("EssentialsChat"), "their order", names)
    ok(e.shell("late", "cat /srv/server/plugins/Chunky/more/notes.txt") == "hello", "the file")
    serves(e, "late")
    # More of them, one that starts before the worlds; none twice.
    late_order = ["at a start Vault comes before Essentials, which runs already"]
    names, took["one_more"] = loaded(e, "late", [vault], problems=late_order)
    ok(names == ["Vault"], "what was loaded", names)
    refused(load(e, "late", [chunky]), 400, "invalid_argument", "Chunky")
    # A file has no place where a directory is, nor under a file. The one before it isn't there either.
    for dest in ("plugins/Chunky/more", "plugins/Chunky/more/notes.txt/more"):
        files = [{**file, "dest": "plugins/Chunky/a.txt"}, {**file, "dest": dest}]
        refused(load(e, "late", [made("More")], files), 400, "invalid_argument", "plugins/Chunky/more")
    ok(e.shell("late", "ls /srv/server/plugins/Chunky/more /srv/server/plugins") and
       "a.txt" not in e.shell("late", "ls /srv/server/plugins/Chunky"), "a refusal left a file")

    # A snapshot has them; what they were loaded into, reset, doesn't.
    point = e.json("snap", "late", "--name", base + "-point")["snapshot"]["id"]
    serves(e, "late")
    e.spawn(point, "late2")
    serves(e, "late2")
    e.run("kill", "late", "late2")
    e.run("snapshots", "rm", point)
    e.spawn(base, "late")
    _, took["again"] = loaded(e, "late", [chunky])
    e.run("reset", "late")
    ok("hunky" not in e.run("exec", "late", "plugins").stdout, "a reset kept a plugin")

    fails(e, "late", [chunky, made("Bad")], "Bad", "it.Missing")
    loaded(e, "late", [chunky])
    e.run("kill", "late")
    if plugins:
        took["own"] = own(e, server, base, plugins)
    e.run("snapshots", "rm", base)
    return took


def main():
    e = Engine(os.path.realpath(sys.argv[1]))
    measured = {}
    for server in sys.argv[4:] or SERVERS:
        began = time.monotonic()
        measured[server] = late(e, server, sys.argv[2], sys.argv[3])
        print(f"ok    {server:<16} {time.monotonic() - began:6.1f} s", flush=True)
    print(json.dumps({"it": "late", "load_plugins_ms": measured}))


if __name__ == "__main__":
    main()
