#!/usr/bin/env python3
"""A minimal offline-mode Minecraft client for the zero-kick reset IT (run.sh it13), stdlib only.

It joins ADDR as NAME into Play, waits for a `ClientboundTransferPacket`, reconnects to the host
and port the packet names with handshake intent 3 (transfer), and joins into Play again; then it
stays (answering keep-alives) until the file STOP exists. Each step is a JSON line on stdout:

  {"event": "play", "n": 1, "protocol": 777, "t": …}         joined (n = 1, then 2 after the transfer)
  {"event": "transfer", "host": "127.0.0.1", "port": 25600, "t": …}
  {"event": "stage", "n": 1, "stage": "slp", "t": …}                the status ping starts (the first event)
  {"event": "stage", "n": 1 | 2, "stage": "connected" | "login_finished" | "configured", "t": …}
  {"event": "kicked", "reason": …}  /  {"event": "error", "error": …}  (and exit 1)

With `--ping N` it only pings: N Server List Pings in a row (handshake, status request, ping,
pong; one connection each), then `{"event": "pings", "ms": [...], "status": {...}}` (each
exchange's wall time, and the last status JSON).

With `--online URL --ca CA_PEM` the server is in online mode: the client answers the Encryption
Request as the vanilla one does (RSA-encrypts a random shared secret and the verify token with
the server's key, tells the session server at URL — a mock, trusted through CA_PEM — that it
joins the server hash, then AES/CFB8 both ways), so the server's `hasJoined` check passes.
A Login `Disconnect` (the wake-on-join gateway's messages too) is `kicked` with its JSON reason.

`t` is time.monotonic() in seconds. The packet ids are Paper 26.3's (protocol 777), from the
server's own `--reports` (packets.json): a server on another protocol is refused, so a Paper bump
fails here first, asking for this table to be updated. With `--packets FILE` the ids are those of that
packets.json, and the server may speak any protocol.

Login: Handshake → Login Start → (Set Compression) → Login Success → Login Acknowledged. Since Minecraft 26.4
Set Compression only says from which size on, and it starts after Login Acknowledged, if Login Success says so
(`ANNOUNCED`; online mode has changed too, which this client doesn't know).
Configuration: Known Packs ↔ Known Packs, keep-alive/ping answered, Finish Configuration →
Acknowledge Finish Configuration. Play: Login (join game) is "in Play".
"""

import argparse
import hashlib
import json
import os
import select
import socket
import struct
import sys
import time
import zlib

PROTOCOL = 777  # Minecraft / Paper 26.3

# Login, clientbound / serverbound.
L_DISCONNECT, L_HELLO, L_FINISHED, L_COMPRESSION, L_CUSTOM_QUERY, L_COOKIE_REQUEST = 0x00, 0x01, 0x02, 0x03, 0x04, 0x05
LS_HELLO, LS_KEY, LS_CUSTOM_QUERY_ANSWER, LS_ACKNOWLEDGED, LS_COOKIE_RESPONSE = 0x00, 0x01, 0x02, 0x03, 0x04
# Configuration.
C_COOKIE_REQUEST, C_DISCONNECT, C_FINISH, C_KEEP_ALIVE, C_PING, C_KNOWN_PACKS, C_CODE_OF_CONDUCT = (
    0x00, 0x02, 0x03, 0x04, 0x05, 0x0F, 0x14)
CS_CLIENT_INFORMATION, CS_COOKIE_RESPONSE, CS_FINISH, CS_KEEP_ALIVE, CS_PONG, CS_KNOWN_PACKS, CS_ACCEPT_COC = (
    0x00, 0x01, 0x03, 0x04, 0x05, 0x07, 0x09)
# Play.
P_DISCONNECT, P_KEEP_ALIVE, P_LOGIN, P_PING, P_TRANSFER = 0x20, 0x2D, 0x32, 0x3E, 0x84
PS_KEEP_ALIVE, PS_PONG = 0x1C, 0x2D
# Whether what a login turns on is announced first, and the bit in the last byte of Login Success for compression.
ANNOUNCED, WITH_COMPRESSION = False, 2

