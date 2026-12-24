#!/usr/bin/env python3
"""Propel natively on a Mac, end to end: real VMs, real Paper, one daemon that the commands start.

  python3 tests/it/mac.py ENGINE [--home DIR] [NAME …]

ENGINE is a `propel-engine` of `cargo xtask dist --target aarch64-apple-darwin` (or a release's).
Everything happens in DIR, a home of its own (default: `/tmp/propel-it-mac`, as its sockets need a
short path; what is built there is used again by the next run), on an Apple silicon Mac with macOS 15.
Nothing else is needed, and nothing else is used: the engine gets a `PATH` with macOS' own programs only.
Hosted CI Macs run no VMs, so this is run by hand, on each generation of chip that is at hand. With NAMEs only those tests run. A line per test, then one of JSON with what was measured; the
exit code says whether all passed.

The times it allows are several times what an M3 Pro needs: they catch what is broken, not what is
slow.
"""

import argparse
import concurrent.futures
import contextlib
import fcntl
import glob
import hashlib
import http.client
import http.server
import json
import os
import re
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback

import macusage

HERE = os.path.dirname(os.path.abspath(__file__))
PLAIN, ONLINE = "mac-it", "mac-it-nat"
RECIPE = '[server]\ntype = "paper@26.3#273"\neula = true\n\n[network]\n%s\n'
# A group's two kinds of server. They know each other by a secret of their own.
PROXY, BACKEND = "mac-it-proxy", "mac-it-backend"
SECRET = "mac-it-forwarding"
PROXY_RECIPE = """[server]
type = "velocity@4.3.1"

[server.velocity]
forwarding_secret_file = "forwarding.secret"

[server.velocity.servers]
try = ["lobby", "games"]
lobby = "172.16.1.1:25565"
games = "172.16.1.2:25565"

[vm]
memory_mib = 1024
"""
BACKEND_RECIPE = """[server]
type = "paper@26.3#273"
eula = true

[[files]]
src = "paper-global.yml"
dest = "config/paper-global.yml"

[snapshot]
warmup_join = false
"""
BACKEND_CONFIG = f"""proxies:
  velocity:
    enabled: true
    online-mode: false
    secret: {SECRET}
"""
measured = {}


class Failed(Exception):
    pass


def ok(cond, what, *more):
    if not cond:
        raise Failed(" ".join([what, *(repr(m) for m in more)]))


def until(cond, what, secs=10):
    end = time.monotonic() + secs
    while True:
        got = cond()
        if got:
            return got
        ok(time.monotonic() < end, f"not within {secs} s: {what}")
        time.sleep(0.01)


class Engine:
    def __init__(self, exe, home):
        self.exe, self.home = exe, home
        self.archive = None  # the sha256 of --e2fsprogs
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("PROPEL_")}
        self.env["PROPEL_HOME"] = home
        self.env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"

    def run(self, *args, code=0, timeout=300):
        r = subprocess.run([self.exe, *args], env=self.env, capture_output=True, text=True, timeout=timeout)
        ok(code is None or r.returncode == code, f"{args}: exit {r.returncode}", r.stdout[-600:], r.stderr[-900:])
        return r

    def json(self, *args, **kw):
        return json.loads(self.run("--json", *args, **kw).stdout)

    def one(self, *args):
        """The one server that a command answers with."""
        got = self.json(*args)
        return got[0] if isinstance(got, list) else got

    def spawn(self, snap, name, *args):
        return self.one("spawn", snap, "--name", name, *args)

    def get(self, name):
        return next((i for i in self.json("ls") if i["name"] == name), None)

    def shell(self, name, script, code=0):
        """`script` in the guest, by its bash."""
        r = self.json("exec", "--shell", name, "--timeout", "40s", "--", "bash", "-c", script)
        ok(code is None or r["status"] == code, f"in {name}: {script}", r)
        return r["stdout"].strip()

    def daemon(self):
        """The pid of the daemon that listens in this home, without starting one."""
        s = socket.socket(socket.AF_UNIX)
        try:
            s.connect(os.path.join(self.home, "run/propel.sock"))
            return s.getsockopt(0, 2)  # SOL_LOCAL, LOCAL_PEERPID
        except OSError:
            return None
        finally:
            s.close()

    def health(self):
        """What the daemon says of itself, which no command prints."""
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(os.path.join(self.home, "run/propel.sock"))
            c = http.client.HTTPConnection("propel")
            c.sock = s
            c.request("GET", "/v1/health")
            return json.load(c.getresponse())

    def vms(self):
        """The VM hosts of this home."""
        out = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
        mine = os.path.realpath(os.path.join(self.home, "run/vm-host"))
        return [int(l.split()[0]) for l in out.splitlines() if mine in l]

    def end_daemon(self, sig=signal.SIGTERM):
        pid = self.daemon()
        if pid:
            os.kill(pid, sig)

            def gone():
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    return True

            until(gone, "the daemon ends", 60)


