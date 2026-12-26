#!/usr/bin/env python3
"""Builds that load what changed into a running server instead of starting it anew (`build::layered`).

  sudo python3 tests/it/layers.py ENGINE DIR PLUGINS [SERVER] [shared | pieces | PART …]

ENGINE is the `propel-engine` of a Linux host with a daemon of the system's; on a Mac, mac.py runs
the same. The recipes are written to DIR. PLUGINS is what tests/fixtures/late/build.sh made. One server is
built over and over, as somebody would who works on a plugin: a new version of it, another config, one
that others need, one that another's code asks for, one less. Another one has plugins that a running server
may not do right by: each time it has to have what a start gives, however it was built. In a third two plugins
of the base share a command. The next is built from two recipes in turn, whose snapshots run a command first, and
one has 1 GiB. Then one with four plugins
from Modrinth, of which one changes as well.

Of the first server and the last one, the same content is built layered and twice whole, and a plugin of a
server of each lists what is registered there: plugins, tasks, channels, handlers, commands, permissions,
services, recipes, and the files in plugins/. What two starts have in common a layered one has to have too
(`compare`, which also says what may vary, and what nobody compares).

With a SERVER (`purpur@26.3`) it is all done on that one, with the newest releases of the plugins from Modrinth.

With PARTs only these run: `layers`, the first server, `odd`, `among`, `two`, `small` or `real`, in the order from above.
The last line is JSON: how long the builds took, in seconds, and how much was compared.

`shared` is a part of IT-24 (shared.sh), for a daemon whose servers share memory: two at once of a layered
snapshot. Its JSON has that one's id. `pieces` is one of IT-28 (pieces.sh), for a host that can make no 2 MiB pages:
one server of such a snapshot, which it leaves there. Its JSON has the ids of all that is to be removed.
"""

import base64
import glob
import gzip
import io
import json
import os
import re
import shutil
import sys
import time
import zipfile
from collections import Counter

from engine import Engine, ok, plugin_releases, until