# What packets.json calls them, by phase and direction (`minecraft:…`): a `/` is before what 26.4 calls it.
PACKETS = {
    ("login", "clientbound"): "L_ DISCONNECT=login_disconnect HELLO=hello/key FINISHED=login_finished COMPRESSION=login_compression/setup_compression "
                              "CUSTOM_QUERY=custom_query COOKIE_REQUEST=cookie_request",
    ("login", "serverbound"): "LS_ HELLO=hello KEY=key CUSTOM_QUERY_ANSWER=custom_query_answer "
                              "ACKNOWLEDGED=login_acknowledged COOKIE_RESPONSE=cookie_response",
    ("configuration", "clientbound"): "C_ COOKIE_REQUEST=cookie_request DISCONNECT=disconnect FINISH=finish_configuration "
                                      "KEEP_ALIVE=keep_alive PING=ping KNOWN_PACKS=select_known_packs "
                                      "CODE_OF_CONDUCT=code_of_conduct",
    ("configuration", "serverbound"): "CS_ CLIENT_INFORMATION=client_information COOKIE_RESPONSE=cookie_response "
                                      "FINISH=finish_configuration KEEP_ALIVE=keep_alive PONG=pong "
                                      "KNOWN_PACKS=select_known_packs ACCEPT_COC=accept_code_of_conduct",
    ("play", "clientbound"): "P_ DISCONNECT=disconnect KEEP_ALIVE=keep_alive LOGIN=login PING=ping TRANSFER=transfer",
    ("play", "serverbound"): "PS_ KEEP_ALIVE=keep_alive PONG=pong",
}


def packet_ids(path):
    """The constants above, as the packets.json at `path` has them."""
    with open(path) as f:
        report = json.load(f)
    ids = {}
    for (phase, direction), names in PACKETS.items():
        prefix, *names = names.split()
        for ours, theirs in (n.split("=") for n in names):
            there = report[phase][direction]
            name = next((n for n in theirs.split("/") if "minecraft:" + n in there), None)
            if not name:
                raise ValueError(f"no {theirs} among the {direction} packets of {phase}: {', '.join(there)}")
            ids[prefix + ours] = there["minecraft:" + name]["protocol_id"]
    return {**ids, "ANNOUNCED": "minecraft:apply_options" in report["login"]["clientbound"]}


class Kicked(Exception):
    pass


def varint(v):
    v &= 0xFFFFFFFF
    out = bytearray()
    while True:
        b = v & 0x7F
        v >>= 7
        if v:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def read_varint(buf, at=0):
    v = 0
    for i in range(5):
        b = buf[at]
        at += 1
        v |= (b & 0x7F) << (7 * i)
        if not b & 0x80:
            if v & 0x80000000:
                v -= 1 << 32
            return v, at
    raise ValueError("VarInt too long")


def string(s):
    b = s.encode()
    return varint(len(b)) + b


def read_string(buf, at=0):
    n, at = read_varint(buf, at)
    return buf[at:at + n].decode(errors="replace"), at + n


def offline_uuid(name):
    h = bytearray(hashlib.md5(("OfflinePlayer:" + name).encode()).digest())
    h[6] = (h[6] & 0x0F) | 0x30
    h[8] = (h[8] & 0x3F) | 0x80
    return bytes(h)


def read_bytes(buf, at=0):
    n, at = read_varint(buf, at)
    return buf[at:at + n], at + n


def server_hash(server_id, secret, public_key):
    """The vanilla client's server hash: SHA-1 as a signed (two's complement) hex number."""
    d = hashlib.sha1(server_id.encode() + secret + public_key).digest()
    n = int.from_bytes(d, "big", signed=True)
    return ("-" if n < 0 else "") + format(abs(n), "x")


