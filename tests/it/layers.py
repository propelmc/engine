#!/usr/bin/env python3
"""Builds that load what changed into a running server instead of starting it anew (`build::layered`).

  sudo python3 tests/it/layers.py ENGINE DIR PLUGINS

ENGINE is the `propel-engine` of a Linux host with a daemon of the system's; on a Mac, mac.py runs
the same. The recipes are written to DIR. PLUGINS is what tests/fixtures/late/build.sh made. One server is
built over and over, as somebody would who works on a plugin: a new version of it, another config, one
that others need, one that another needs without saying so, one that only a start can load, one less. Each
time the server has to have what the recipe has, however it was built. Then one with four plugins from
Modrinth, of which one changes as well.
The last line is JSON: how long the builds took, in seconds.
"""

import io
import json
import os
import shutil
import sys
import time
import zipfile

from engine import Engine, ok, until

SERVER = """[server]
type = "paper@26.3#273"
eula = true

[network]
egress = "%s"

[[plugins]]
source = "path"
path = "plugins"

[[files]]
src = "run.txt"
dest = "run.txt"
"""
MODRINTH = """
[[plugins]]
source = "modrinth"
project = "%s"
version = "%s"
"""
# By their ids, and what each says of itself. LuckPerms and WorldEdit start before the worlds, and LuckPerms
# after ViaVersion: these three are only ever in a base.
REAL = {
    "luckperms": ("kDV5uNjT", "lp info", "Running LuckPerms"),
    "worldedit": ("YFnqiUlL", "worldedit version", "WorldEdit"),
    "viaversion": ("kKCCUxhD", "viaversion", "ViaVersion 5.13.2"),
}
ESSENTIALS = {"2.22.0": "nY6VN1XH", "2.22.1": "B0EYVC8h"}
CONFIG = """
[[files]]
src = "mine.yml"
dest = "plugins/Mine/config.yml"
"""