@contextlib.contextmanager
def by_a_link(e):
    """The same home by another name, for the commands and the daemon they start."""
    with tempfile.TemporaryDirectory(prefix="pmi", dir="/tmp") as d:
        link = os.path.join(d, "home")
        os.symlink(e.home, link)
        e.env["PROPEL_HOME"] = link
        try:
            yield
        finally:
            e.env["PROPEL_HOME"] = e.home


def mark(e, name):
    """Puts a block into the world of server `name`, for `kept` to find."""
    e.run("exec", name, "forceload add 0 0", "--expect", "Marked chunk")
    e.run("exec", name, "setblock 0 100 0 minecraft:diamond_block", "--expect", "Changed the block")


def kept(e, name):
    found = "execute if block 0 100 0 minecraft:diamond_block run say KEPT"
    e.run("exec", name, found, "--expect", "KEPT")


def game(i):
    return next(p["host"] for p in i["ports"] if p.get("role") == "game")


class Player:
    """mcjoin.py in the background, with the events it has told so far."""

    def __init__(self, addr, name, *args):
        self.stop = tempfile.mktemp(prefix="mac-it-")
        cmd = [sys.executable, os.path.join(HERE, "mcjoin.py"), "--addr", addr, "--name", name]
        self.p = subprocess.Popen([*cmd, "--stop", self.stop, *args], stdout=subprocess.PIPE, text=True)
        self.events = []
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.p.stdout:
            self.events.append(json.loads(line))

    def event(self, kind, n=None, secs=60):
        def there():
            for e in list(self.events):
                if e["event"] == kind and (n is None or e.get("n") == n):
                    return e
                ok(e["event"] not in ("error", "kicked") or e["event"] == kind, f"waiting for {kind}", e)

        return until(there, f"{kind} of {self.p.args[5]}", secs)

    def leave(self):
        open(self.stop, "w").close()
        self.p.wait(20)
        os.remove(self.stop)


# ---- the tests ----


def build(e, name, recipe, files={}):
    """The snapshot `name` of `recipe`, with `files` beside it."""
    d = os.path.join(e.home, "recipes-it", name)
    os.makedirs(d, exist_ok=True)
    for f, text in ({"propel.toml": recipe} | files).items():
        with open(os.path.join(d, f), "w") as out:
            out.write(text)
    e.run("build", d, "--name", name)


def setup(e):
    """Doctor, setup and the snapshots everything else starts from."""
    own = e.json("setup", "--backend", "hvf")["runtime"].get("e2fsprogs", {})
    ok(own and "missing" not in own, "setup brings e2fsprogs (--e2fsprogs, if the pin isn't published)", own)
    ok(e.archive in (None, own["sha256"]), "--e2fsprogs isn't the archive that is pinned", e.archive, own)
    report = e.json("doctor")
    ok(report["ok"], "doctor", [c for c in report["checks"] if c["status"] == "fail"])
    disks = next(c for c in report["checks"] if c["id"] == "e2fsprogs")
    ok(disks["summary"].startswith("Propel's own"), "those are in use", disks)
    for name, net in ((PLAIN, ""), (ONLINE, 'egress = "nat"')):
        t = time.monotonic()
        build(e, name, RECIPE % net)
        measured.setdefault("build_s", round(time.monotonic() - t, 1))


def start(e):
    """Servers start at once and answer, each with memory of its own, and go without a trace."""
    ms = []
    for k in range(10):
        i = e.spawn(PLAIN, "one")
        ms.append(i["timings_ms"]["api_to_ready"])
        ok(i["backend"] == "hvf" and i["state"] == "ready", "not a server of Propel's own VMs", i)
        ok(abs(i["clock"]["guest_wall_delta_ms"]) < 50, "the guest's clock is off", i["clock"])
        e.run("exec", "one", "list", "--expect", "There are 0 of a max")
        e.run("ping", "one")
        e.run("kill", "one")
    measured["start_ms"] = round(statistics.median(ms), 1)
    ok(statistics.median(ms) < 400, "slow starts", ms)
    names = [f"m{k}" for k in range(4)]
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        many = list(pool.map(lambda n: e.spawn(PLAIN, n), names))
    ok(len({game(i) for i in many}) == 4, "servers share an address", many)
    # What one writes the others don't see.
    for n in names:
        e.shell(n, f"echo {n} > /srv/who 2>/dev/null || echo {n} > /tmp/who")
    for n in names:
        ok(e.shell(n, "cat /srv/who /tmp/who 2>/dev/null || true") == n, "memory shared between servers")
    ids = {e.shell(n, "cat /proc/sys/kernel/random/uuid") for n in names}
    ok(len(ids) == 4, "clones draw the same random numbers", ids)
    time.sleep(20)
    own = [macusage.of(i["pid"])[0] for i in many]
    measured["idle_server_mib"] = round(statistics.mean(own))
    ok(max(own) < 900, "an idle server takes too much memory", own)
    e.run("kill", "--all")
    until(lambda: not e.vms(), "the VMs are gone")