class Conn:
    def __init__(self, host, port, timeout):
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.threshold = -1
        self.enc = self.dec = None

    def encrypt(self, secret):
        """AES/CFB8 with the shared secret as key and IV, both ways, from now on."""
        from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

        self.enc = Cipher(algorithms.AES(secret), modes.CFB8(secret)).encryptor()
        self.dec = Cipher(algorithms.AES(secret), modes.CFB8(secret)).decryptor()

    def recv_exact(self, n):
        out = bytearray()
        while len(out) < n:
            chunk = self.sock.recv(n - len(out))
            if not chunk:
                raise ConnectionError("the server closed the connection")
            out += self.dec.update(chunk) if self.dec else chunk
        return bytes(out)

    def recv_varint(self):
        v = 0
        for i in range(5):
            b = self.recv_exact(1)[0]
            v |= (b & 0x7F) << (7 * i)
            if not b & 0x80:
                return v
        raise ValueError("VarInt too long")

    def send(self, pid, payload=b""):
        body = varint(pid) + payload
        if self.threshold >= 0:
            if len(body) >= self.threshold:
                body = varint(len(body)) + zlib.compress(body)
            else:
                body = varint(0) + body
        data = varint(len(body)) + body
        self.sock.sendall(self.enc.update(data) if self.enc else data)

    def recv(self):
        data = self.recv_exact(self.recv_varint())
        if self.threshold >= 0:
            size, at = read_varint(data)
            data = zlib.decompress(data[at:]) if size else data[at:]
        pid, at = read_varint(data)
        return pid, data[at:]

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


def emit(**kv):
    kv["t"] = time.monotonic()
    print(json.dumps(kv), flush=True)


def status_protocol(host, port, timeout, ours=-1):
    """The server's protocol. A proxy that speaks several answers with `ours` if that is one of them."""
    c = Conn(host, port, timeout)
    try:
        c.sock.sendall(frame(0, varint(ours) + string(host) + struct.pack(">H", port) + varint(1)) + frame(0))
        pid, payload = c.recv()
        if pid != 0:
            raise ValueError("status answered with packet %#x" % pid)
        return json.loads(read_string(payload)[0])["version"]["protocol"]
    finally:
        c.close()


def pings(host, port, n, timeout):
    """N Server List Pings, one connection each: the wall ms of each and the last status."""
    out, status = [], None
    for i in range(n):
        t0 = time.perf_counter()
        c = Conn(host, port, timeout)
        try:
            c.sock.sendall(frame(0, varint(PROTOCOL) + string(host) + struct.pack(">H", port) + varint(1)) + frame(0))
            pid, payload = c.recv()
            if pid != 0:
                raise ValueError("status answered with packet %#x" % pid)
            token = struct.pack(">q", i)
            c.sock.sendall(frame(1, token))
            pid, pong = c.recv()
            if (pid, pong) != (1, token):
                raise ValueError("pong %#x %r" % (pid, pong))
            out.append((time.perf_counter() - t0) * 1000)
            status = json.loads(read_string(payload)[0])
        finally:
            c.close()
    return out, status


def online_key(c, p, name, online, ca):
    """Answers an Encryption Request as an online-mode client: joins the server hash at the
    session server, sends the encrypted secret and token, then encrypts the connection."""
    import ssl
    import urllib.request

    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import padding

    server_id, at = read_string(p)
    public_key, at = read_bytes(p, at)
    token, at = read_bytes(p, at)
    secret = os.urandom(16)
    body = json.dumps({"accessToken": "propel-it", "selectedProfile": offline_uuid(name).hex(),
                       "serverId": server_hash(server_id, secret, public_key)}).encode()
    req = urllib.request.Request(online + "/session/minecraft/join", data=body,
                                 headers={"Content-Type": "application/json"}, method="POST")
    ctx = ssl.create_default_context(cafile=ca)
    ctx.verify_flags &= ~ssl.VERIFY_X509_STRICT  # the IT CA is minimal (no key usage)
    with urllib.request.urlopen(req, timeout=10, context=ctx) as r:
        if r.status not in (200, 204):
            raise RuntimeError("the session server answered the join with %d" % r.status)
    key = serialization.load_der_public_key(public_key)
    enc_secret = key.encrypt(secret, padding.PKCS1v15())
    enc_token = key.encrypt(token, padding.PKCS1v15())
    c.send(LS_KEY, varint(len(enc_secret)) + enc_secret + varint(len(enc_token)) + enc_token)
    c.encrypt(secret)


