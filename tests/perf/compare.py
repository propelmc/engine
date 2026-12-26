#!/usr/bin/env python3
"""Two builds of the engine on one machine, in turn: does the second make anything slower or bigger?

  python3 tests/perf/compare.py BASE HEAD [--home DIR] [--rounds 4] [--only speed|memory]
                                [--minutes 1,20] [--recipes BASE.toml,HEAD.toml] [--report FILE.md] [--json FILE]

BASE and HEAD are two `propel-engine`s of `cargo xtask dist`: usually `main` and a change. Each gets a
home of its own below DIR (default: `/tmp/propel-perf`; its downloads are used again), builds the same
plain Paper server, and is measured in turns, each round in the other order, so that a machine that gets
slower or busier meanwhile does so for both.

  speed    building the snapshot, building one again whose plugin changed, starting a server, `reset`, a
           first player's join, 256 new chunks, ticks with 320 cows, and putting a server with a world of
           its own to sleep and waking it
  memory   what an idle server has of its own, and what its CPU does, so many `--minutes` after its
           start: a server each from three snapshots, as two builds of one recipe differ too

Each round gives one difference between the two, from the medians of what it measured. Something got
worse when the median of those is over its limit (`LIMITS`) and two rounds in three agree. Exit 3 then;
any other failure means that it couldn't be measured. Ticks are only judged after `TICK_ROUNDS` rounds.
A changed plugin has to be loaded into the base that Propel made (`build::layered`): when HEAD starts the
whole server for it instead, that is a failure too, with the reason that the build gives.
`mac.sh` builds both and runs this on a Mac; `perf.yml` does so on a Linux runner.

On Linux it runs each daemon as root, one at a time, as only one can own a host. An installed Propel must
not run meanwhile: this disables its units.

With `--recipes` the two servers differ too: the same engine twice, and a default to be changed written
out in one of them, tells what the change would do.
"""

import argparse
import io
import json
import os
import platform
import re
import signal
import statistics
import subprocess
import sys
import tempfile
import time
import zipfile

IT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "it")
MCJOIN = os.path.join(IT, "mcjoin.py")
sys.path.insert(0, IT)
import macusage  # noqa: E402

MAC = platform.system() == "Darwin"
SNAPSHOT = "perf"
CHANGED = "perf-changed"
WORSE = 3
LATE = 4  # what the engine exits with when something didn't come in time
CHUNKS_WITHIN = 180  # seconds
BASE_WITHIN = 300
RECIPE = """\
[server]
type = "paper@26.3#273"
eula = true
[server.properties]
level-seed = "propel"
online-mode = false
"""
# What the recipe of a server with a plugin has besides: it, and what makes it another server in each run, as an
# engine remembers how a server's last builds went.
PLUGIN_RECIPE = """
[[plugins]]
source = "path"
path = "Changes.jar"
[[files]]
src = "run.txt"
dest = "run.txt"
"""
PLUGIN_YML = """\
name: Changes
version: "{}"
main: perf.Changes
api-version: "1.21"
commands:
  changes: {{description: does nothing}}
"""

# Metric: (what the report calls it, unit, how much worse is too much: at least this, and this share).
# Above what pairs of the same build gave, on an M3 Pro (`change`: not measured there) and on GitHub's runners.
LIMITS = {
    "build": ("Build a snapshot (the server image is there)", "s", 1.5, 0.08),
    "change": ("Build it again after a plugin changed", "s", 0.5, 0.10),
    "start": ("Start a server", "ms", 20, 0.15),
    "reset": ("Reset a server", "ms", 25, 0.15),
    "join": ("First join of a server", "ms", 40, 0.30),
    "chunks": ("Generate 256 chunks", "s", 0.5, 0.15),
    "tick": ("A tick with 320 cows", "ms", 1.0, 0.15),
    "sleep": ("Put a server to sleep", "ms", 200, 0.20),
    "wake": ("Wake it", "ms", 60, 0.20),
    "memory": ("Own memory of an idle server after {} min", "MB", 40, 0.10),
    "cpu": ("CPU of an idle server after {} min, share of a core", "%", 2.0, 0.30),
}