def reset(e):
    """A reset gives the same address a fresh server, and brings a player along."""
    i = e.spawn(PLAIN, "r")
    ada = Player(game(i), "Ada")
    ada.event("play", 1)
    e.run("exec", "r", "say before", "--expect", "before")
    t = time.monotonic()
    now = e.one("reset", "r")
    measured["reset_ms"] = round((time.monotonic() - t) * 1e3)
    ok(game(now) == game(i), "another address after the reset", now)
    ada.event("play", 2)
    ada.leave()
    log = e.run("logs", "r").stdout
    ok("Ada joined the game" in log and "before" not in log, "the old server's log", log[-900:])
    e.run("kill", "r")


def checkpoint(e):
    """A snapshot of a running server keeps its state, its player comes along, and clones have it: also
    one of a server that comes from such a snapshot itself, right after it."""
    i = e.spawn(PLAIN, "c")
    bob = Player(game(i), "Bob")
    bob.event("play", 1)
    e.run("exec", "c", "scoreboard objectives add kept dummy", "--expect", "Created new objective")
    blinks, points = [], []
    for k in range(6):
        r = e.json("snap", "c", "--name", f"mac-it-point{k}")
        blinks.append(r["timings_ms"]["blink"])
        points.append(r["snapshot"]["id"])
        if k == 0:
            ok(r["transferred"] == 1, "the player wasn't handed over", r)
            bob.event("play", 2)
            e.run("exec", "c", "list", "--expect", "Bob")
            bob.leave()
    measured["checkpoint_ms"] = round(statistics.median(blinks))
    ok(statistics.median(blinks) < 5000, "slow checkpoints", blinks)
    e.spawn(points[-1], "c2")
    for name in ("c", "c2"):
        e.run("exec", name, "scoreboard objectives list", "--expect", "kept")
    e.run("kill", "c", "c2")
    for p in points:
        e.run("snapshots", "rm", p)


def volume(e):
    """A world outlives its server, asleep and killed; a join wakes it, an unlisted one doesn't."""
    if any(v["name"] == "mac-it-world" for v in e.json("volumes", "ls")):
        e.run("kill", "--all")
        e.run("volumes", "rm", "--force", "mac-it-world")
    i = e.spawn(PLAIN, "v", "--volume", "mac-it-world", "--timeout", "120s")
    addr = game(i)
    mark(e, "v")
    hib, wake = [], []
    for _ in range(3):
        t = time.monotonic()
        e.run("hibernate", "v")
        hib.append((time.monotonic() - t) * 1e3)
        ok(not e.vms(), "a VM runs while its world sleeps")
        t = time.monotonic()
        e.run("wake", "v")
        wake.append((time.monotonic() - t) * 1e3)
        kept(e, "v")
    measured["hibernate_ms"], measured["wake_ms"] = round(statistics.median(hib)), round(statistics.median(wake))
    ok(statistics.median(wake) < 1000, "slow wakes", wake)
    # Asleep it answers pings by itself, and four joins at once wake it once.
    e.run("hibernate", "v")
    p = Player(addr, "Ping", "--ping", "20")
    pong = p.event("pings")
    ok(statistics.median(pong["ms"]) < 20, "slow pongs while asleep", pong["ms"])
    ok(e.get("v")["state"] == "asleep" and not e.vms(), "a ping woke it")
    t = time.monotonic()
    who = [Player(addr, n, "--no-transfer", "--no-slp") for n in ("Alice", "Bea", "Carol", "Dave")]
    who[0].event("play", 1)
    measured["join_wakes_ms"] = round((time.monotonic() - t) * 1e3)
    for w in who:
        w.event("play", 1)
    ok(e.get("v")["wake"]["stats"]["count"] == 1, "woken more than once", e.get("v")["wake"])
    ok(len(e.vms()) == 1, "one VM after four joins")
    for w in who:
        w.leave()
    # A daemon of the same home by another name wakes it with its memory, and so does the next one here.
    e.run("hibernate", "v", "--kick")
    e.end_daemon()
    with by_a_link(e):
        i = e.one("wake", "v")
        ok(i["timings_ms"].get("step") is not None, "booted through a link, not woken", i["timings_ms"])
        kept(e, "v")
        e.run("hibernate", "v")
        e.end_daemon()
    ok(e.one("wake", "v")["timings_ms"].get("step") is not None, "booted after a link, not woken")
    # The daemon ends and comes back: the world still sleeps, at the same address, and wakes there.
    e.run("hibernate", "v", "--kick")
    e.end_daemon()
    e.run("ls")
    ok(e.get("v")["wake"]["gateway"] == addr, "the gateway isn't back", e.get("v"))
    eve = Player(addr, "Eve", "--no-transfer", "--no-slp")
    eve.event("play", 1)
    eve.leave()
    kept(e, "v")
    # Killed, then attached anew: from the disk alone.
    e.run("kill", "v")
    e.spawn(PLAIN, "v", "--volume", "mac-it-world", "--timeout", "120s")
    kept(e, "v")
    e.run("kill", "v")
    e.run("volumes", "rm", "mac-it-world")