def frame(pid, payload=b""):
    body = varint(pid) + payload
    return varint(len(body)) + body


def join(host, port, name, intent, timeout, n, online=None, ca=None, address=None):
    """Logs in and configures; returns the connection once in Play (after the Login packet).
    Each stage is a `stage` event (n, name), to see where a slow join spends its time. `address` is what it says that
    it connects to, if not `host`."""
    c = Conn(host, port, timeout)
    emit(event="stage", n=n, stage="connected")
    c.send(0x00, varint(PROTOCOL) + string(address or host) + struct.pack(">H", port) + varint(intent))
    c.send(LS_HELLO, string(name) + offline_uuid(name))
    # Login.
    announced = -1
    while True:
        pid, p = c.recv()
        if pid == L_COMPRESSION:
            announced = read_varint(p)[0]
            if not ANNOUNCED:
                c.threshold = announced
        elif pid == L_FINISHED:
            emit(event="stage", n=n, stage="login_finished")
            c.send(LS_ACKNOWLEDGED)
            if ANNOUNCED and p[-1] & WITH_COMPRESSION:
                c.threshold = announced
            break
        elif pid == L_DISCONNECT:
            raise Kicked("login: " + read_string(p)[0])
        elif pid == L_HELLO:
            if not online:
                raise Kicked("the server is in online mode")
            online_key(c, p, name, online, ca)
            emit(event="stage", n=n, stage="encrypted")
        elif pid == L_CUSTOM_QUERY:
            c.send(LS_CUSTOM_QUERY_ANSWER, varint(read_varint(p)[0]) + b"\x00")
        elif pid == L_COOKIE_REQUEST:
            c.send(LS_COOKIE_RESPONSE, string(read_string(p)[0]) + b"\x00")
    # Configuration.
    c.send(CS_CLIENT_INFORMATION,
           string("en_us") + bytes([2]) + varint(0) + b"\x01" + bytes([0x7F]) + varint(1) + b"\x00\x01" + varint(0))
    while True:
        pid, p = c.recv()
        if pid == C_KNOWN_PACKS:
            c.send(CS_KNOWN_PACKS, p)  # the same packs: this client "has" the server's own
        elif pid == C_KEEP_ALIVE:
            c.send(CS_KEEP_ALIVE, p)
        elif pid == C_PING:
            c.send(CS_PONG, p)
        elif pid == C_CODE_OF_CONDUCT:
            c.send(CS_ACCEPT_COC)
        elif pid == C_COOKIE_REQUEST:
            c.send(CS_COOKIE_RESPONSE, string(read_string(p)[0]) + b"\x00")
        elif pid == C_DISCONNECT:
            raise Kicked("configuration: %r" % p[:200])
        elif pid == C_FINISH:
            emit(event="stage", n=n, stage="configured")
            c.send(CS_FINISH)
            break
    # Play: the Login packet means we are in.
    while True:
        pid, p = c.recv()
        if pid == P_LOGIN:
            return c
        if pid == P_DISCONNECT:
            raise Kicked("play: %r" % p[:200])
        if pid == P_KEEP_ALIVE:
            c.send(PS_KEEP_ALIVE, p)


def rejoin(host, port, name, online, ca):
    """A transfer's join (n = 2). A proxy that sent the transfer itself may not have dropped the
    session just closed when the new login arrives (Velocity: "already connected"): a vanilla
    client is never that quick, so that refusal is retried for up to 5 s."""
    deadline = time.monotonic() + 5
    while True:
        try:
            return join(host, port, name, 3, 30, 2, online, ca)
        except Kicked as e:
            if "already connected" not in str(e) or time.monotonic() > deadline:
                raise
            emit(event="retry", n=2, reason=str(e))
            time.sleep(0.2)


