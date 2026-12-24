#!/usr/bin/env python3
"""Two builds of the engine on one machine, in turn: does the second make anything slower or bigger?

  python3 tests/perf/compare.py BASE HEAD [--home DIR] [--rounds 4] [--only speed|memory]
                                [--minutes 1,20] [--recipes BASE.toml,HEAD.toml] [--report FILE.md] [--json FILE]

BASE and HEAD are two `propel-engine`s of `cargo xtask dist`: usually `main` and a change. Each gets a
home of its own below DIR (default: `/tmp/propel-perf`; what is there is used again), builds the same
plain Paper server, and is measured in turns, each round in the other order, so that a machine that gets
slower or busier meanwhile does so for both.

  speed    building the snapshot, starting a server from it, `reset`, a first player's join, 256 new
           chunks, and putting a server with a world of its own to sleep and waking it
  memory   what an idle server has of its own, and what its CPU does, so many `--minutes` after its start

A difference counts when it is over the limit of its metric (`LIMITS`) and, where there are enough
samples, when they don't overlap by chance. Exit 1: something got worse. `mac.sh` builds both and runs
this on a Mac; `perf.yml` does so on a Linux runner, where `--daemon` has this script run the daemon as
root. Only one daemon can own a Linux host, so there the two never run at the same time.

With `--recipes` the two servers differ too: the same engine twice, and a default to be changed written
out in one of them, tells what the change would do.
"""

import argparse
import ctypes
import json
import os
import platform
import re
import statistics
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
MCJOIN = os.path.join(HERE, "..", "it", "mcjoin.py")
MAC = platform.system() == "Darwin"
SNAPSHOT = "perf"
RECIPE = """\
[server]
type = "paper@26.3#273"
eula = true
[server.properties]
level-seed = "propel"
online-mode = false
"""

# Metric: (what the report calls it, unit, how much worse is too much: at least this, and this share).
# Set from pairs of the same build on an M3 Pro and on GitHub's runners, which stay below them.
LIMITS = {
    "build": ("Build a snapshot (the downloads are there)", "s", 1.0, 0.07),
    "start": ("Start a server", "ms", 20, 0.15),
    "reset": ("Reset a server", "ms", 25, 0.15),
    "join": ("First join of a server", "ms", 30, 0.20),
    "chunks": ("Generate 256 chunks", "s", 0.5, 0.15),
    "sleep": ("Put a server to sleep", "ms", 150, 0.20),
    "wake": ("Wake it", "ms", 40, 0.20),
    "memory": ("Own memory of an idle server after {} min", "MB", 30, 0.10),
    "cpu": ("CPU of an idle server after {} min, share of a core", "%", 2.0, 0.30),
}


def log(*words):
    print(time.strftime("%H:%M:%S"), *words, file=sys.stderr, flush=True)


def sudo(*argv):
    return list(argv) if os.geteuid() == 0 else ["sudo", "-n", *argv]