PINNED = "paper@26.3#273"
SERVER = f"""[server]
type = "{PINNED}"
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
ESSENTIALS = {"2.22.0": "nY6VN1XH", "2.22.1": "B0EYVC8h"}  # one, and the next one
WARMUP = """
[snapshot]
warmup = [{ line = "mine" }]
"""
# After a reload all of Paper's lifecycle commands are new ones, those of the base's plugins too.
RELOAD = WARMUP.replace("[{", '[{ line = "minecraft:reload" }, {')
SMALL = """
[vm]
memory_mib = 1024
"""
CONFIG = """
[[files]]
src = "mine.yml"
dest = "plugins/Mine/config.yml"
"""


# Files in plugins/ that are others after each start, and why. A layered server has to have them, whatever is in
# them, if both that started do.
VARIES = {
    r"bStats/config\.yml": "the server's random id",
    r"spark/tmp/.*": "random names",
    r"LuckPerms/libs/.*-remapped\.jar": "written at the first start, with the time",
    r"LuckPerms/.*\.db": "its database",
    r"LuckPerms/translations/repository/status\.json": "when it looked for new ones",
    r"Essentials/userdata/.*": "when the warmup's player was there",
}
# Handlers that aren't compared, of this event alone: EssentialsX's for signs take themselves out at their first one,
# as it comes with no signs turned on. It is chance whether sand fell or a sheep ate before the snapshot.
GONE_AT_ONCE = ("org.bukkit.event.entity.EntityChangeBlockEvent", "com.earth2me.essentials.signs.")


class Project:
    """The recipe's directory, and what was built of it."""

    def __init__(self, e, scratch, jars, name="layers-it", egress="none", like=None, keeps=2, more=""):
        self.keeps, self.began = keeps, time.time()  # so many of the snapshots built
        self.e, self.jars, self.name, self.recipe = e, jars, name, SERVER % egress + more
        self.dir = os.path.join(scratch, name)
        shutil.rmtree(self.dir, ignore_errors=True)
        os.makedirs(os.path.join(self.dir, "plugins"))
        # Another server in each run, as what the last one's builds were like is remembered. Or that of the
        # project `like`, with other plugins.
        self.run = like.run if like else f"{time.time()}\n"
        with open(os.path.join(self.dir, "run.txt"), "w") as f:
            f.write(self.run)
        self.version = None  # of Mine
        self.config(None)
        self.built, self.awaited, self.others = [], set(), set()
        self.told = 0  # so many builds said which base comes next
        self.others = {b["id"] for b in self.bases()}

    def put(self, name, version="1", was="", now=""):
        """This version of the fixture's plugin `name`, which differs in its plugin.yml alone: also in what `was`
        there, and is `now`."""
        out = io.BytesIO()
        with zipfile.ZipFile(os.path.join(self.jars, f"{name}.jar")) as jar, zipfile.ZipFile(out, "w") as z:
            for item in jar.infolist():
                body = jar.read(item)
                if item.filename.endswith("plugin.yml"):
                    ok(was.encode() in body, f"no {was} in it", body)
                    body = body.replace(b'version: "1"', f'version: "{version}"'.encode())
                    body = body.replace(was.encode(), now.encode()) if was else body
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
        r = self.e.run("--json", "build", self.dir, "--name", self.name, *args, timeout=900)
        snapshot, self.said = json.loads(r.stdout), r.stderr
        took = round(time.monotonic() - began, 1)
        # The one before stays, for a change that is undone. More would fill the disk, and the memory.
        self.built = [s for s in self.built if s != snapshot["id"]] + [snapshot["id"]]
        for old in self.built[:-self.keeps]:
            self.e.run("snapshots", "rm", old)
        self.built = self.built[-self.keeps:]
        how = self.how = snapshot["layering"]
        print(f"{self.name}: {took:6.1f} s  {', '.join(how.get('late', [])) if how['used'] else how['reason']}", flush=True)
        return how, took

    def layered(self, *late, args=()):
        """A build that loads these."""
        how, took = self.build(*args)
        ok(how["used"] and sorted(how["late"]) == sorted(late), f"not {late} loaded late", how)
        ok(how["base"] in (b["id"] for b in self.bases()), "its base isn't there", how)
        if sys.platform != "darwin":  # no Mac's VM tells
            never = self.stats().get("never_loaded_bytes", 0) >> 20
            print(f"{self.name}: {never} MiB as they were in the base, never loaded", flush=True)
        return took

    def whole(self, reason, *args):
        how, took = self.build(*args)
        ok(not how["used"] and how["reason"] == reason, f"not whole for {reason}", how)
        return took

    def stats(self):
        """Those of the last build."""
        return self.e.json("snapshots", "inspect", self.built[-1])["stats"]

    def bases(self):
        """Those of this server."""
        return [b for b in self.e.json("snapshots", "ls", "--bases") if "base" in b and b["id"] not in self.others]

    def await_base(self, *without):
        """Until there is a new base without these, as the last build says, unless there was no room just then."""
        began, want, said = time.monotonic(), sorted(without), sorted(self.how.get("next_late", []))
        ok(said in (want, []), f"it says that another base comes than one without {want}", self.how)
        self.told += bool(said)
        if not said:
            print(f"{self.name}: it doesn't say which base comes: there was no room for it", flush=True)
        is_it = lambda b: b["id"] not in self.awaited and sorted(b["base"]["without"]) == want
        # As any build, but behind everything else that the host does.
        until(lambda: any(map(is_it, self.bases())), f"a base without {want}", 600, every=1)
        self.awaited.update(b["id"] for b in self.bases())
        took = round(time.monotonic() - began, 1)
        print(f"{self.name}: {took:6.1f} s  for a base without {', '.join(want)}", flush=True)
        return took

    def await_refusal(self, why):
        """Until Propel remembers `why` no such base came to be."""
        records = os.path.join(self.e.home or "/var/lib/propel", "layers", "sha256-*.json")

        def is_said():
            for path in glob.glob(records):
                with open(path) as f:
                    if os.path.getmtime(path) > self.began and why in f.read():
                        return True

        until(is_said, f"remembered: {why}", 600, every=1)

    def runs(self):
        """A server of the last build has the recipe's plugins, as they are now, and no more."""
        name = self.name
        self.e.spawn(name, name)
        # First, as it says what had come by the snapshot.
        if self.has("Later"):
            self.e.run("exec", name, "later", "--expect", "ticked true, waited true")
        listed = self.e.run("exec", name, "plugins").stdout
        for plugin in (
            *("First", "Second", "Mine", "Leans", "Whispers", "Quits", "Later", "Takes", "Starts", "Both", "Works"),
            *("Lends", "Borrows", "Begs", "Grafts", "Rids"),
        ):
            ok((plugin in listed) == self.has(plugin), f"plugins, about {plugin}", listed)
        for plugin, command, says in (
            ("Mine", "mine", f"version {self.version}, {self.greeting}"),
            # At a start the names of their jars decide which of the two has the command.
            ("Second", "second is there", "second is there" + ("|not Second's second" if self.has("Takes") else "")),
            ("Leans", "leans", "leans on Mine"),
            ("Whispers", "whispers", "heard Mine"),
        ):
            if self.has(plugin):
                self.e.run("exec", name, command, "--expect", says)
        self.e.run("reset", name)
        self.e.run("kill", name)

    def clear(self):
        """Removes all of it. Propel keeps no more than two bases, whosever they are."""
        bases = lambda: [s for s in self.e.json("snapshots", "ls", "--bases") if "base" in s]
        until(lambda: len(bases()) <= 2, "no more than two bases are left", 120, every=1)
        for snapshot in self.built:
            self.e.run("snapshots", "rm", snapshot)
        for base in self.bases():
            self.e.run("snapshots", "rm", base["id"], code=None)  # Propel may be about to do the same


