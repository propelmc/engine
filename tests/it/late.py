#!/usr/bin/env python3
"""Plugins loaded into Paper servers that run (`POST /v1/instances/{id}/plugins`, guest/load).

  sudo python3 tests/it/late.py ENGINE PLUGINS [SERVER …]

ENGINE is the `propel-engine` of a Linux host with a daemon of the system's; on a Mac, mac.py runs
the same. Four real plugins come from Modrinth. PLUGINS is what tests/fixtures/late/build.sh made:
plugins that say what the server did with them, one that breaks and one that hangs. The last line is
JSON: what each load took, in ms.
"""

import hashlib
import io
import json
import os
import sys
import time
import zipfile

from engine import Engine, ok

# By server: a build of Paper's, and the versions of the plugins for it, by their ids.
SERVERS = {
    server: {
        "chunky": chunky,
        "essentialsx": "B0EYVC8h",
        "essentialsx-chat-module": "z6rp0f2m",
        "vaultunlocked": "PekMzpZA",
    }
    for server, chunky in {"paper@26.3#273": "5DNJikGG", "paper@1.21.11": "P3y2MXnd"}.items()
}
RECIPE = '[server]\ntype = "%s"\neula = true\n\n[[files]]\nsrc = "commands.yml"\ndest = "commands.yml"\n'
# Aliases for commands that only come with late plugins.
COMMANDS = """command-block-overrides: []
ignore-vanilla-permissions: false
aliases:
  pregen:
  - chunky $1-
  also:
  - second $1-
"""


def jar(name, extra=""):
    """A plugin whose class isn't there."""
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as z:
        z.writestr("plugin.yml", f"name: {name}\nversion: '1'\nmain: it.Missing\napi-version: '1.21'\n{extra}")
    return out.getvalue()


def upload(e, body):
    sha = hashlib.sha256(body).hexdigest()
    status, got = e.api("POST", "/blobs", body, {"Propel-Sha256": sha})
    ok(status == 201, "upload", got)
    return sha


def load(e, name, jars, files=(), timeout_ms=60000):
    body = {"plugins": jars, "files": list(files), "timeout_ms": timeout_ms}
    return e.api("POST", f"/instances/{name}/plugins", body)


def loaded(e, name, jars, files=()):
    status, got = load(e, name, jars, files)
    ok(status == 200, f"load into {name}", got)
    return [p["name"] for p in got["loaded"]], got["duration_ms"]


def refused(answer, status, code, why):
    got, body = answer
    error = body.get("error", {})
    ok(got == status and error.get("code") == code and why in error.get("message", ""), f"not {code}: {why}", answer)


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


def build(e, server):
    """The snapshot of a server without plugins; its name."""
    name = "late-it-" + server.split("@")[1].split("#")[0].replace(".", "-")
    d = os.path.join(e.home or "/var/tmp/propel-it", "recipes-it", name)
    os.makedirs(d, exist_ok=True)
    for file, text in (("propel.toml", RECIPE % server), ("commands.yml", COMMANDS)):
        with open(os.path.join(d, file), "w") as f:
            f.write(text)
    e.run("build", d, "--name", name, timeout=900)
    return name


def fails(e, name, jars, why, timeout_ms=60000):
    """Loading `jars` into `name` fails, and nothing comes of that server but a new one."""
    refused(load(e, name, jars, timeout_ms=timeout_ms), 422, "plugin_load_failed", why)
    refused(e.api("POST", f"/instances/{name}/checkpoint"), 422, "plugin_load_failed", why)
    refused(load(e, name, jars), 422, "plugin_load_failed", why)
    e.run("reset", name)


def own(e, base, plugins):
    """The fixture's plugins find in a running server what a start gives them."""
    first, second, breaks, hangs = (
        {"sha256": upload(e, open(os.path.join(plugins, f"{name}.jar"), "rb").read()), "file_name": f"{name}.jar"}
        for name in ("First", "Second", "Breaks", "Hangs")
    )
    e.spawn(base, "own")
    names, ms = loaded(e, "own", [second, first])
    ok(names == ["First", "Second"], "their order", names)
    log = e.run("logs", "own").stdout
    for line in ("init of world", "load of world", "server load STARTUP", "a tick later"):
        ok(log.count(f"[First] {line}\n") == 1, f"not once: {line}", log[-3000:])
    says(e, "own", "brig red", "brig red")
    says(e, "own", "br blue", "brig blue")
    says(e, "own", "second a b", "second a b")
    says(e, "own", "also a b", "second a b")
    says(e, "own", "help me", "help me")
    got = e.run("exec", "own", "second check", "--expect", "after First true").stdout
    for line in ("tab [one, two]", "tab of brig [blue, red]", "permission op", "topics true true"):
        ok(line in got, line, got)
    e.run("reset", "own")
    fails(e, "own", [breaks], "no commands today")
    fails(e, "own", [first, hangs], "1.5 s", timeout_ms=1500)
    loaded(e, "own", [first])
    e.run("kill", "own")
    return ms


def late(e, server, plugins=None):
    base = build(e, server)
    want = [f"modrinth:{p}@{v}" for p, v in SERVERS[server].items()]
    status, got = e.api("POST", "/plugins/resolve", {"server_type": server.split("#")[0], "plugins": want})
    ok(status == 200, "resolve", got)
    chunky, essentials, chat, vault = ({"sha256": p["sha256"], "file_name": p["filename"]} for p in got["plugins"])

    def made(name, extra=""):
        return {"sha256": upload(e, jar(name, extra)), "file_name": f"{name}.jar"}

    took = {}

    # Refused, the server is as it was.
    e.spawn(base, "late")
    refused(load(e, "late", [chat]), 400, "invalid_argument", "Essentials")
    refused(load(e, "late", [chunky, made("Needs", "depend: [Nobody]\n")]), 400, "invalid_argument", "Nobody")
    refused(load(e, "late", [{**chunky, "sha256": "0" * 64}]), 404, "not_found", "blob")
    ok("hunky" not in e.run("exec", "late", "plugins").stdout, "a refusal left a plugin")

    # Loaded, in the order they need, with a file.
    file = {"sha256": upload(e, b"hello\n"), "dest": "plugins/Chunky/more/notes.txt"}
    names, took["three"] = loaded(e, "late", [chat, chunky, essentials], [file])
    ok(sorted(names) == ["Chunky", "Essentials", "EssentialsChat"], "what was loaded", names)
    ok(names.index("Essentials") < names.index("EssentialsChat"), "their order", names)
    ok(e.shell("late", "cat /srv/server/plugins/Chunky/more/notes.txt") == "hello", "the file")
    serves(e, "late")
    # More of them, one that starts before the worlds; none twice.
    names, took["one_more"] = loaded(e, "late", [vault])
    ok(names == ["Vault"], "what was loaded", names)
    refused(load(e, "late", [chunky]), 400, "invalid_argument", "Chunky")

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

    fails(e, "late", [chunky, made("Bad")], "Bad")
    loaded(e, "late", [chunky])
    e.run("kill", "late")
    if plugins:
        took["own"] = own(e, base, plugins)
    return took


def main():
    e = Engine(os.path.realpath(sys.argv[1]))
    measured = {}
    for server in sys.argv[3:] or SERVERS:
        began = time.monotonic()
        measured[server] = late(e, server, sys.argv[2])
        print(f"ok    {server:<16} {time.monotonic() - began:6.1f} s", flush=True)
    print(json.dumps({"it": "late", "load_plugins_ms": measured}))


if __name__ == "__main__":
    main()
