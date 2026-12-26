#!/usr/bin/env python3
"""The newest version of each server, once a week (newest.yml): what no other test sees, as all of them pin
theirs.

  python3 tests/it/newest.py versions [SERVER …]
  sudo env JAVA_HOME=… python3 tests/it/newest.py test ENGINE DIR PLUGINS SERVER [CHECK …]
  python3 tests/it/newest.py table VERSIONS DIR

`versions` asks where each server comes from for its newest version with a release, and prints them as JSON.
A SERVER is `paper`, or one of a recipe (`paper@26.4.1#90`), which is taken as it is. If Paper has a newer
version without a release, that is there too, as `paper-pre`.

`test` runs CHECKs, or all that are for this server, one after the other on a Linux host with a daemon of the
system's. Which build it is of a version the engine says. PLUGINS is what tests/fixtures/late/build.sh made. JAVA_HOME runs
Minecraft's own program that lists its packets, for the client of the tests. What came of it is in DIR/newest.json
after each check; a check that failed doesn't stop the next one, unless there is no server without it.

`table` puts the newest.json files under DIR into one table, in Markdown.
"""

import glob
import hashlib
import json
import os
import re
import subprocess
import sys
import time
import tomllib
import traceback
import urllib.request

import late
import layers
from engine import HERE, Engine, Failed, Player, fetch, game, kept, mark, ok, until

FILL = "https://fill.papermc.io/v3/projects"
PURPUR = "https://api.purpurmc.org/v2/purpur"
FABRIC = "https://meta.fabricmc.net/v2/versions"
MOJANG = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json"
SOFTWARE = ("paper", "purpur", "folia", "fabric", "velocity")
NAME = "newest"

# ---- which ones ----


def fill(project):
    """The newest version with a release, and before it one that is newer and has none yet, if there is one: each
    with its newest build and that one's channel."""
    release = {"STABLE", "RECOMMENDED"} if project == "velocity" else {"STABLE"}  # docs/recipe.md
    newer = None
    for version in (v for group in fetch(f"{FILL}/{project}")["versions"].values() for v in group):
        builds = sorted(fetch(f"{FILL}/{project}/versions/{version}/builds"), key=lambda b: b["id"], reverse=True)
        for b in builds:
            if b["channel"] in release:
                return newer, (version, b["id"], b["channel"])
        if builds and not newer:
            newer = (version, builds[0]["id"], builds[0]["channel"])
    raise Failed(f"no release of {project}")


def newest(software):
    """What to test of it: a line of the table each."""
    if software == "fabric":
        version, loader, installer = (
            next(v["version"] for v in fetch(f"{FABRIC}/{what}") if v["stable"]) for what in ("game", "loader", "installer")
        )
        return [{"name": software, "server": f"fabric@{version}", "build": f"loader {loader}, installer {installer}"}]
    if software == "purpur":
        version = fetch(PURPUR)["metadata"]["current"]
        return [{"name": software, "server": f"purpur@{version}", "build": fetch(f"{PURPUR}/{version}/latest")["build"]}]
    newer, (version, build, channel) = fill(software)
    found = [{"name": software, "server": f"{software}@{version}", "build": f"{build} {channel}"}]
    if newer and software == "paper":
        version, build, channel = newer
        # Without its number the engine takes none but a release.
        found.append({"name": "paper-pre", "server": f"paper@{version}#{build}", "build": f"{build} {channel}", "told_only": True})
    return found


def versions(asked):
    found = []
    for server in asked or SOFTWARE:
        ok(re.fullmatch(rf"({'|'.join(SOFTWARE)})(@[\w.+-]+(#\d+)?)?", server, re.ASCII), "no server to test", server)
        # Its name is also that of its files on GitHub, which may have no such signs.
        name = re.sub(r"[@#+]", "-", server)
        found += [{"name": name, "server": server, "build": "as asked for"}] if "@" in server else newest(server)
    return [{"told_only": False, **one} for one in found]


# ---- the checks ----