class Project:
    """The recipe's directory, and what was built of it."""

    def __init__(self, e, scratch, jars, name="layers-it", egress="none"):
        self.e, self.jars, self.name, self.recipe = e, jars, name, SERVER % egress
        self.dir = os.path.join(scratch, name)
        shutil.rmtree(self.dir, ignore_errors=True)
        os.makedirs(os.path.join(self.dir, "plugins"))
        # Another server in each run: what the last one's builds were like is remembered.
        with open(os.path.join(self.dir, "run.txt"), "w") as f:
            f.write(f"{time.time()}\n")
        self.version = None  # of Mine
        self.config(None)
        self.built, self.awaited, self.others = [], set(), set()
        self.others = {b["id"] for b in self.bases()}

    def put(self, name, version="1"):
        """This version of the fixture's plugin `name`, which differs in its plugin.yml alone."""
        out = io.BytesIO()
        with zipfile.ZipFile(os.path.join(self.jars, f"{name}.jar")) as jar, zipfile.ZipFile(out, "w") as z:
            for item in jar.infolist():
                body = jar.read(item)
                if item.filename.endswith("plugin.yml"):
                    body = body.replace(b'version: "1"', f'version: "{version}"'.encode())
                z.writestr(item, body)
        with open(self.path(name), "wb") as f:
            f.write(out.getvalue())
        if name == "Mine":
            self.version = version

    def remove(self, name):
        os.remove(self.path(name))

    def has(self, name):
        return os.path.exists(self.path(name))

    def path(self, name):
        return os.path.join(self.dir, "plugins", f"{name}.jar")

    def config(self, greeting):
        self.greeting = greeting or "no greeting"
        with open(os.path.join(self.dir, "propel.toml"), "w") as f:
            f.write(self.recipe + (CONFIG if greeting else ""))
        with open(os.path.join(self.dir, "mine.yml"), "w") as f:
            f.write(f"greeting: {greeting}\n")

    def build(self, *args):
        """How the build says that it was made, and how long it took."""
        began = time.monotonic()
        snapshot = self.e.json("build", self.dir, "--name", self.name, *args, timeout=900)
        took = round(time.monotonic() - began, 1)
        # The one before stays, for a change that is undone. More would fill the disk.
        self.built = [s for s in self.built if s != snapshot["id"]] + [snapshot["id"]]
        for old in self.built[:-2]:
            self.e.run("snapshots", "rm", old)
        self.built = self.built[-2:]
        how = snapshot["layering"]
        print(f"{self.name}: {took:6.1f} s  {', '.join(how.get('late', [])) if how['used'] else how['reason']}", flush=True)
        return how, took

    def layered(self, *late):
        """A build that loads these."""
        how, took = self.build()
        ok(how["used"] and sorted(how["late"]) == sorted(late), f"not {late} loaded late", how)
        ok(how["base"] in (b["id"] for b in self.bases()), "its base isn't there", how)
        return took

    def whole(self, reason, *args):
        how, took = self.build(*args)
        ok(not how["used"] and how["reason"] == reason, f"not whole for {reason}", how)
        return took

    def bases(self):
        """Those of this server."""
        return [b for b in self.e.json("snapshots", "ls", "--bases") if "base_without" in b and b["id"] not in self.others]

    def await_base(self, *without):
        """Until there is a new base without these."""
        began, want = time.monotonic(), sorted(without)
        is_it = lambda b: b["id"] not in self.awaited and sorted(b["base_without"]) == want
        # As any build, but behind everything else that the host does.
        until(lambda: any(map(is_it, self.bases())), f"a base without {want}", 600, every=1)
        self.awaited.update(b["id"] for b in self.bases())
        took = round(time.monotonic() - began, 1)
        print(f"{self.name}: {took:6.1f} s  for a base without {', '.join(want)}", flush=True)
        return took

    def runs(self):
        """A server of the last build has the recipe's plugins, as they are now, and no more."""
        name = self.name
        self.e.spawn(name, name)
        listed = self.e.run("exec", name, "plugins").stdout
        for plugin in ("First", "Second", "Mine", "Leans", "Starts"):
            ok((plugin in listed) == self.has(plugin), f"plugins, about {plugin}", listed)
        for plugin, command, says in (
            ("Mine", "mine", f"version {self.version}, {self.greeting}"),
            ("Second", "second is there", "second is there"),
            ("Leans", "leans", "leans on Mine"),
        ):
            if self.has(plugin):
                self.e.run("exec", name, command, "--expect", says)
        self.e.run("reset", name)
        self.e.run("kill", name)

    def clear(self):
        """Removes all of it. Propel keeps no more than two bases, whosever they are."""
        bases = lambda: [s for s in self.e.json("snapshots", "ls", "--bases") if "base_without" in s]
        until(lambda: len(bases()) <= 2, "no more than two bases are left", 120, every=1)
        for snapshot in self.built:
            self.e.run("snapshots", "rm", snapshot)
        for base in self.bases():
            self.e.run("snapshots", "rm", base["id"], code=None)  # Propel may be about to do the same


def world(p):
    """A world made of a layered snapshot is that server's, from its disk alone too."""
    run, name = p.e.run, p.name
    has_it = lambda: run("exec", name, "mine", "--expect", f"version {p.version}, ")
    run("volumes", "rm", "--force", name, code=None)
    p.e.spawn(name, name, "--volume", name, "--timeout", "120s")
    has_it()
    run("hibernate", name)
    run("wake", name)
    has_it()
    run("kill", name)
    p.e.spawn(name, name, "--volume", name, "--timeout", "120s")
    has_it()
    run("kill", name)
    run("volumes", "rm", name)