def listed(p, after=0):
    """What is registered in a server of the last snapshot, so many seconds after it is there, as the fixture Lists
    has it: by kind and name, all that is said of it. Two are of the kind `order`: the plugins as they came up, and
    those whose handlers an event has, by priority, in the order in which they run."""
    e, name = p.e, p.name
    e.spawn(name, name)
    time.sleep(after)
    e.run("exec", name, "lists lists.txt", "--expect", "listed", "--timeout", "60s")
    text = gzip.decompress(base64.b64decode(e.shell(name, "gzip -c lists.txt | base64 -w0"))).decode()
    e.run("kill", name)
    return parsed(text)


def parsed(text):
    all = {}
    for line in text.splitlines():
        kind, what, *said = line.split("\t")
        if kind == "event" and what == GONE_AT_ONCE[0] and said[2].startswith(GONE_AT_ONCE[1]):
            continue
        all.setdefault((kind, what), []).append(" ".join(said))
        if kind == "plugin":
            all.setdefault(("order", "of the plugins"), []).append(what)
        if kind == "event":
            plugins = all.setdefault(("order", f"{what} {said[0].split()[0]}"), [])
            plugins += [] if said[1] in plugins else [said[1]]
    return {what: sorted(said) if what[0] == "event" else said for what, said in all.items()}


def whole_twice(p):
    """What is registered in two servers that started with all of the last build's plugins, each from an image of its
    own."""
    both, first = [], p.built[-1]
    for _ in range(2):
        if both:
            # The build after this one makes both anew.
            images = p.e.json("snapshots", "inspect", p.built[-1])["artifacts"]["images"]
            image = next(i["path"] for i in images if i["role"] == "server")
            p.e.run("snapshots", "rm", p.built.pop())
            os.remove(image)
        p.whole("disabled", "--no-layers", "--force")
        ok(p.built[-1] != first, "nothing was built")
        both.append(listed(p))
    return both


def is_right(kind, one, two, layered):
    """Whether a layered server has what two that started both have, and nothing that neither has. Of a file that is
    another one after each start: whether it is there."""
    if one and two and not layered:
        return False
    a, b, c = map(Counter, (one, two, layered))
    return kind == "file" and one != two or a & b <= c <= a | b


def comes_late(what, start, layered, late):
    """Whether the plugins in `layered` have the order that they have in `start`, but for the `late` ones, which are
    behind all others. A late one that names some of the others may have them come up in another order at a start: that
    may differ, but not whose handlers run first."""
    before = [p for p in start if p not in late]
    after = [p for p in layered if p in late]
    has_moved = what == "of the plugins" and sorted(layered[: len(before)]) == sorted(before)
    return layered == before + after or has_moved and layered[len(before) :] == after