def damaged(e):
    """A world whose saved memory can't be read any more wakes all the same, from its disk."""
    e.run("volumes", "rm", "--force", "mac-it-damaged", code=None)
    e.spawn(PLAIN, "w", "--volume", "mac-it-damaged", "--timeout", "120s")
    mark(e, "w")
    e.run("hibernate", "w")
    snap = e.get("w")["snapshot"]
    chunks = os.path.join(e.home, "snapshots", snap, "mem.chunks")

    def copied():
        with open(os.path.join(e.home, "snapshots", snap, "manifest.json")) as f:
            return json.load(f)["artifacts"]["mem"]["tiers"].get("disk", {}).get("state") == "ready"

    until(copied, "its copy on disk", 60)
    # The memory it would map is gone, and the copy that it is made from again is broken.
    os.remove(os.path.join(e.home, "hot", snap + ".mem"))
    os.chmod(chunks, 0o644)
    with open(chunks, "r+b") as f:
        f.seek(os.path.getsize(chunks) // 2)
        f.write(b"\xff" * 4096)
    woken = e.json("wake", "w", timeout=120)
    ok("step" not in woken["timings_ms"], "restored from a broken memory", woken)
    kept(e, "w")
    e.run("kill", "w")
    e.run("volumes", "rm", "mac-it-damaged")


def metadata(e):
    """What the guest is told from outside, and what a clone's clock may be."""
    e.spawn(PLAIN, "d", "--metadata", '{"match": 7}', "--clock-offset", "+24h")
    read = "exec 3<>/dev/tcp/127.0.0.1/7172; printf 'GET /v1/metadata HTTP/1.0\\r\\nHost: x\\r\\n\\r\\n' >&3; cat <&3"
    ok('"match":7' in e.shell("d", read).replace(" ", ""), "the metadata")
    e.run("metadata", "set", "d", '{"match": 8}')
    ok('"match":8' in e.shell("d", read).replace(" ", ""), "the metadata after a change")
    ahead = int(e.shell("d", "date +%s")) - time.time()
    ok(abs(ahead - 86400) < 5, "a clock a day ahead", ahead)
    e.run("kill", "d")


def own_address():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.connect(("192.0.2.1", 9))
        return s.getsockname()[0]
    except OSError:
        return None
    finally:
        s.close()


def connects(e, name, host, port=25565):
    """Whether the guest gets a connection to there that isn't ended at once."""
    script = (f"timeout 5 bash -c 'exec 3<>/dev/tcp/{host}/{port}; timeout 0.5 cat <&3 >/dev/null; "
              "[ $? = 124 ]' 2>/dev/null && echo in || echo out")
    return e.shell(name, script) == "in"


def egress(e):
    """With egress a guest reaches the internet; it never reaches this Mac, its network or another
    server, and without egress nothing at all."""

    class Quiet(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"reached")

        def log_message(self, *_):
            pass

    srv = http.server.ThreadingHTTPServer(("0.0.0.0", 0), Quiet)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    port = srv.server_port
    nat, none = e.spawn(ONLINE, "nat"), e.spawn(PLAIN, "none")
    try:
        ok(connects(e, "nat", "one.one.one.one", 443), "no way out to the internet (is this Mac online?)")
        gateway = e.shell("nat", "awk '$2 == \"00000000\" {print $3}' /proc/net/route")
        gateway = ".".join(str(b) for b in struct.pack("<I", int(gateway, 16)))
        lan = own_address()
        other = game(none).split(":")
        shut = [(gateway, port), ("127.0.0.1", port), (gateway, other[1]), ("169.254.169.254", 80)]
        if lan:
            shut += [(lan, port), (lan.rsplit(".", 1)[0] + ".1", 80), (lan.rsplit(".", 1)[0] + ".1", 53)]
        for name in ("nat", "none"):
            for to in shut:
                ok(not connects(e, name, *to), f"{name} reaches", to)
        ok(not connects(e, "none", "1.1.1.1", 443), "a server without egress gets out")
    finally:
        srv.shutdown()
        e.run("kill", "--all")


def group(e):
    """A proxy reaches its backends' game port and nothing else, and nobody reaches anything without a
    group; players come through it, and their connections last as long as the link between the two."""
    build(e, BACKEND, BACKEND_RECIPE, {"paper-global.yml": BACKEND_CONFIG})
    build(e, PROXY, PROXY_RECIPE, {"forwarding.secret": SECRET})
    e.run("volumes", "rm", "--force", "mac-it-games", code=None)
    e.spawn(BACKEND, "lobby")
    games = e.spawn(BACKEND, "games", "--volume", "mac-it-games", "--timeout", "120s")
    proxy = e.spawn(PROXY, "proxy")
    e.spawn(PLAIN, "other")
    one, two = "172.16.1.1", "172.16.1.2"
    names = ("lobby", "games", "proxy", "other")
    for n in names:
        ok(connects(e, n, "127.0.0.1"), f"{n} can't reach its own game port")
        ok(not connects(e, n, one), f"{n} reaches a service address without a group")
    net = e.json("network", "create", "it", "--proxy", "proxy", "--backend", "lobby=lobby")
    ok(net["members"][1]["address"] == f"{one}:25565", "the backend's service address", net)
    ok(connects(e, "proxy", one), "the proxy doesn't reach its backend")
    direct = int(game(games).split(":")[1])
    for to in ((one, 25575), (one, 80), (two, 25565), ("172.16.0.1", 25565), ("172.16.0.1", direct), ("127.0.0.1", direct)):
        ok(not connects(e, "proxy", *to), "the proxy reaches", to)
    for n in ("lobby", "games", "other"):
        for to in ((one, 25565), (two, 25565), ("172.16.0.1", int(game(proxy).split(":")[1]))):
            ok(not connects(e, n, *to), f"{n} reaches", to)
    r = e.run("network", "create", "it2", "--proxy", "other", "--backend", "x=lobby", code=None)
    ok(r.returncode != 0 and "network it" in r.stderr, "a server in two groups", r.stderr)

    # Players join the backend through the proxy.
    def joins(name, through="proxy"):
        p = Player(game(e.get(through)), name, "--no-transfer")
        p.event("play", 1)
        return p

    def ends(p, secs=15):
        try:
            until(lambda: p.p.poll() is not None, f"{p.p.args[5]} is hung up on", secs)
        finally:
            p.p.kill()

    ada = joins("Ada")
    e.run("exec", "lobby", "list", "--expect", "Ada")
    ok("Ada[/172.16.0.1:" in re.sub(r"\x1b\[[0-9;]*m", "", e.run("logs", "--raw", "lobby").stdout), "Ada's address")
    ok(ada.p.poll() is None, "Ada left")

    # The backend is reset while Ada plays: that ends, and the next one has its address.
    now = e.one("reset", "lobby")
    ends(ada)
    m = e.json("network", "inspect", "it")["members"][1]
    ok((m["instance"], m["address"]) == (now["id"], f"{one}:25565"), "the backend's successor", m)
    bob = joins("Bob")
    e.run("exec", "lobby", "list", "--expect", "Bob")
    # So is the proxy: its next program knows its backends.
    e.run("reset", "proxy")
    ends(bob)
    cy = joins("Cy")
    e.run("exec", "lobby", "list", "--expect", "Cy")

    # The end of the group is the end of what went through it, for the backend too.
    t = time.monotonic()
    e.run("network", "rm", "it")
    ends(cy)
    measured["group_end_ms"] = round((time.monotonic() - t) * 1e3)
    until(lambda: "0 of a max" in e.run("exec", "lobby", "list", "--expect", "of a max").stdout, "the backend hears of it")
    ok(not connects(e, "proxy", one), "the proxy reaches a backend after its group's end")

    # Two backends, one of which goes.
    e.run("network", "create", "it", "--proxy", "proxy", "--backend", "lobby=lobby", "--backend", "games=games")
    ok(connects(e, "proxy", one) and connects(e, "proxy", two), "the proxy doesn't reach both")
    ok(not connects(e, "lobby", two) and not connects(e, "games", one), "backends reach each other")
    dan = joins("Dan")
    e.run("kill", "lobby")
    ok(not connects(e, "proxy", one) and connects(e, "proxy", two), "the wrong one went")
    dan.p.kill()
    eve = joins("Eve")
    e.run("exec", "games", "list", "--expect", "Eve")
    # No world is put to sleep under her: that she came through the proxy makes no difference.
    r = e.run("hibernate", "games", code=None)
    ok(r.returncode != 0 and "1 connected player" in r.stderr, "a world sleeps with a player on it", r.stderr)
    ok(eve.p.poll() is None and e.get("games")["state"] == "ready", "Eve left")

    # A proxy's snapshot that was taken in one group works in another, by the same addresses; and the proxy
    # itself goes on as before.
    eve.leave()
    e.run("snapshots", "rm", "mac-it-proxy-live", code=None)
    e.run("snap", "proxy", "--name", "mac-it-proxy-live")
    ok(connects(e, "proxy", two), "a proxy lost its backend with its snapshot")
    e.run("kill", "other")
    e.spawn("mac-it-proxy-live", "proxy2")
    ok(not connects(e, "proxy2", two), "a snapshot brought its group along")
    e.run("network", "rm", "it")
    e.run("network", "create", "again", "--proxy", "proxy2", "--proxy", "proxy", "--backend", "lobby=games")
    for n in ("proxy2", "proxy"):
        ok(connects(e, n, one) and not connects(e, n, two), f"{n} in another group, with two proxies")
    finn = joins("Finn", "proxy2")
    e.run("exec", "games", "list", "--expect", "Finn")
    # Their backend crashes: that is the end of it for both.
    os.kill(e.get("games")["pid"], signal.SIGKILL)
    ends(finn)
    until(lambda: e.json("network", "inspect", "again")["members"][2]["slot"] is None, "it has no VM any more")
    ok(not connects(e, "proxy2", one) and not connects(e, "proxy", one), "a proxy reaches a backend that crashed")

    # Nothing outlives the daemon, not even one that is killed.
    e.end_daemon(signal.SIGKILL)
    until(lambda: not e.vms(), "the VMs die with a daemon that is killed")
    ok(e.json("network", "ls") == [], "a group after a crash")
    e.run("snapshots", "rm", "mac-it-proxy-live")
    e.run("volumes", "rm", "--force", "mac-it-games")

    # Asleep, a member is reached by nobody; awake, it has its place again, whichever of the two it is.
    # (Velocity has no world to sleep with, but any server may be a proxy.)
    for n in ("front", "back"):
        e.run("volumes", "rm", "--force", f"mac-it-{n}", code=None)
        e.spawn(PLAIN, n, "--volume", f"mac-it-{n}", "--timeout", "120s")
    e.run("network", "create", "it", "--proxy", "front", "--backend", "lobby=back")
    for n in ("back", "front"):
        ok(connects(e, "front", one), f"no connection before {n} sleeps")
        e.run("hibernate", n, timeout=120)
        ok(n == "front" or not connects(e, "front", one), "the proxy reaches a backend that sleeps")
        e.run("wake", n, timeout=120)
    ok(connects(e, "front", one), "no connection after both slept")
    # A proxy whose program doesn't hear that its group is over is ended, and nobody else waits for it.
    pid = e.get("front")["pid"]
    os.kill(pid, signal.SIGSTOP)
    with concurrent.futures.ThreadPoolExecutor(1) as pool:
        gone = pool.submit(e.run, "network", "rm", "it")
        until(lambda: not e.json("network", "ls"), "the group is over")
        t = time.monotonic()
        e.spawn(PLAIN, "third")
        ok(time.monotonic() - t < 3 and not gone.done(), "a new server waits for a program that hangs")
        gone.result(30)
    until(lambda: pid not in e.vms(), "the program that hangs is ended", 5)
    why = until(lambda: e.get("front").get("error"), "its server ends")
    ok("didn't take a change of its network" in why["message"], "why it ended", why)
    e.run("exec", "back", "list", "--expect", "There are 0 of a max")

    # A daemon without a server stays for a group, which nobody else knows.
    e.run("network", "create", "last", "--proxy", "third", "--backend", "lobby=back")
    e.run("kill", "--all")
    until(lambda: not e.health()["disk_tiers_pending"], "the snapshots are on the disk", 60)
    ok(e.health()["busy"], "a daemon would end, and its group with it")
    e.run("network", "rm", "last")
    ok(not e.health()["busy"], "what is there to do?", e.health())
    for n in ("front", "back"):
        e.run("volumes", "rm", f"mac-it-{n}")
    # Nobody else wants its snapshots: `full_disk` would copy them.
    for n in (PROXY, BACKEND):
        e.run("snapshots", "rm", n)
    e.run("snapshots", "prune")


def prune(e):
    """A prune takes what is no longer wanted and leaves what is."""
    e.spawn(PLAIN, "p")
    e.run("snap", "p", "--name", "mac-it-old")
    e.run("kill", "p")
    e.run("snapshots", "rm", "mac-it-old")
    e.run("snapshots", "prune")
    left = {s.get("name") for s in e.json("snapshots", "ls")}
    ok({PLAIN, ONLINE} <= left and "mac-it-old" not in left, "the snapshots after a prune", left)
    hot = os.listdir(os.path.join(e.home, "hot"))
    ok(len(hot) <= len(left) + 1, "memory files left behind", hot)
    e.spawn(PLAIN, "p")
    e.run("kill", "p")


@contextlib.contextmanager
def small_disk(gib):
    """A disk of its own, an image that takes up what is written to it."""
    d = tempfile.mkdtemp(prefix="mac-it-", dir="/private/tmp")
    image, at = f"{d}/disk.sparseimage", f"{d}/m"
    tool = lambda *a: subprocess.run(["hdiutil", *a, "-quiet"], check=True)  # noqa: E731
    try:
        tool("create", "-size", f"{gib}g", "-type", "SPARSE", "-fs", "APFS", "-volname", "mac-it", image)
        tool("attach", image, "-nobrowse", "-mountpoint", at)
        try:
            yield at
        finally:
            tool("detach", at, "-force")
    finally:
        shutil.rmtree(d)


def leave_free(disk, mib):
    """Takes all but `mib` of the free space of `disk`, with a file whose path this returns."""
    path = f"{disk}/filler"
    with open(path, "wb") as f:

        def left():
            st = os.statvfs(disk)
            return st.f_bavail * st.f_frsize - (mib << 20)

        while left() > 1 << 20:
            # At most five sixths of what is free are given at once. (fstore_t: F_ALLOCATEALL, F_PEOFPOSMODE)
            fcntl.fcntl(f, 42, struct.pack("<Iiqqq", 4, 3, 0, left() // 2, 0))
    return path


def full_disk(e):
    """What a sleeping world or a snapshot needs of a full disk, the memory files that nothing uses
    make room for; what doesn't fit all the same is refused, and the server runs on."""
    e.end_daemon()
    with small_disk(8) as disk:
        home = f"{disk}/home"
        os.mkdir(home)
        # (Without its holes: with them a file takes `cp` many times as long.)
        for d in ("runtime", "images", "snapshots"):
            subprocess.run(["cp", "-RS", f"{e.home}/{d}", home], check=True)
        # Files are recorded with their full paths.
        for m in glob.glob(f"{home}/**/*.json", recursive=True):
            with open(m) as was:
                text = was.read().replace(e.home, home)
            os.chmod(m, 0o644)
            with open(m, "w") as now:
                now.write(text)
        f = Engine(e.exe, home)
        hot = lambda: set(os.listdir(f"{home}/hot"))  # noqa: E731
        try:
            f.spawn(ONLINE, "once")
            f.run("kill", "once")
            f.spawn(PLAIN, "f", "--volume", "world", "--timeout", "120s")
            mark(f, "f")
            idle = hot()
            ok(len(idle) == 1, "the memory file of a server that ended", idle)
            filler = leave_free(disk, 2000)
            f.run("hibernate", "f")
            ok(not idle & hot(), "it is still there", idle, hot())
            woken = f.json("wake", "f")
            ok("step" in woken["timings_ms"], "not from its snapshot", woken)
            kept(f, "f")
            os.unlink(filler)
            filler = leave_free(disk, 700)
            r = f.run("--json", "hibernate", "f", code=None)
            ok(r.returncode and "capacity_exhausted" in r.stdout + r.stderr, "it fit?", r.stdout[-600:], r.stderr[-600:])
            kept(f, "f")
            os.unlink(filler)
            f.run("hibernate", "f")
            f.run("wake", "f")
            kept(f, "f")
        finally:
            f.run("kill", "--all", code=None)
            f.end_daemon()
            # The one that a new daemon runs to have macOS look the program over first.
            until(lambda: not f.vms(), "its VM hosts end", 60)
        # Uninstalled, nothing of Propel's is left there, and what isn't Propel's is.
        with open(f"{home}/mine.txt", "w") as mine:
            mine.write("not Propel's")
        f.run("ls")
        f.run("uninstall", "--force", "--purge")
        until(lambda: not f.daemon() and not f.vms(), "the daemon ends with its files", 60)
        ok(os.listdir(home) == ["mine.txt"], "left behind", os.listdir(home))


def daemon(e):
    """Commands start the daemon, one between them; it dies with its VMs and is started again."""
    e.end_daemon()
    ok(not e.vms(), "VMs outlive a daemon that was told to end")
    t = time.monotonic()
    e.run("ls")
    measured["daemon_start_ms"] = round((time.monotonic() - t) * 1e3)
    e.end_daemon()
    t = time.monotonic()
    e.spawn(PLAIN, "first")
    measured["daemon_and_server_ms"] = round((time.monotonic() - t) * 1e3)
    e.run("kill", "--all")
    e.end_daemon()
    with concurrent.futures.ThreadPoolExecutor(6) as pool:
        got = list(pool.map(lambda k: e.spawn(PLAIN, f"at-once{k}"), range(6)))
    ok(len({i["id"] for i in got}) == 6 and len(e.json("ls")) == 6, "six daemons, or fewer servers", got)
    e.end_daemon(signal.SIGKILL)
    until(lambda: not e.vms(), "the VMs die with a daemon that is killed")
    ok(e.json("ls") == [], "servers after a crash")
    e.spawn(PLAIN, "after")
    e.run("exec", "after", "list", "--expect", "There are 0 of a max")
    e.run("kill", "after")
    # Told to end with a world in use, it saves that first.
    e.run("volumes", "rm", "--force", "mac-it-ended", code=None)
    e.spawn(PLAIN, "u", "--volume", "mac-it-ended", "--timeout", "120s")
    mark(e, "u")
    e.end_daemon()
    ok(not e.vms(), "a world's VM outlives a daemon that was told to end")
    e.run("wake", "u", timeout=120)
    kept(e, "u")
    e.run("kill", "u")
    e.run("volumes", "rm", "mac-it-ended")


def ending(e):
    """Commands that come just as the daemon ends get their answer, from it or from the next one."""
    e.run("ls")
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        for k in range(60):
            asked = [pool.submit(e.run, "ls", code=None, timeout=60) for _ in range(8)]
            time.sleep(k % 20 / 1000)
            pid = e.daemon()
            if pid:
                os.kill(pid, signal.SIGTERM)
            for r in asked:
                ok(r.result().returncode == 0, f"cut off in round {k}", r.result().stderr[-600:])


def commands(e):
    """What only asks is quick."""
    e.run("ls")
    ms = []
    for _ in range(20):
        t = time.monotonic()
        e.run("ls")
        ms.append((time.monotonic() - t) * 1e3)
    measured["ls_ms"] = round(statistics.median(ms), 1)
    ok(statistics.median(ms) < 100, "slow commands", ms)


TESTS = [
    start, reset, checkpoint, volume, damaged, metadata, egress, group, prune, full_disk, daemon, ending, commands
]


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    ap.add_argument("engine")
    ap.add_argument("--home", default="/tmp/propel-it-mac")
    ap.add_argument("--e2fsprogs", metavar="ARCHIVE", help="one of third_party/e2fsprogs/build.sh, as if it "
                    "had been downloaded: for a pin that isn't published yet")
    ap.add_argument("tests", nargs="*", metavar="NAME", help=" ".join(t.__name__ for t in TESTS))
    a = ap.parse_args()
    unknown = set(a.tests) - {t.__name__ for t in TESTS}
    if unknown:
        ap.error("no such test: " + " ".join(sorted(unknown)))
    home = os.path.realpath(a.home)
    os.makedirs(home, exist_ok=True)
    e = Engine(os.path.realpath(a.engine), home)
    if a.e2fsprogs:
        with open(a.e2fsprogs, "rb") as f:
            e.archive = hashlib.sha256(f.read()).hexdigest()
        os.makedirs(os.path.join(home, "runtime/dl"), exist_ok=True)
        shutil.copyfile(a.e2fsprogs, os.path.join(home, "runtime/dl", e.archive))
    chip = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
    failed = []
    for t in [setup, *(t for t in TESTS if not a.tests or t.__name__ in a.tests)]:
        began = time.monotonic()
        try:
            t(e)
            print(f"ok    {t.__name__:<11} {time.monotonic() - began:6.1f} s", flush=True)
        except Exception as x:  # noqa: BLE001 - each test's failure is told, and the next one runs
            failed.append(t.__name__)
            print(f"FAIL  {t.__name__:<11} {x if isinstance(x, Failed) else traceback.format_exc()}", flush=True)
            if t is setup:
                break
            e.run("kill", "--all", code=None)
    e.end_daemon()
    print(json.dumps({"it": "mac", "chip": chip, "failed": failed, **measured}))
    sys.exit(bool(failed))


if __name__ == "__main__":
    main()