class Test:
    def __init__(self, exe, scratch, jars, server):
        self.e, self.scratch, self.jars, self.server = Engine(exe), os.path.realpath(scratch), jars, server
        self.software = server.split("@")[0]
        self.snapshot = self.packets = None  # what it builds, and the file with the ids of the server's packets

    def build(self):
        """The least that a recipe can say. The version and build are those that the engine took."""
        recipe = f'[server]\ntype = "{self.server}"\n' + ("" if self.software == "velocity" else "eula = true\n")
        self.dir = os.path.join(self.scratch, NAME)
        os.makedirs(self.dir, exist_ok=True)
        with open(os.path.join(self.dir, "propel.toml"), "w") as f:
            f.write(recipe)
        r = self.e.run("--json", "build", self.dir, "--name", NAME, code=None, timeout=900)
        print(r.stderr, flush=True)
        ok(not r.returncode, (r.stderr.splitlines() or ["it says nothing"])[-1])
        with open(os.path.join(self.dir, "propel.lock"), "rb") as f:
            of = tomllib.load(f)["server"]
        self.took = {k: of[k] for k in ("version", "build", "loader", "installer") if of.get(k)}
        self.snapshot = json.loads(r.stdout)

    def visited(self):
        """The build had its test player in the server. It goes on without, and says so."""
        without = self.snapshot.get("warmup_join", {})
        ok("problem" not in without, "built without its warmup join:", without.get("detail") or without.get("problem"))
        ok("warmup_join_ms" in self.snapshot["stats"], "nothing says that a player was there", self.snapshot["stats"])

    def cached(self):
        again = self.e.json("build", self.dir, "--name", NAME, timeout=900)
        ok(again["cached"] and again["id"] == self.snapshot["id"], "built once more", again["id"])

    def start(self):
        i = self.e.spawn(NAME, "one")
        ok(i["state"] == "ready", "not ready", i)
        self.e.run("ping", "one")

    def command(self):
        self.e.spawn(NAME, "one")
        line, answer = ("velocity info", "Velocity") if self.software == "velocity" else ("say it works", "it works")
        self.e.run("exec", "one", line, "--expect", answer)

    def player(self, addr, name, *args):
        return Player(addr, name, "--packets", self.packets, *args)

    def join(self):
        i = self.e.spawn(NAME, "one")
        self.packets = packets(self.took["version"], self.scratch)
        ada = self.player(game(i), "Ada", "--no-transfer")
        ada.event("play", 1)
        until(lambda: "Ada joined the game" in self.e.run("logs", "one").stdout, "the server says that Ada joined")
        ada.leave()

    def reset(self):
        """What a server wrote is gone, and its player comes along, where the client can join."""
        i, bea = self.e.spawn(NAME, "one"), None
        if self.packets:
            # As a client that came by a DNS record: it is to come back to the address without that.
            bea = self.player(game(i), "Bea", "--properties", "_o=play.example.com:25565")
            bea.event("play", 1)
        self.e.shell("one", "touch /srv/server/of-before")
        now = self.e.one("reset", "one")
        ok(now["state"] == "ready" and game(now) == game(i), "not the same address, ready", now)
        self.e.shell("one", "! test -e /srv/server/of-before")
        if bea:
            ok(now.get("transferred") == 1, "the player wasn't handed over", now)
            bea.event("play", 2)
            bea.leave()

    def sleep(self):
        """A world sleeps, and wakes from its memory, also for a player."""
        self.e.spawn(NAME, "one", "--volume", NAME, "--timeout", "120s")
        mark(self.e, "one")
        self.e.run("hibernate", "one")
        ok(self.e.get("one")["state"] == "asleep", "not asleep", self.e.get("one"))
        i = self.e.one("wake", "one")
        ok(i["timings_ms"].get("step") is not None, "booted, not woken", i["timings_ms"])
        kept(self.e, "one")
        if self.packets:
            # Asleep it still answers pings, and a player who joins wakes it.
            self.e.run("hibernate", "one")
            pong = self.player(game(i), "Ping", "--ping", "1").event("pings")
            ok(pong["status"]["players"]["online"] == 0, "not the status of one that sleeps", pong)
            ok(self.e.get("one")["state"] == "asleep", "a ping woke it")
            cleo = self.player(game(i), "Cleo", "--no-transfer")
            cleo.event("play", 1)
            kept(self.e, "one")
            cleo.leave()

    def proxy(self):
        """A player goes through it to a Paper server, which is pinned. The rest of IT-22d too."""
        env = {**os.environ, "PROPEL": self.e.exe, "IT": os.path.join(self.scratch, "it22"), "V22_VELOCITY": self.server}
        r = subprocess.run([os.path.join(HERE, "run.sh"), "it22net"], env=env, stderr=subprocess.PIPE, text=True)
        print(r.stderr, flush=True)
        why = [l for l in r.stderr.splitlines() if re.search(r'FAIL: |"event": "(error|kicked)"', l)]
        ok(not r.returncode, " ".join(why[-3:]) or "it22net failed")

    def late(self):
        late.late(self.e, self.exactly(), os.path.join(self.scratch, "late"), self.jars)

    def layers(self, part):
        """A build that doesn't load what it should into a server that runs fails here, with its reason."""
        if layers.PINNED in layers.SERVER:
            layers.use(self.exactly())
        layers.PARTS[part](self.e, os.path.join(self.scratch, "layers"), self.jars)

    def exactly(self):
        """The build that was tested so far, also if there is a newer one by now."""
        return f"{self.software}@{self.took['version']}#{self.took['build']}"

    def checks(self):
        """By name, all that are for this server."""
        proxy, paper = self.software == "velocity", self.software in ("paper", "purpur")
        return {
            "build": self.build,
            **({} if proxy else {"warmup join": self.visited}),
            "cached build": self.cached,
            "start and ping": self.start,
            "console command": self.command,
            **({"join through it": self.proxy} if proxy else {"join": self.join}),
            "reset": self.reset,
            **({"sleep and wake": self.sleep} if paper or self.software == "fabric" else {}),
            **({"late plugins": self.late} if paper else {}),
            **({f"layers: {part}": lambda part=part: self.layers(part) for part in layers.PARTS} if paper else {}),
        }

    def clear(self):
        """Nothing of a check is left for the next one. Without room for them, that one would fail as well."""
        self.e.run("kill", "--all", code=None)
        for v in self.e.json("volumes", "ls"):
            self.e.run("volumes", "rm", "--force", v["id"], code=None)
        for s in self.e.json("snapshots", "ls", "--bases"):
            if s["id"] != self.snapshot["id"]:
                self.e.run("snapshots", "rm", "--force", s["id"], code=None)

    def run(self, only):
        checks = self.checks()
        ok(not set(only) - set(checks), "no such check", only, list(checks))
        result = {"server": self.server, "checks": {}}
        for name in checks:
            if only and name not in (*only, "build"):
                continue
            began = time.monotonic()
            result["checks"][name] = "didn't end"  # if this is the last that anybody hears
            self.write(result)
            try:
                checks[name]()
                result["checks"][name] = None
            except Exception as x:  # noqa: BLE001 - each check's failure is told, and the next one runs
                result["checks"][name] = str(x) if isinstance(x, Failed) else f"{type(x).__name__}: {x}"
                print(result["checks"][name] if isinstance(x, Failed) else traceback.format_exc(), flush=True)
            if self.snapshot:
                result["took"] = self.took
            self.write(result)
            print(f"{'FAIL' if result['checks'][name] else 'ok':<5} {name:<16} {time.monotonic() - began:6.1f} s", flush=True)
            if not self.snapshot:
                break
            self.clear()
        return not any(result["checks"].values())

    def write(self, result):
        with open(os.path.join(self.scratch, "newest.json"), "w") as f:
            json.dump(result, f)