def compare(name, layered, whole, late):
    """What `whole`, two servers that were built so, agree on the layered one has to have too (`is_right`). One thing
    is otherwise (docs/recipe.md): the `late` plugins came up after all others, and so their handlers of an event run
    after those of the others with the same priority (`comes_late`). All that differs is printed.

    This doesn't look at all that a server has: not at the help, a command's aliases and permission, the tree of
    commands that a player gets, Minecraft's own recipes, worlds and their rules, files elsewhere than in plugins/,
    and what a plugin keeps to itself."""
    one, two = whole
    varies, order, wrong, counts = [], [], [], {}
    for key in sorted({*one, *two, *layered}):
        kind, what = key
        counts[kind] = counts.get(kind, 0) + 1
        a, b, c = (one.get(key, []), two.get(key, []), layered.get(key, []))
        if a == b == c:
            continue
        why = next((why for path, why in VARIES.items() if kind == "file" and re.fullmatch(path, what)), None)
        said = f"{kind} {what}: {', '.join(a)} | {', '.join(b)} | {', '.join(c)}"
        if kind == "order":
            (order if a == b and comes_late(what, a, c, late) else wrong).append(said)
        elif is_right(kind, a, b, c) or why and (c or not (a and b)):
            varies.append(f"{kind} {what} ({why})" if why else said)
        else:
            wrong.append(said)
    print(f"{name}: compared {counts}", flush=True)
    for title, all in (
        ("may be another in each server", varies),
        ("in another order, after a start | another | layered", order),
        ("wrong, after a start | another | layered", wrong),
    ):
        print(f"{name}: {len(all)} {title}", *all, sep="\n    ", flush=True)
    handlers = sum(not said.startswith("order of the plugins:") for said in order)
    ok(not wrong, "a layered server isn't what a start gives, or two starts give another order", wrong[:20])
    return {"compared": sum(counts.values()), "vary": len(varies), "order": len(order), "handlers": handlers}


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
    """Four that many servers have, and somebody's own; the times. EssentialsX and WorldEdit share nine commands,
    which a start gives to the same ones as a late load of the first does."""
    p, took = Project(e, scratch, jars, "layers-real-it", "nat"), {"layered": []}
    alone, (old, new) = p.recipe, ESSENTIALS
    p.put("Lists")
    # Mine names all others, so it comes after them at a start too.
    after_all = {"was": "[LuckPerms]", "now": "[LuckPerms, WorldEdit, ViaVersion, Essentials, Lists]"}

    def change(own, essentials):
        p.put("Mine", own, **after_all)
        versions = {**{name: which for name, (which, *_) in REAL.items()}, "essentialsx": ESSENTIALS[essentials]}
        p.recipe = alone + "".join(MODRINTH % one for one in versions.items())
        p.config(None)

    def works(own, essentials):
        e.spawn(p.name, p.name)
        for command, says in (*(says for _, *says in REAL.values()), ("essentials version", essentials)):
            e.run("exec", p.name, command, "--expect", says)
        e.run("exec", p.name, "mine", "--expect", f"version {own}, ")
        e.run("kill", p.name)

    # Their own alone, as most of the time.
    change(1, old)
    p.whole("first_build")
    change(2, old)
    took["whole"] = p.whole("no_base")
    took["base"] = p.await_base("Mine")
    change(3, old)
    took["layered"].append(p.layered("Mine"))
    works(3, old)
    own_alone, whole = listed(p), whole_twice(p)
    took["same"] = [compare(p.name, own_alone, whole, ["Mine"])]
    ok(took["same"][0]["handlers"] == 0, "a plugin that names all others doesn't come after them at a start")
    # And one of the others.
    first = p.bases()
    change(4, new)
    p.whole("no_base")
    works(4, new)
    p.await_base("Essentials", "Mine")
    # The last one is what was built whole before. The first base has that version of Essentials, so a build would
    # take it, and load less.
    for base in first:
        e.run("snapshots", "rm", base["id"])
    for own, essentials in ((5, new), (3, old)):
        change(own, essentials)
        took["layered"].append(p.layered("Essentials", "Mine"))
        works(own, essentials)
    # EssentialsX writes down who was there every 5 s. It has run for 3 s before the snapshot.
    took["same"].append(compare(p.name, listed(p, after=8), whole, ["Essentials", "Mine"]))
    p.clear()
    return took