def serve_play(c, until):
    """Answers keep-alives and pings until `until()` says stop; returns a transfer's
    (host, port) if one arrives first."""
    # Poll between packets only: a timeout inside one would drop the bytes read so far and
    # desynchronise the stream (a stalled nested-virt runner can pause mid-chunk).
    c.sock.settimeout(30)
    while not until():
        if not select.select([c.sock], [], [], 0.2)[0]:
            continue
        pid, p = c.recv()
        if pid == P_TRANSFER:
            host, at = read_string(p)
            port, _ = read_varint(p, at)
            return host, port
        if pid == P_KEEP_ALIVE:
            c.send(PS_KEEP_ALIVE, p)
        elif pid == P_PING:
            c.send(PS_PONG, p)
        elif pid == P_DISCONNECT:
            raise Kicked("play: %r" % p[:200])
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--addr", required=True, help="HOST:PORT")
    ap.add_argument("--name", required=True)
    ap.add_argument("--stop", required=True, help="exit once this file exists")
    ap.add_argument("--transfer-timeout", type=float, default=120.0)
    ap.add_argument("--no-transfer", action="store_true", help="join, then stay until STOP")
    ap.add_argument("--ping", type=int, default=0, help="only ping N times, then exit")
    ap.add_argument("--online", help="the session server's URL (an online-mode server)")
    ap.add_argument("--ca", help="the CA the session server's certificate chains to")
    ap.add_argument("--no-slp", action="store_true", help="log in without a status ping first")
    ap.add_argument("--packets", help="the server's packets.json, for another protocol than %d" % PROTOCOL)
    ap.add_argument("--properties", help="what the first login adds to the address, as clients do since 26.4 (`_o=example.com:25565`)")
    a = ap.parse_args()
    host, port = a.addr.rsplit(":", 1)
    port = int(port)

    def stopped():
        return os.path.exists(a.stop)

    try:
        if a.packets:
            globals().update(packet_ids(a.packets), PROTOCOL=status_protocol(host, port, 10))
        if a.ping:
            ms, status = pings(host, port, a.ping, 10)
            emit(event="pings", ms=ms, status=status)
            return
        proto = PROTOCOL
        if not a.no_slp:
            emit(event="stage", n=1, stage="slp")
            proto = status_protocol(host, port, 10, PROTOCOL)
            if proto != PROTOCOL:
                raise RuntimeError("the server speaks protocol %d; this client's packet ids are for %d" % (proto, PROTOCOL))
        # A login woken on join waits for the server: give it the gateway's longest hold and then
        # some.
        c = join(host, port, a.name, 2, 90, 1, a.online, a.ca, f"{host}?{a.properties}" if a.properties else None)
        emit(event="play", n=1, protocol=proto)
        if a.no_transfer:
            serve_play(c, stopped)
            c.close()
            return
        deadline = time.monotonic() + a.transfer_timeout
        to = serve_play(c, lambda: stopped() or time.monotonic() > deadline)
        if to is None:
            raise RuntimeError("no transfer within %.0f s" % a.transfer_timeout)
        emit(event="transfer", host=to[0], port=to[1])
        # As the vanilla client does: leave, then connect where the packet says, intent 3.
        c.close()
        c = rejoin(to[0], to[1], a.name, a.online, a.ca)
        emit(event="play", n=2, protocol=proto)
        serve_play(c, stopped)
        c.close()
    except Kicked as e:
        emit(event="kicked", reason=str(e))
        sys.exit(1)
    except Exception as e:  # noqa: BLE001 — report anything, then fail
        emit(event="error", error="%s: %s" % (type(e).__name__, e))
        sys.exit(1)


if __name__ == "__main__":
    main()
