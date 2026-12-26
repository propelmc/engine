"""What the tests in Python share: `propel-engine` as they run it, and how they say that one failed."""

import contextlib
import http.client
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))


class Failed(Exception):
    pass


def ok(cond, what, *more):
    if not cond:
        raise Failed(" ".join([what, *(repr(m) for m in more)]))


def until(cond, what, secs=10, every=0.01):
    end = time.monotonic() + secs
    while True:
        got = cond()
        if got:
            return got
        ok(time.monotonic() < end, f"not within {secs} s: {what}")
        time.sleep(every)


class Engine:
    """The program at `exe`, with the daemon of `home`, or without one the system's."""

    def __init__(self, exe, home=None):
        self.exe, self.home = exe, home
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("PROPEL_")}
        if home:
            self.env["PROPEL_HOME"] = home
            self.env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"  # macOS' own programs, nobody else's
        self.socket = os.path.join(home, "run/propel.sock") if home else "/run/propel/propel.sock"

    def run(self, *args, code=0, timeout=300):
        r = subprocess.run([self.exe, *args], env=self.env, capture_output=True, text=True, timeout=timeout)
        ok(code is None or r.returncode == code, f"{args}: exit {r.returncode}", r.stdout[-600:], r.stderr[-900:])
        return r

    def json(self, *args, **kw):
        return json.loads(self.run("--json", *args, **kw).stdout)

    def api(self, method, path, body=None, headers=None, timeout=300):
        """The daemon's answer to one request over its socket: the status and the JSON. A `body` that
        isn't bytes is sent as JSON."""
        c = http.client.HTTPConnection("propel", timeout=timeout)
        c.sock = socket.socket(socket.AF_UNIX)
        c.sock.settimeout(timeout)
        c.sock.connect(self.socket)
        with contextlib.closing(c):
            if not isinstance(body, bytes) and method != "GET":
                body, headers = json.dumps(body or {}).encode(), {"content-type": "application/json"}
            c.request(method, "/v1" + path, body, headers or {})
            r = c.getresponse()
            return r.status, json.loads(r.read())

    def health(self):
        """What the daemon says of itself, which no command prints."""
        return self.api("GET", "/health")[1]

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
            s.connect(self.socket)
            return s.getsockopt(0, 2)  # SOL_LOCAL, LOCAL_PEERPID
        except OSError:
            return None
        finally:
            s.close()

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


def mark(e, name):
    """Puts a block into the world of server `name`, for `kept` to find."""
    e.run("exec", name, "forceload add 0 0", "--expect", "Marked chunk")
    e.run("exec", name, "setblock 0 100 0 minecraft:diamond_block", "--expect", "Changed the block")


def kept(e, name):
    found = "execute if block 0 100 0 minecraft:diamond_block run say KEPT"
    e.run("exec", name, found, "--expect", "KEPT")


def game(i):
    """The address of the server `i` for players on this host."""
    return next(p["host"] for p in i["ports"] if p.get("role") == "game")


class Player:
    """mcjoin.py in the background, with the events it has told so far."""

    def __init__(self, addr, name, *args):
        self.stop = tempfile.mktemp(prefix="propel-it-")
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


def fetch(url, **query):
    """The JSON that a public API answers with."""
    if query:
        url += "?" + urllib.parse.urlencode({k: json.dumps(v) for k, v in query.items()})
    request = urllib.request.Request(url, headers={"User-Agent": "integration-tests"})
    for left in (3, 2, 1, 0):
        try:
            with urllib.request.urlopen(request, timeout=60) as r:
                return json.load(r)
        except OSError as x:  # a refusal too
            ok(left and getattr(x, "code", 500) in (429, *range(500, 600)), f"{url}: {x}")
            time.sleep(20)


def plugin_releases(project, server):
    """The releases of a Modrinth project for Paper servers, the newest first: their ids and what they call
    themselves. Those that say they are for `server`'s version of Minecraft go first, if there are any, and of two
    jars of one release Bukkit's, as a server that runs doesn't load one that is Paper's alone."""
    url = f"https://api.modrinth.com/v2/project/{project}/version"
    minecraft = server.split("@")[1].split("#")[0]
    found = [v for v in fetch(url, loaders=["paper", "bukkit", "spigot"]) if v["version_type"] == "release"]
    found.sort(key=lambda v: v["date_published"], reverse=True)
    found.sort(key=lambda v: (minecraft not in v["game_versions"], "bukkit" not in v["loaders"]))
    return [(v["id"], v["version_number"]) for v in found]