def layers(e, scratch, jars):
    """One server, over and over; the times."""
    p, took = Project(e, scratch, jars), {}
    for name in ("First", "Second", "Leans", "Mine", "Lists"):
        p.put(name)
    p.whole("first_build")

    # The plugin that changes. The second build has no base yet, the next ones have. Nobody says that Leans
    # needs it: its code asks for it.
    p.put("Mine", "2")
    took["whole"] = p.whole("no_base")
    p.runs()
    took["base"] = p.await_base("Leans", "Mine")
    ok(all("base" not in s for s in e.json("snapshots", "ls")), "a base is listed")
    p.put("Mine", "3")
    p.layered("Leans", "Mine")
    p.runs()
    p.remove("Leans")
    took["layered"] = []
    for version in (5, 6, 7):
        p.put("Mine", version)
        took["layered"].append(p.layered("Mine"))
        p.runs()
    # One that looks for a line in the log, which isn't there.
    p.put("Mine", "8")
    p.layered("Mine", args=("--fail-on-log", "version 8 is broken"))
    # Its config alone, and that undone: the name means the snapshot before again.
    for greeting in ("hello", None, "good morning"):
        p.config(greeting)
        secs = p.layered("Mine")
        p.runs()
        if greeting:
            took["layered"].append(secs)
    world(p)
    took["same"] = compare(p.name, listed(p), whole_twice(p), ["Mine"])

    # One more that changes, and who needs it. A build doesn't wait for the base that is being made.
    p.put("Second", "2")
    p.whole("no_base")
    time.sleep(6)
    p.put("Second", "3")
    took["past_a_base"] = p.whole("no_base")
    ok("a base is being made" not in p.said, "a build waited for a base", p.said)
    p.await_base("Mine", "Second")
    p.put("Second", "4")
    p.layered("Mine", "Second")
    p.runs()

    # Gone, and back.
    p.config(None)
    p.remove("Mine")
    p.layered("Second")
    p.runs()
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
    p.await_base("Mine", "Second")  # Second changed lately too

    # One that ends the server, however it is started: both say so, with its code, and nothing is built.
    p.put("Halts")
    said = e.run("build", p.dir, "--name", p.name, code=9, timeout=900).stderr
    for when in ("as it loaded them", "before it was ready"):
        ok(f"the server exited with 7 {when}" in said, "a server's end isn't told", when, said[-3000:])
    p.remove("Halts")

    p.put("Mine", "11")
    p.whole("disabled", "--no-layers")
    p.runs()
    p.clear()
    return took