# How fast a server ticks is mostly settled when its snapshot is built: of 12 built the same way, one had ticks of
# 5.4 ms and another of 7.1. Each round builds a new one, and fewer rounds than this say nothing.
TICK_ROUNDS = 3


def give_up(why):
    print(f"compare.py: {why}", file=sys.stderr)
    raise SystemExit(1)


def log(*words):
    print(time.strftime("%H:%M:%S"), *words, file=sys.stderr, flush=True)


def sudo(*argv):
    return list(argv) if os.geteuid() == 0 else ["sudo", "-n", *argv]


def plugin(version):
    """The jar of a plugin that has a command and does nothing: `public class Changes extends JavaPlugin {}`,
    put together here, as neither a Mac nor a runner has to have a JDK."""

    def utf8(text):
        return b"\x01" + len(text).to_bytes(2, "big") + text.encode()

    constants = [
        utf8("perf/Changes"), b"\x07\0\x01",  # 2: this class
        utf8("org/bukkit/plugin/java/JavaPlugin"), b"\x07\0\x03",  # 4: what it extends
        utf8("<init>"), utf8("()V"), b"\x0c\0\x05\0\x06", b"\x0a\0\x04\0\x07",  # 8: that one's constructor
        utf8("Code"),
    ]
    code = b"\0\x01\0\x01" + b"\0\0\0\x05" + b"\x2a\xb7\0\x08\xb1" + b"\0\0\0\0"  # aload_0, invokespecial 8, return
    constructor = b"\0\x01\0\x05\0\x06\0\x01" + b"\0\x09" + len(code).to_bytes(4, "big") + code
    body = b"".join([
        b"\xca\xfe\xba\xbe\0\0\0\x34", (len(constants) + 1).to_bytes(2, "big"), *constants,
        b"\0\x21\0\x02\0\x04", b"\0\0\0\0", b"\0\x01", constructor, b"\0\0",
    ])
    jar = io.BytesIO()
    with zipfile.ZipFile(jar, "w") as z:
        z.writestr("plugin.yml", PLUGIN_YML.format(version))
        z.writestr("perf/Changes.class", body)
    return jar.getvalue()