def packets(version, scratch):
    """The file in which this version of Minecraft lists the ids of its packets, by its own server."""
    url = next((v["url"] for v in fetch(MOJANG)["versions"] if v["id"] == version), None)
    ok(url, "Mojang has no such version", version)
    of, d = fetch(url)["downloads"]["server"], os.path.join(scratch, "packets")
    os.makedirs(d, exist_ok=True)
    with urllib.request.urlopen(of["url"], timeout=120) as r:
        jar = r.read()
    ok(hashlib.sha1(jar).hexdigest() == of["sha1"], "not the jar that Mojang names", of)
    with open(os.path.join(d, "server.jar"), "wb") as f:
        f.write(jar)
    java = os.path.join(os.environ["JAVA_HOME"], "bin/java")
    cmd = [java, "-DbundlerMainClass=net.minecraft.data.Main", "-jar", "server.jar", "--reports"]
    r = subprocess.run(cmd, cwd=d, capture_output=True, text=True, timeout=300)
    ok(not r.returncode, "Minecraft doesn't list its packets", r.stdout[-600:], r.stderr[-600:])
    return os.path.join(d, "generated/reports/packets.json")


# ---- what came of it ----


def brief(why):
    """What fits into a table: of an error of the engine's its message."""
    said = re.findall(r'"message": ?"((?:[^"\\]|\\.)*)"', why) or re.findall(r"error\[\w+\]: (.*?)(?:\\n|$)", why)
    text = " ".join((said[-1] if said else why).split()).replace("|", "\\|").replace("`", "'")
    return text if len(text) <= 400 else text[:400] + " …"


def table(all, results):
    """`all` that was to be tested, as `versions` has it, with what is in the directory `results` by its name."""
    rows = ["| Server | Version | Build | Passed | Failed |", "|---|---|---|---|---|"]
    failures = []
    for one in all:
        paths = glob.glob(os.path.join(results, f"newest-result-{one['name']}", "**/newest.json"), recursive=True)
        result = {"checks": {"all": "there is no result: its job ended before"}}
        if paths:
            with open(paths[0]) as f:
                result = json.load(f)
        took, failed = result.get("took", {}), {k: why for k, why in result["checks"].items() if why}
        passed = [k for k in result["checks"] if k not in failed]
        build = took.get("build") or ", ".join(f"{k} {took[k]}" for k in ("loader", "installer") if k in took) or one["build"]
        name = one["name"] + (" (for information)" if one["told_only"] else "")
        version = took.get("version") or one["server"].partition("@")[2]
        rows.append(f"| {name} | {version} | {build} | {', '.join(passed) or '-'} | {', '.join(failed) or '-'} |")
        failures += [f"- **{one['name']}, {k}:** {brief(why)}" for k, why in failed.items()]
    return "\n".join(["### The newest version of each server", "", *rows, *([""] if failures else []), *failures])


def main():
    command, *args = sys.argv[1:]
    if command == "versions":
        print(json.dumps(versions(args)))
    elif command == "test":
        os.makedirs(args[1], exist_ok=True)
        sys.exit(not Test(os.path.realpath(args[0]), *args[1:4]).run(args[4:]))
    elif command == "table":
        print(table(json.loads(args[0]), args[1]))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