def odd(e, scratch, jars):
    """Plugins that a running server may not do right by."""
    p = Project(e, scratch, jars, "layers-odd-it")
    changing = ("Later", "Mine", "Whispers")

    def change(version):
        """One that somebody works on, and one that isn't done when it is enabled."""
        for name in ("Mine", "Later"):
            p.put(name, version)

    change("1")
    for name in ("First", "Second", "Whispers", "Quits", "Rids"):
        p.put(name)
    p.whole("first_build")
    # Only a start shows whether Quits is still off beside what changed, so there is no base while it is here.
    change("2")
    p.whole("plugin_off")
    ok("Quits was off" in p.said, "nobody hears which one it is", p.said)
    p.runs()
    p.remove("Quits")
    # Nothing says that Whispers needs Mine. The first base shows it, as Whispers is off there and wasn't after
    # a start.
    change("3")
    p.whole("no_base")
    p.await_refusal("Whispers was off in a server without")
    ok(not p.bases(), "a base where a plugin is off that runs after a start", p.bases())
    change("4")
    p.whole("no_base")
    p.await_base(*changing)
    change("5")
    p.layered(*changing)
    p.runs()

    # A new one, with a command that First has too. Only a start shows whose it is, and that has been First's:
    # a late Takes would get it.
    p.put("Takes")
    p.whole("needs_start")
    ok("only a start shows which of First and Takes gets the command /brig" in p.said, "why it was whole", p.said)
    p.runs()
    # Another way to the same command, which may come to another end at a start.
    alias = {"was": "brig: {", "now": "brag: {aliases: [brig], "}
    p.put("Takes", "2", **alias)
    p.whole("needs_start")
    ok("only a start shows which of First and Takes gets the command /brig" in p.said, "why it was whole", p.said)
    p.runs()
    p.put("Takes", "3", **alias)
    p.whole("needs_start")
    ok("a start gives the command /brig of First and Takes to First" in p.said, "why it was whole", p.said)
    p.runs()
    p.await_base(*changing)
    # One that only works in a server that starts. A new version of it may do better, and is tried once more.
    # After that it is in the base, whatever its version. What hasn't changed for five builds would be too.
    for version in "12":
        p.put("Starts", version)
        change(f"5.{version}")
        p.whole("load_failed")
        p.await_base(*changing)
    p.runs()
    p.put("Starts", "3")
    p.whole("failed_before")
    p.runs()
    p.remove("Starts")
    change("6")
    p.layered(*changing)
    p.runs()

    # One that has work aside when all others are done, for so many seconds: it is waited for, if not for as long as it
    # likes, and that version not once more. But the next one is, and its work is in the snapshot.
    waited, at_work = [], "Works had work running when the snapshot was made"
    unwaited = f"{at_work}. Nobody waited for Works, whose work had no end the last time"
    for secs, others, problems in (("5", "6", []), ("30", "6", [at_work]), ("30", "6.01", [unwaited]), ("7", "6.01", [])):
        change(others)
        p.put("Works", secs)
        p.layered(*changing, "Works")
        waited.append(p.stats()["settle_ms"])
        ok(p.how.get("problems", []) == problems, "what may be otherwise", p.how)
        ok(p.how.get("unwaited", []) == (["Works"] if unwaited in problems else []), "who wasn't waited for", p.how)
        e.spawn(p.name, p.name)
        e.run("exec", p.name, "works", "--expect", "at work" if problems else "done")
        e.run("kill", p.name)
    ok(waited[2] < waited[1] / 2, "work without an end was waited for once more", waited)
    # Rids, which is in the base, takes a command of its and one of Drops' away in the first tick, and that was before
    # they came. Only a start shows it: of /rob, nothing is left there but what the plugin.yml says.
    rid = {"was": "works: {", "now": "rid: {description: soon gone}\n  works: {"}
    rob = {"was": 'api-version: "1.21"', "now": 'api-version: "1.21"\ncommands: {rob: {description: soon gone}}'}
    change("6.1")
    p.put("Works", "1", **rid)
    p.put("Drops", "1", **rob)
    p.whole("disabled", "--no-layers")
    p.runs()
    # The start that follows says so again. So no other version of it is tried, and it is in the next base.
    for name, command, late in (("Works", "rid", (*changing, "Drops")), ("Drops", "rob", changing)):
        p.put(name, "2", **(rid if name == "Works" else rob))
        p.whole("needs_start")
        ok(f"a start gives the command /{command} of {name} to nobody" in p.said, "why it was whole", p.said)
        p.runs()
        p.await_base(*late)
    change("6.2")
    p.layered(*changing)
    p.runs()

    # One that puts its command where only Minecraft looks: alone it does no harm.
    p.put("Grafts")
    p.layered(*changing, "Grafts")
    p.runs()
    p.remove("Grafts")
    # Two that have a command of the class that a third one lends them, so it isn't the class that says whose it is.
    for name in ("Lends", "Borrows", "Begs"):
        p.put(name)
    p.whole("needs_start")
    ok("only a start shows which of Begs and Borrows gets the command /lent" in p.said, "why it was whole", p.said)
    has_it = lent(p)
    change("7")
    how, _ = p.build()
    if how["used"]:
        ok(lent(p) == has_it, f"a start gave /lent to {has_it}, and not to", lent(p))
    else:
        ok(f"a start gives the command /lent of Begs and Borrows to {has_it}" in p.said, "why it was whole", p.said)
    p.remove("Begs")
    # With the first one again: the other one takes the place of its command, or gets something added to its own.
    p.put("Grafts")
    p.whole("needs_start")
    either = "Borrows took the command /lent from Grafts|nothing tells whose the command /lent is, which Borrows registered"
    ok(re.search(either, p.said), "why it was whole", p.said)
    # That was between the two. At once, as the next base would have the one that is held back.
    p.remove("Grafts")
    change("8")
    p.layered(*changing, "Lends", "Borrows")
    p.runs()
    for name in ("Borrows", "Lends"):
        p.remove(name)

    # A Paper plugin, whatever it has besides.
    p.put("Both")
    p.whole("needs_start")
    p.runs()
    ok(p.told, "no build said which base comes next")
    p.clear()