def real(e, scratch, jars):
    """Four that many servers have, and somebody's own; the times."""
    p, took = Project(e, scratch, jars, "layers-real-it", "nat"), {"layered": []}
    alone = p.recipe

    def change(own, essentials):
        p.put("Mine", own)
        versions = {**{name: which for name, (which, *_) in REAL.items()}, "essentialsx": ESSENTIALS[essentials]}
        p.recipe = alone + "".join(MODRINTH % one for one in versions.items())
        p.config(None)

    def works(own, essentials):
        e.spawn(p.name, p.name)
        for command, says in (*(says for _, *says in REAL.values()), ("essentials version", essentials)):
            e.run("exec", p.name, command, "--expect", says)
        e.run("exec", p.name, "mine", "--expect", f"version {own}, ")
        e.run("kill", p.name)

    change(1, "2.22.0")
    p.whole("first_build")
    change(2, "2.22.1")
    took["whole"] = p.whole("no_base")
    works(2, "2.22.1")
    took["base"] = p.await_base("Essentials", "Mine")
    for own, essentials in ((3, "2.22.1"), (4, "2.22.0")):
        change(own, essentials)
        took["layered"].append(p.layered("Essentials", "Mine"))
        works(own, essentials)
    p.clear()
    return took


def layers(e, scratch, jars):
    """One server, over and over; the times."""
    p, took = Project(e, scratch, jars), {}
    for name in ("First", "Second", "Leans", "Mine"):
        p.put(name)
    p.whole("first_build")

    # The plugin that changes. The second build has no base yet, the next ones have: once the first try has
    # shown that Leans doesn't run without it, in twice the time of a whole build.
    p.put("Mine", "2")
    took["whole"] = p.whole("no_base")
    p.runs()
    time.sleep(2 * took["whole"] + 10)
    ok(not p.bases(), "a base where a plugin is off", p.bases())
    p.put("Mine", "3")
    p.whole("no_base")
    took["base"] = p.await_base("Leans", "Mine")
    ok(all("base_without" not in s for s in e.json("snapshots", "ls")), "a base is listed")
    p.put("Mine", "4")
    p.layered("Leans", "Mine")
    p.runs()
    p.remove("Leans")
    took["layered"] = []
    for version in (5, 6, 7):
        p.put("Mine", version)
        took["layered"].append(p.layered("Mine"))
        p.runs()
    # Its config alone, and that undone: the name means the snapshot before again.
    for greeting in ("hello", None, "good morning"):
        p.config(greeting)
        secs = p.layered("Mine")
        p.runs()
        if greeting:
            took["layered"].append(secs)
    world(p)

    # One more that changes, and who needs it. A build doesn't wait for the base that is being made.
    p.put("Second", "2")
    p.whole("no_base")
    time.sleep(6)
    p.put("Second", "3")
    took["past_a_base"] = p.whole("no_base")
    ok(took["past_a_base"] < 1.5 * took["whole"] + 15, "a build waited for a base", took)
    p.await_base("Mine", "Second")
    p.put("Second", "4")
    p.layered("Mine", "Second")
    p.runs()

    # Gone, and back.
    p.config(None)
    p.remove("Mine")
    p.layered("Second")
    p.runs()
    p.put("Mine", "8")
    p.layered("Mine", "Second")
    p.runs()

    # One that doesn't load late: tried once, and in the base from then on.
    p.put("Starts")
    p.whole("load_failed")
    p.runs()
    p.await_base("Mine", "Second")
    p.put("Mine", "9")
    p.layered("Mine", "Second")
    p.runs()

    # One that says itself that it has to see the start: no base is worth making until it stays as it is.
    p.put("First", "2")
    p.whole("needs_start")
    p.runs()
    p.put("Mine", "10")
    p.whole("no_base")
    p.runs()
    p.await_base("Mine")  # the others stayed as they are for five builds

    p.put("Mine", "11")
    p.whole("disabled", "--no-layers")
    p.runs()
    p.clear()
    return took


def every(e, scratch, jars):
    return {"small": layers(e, scratch, jars), "real": real(e, scratch, jars)}


def main():
    e = Engine(os.path.realpath(sys.argv[1]))
    print(json.dumps({"it": "layers", "build_s": every(e, sys.argv[2], sys.argv[3])}))


if __name__ == "__main__":
    main()