class Engine:
    """One of the two, with a home of its own and, on Linux, a daemon that runs only while it is measured."""

    def __init__(self, side, exe, home, as_root, recipe):
        self.side, self.exe, self.as_root, self.recipe = side, os.path.realpath(exe), as_root, recipe
        self.home = os.path.join(home, side)
        self.run_dir = os.path.join("/run", f"propel-perf-{side}")
        self.server = None
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("PROPEL_")}
        if as_root:
            self.env["PROPEL_HOST"] = f"unix:{self.run_dir}/propel.sock"
        else:
            self.env["PROPEL_HOME"] = self.home

    def setup(self):
        log(self.side, "setup")
        os.makedirs(self.home, exist_ok=True)
        if self.as_root:
            # It also installs the units of a daemon of its own, which must not run beside this one.
            subprocess.run(sudo("env", *self.root_env(), self.exe, "setup", "--ci"), check=True, stdout=sys.stderr)
            subprocess.run(sudo("systemctl", "disable", "--now", "propel.socket", "propel.service"), stderr=subprocess.DEVNULL)
        else:
            subprocess.run([self.exe, "setup", *(["--backend", "hvf"] if MAC else [])], env=self.env, check=True, stdout=sys.stderr)

    def root_env(self):
        return [f"PROPEL_HOME={self.home}", f"PROPEL_RUN_DIR={self.run_dir}"]

    def __enter__(self):
        if self.as_root:
            listen = f"unix:{self.run_dir}/propel.sock"
            out = open(f"{self.home}.log", "ab")
            self.server = subprocess.Popen(sudo("env", *self.root_env(), self.exe, "serve", "--listen", listen), stdout=out, stderr=out)
            end = time.monotonic() + 60
            while subprocess.run(self.argv("ls"), env=self.env, capture_output=True).returncode:
                if self.server.poll() is not None or time.monotonic() > end:
                    raise SystemExit(f"the {self.side} daemon did not start: see {self.home}.log")
                time.sleep(0.2)
        return self

    def __exit__(self, *_):
        self.call("kill", "--all", code=None)
        if self.server:
            # sudo passes the signal on, and ends when the daemon has.
            subprocess.run(sudo("kill", str(self.server.pid)))
            self.server.wait(120)
            self.server = None

    def argv(self, *args):
        argv = [self.exe, "--json", *args]
        # sudo drops the environment.
        return sudo("env", f"PROPEL_HOST={self.env['PROPEL_HOST']}", *argv) if self.as_root else argv

    def call(self, *args, code=0, timeout=600):
        """Runs a command: what it printed as JSON, and how many seconds it took."""
        started = time.monotonic()
        r = subprocess.run(self.argv(*args), env=self.env, capture_output=True, text=True, timeout=timeout)
        took = time.monotonic() - started
        if code is not None and r.returncode != code:
            raise SystemExit(f"{self.side}: {' '.join(args)}: exit {r.returncode}\n{r.stdout[-800:]}\n{r.stderr[-1500:]}")
        got = json.loads(r.stdout) if code is not None and r.stdout.strip() else None
        return got, took

    def spawn(self, *args):
        got, took = self.call("spawn", SNAPSHOT, *args)
        return (got if isinstance(got, list) else [got]), took

    def build(self, *args):
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "propel.toml"), "w") as f:
                f.write(self.recipe)
            return self.call("build", os.path.join(d, "propel.toml"), "--name", SNAPSHOT, *args)[1]

    def own_memory(self, server):
        """What a server has of its own, in MB: what goes away with it."""
        if MAC:
            return usage(server["pid"])[0]
        out = subprocess.run(sudo("cat", f"/proc/{server['pid']}/smaps_rollup"), capture_output=True, text=True, check=True).stdout
        return sum(int(kb) for kb in re.findall(r"^Private_\w+: +(\d+) kB", out, re.M)) / 1024

    def cpu_seconds(self, server):
        if MAC:
            return usage(server["pid"])[1]
        with open(f"/proc/{server['pid']}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def usage(pid):
    """What macOS bills a process: MB with the guest's memory, which the `footprint` tool misses, and seconds of CPU."""
    buf = ctypes.create_string_buffer(512)
    lib = ctypes.CDLL("/usr/lib/libproc.dylib")
    if lib.proc_pid_rusage(pid, 4, buf):
        raise SystemExit(f"process {pid} is gone")
    numbers = struct.unpack_from("<16x 10Q", buf)
    timebase = struct.unpack("<II", _timebase())
    return numbers[7] / 2**20, (numbers[0] + numbers[1]) * timebase[0] / timebase[1] / 1e9


def _timebase():
    buf = ctypes.create_string_buffer(8)
    ctypes.CDLL("/usr/lib/libSystem.dylib").mach_timebase_info(buf)
    return buf.raw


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
        raise SystemExit(f"{name} did not get in: {line}")
    return (at["play"] - at["slp"]) * 1000


def chunks(engine, server):
    """Seconds until 256 chunks far from the spawn are there."""
    first, last = 4096, 4096 + 16 * 16 - 1
    started = time.monotonic()
    engine.call("exec", server["name"], f"forceload add {first} {first} {last} {last}")
    waiting = [(x, z) for x in (first, last) for z in (first, last)]
    while waiting:
        x, z = waiting[0]
        if "passed" in json.dumps(engine.call("exec", server["name"], f"execute if loaded {x} 0 {z}")[0]):
            waiting.pop(0)
        elif time.monotonic() - started > 180:
            raise SystemExit(f"{engine.side}: 256 chunks were not there after 180 s")
        else:
            time.sleep(0.05)
    return time.monotonic() - started


def speed(engine, found):
    """One round of one side."""
    def add(metric, value):
        found.setdefault(metric, {}).setdefault(engine.side, []).append(value)

    add("build", engine.build("--force"))
    engine.spawn()  # the first one reads the snapshot in
    engine.call("kill", "--all")
    for _ in range(6):
        _, took = engine.spawn()
        add("start", took * 1000)
        engine.call("kill", "--all")
    servers, _ = engine.spawn()
    for _ in range(5):
        add("reset", engine.call("reset", servers[0]["name"])[1] * 1000)
    engine.call("kill", "--all")
    servers, _ = engine.spawn()
    time.sleep(3)
    add("chunks", chunks(engine, servers[0]))
    engine.call("kill", "--all")
    for _ in range(5):
        servers, _ = engine.spawn()
        add("join", join(servers[0], "Alice"))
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


def memory(engines, minutes, servers, found):
    """What idle servers have of their own. All `engines` at the same time."""
    up = {e.side: e.spawn("--count", str(servers))[0] for e in engines}
    started = time.monotonic()
    for minute in minutes:
        time.sleep(max(0, started + minute * 60 - 20 - time.monotonic()))
        before = {e.side: [e.cpu_seconds(s) for s in up[e.side]] for e in engines}
        time.sleep(20)
        for e in engines:
            for s, b in zip(up[e.side], before[e.side]):
                found.setdefault(f"cpu {minute}", {}).setdefault(e.side, []).append((e.cpu_seconds(s) - b) / 20 * 100)
                found.setdefault(f"memory {minute}", {}).setdefault(e.side, []).append(e.own_memory(s))
        log(f"memory after {minute} min", {e.side: [round(x) for x in found[f'memory {minute}'][e.side]] for e in engines})
    for e in engines:
        e.call("kill", "--all")


def by_chance(base, head):
    """Whether samples like these come from the same machine now and then: Mann-Whitney's U, one-sided, z < 2."""
    n, m = len(base), len(head)
    if min(n, m) < 4:
        return False  # too few to tell: the limit alone decides
    u = sum((h > b) + (h == b) / 2 for b in base for h in head)
    return (u - n * m / 2) / (n * m * (n + m + 1) / 12) ** 0.5 < 2


def verdicts(found):
    """A row for each metric: what it is called, its unit, both medians and whether it got worse."""
    for metric, sides in found.items():
        kind, _, minute = metric.partition(" ")
        what, unit, least, share = LIMITS[kind]
        base, head = statistics.median(sides["base"]), statistics.median(sides["head"])
        worse = head - base > max(least, share * base) and not by_chance(sides["base"], sides["head"])
        better = base - head > max(least, share * base) and not by_chance(sides["head"], sides["base"])
        yield {"metric": metric, "what": what.format(minute), "unit": unit, "base": base, "head": head,
               "worse": worse, "better": better, "samples": len(sides["head"])}


def markdown(rows, machine, names):
    def number(value, unit):
        return f"{value:,.1f} {unit}" if unit in ("s", "%") else f"{value:,.0f} {unit}"

    lines = [f"{machine}, one after the other or side by side. Medians.", "", f"| | {names[0]} | {names[1]} | |", "|---|---|---|---|"]
    for r in rows:
        change = r["head"] - r["base"]
        sign = "+" if change > 0 else "−" if change < 0 else "±"
        said = f"{sign}{number(abs(change), r['unit'])}"
        said = f"❌ **{said}**" if r["worse"] else f"✅ {said}" if r["better"] else said
        lines.append(f"| {r['what']} | {number(r['base'], r['unit'])} | {number(r['head'], r['unit'])} | {said} |")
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
    ap.add_argument("--servers", type=int, default=2, help="idle servers of each side")
    ap.add_argument("--names", default="main,this", help="what the report calls the two")
    ap.add_argument("--recipes", help="two recipes, for BASE's server and for HEAD's (default: the same plain one)")
    ap.add_argument("--daemon", action="store_true", help="run the daemon as root (Linux)")
    ap.add_argument("--report", help="write the table to this file, too")
    ap.add_argument("--json", help="write every sample to this file")
    a = ap.parse_args()
    if a.daemon and MAC:
        ap.error("--daemon is for Linux")
    minutes = [int(m) for m in a.minutes.split(",")]
    recipes = [RECIPE, RECIPE]
    if a.recipes:
        recipes = [open(f).read() for f in a.recipes.split(",")]
    sides = zip(("base", "head"), (a.base, a.head), recipes)
    base, head = (Engine(side, exe, a.home, a.daemon, recipe) for side, exe, recipe in sides)
    found = {}
    for e in (base, head):
        e.setup()
        with e:
            log(e.side, f"first build {e.build():.1f} s")
    if a.only != "memory":
        for k in range(a.rounds):
            for e in (base, head) if k % 2 == 0 else (head, base):
                with e:
                    speed(e, found)
                log(f"round {k + 1}/{a.rounds}", e.side, {m: round(v[e.side][-1], 1) for m, v in found.items()})
    if a.only != "speed":
        if a.daemon:
            for e in (base, head):
                with e:
                    memory([e], minutes, a.servers, found)
        else:
            with base, head:
                memory([base, head], minutes, a.servers, found)
    rows = list(verdicts(found))
    report = markdown(rows, machine(), a.names.split(","))
    print(report)
    if a.report:
        with open(a.report, "w") as f:
            f.write(report)
    if a.json:
        with open(a.json, "w") as f:
            json.dump({"machine": machine(), "rows": rows, "samples": found}, f, indent=1)
    return 1 if any(r["worse"] for r in rows) else 0


if __name__ == "__main__":
    sys.exit(main())