def among(e, scratch, jars):
    """Two in the base have one command, and the late plugin names one of them: a start enables that one earlier for it."""
    p = Project(e, scratch, jars, "layers-among-it")
    rob = {"was": 'api-version: "1.21"', "now": 'api-version: "1.21"\ncommands: {rob: {description: one that two have}}'}
    names_it = {"was": "[LuckPerms]", "now": "[Works]"}
    p.put("Lists")
    p.put("Drops", **rob)
    p.put("Works", was="works: {", now="rob: {description: one that two have}\n  works: {")
    p.put("Mine", "1", **names_it)
    p.whole("first_build")
    p.put("Mine", "2", **names_it)
    p.whole("no_base")
    has_it = listed(p)["command", "rob"]
    ok(has_it == ["Works rob"], "the plugin that Mine names doesn't come first, so this shows nothing", has_it)
    p.await_base("Mine")
    p.put("Mine", "3", **names_it)
    p.whole("needs_start")
    why = "a start gives the command /rob of Drops and Works to Works, and one without Mine to Drops"
    ok(why in p.said, "why it was whole", p.said)
    ok(listed(p)["command", "rob"] == has_it, f"/rob isn't {has_it} any more")
    p.put("Mine", "4", **names_it)
    p.whole("failed_before")
    p.clear()


def lent(p):
    """Whose /lent is in the last snapshot."""
    p.e.spawn(p.name, p.name)
    said = p.e.run("exec", p.name, "lent", "--expect", "lent to me").stdout
    p.e.run("kill", p.name)
    return re.search(r"\[(\w+)\] lent to me", said)[1]


def two(e, scratch, jars):
    """Two recipes of one server, built in turn, as of two branches: neither takes the other's base away. The
    command that runs before their snapshots is the changed plugin's own: a base is from before it. The second one
    reloads Minecraft's data first."""
    a = Project(e, scratch, jars, "layers-two-a-it", keeps=1, more=WARMUP)
    b = Project(e, scratch, jars, "layers-two-b-it", like=a, keeps=1, more=RELOAD)
    for p, more in ((a, "Second"), (b, "Later")):
        for name in ("First", "Mine", more):
            p.put(name)
    a.whole("first_build")
    b.put("Mine", "2")
    b.whole("no_base")
    b.await_base("Later", "Mine")
    for version in range(3, 9):
        p = (a, b)[version % 2]
        p.put("Mine", version)
        how, _ = p.build()
        ok(how["used"] and "Mine" in how["late"], "whole, with another recipe built in between", how)
        p.e.spawn(p.name, p.name)
        ran = p.e.shell(p.name, "grep -o '\\[Mine\\] version [0-9]*' /srv/server/logs/latest.log")
        ok(ran == f"[Mine] version {version}", "the warmup command didn't run once, in this version", ran)
        p.e.run("kill", p.name)
        p.runs()
    a.clear()
    b.clear()


def small(e, scratch, jars):
    """A server of 1 GiB, which has little to spare. What is loaded into it leaves it as much as a start does. One that
    takes all of its heap then is nobody's fault: the build goes on whole, and no other is made of such a base."""
    p, took = Project(e, scratch, jars, "layers-small-it", more=SMALL), {}

    def left():
        """MiB, in a server of the last snapshot."""
        e.spawn(p.name, p.name)
        free = e.shell(p.name, "awk '/^MemAvailable:/ { print int($2 / 1024) }' /proc/meminfo")
        e.run("kill", p.name)
        return int(free)

    for name in ("First", "Second", "Mine"):
        p.put(name)
    p.whole("first_build")
    p.put("Mine", "2")
    took["whole"], took["whole_mib_left"] = p.whole("no_base"), left()
    p.await_base("Mine")
    p.put("Mine", "3")
    took["layered"], took["layered_mib_left"] = p.layered("Mine"), left()
    ok(took["layered_mib_left"] >= 60, "little is left", took)
    p.runs()

    p.put("Fills")
    p.whole("short_of_memory")
    says = "a running server has too little memory for Fills, Mine: "
    ok(says in p.said and "`memory_mib` under [vm]" in p.said, "it isn't said", p.said)
    ok(p.how.get("lacked_memory"), "it isn't there for programs", p.how)
    p.runs()
    p.put("Mine", "4")
    p.whole("base_not_made")
    p.clear()
    return took