class Engine:
    """One of the two, with a home of its own and, on Linux, a daemon that runs only while it is measured."""

    def __init__(self, side, exe, home, recipe):
        self.side, self.exe, self.recipe = side, os.path.realpath(exe), recipe
        self.home = os.path.join(home, side)
        self.run_dir = os.path.join("/run", f"propel-perf-{side}")
        self.server = None
        self.run, self.version = f"{time.time_ns()}\n", 0  # of the server with a plugin, and of that
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("PROPEL_")}
        if MAC:
            self.env["PROPEL_HOME"] = self.home

    def setup(self):
        log(self.side, "setup")
        os.makedirs(self.home, exist_ok=True)
        if MAC:
            # Up to 0.3.1 a plain `setup` made a Linux VM.
            subprocess.run([self.exe, "setup", "--backend", "hvf"], env=self.env, check=True, stdout=sys.stderr)
        else:
            # It also installs the units of a daemon of its own, which must not run beside this one.
            subprocess.run(sudo("env", *self.root_env(), self.exe, "setup", "--ci"), check=True, stdout=sys.stderr)
            subprocess.run(sudo("systemctl", "disable", "--now", "propel.socket", "propel.service"), stderr=subprocess.DEVNULL)

    def root_env(self):
        return [f"PROPEL_HOME={self.home}", f"PROPEL_RUN_DIR={self.run_dir}"]

    def __enter__(self):
        if MAC:
            return self
        out = open(f"{self.home}.log", "ab")
        self.server = subprocess.Popen(sudo("env", *self.root_env(), self.exe, "serve", "--listen", self.address()), stdout=out, stderr=out)
        try:
            end = time.monotonic() + 60
            while subprocess.run(self.argv("ls"), env=self.env, capture_output=True).returncode:
                if self.server.poll() is not None or time.monotonic() > end:
                    give_up(f"the {self.side} daemon did not start: see {self.home}.log")
                time.sleep(0.2)
        except BaseException:
            self.stop()
            raise
        return self

    def __exit__(self, *_):
        try:
            self.call("kill", "--all", code=None)
        finally:
            self.stop()

    def stop(self):
        if self.server and self.server.poll() is None:
            # sudo passes the signal on, and ends when the daemon has.
            subprocess.run(sudo("kill", str(self.server.pid)))
            self.server.wait(120)
        self.server = None

    def address(self):
        return f"unix:{self.run_dir}/propel.sock"

    def argv(self, *args):
        argv = [self.exe, "--json", *args]
        # sudo drops the environment.
        return argv if MAC else sudo("env", f"PROPEL_HOST={self.address()}", *argv)

    def call(self, *args, code=0, late=False, timeout=600):
        """Runs a command: what it printed as JSON (None if it came too `late` and may), and how many seconds it took."""
        started = time.monotonic()
        r = subprocess.run(self.argv(*args), env=self.env, capture_output=True, text=True, timeout=timeout)
        took = time.monotonic() - started
        if code is not None and r.returncode != code and not (late and r.returncode == LATE):
            give_up(f"{self.side}: {' '.join(args)}: exit {r.returncode}\n{r.stdout[-800:]}\n{r.stderr[-1500:]}")
        got = json.loads(r.stdout) if code is not None and r.stdout.strip() else None
        return got, took

    def spawn(self, *args, snapshot=SNAPSHOT):
        got, took = self.call("spawn", snapshot, *args)
        return (got if isinstance(got, list) else [got])[0], took

    def build(self, name=SNAPSHOT):
        """Builds the snapshot anew, whatever is there: seconds."""
        return self.made_from({"propel.toml": self.recipe.encode()}, name, "--force")[1]

    def made_from(self, files, name, *args):
        """The snapshot that a build makes of a directory with these files, and in how many seconds. Its predecessor
        goes, once its disk tier is written."""
        old = [s["id"] for s in self.call("snapshots", "ls")[0] if s.get("name") == name]
        with tempfile.TemporaryDirectory() as d:
            for file, body in files.items():
                with open(os.path.join(d, file), "wb") as f:
                    f.write(body)
            got, took = self.call("build", os.path.join(d, "propel.toml"), "--name", name, *args)
        phases = [(what[:-3], ms) for what, ms in got["stats"].items() if what.endswith("_ms") and ms >= 100]
        log(self.side, f"build {took:.1f} s:", *(f"{what} {ms / 1000:.1f}" for what, ms in sorted(phases)))
        self.await_disk(name)
        for s in old:
            self.call("snapshots", "rm", s)
        return got, took

    def await_disk(self, snapshot):
        end = time.monotonic() + 120
        while self.call("snapshots", "inspect", snapshot)[0]["artifacts"]["mem"]["tiers"]["disk"]["state"] != "ready":
            if time.monotonic() > end:
                give_up(f"{self.side}: the disk tier of {snapshot} was not written in 120 s")
            time.sleep(0.2)

    def change(self):
        """Builds the server with a plugin, which is a new version each time: how it was made, and in how many seconds."""
        self.version += 1
        files = {"propel.toml": (self.recipe + PLUGIN_RECIPE).encode(), "run.txt": self.run.encode(), "Changes.jar": plugin(self.version)}
        got, took = self.made_from(files, CHANGED)
        return got.get("layering") or {"used": False, "reason": "this engine has no layered builds"}, took

    def bases(self):
        """Those that lack this plugin, of earlier runs too."""
        bases = self.call("snapshots", "ls", "--bases")[0]
        return {s["id"] for s in bases if s.get("base", {}).get("without") == ["Changes"]}

    def await_base(self):
        """Has Propel make the base that the plugin is loaded into from now on. It does so by itself, after the first
        build that finds a plugin changed: that one is whole, as the server's first one is."""
        self.change()
        how, _ = self.change()
        if how["used"]:
            return log(self.side, f"the second build was layered already, with base {how.get('base')}: none to wait for")
        if how.get("reason") != "no_base":
            return self.not_layered(how)
        before, started = self.bases(), time.monotonic()
        while not (made := self.bases() - before):
            if time.monotonic() - started > BASE_WITHIN:
                return self.not_layered({"reason": f"no base was made in {BASE_WITHIN} s"})
            time.sleep(0.5)
        log(self.side, f"base {time.monotonic() - started:.1f} s")
        self.await_disk(made.pop())

    def not_layered(self, how):
        """HEAD has to load what changed into a base. BASE may be from before that, or what HEAD repairs."""
        said = f"{self.side}: one plugin changed, and the whole server was started for it: {how.get('reason', 'it gives no reason')}: {how.get('detail', '')}"
        if self.side == "head":
            give_up(said)
        log(said)

    def rebuild(self):
        """Seconds for a build that finds one plugin changed."""
        how, took = self.change()
        if not how["used"]:
            self.not_layered(how)
        return took

    def own_memory(self, server):
        """What a server has of its own, in MB: what goes away with it."""
        if MAC:
            return macusage.of(server["pid"])[0]
        def proc(what):
            return subprocess.run(sudo("cat", f"/proc/{server['pid']}/{what}"), capture_output=True, text=True, check=True).stdout
        # Its own copies of the snapshot's huge pages, which `Anonymous` leaves out, and the rest.
        huge = sum(int(n) for n in re.findall(r"^.* huge .*\banon=(\d+).*kernelpagesize_kB=2048", proc("numa_maps"), re.M))
        return huge * 2 + int(re.search(r"^Anonymous: +(\d+) kB", proc("smaps_rollup"), re.M)[1]) / 1024

    def cpu_seconds(self, server):
        if MAC:
            return macusage.of(server["pid"])[1]
        with open(f"/proc/{server['pid']}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def join(server, name):
    """Milliseconds from the client's first packet until the player is in the game."""
    addr = next(p["host"] for p in server["ports"] if p.get("role") == "game")
    with tempfile.TemporaryDirectory() as d:
        stop = os.path.join(d, "stop")
        client = subprocess.Popen(
            [sys.executable, MCJOIN, "--addr", addr, "--name", name, "--stop", stop, "--no-transfer"],
            stdout=subprocess.PIPE, text=True)
        at = {}
        for line in client.stdout:
            event = json.loads(line)
            at[event.get("stage", event["event"])] = event["t"]
            if event["event"] in ("play", "kicked", "error"):
                break
        open(stop, "w").close()
        client.wait(30)
    if "play" not in at:
        give_up(f"{name} did not get in: {line}")
    return (at["play"] - at["slp"]) * 1000


def chunks(engine, server):
    """Seconds until 256 chunks far from the spawn are there."""
    first, last = 4096, 4096 + 16 * 16 - 1
    started = time.monotonic()
    engine.call("exec", server["name"], f"forceload add {first} {first} {last} {last}")
    waiting = [(x, z) for x in (first, last) for z in (first, last)]
    while waiting:
        x, z = waiting[0]
        # The server answers only once its main thread is done with the chunks: on a slow machine that is
        # later than exec's own 10 s.
        answer, _ = engine.call(
            "exec", server["name"], f"execute if loaded {x} 0 {z}", "--expect", "Test (passed|failed)",
            "--timeout", f"{CHUNKS_WITHIN}s", late=True)
        if "passed" in json.dumps(answer):
            waiting.pop(0)
        elif time.monotonic() - started > CHUNKS_WITHIN:
            give_up(f"{engine.side}: 256 chunks were not there after {CHUNKS_WITHIN} s")
        else:
            time.sleep(0.05)
    return time.monotonic() - started


def ticks(engine, server):
    """Milliseconds that a tick takes with 320 cows in one place, twice, over 1,200 ticks each."""

    def say(line, *more):
        return engine.call("exec", server["name"], line, *more)[0]

    say("gamerule max_entity_cramming 0")  # else they hurt each other
    say("forceload add 0 0 47 47")
    for _ in range(10):
        say("execute positioned 24 100 24 run summon minecraft:cow ~ ~ ~")
    for _ in range(5):
        say("execute as @e[type=cow] at @s run summon minecraft:cow ~ ~ ~")
    time.sleep(5)
    done = r"Sprint completed with .* or ([\d.]+) ms per tick"
    return [float(re.search(done, json.dumps(say("tick sprint 1200", "--expect", done, "--timeout", "120s")))[1]) for _ in range(2)]


def speed(engine, samples):
    """One round of one side."""
    found = {}

    def add(metric, value):
        found.setdefault(metric, []).append(value)

    add("build", engine.build())
    for _ in range(2):
        add("change", engine.rebuild())
    engine.spawn()  # the first one reads the snapshot in
    engine.call("kill", "--all")
    for _ in range(6):
        _, took = engine.spawn()
        add("start", took * 1000)
        engine.call("kill", "--all")
    server, _ = engine.spawn()
    for _ in range(5):
        add("reset", engine.call("reset", server["name"])[1] * 1000)
    engine.call("kill", "--all")
    server, _ = engine.spawn()
    time.sleep(3)
    add("chunks", chunks(engine, server))
    engine.call("kill", "--all")
    took = []
    for _ in range(2):
        server, _ = engine.spawn()
        took += ticks(engine, server)
        engine.call("kill", "--all")
    add("tick", min(took))  # what else runs on the machine only ever makes them slower, for seconds at a time
    for _ in range(5):
        server, _ = engine.spawn()
        add("join", join(server, "Alice"))
        engine.call("kill", "--all")
    engine.call("volumes", "rm", "perf", code=None)
    engine.spawn("--volume", "perf", "--name", "sleeper")
    time.sleep(5)
    for _ in range(3):
        add("sleep", engine.call("hibernate", "sleeper")[1] * 1000)
        time.sleep(0.5)
        add("wake", engine.call("wake", "sleeper")[1] * 1000)
        time.sleep(3)
    engine.call("kill", "--all")
    engine.call("volumes", "rm", "perf", code=None)
    for metric, values in found.items():
        samples.setdefault(metric, {}).setdefault(engine.side, []).append(values)
    return {m: round(statistics.median(v), 2) for m, v in found.items()}


def memory(engines, minutes, snapshots, samples):
    """What idle servers have of their own, one of each snapshot. All `engines` at the same time."""
    names = [f"{SNAPSHOT}-{k}" for k in range(snapshots)]
    for name in names:
        for e in engines:
            e.build(name)
    up = {e.side: [e.spawn(snapshot=name)[0] for name in names] for e in engines}
    started = time.monotonic()
    for minute in minutes:
        time.sleep(max(0, started + minute * 60 - 20 - time.monotonic()))
        before = {e.side: [e.cpu_seconds(s) for s in up[e.side]] for e in engines}
        time.sleep(20)
        for e in engines:
            cpu = [[(e.cpu_seconds(s) - b) / 20 * 100] for s, b in zip(up[e.side], before[e.side])]
            own = [[e.own_memory(s)] for s in up[e.side]]
            samples.setdefault(f"memory {minute}", {})[e.side] = own
            samples.setdefault(f"cpu {minute}", {})[e.side] = cpu
            log(f"after {minute} min", e.side, "MB:", *(round(m) for [m] in own))
    for e in engines:
        e.call("kill", "--all")


def verdicts(samples):
    """A row for each metric: what it is called, both medians, the change between them and whether it is too much."""
    for metric, sides in samples.items():
        kind, _, minute = metric.partition(" ")
        what, unit, least, share = LIMITS[kind]
        base, head = ([statistics.median(r) for r in sides[s]] for s in ("base", "head"))
        changes = [h - b for b, h in zip(base, head)]
        change, limit = statistics.median(changes), max(least, share * statistics.median(base))

        def agree(sign):
            if kind == "tick" and len(changes) < TICK_ROUNDS:
                return False
            return sum(c * sign > 0 for c in changes) * 3 >= len(changes) * 2

        yield {"metric": metric, "what": what.format(minute), "unit": unit, "base": statistics.median(base),
               "head": statistics.median(head), "change": change, "changes": changes, "limit": limit,
               "worse": change > limit and agree(1), "better": change < -limit and agree(-1)}


def markdown(rows, machine, names):
    def number(value, row):
        digits = 2 if row["metric"] == "tick" else 1 if row["unit"] in ("s", "%") else 0
        return f"{value:,.{digits}f} {row['unit']}"

    rounds = max(len(r["changes"]) for r in rows)
    lines = [f"{machine}. Medians of {rounds} rounds; the change is the median of each round's.", "", f"| | {names[0]} | {names[1]} | |", "|---|---|---|---|"]
    for r in rows:
        change = r["change"]
        sign = "+" if change > 0 else "−" if change < 0 else "±"
        said = f"{sign}{number(abs(change), r)}"
        said = f"❌ **{said}**" if r["worse"] else f"✅ {said}" if r["better"] else said
        lines.append(f"| {r['what']} | {number(r['base'], r)} | {number(r['head'], r)} | {said} |")
    worse = [r["what"] for r in rows if r["worse"]]
    lines += ["", f"**Worse:** {'; '.join(worse)}." if worse else "Nothing got worse by more than its limit."]
    return "\n".join(lines) + "\n"


def machine():
    if MAC:
        chip = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
        return f"{chip}, macOS {platform.mac_ver()[0]}"
    with open("/proc/cpuinfo") as f:
        chip = re.search(r"model name\s*: (.+)", f.read())
    return f"{chip[1] if chip else platform.machine()}, {os.cpu_count()} CPUs, Linux {platform.release()}"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("base")
    ap.add_argument("head")
    ap.add_argument("--home", default="/tmp/propel-perf")
    ap.add_argument("--rounds", type=int, default=4)
    ap.add_argument("--only", choices=("speed", "memory"))
    ap.add_argument("--minutes", default="1,20", help="when to look at an idle server's memory")
    ap.add_argument("--snapshots", type=int, default=3, help="snapshots of each side whose memory is looked at")
    ap.add_argument("--names", default="main,this", help="what the report calls the two")
    ap.add_argument("--recipes", help="two recipes, for BASE's server and for HEAD's (default: the same plain one)")
    ap.add_argument("--report", help="write the table to this file, too")
    ap.add_argument("--json", help="write every sample to this file")
    a = ap.parse_args()
    minutes = [int(m) for m in a.minutes.split(",")]
    recipes = [RECIPE, RECIPE]
    if a.recipes:
        recipes = [open(f).read() for f in a.recipes.split(",")]
    sides = zip(("base", "head"), (a.base, a.head), recipes)
    base, head = (Engine(side, exe, a.home, recipe) for side, exe, recipe in sides)
    signal.signal(signal.SIGTERM, lambda *_: give_up("told to end"))
    samples = {}
    for e in (base, head):
        e.setup()
        with e:
            log(e.side, f"first build {e.build():.1f} s")
            if a.only != "memory":
                e.await_base()
    if a.only != "memory":
        for k in range(a.rounds):
            for e in (base, head) if k % 2 == 0 else (head, base):
                with e:
                    log(f"round {k + 1}/{a.rounds}", e.side, speed(e, samples))
    if a.only != "speed":
        if MAC:
            with base, head:
                memory([base, head], minutes, a.snapshots, samples)
        else:
            for e in (base, head):
                with e:
                    memory([e], minutes, a.snapshots, samples)
    rows = list(verdicts(samples))
    report = markdown(rows, machine(), a.names.split(","))
    print(report)
    if a.report:
        with open(a.report, "w") as f:
            f.write(report)
    if a.json:
        with open(a.json, "w") as f:
            json.dump({"machine": machine(), "rows": rows, "samples": samples}, f, indent=1)
    return WORSE if any(r["worse"] for r in rows) else 0


if __name__ == "__main__":
    sys.exit(main())