def tiers(e, snapshot):
    return e.json("snapshots", "inspect", snapshot)["artifacts"]["mem"]["tiers"]


def one_layered(e, scratch, jars):
    """A project whose last build is layered. It has checked that nothing of a base is in RAM. Only its last snapshot
    stays: a base is made where there is plenty of memory, and beside two of them there may not be for minutes."""
    p = Project(e, scratch, jars, "layers-shared-it", keeps=1)
    for name in ("First", "Second", "Mine"):
        p.put(name)
    p.whole("first_build")
    p.put("Mine", "2")
    p.whole("no_base")
    p.await_base("Mine")
    for base in p.bases():
        ok(not tiers(e, base["id"]).get("hot"), "a base takes RAM", base)
    p.put("Mine", "3")
    p.layered("Mine")
    hot = tiers(e, p.built[-1])["hot"]["path"]
    ok(hot.startswith("/run/propel/shm/hot/"), "its hot file is elsewhere", hot)
    return p


def shared(e, scratch, jars):
    """Two servers at once of one layered snapshot, on one file in RAM (`file-4k`); its id."""
    p = one_layered(e, scratch, jars)
    names = [p.name, f"{p.name}-2"]
    has_it = lambda name: e.run("exec", name, "mine", "--expect", "version 3, ", "--timeout", "60s")
    for name in names:
        server = e.spawn(p.name, name, "--timeout", "180s")
        ok(server["memory_backing"] == "file-4k", "its memory isn't shared", server)
    for name in names:
        has_it(name)
    e.run("reset", names[1], "--timeout", "180s")
    for name in names:
        has_it(name)
    for name in names:
        e.run("kill", name)
    p.clear()
    return p.built[-1]


def pieces(e, scratch, jars):
    """A server of a layered snapshot, both in 4 KiB pages as there are no others. The ids of the snapshots to remove."""
    p = one_layered(e, scratch, jars)
    server = e.spawn(p.name, p.name, "--timeout", "180s")
    ok(server["memory_backing"] == "uffd-4k", "it isn't in small pages", server)
    e.run("exec", p.name, "mine", "--expect", "version 3, ", "--timeout", "60s")
    return p.built + [base["id"] for base in p.bases()]


def use(server):
    """All of it is done on this server from now on, with the newest releases of what comes from Modrinth."""
    global SERVER
    for name, (_, command, says) in REAL.items():
        version, number = plugin_releases(name, server)[0]
        REAL[name] = (version, command, f"ViaVersion {number}" if name == "viaversion" else says)
    last, before, *_ = plugin_releases("essentialsx", server)
    ESSENTIALS.clear()
    ESSENTIALS.update({number: version for version, number in (before, last)})
    SERVER = SERVER.replace(PINNED, server)  # last, so it is still the pinned one if Modrinth didn't answer


# By name, in the order in which they are run.
PARTS = {part.__name__: part for part in (layers, odd, among, two, small, real)}


def every(e, scratch, jars, parts=PARTS):
    """Those of the `parts` that measure something, with what they did."""
    return {name: took for name in parts if (took := PARTS[name](e, scratch, jars))}


def main():
    e = Engine(os.path.realpath(sys.argv[1]))
    args = sys.argv[4:]
    if args and "@" in args[0]:
        use(args.pop(0))
    if args == ["shared"]:
        print(json.dumps({"it": "layers", "snapshot": shared(e, sys.argv[2], sys.argv[3])}))
    elif args == ["pieces"]:
        print(json.dumps({"it": "layers", "snapshots": pieces(e, sys.argv[2], sys.argv[3])}))
    else:
        parts = args or PARTS
        print(json.dumps({"it": "layers", "build_s": every(e, sys.argv[2], sys.argv[3], parts)}))


if __name__ == "__main__":
    main()
