#!/usr/bin/env python3
"""IT-4's mock network on the host: a DNS server and TLS endpoints a guest with `egress = "nat"`
reaches through its slot's default route (spec §7.2 IT-4).

    mocknet.py serve STATE_DIR      # DNS on 198.18.0.53:53 (UDP+TCP), TLS on .11/.12:443, a mock
                                    #   session server (online mode) on https://198.18.0.13
    mocknet.py ca STATE_DIR         # a test CA (ca.pem, ca.key)
    mocknet.py leaves STATE_DIR TARGET_UNIX_S
                                    # right.pem: valid around TARGET; wrong.pem: expired 1 h before

The zone is STATE_DIR/zone.json ({"name": "ip"}; a missing `*.it.test` name is NXDOMAIN), read
on every query, so a test flips answers while a snapshot sleeps. Every other name goes to
1.1.1.1: the bake boot resolves through the recipe's nameservers too (Paperclip downloads). The TLS endpoints read their leaf
(`right.pem`/`wrong.pem` + key) on every connection.

The session server (IT-18) is the part of Mojang's an online-mode Paper and a client use:
`GET /minecraft/client` (authlib's service discovery, `-Dminecraft.api.discovery.host=` that
URL: discovery-prod.json, the real document captured from
https://discovery.minecraftservices.com/minecraft/client, with every Mojang host rewritten to
this server), `POST /session/minecraft/join` (the client: its profile joins a server hash),
`GET /session/minecraft/hasJoined?username=&serverId=` (the server: 200 and the profile once
joined, else 204), `GET /session/minecraft/profile/{id}` (a profile hasJoined confirmed, else 204)
and `GET /publickeys` (no keys). Its leaf (`ygg.pem`, IP SAN 198.18.0.13) is
made from the CA on start; every request is a JSON line in STATE_DIR/ygg.log. Needs root (port
53, 443) and python3-cryptography.
"""

import datetime
import http.server
import ipaddress
import json
import os
import socket
import socketserver
import ssl
import struct
import sys
import threading

DNS_IP = "198.18.0.53"
UPSTREAM = ("1.1.1.1", 53)
ZONE = "it.test"
TLS = {"198.18.0.11": "right", "198.18.0.12": "wrong"}
YGG_IP = "198.18.0.13"
# The hosts in the captured discovery document that the mock stands in for.
MOJANG_HOSTS = ("https://sessionserver.mojang.com", "https://api.minecraftservices.com", "https://api.mojang.com")


def discovery():
    """The captured production discovery document, its Mojang endpoints pointed at the mock."""
    with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "discovery-prod.json")) as f:
        text = f.read()
    for host in MOJANG_HOSTS:
        text = text.replace(host, "https://" + YGG_IP)
    return json.loads(text)


def zone(state):
    try:
        with open(os.path.join(state, "zone.json")) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def upstream(q):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.settimeout(3)
        s.sendto(q, UPSTREAM)
        return s.recv(65535)


def answer(state, q):
    """A DNS reply to query `q`: A records from the zone, NXDOMAIN (rcode 3) for the rest of
    `it.test`, anything else from upstream."""
    qid, _flags, qd = struct.unpack(">HHH", q[:6])
    i, labels = 12, []
    while q[i]:
        labels.append(q[i + 1 : i + 1 + q[i]].decode("ascii", "replace"))
        i += 1 + q[i]
    qend = i + 5
    name = ".".join(labels).lower()
    qtype = struct.unpack(">H", q[i + 1 : i + 3])[0]
    if name != ZONE and not name.endswith("." + ZONE):
        return upstream(q)
    ip = zone(state).get(name)
    with open(os.path.join(state, "queries.log"), "a") as log:
        log.write(f"{name} {qtype} -> {ip or 'NXDOMAIN'}\n")
    question = q[12:qend]
    if ip is None:
        return struct.pack(">HHHHHH", qid, 0x8183, 1, 0, 0, 0) + question
    if qtype != 1:  # AAAA and others: no data
        return struct.pack(">HHHHHH", qid, 0x8180, 1, 0, 0, 0) + question
    rr = b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 0, 4) + socket.inet_aton(ip)
    return struct.pack(">HHHHHH", qid, 0x8180, 1, 1, 0, 0) + question + rr


def serve(state):
    class Udp(socketserver.BaseRequestHandler):
        def handle(self):
            data, sock = self.request
            try:
                sock.sendto(answer(state, data), self.client_address)
            except OSError:
                pass  # upstream timed out: the client retries

    class Tcp(socketserver.BaseRequestHandler):
        def handle(self):
            n = struct.unpack(">H", self.request.recv(2))[0]
            try:
                r = answer(state, self.request.recv(n))
            except OSError:
                return
            self.request.sendall(struct.pack(">H", len(r)) + r)

    class TlsHandler(socketserver.BaseRequestHandler):
        def handle(self):
            which = TLS[self.server.server_address[0]]
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.load_cert_chain(os.path.join(state, f"{which}.pem"), os.path.join(state, f"{which}.key"))
            try:
                with ctx.wrap_socket(self.request, server_side=True) as s:
                    s.recv(1)
            except (ssl.SSLError, OSError):
                pass

    joined = {}  # server hash -> profile id
    names = {}  # profile id -> the name hasJoined confirmed
    lock = threading.Lock()

    class Ygg(http.server.BaseHTTPRequestHandler):
        # Each connection's TLS handshake runs in its own thread under this deadline (not in
        # `accept`, where one silent client would stall every other).
        timeout = 10

        def log_message(self, *_):
            pass

        def reply(self, code, body=None):
            # Logged before the answer: the IT reads the log as soon as the server acted on it.
            with lock, open(os.path.join(state, "ygg.log"), "a") as log:
                log.write(json.dumps({"method": self.command, "path": self.path, "status": code}) + "\n")
            data = json.dumps(body).encode() if body is not None else b""
            self.send_response(code)
            if body is not None:
                self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):
            if self.path != "/session/minecraft/join":
                return self.reply(404, {"error": "not found"})
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
            with lock:
                joined[body.get("serverId")] = body.get("selectedProfile")
            self.reply(204)

        def do_GET(self):
            from urllib.parse import parse_qs, urlparse

            u = urlparse(self.path)
            if u.path == "/minecraft/client":
                return self.reply(200, discovery())
            if u.path == "/publickeys":
                return self.reply(200, {"profilePropertyKeys": [], "playerCertificateKeys": []})
            prefix = "/session/minecraft/profile/"
            if u.path.startswith(prefix):
                uid = u.path[len(prefix) :]
                with lock:
                    name = names.get(uid)
                if name is None:
                    return self.reply(204)
                return self.reply(200, {"id": uid, "name": name, "properties": []})
            if u.path != "/session/minecraft/hasJoined":
                return self.reply(404, {"error": "not found"})
            q = parse_qs(u.query)
            name, server = q.get("username", [""])[0], q.get("serverId", [""])[0]
            with lock:
                profile = joined.get(server)
                if profile is not None:
                    names[profile] = name
            if profile is None:
                return self.reply(204)
            self.reply(200, {"id": profile, "name": name, "properties": []})

    class YggServer(http.server.ThreadingHTTPServer):
        # HTTPServer's own bind looks its address up in the DNS, which can take longer to
        # time out than `mocknet_up` waits. Nothing here needs the name.
        def server_bind(self):
            socketserver.TCPServer.server_bind(self)
            self.server_name, self.server_port = self.server_address[:2]

    ygg_leaf(state)
    ygg = YggServer((YGG_IP, 443), Ygg)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(os.path.join(state, "ygg.pem"), os.path.join(state, "ygg.key"))
    ygg.socket = ctx.wrap_socket(ygg.socket, server_side=True, do_handshake_on_connect=False)

    socketserver.ThreadingUDPServer.allow_reuse_address = True
    socketserver.ThreadingTCPServer.allow_reuse_address = True
    servers = [socketserver.ThreadingUDPServer((DNS_IP, 53), Udp), socketserver.ThreadingTCPServer((DNS_IP, 53), Tcp)]
    servers += [socketserver.ThreadingTCPServer((ip, 443), TlsHandler) for ip in TLS]
    servers.append(ygg)
    for s in servers:
        threading.Thread(target=s.serve_forever, daemon=True).start()
    print("mocknet: serving", flush=True)
    threading.Event().wait()


def ca(state):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "propel IT CA")])
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(days=1))
        .not_valid_after(now + datetime.timedelta(days=3650))
        .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True)
        .sign(key, hashes.SHA256())
    )
    with open(os.path.join(state, "ca.pem"), "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.PEM))
    with open(os.path.join(state, "ca.key"), "wb") as f:
        f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))


def ygg_leaf(state):
    """The session server's leaf, issued afresh on every start (a kept state dir must never
    serve an expired one): valid a month from now, for its IP and a name."""
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    with open(os.path.join(state, "ca.pem"), "rb") as f:
        ca_cert = x509.load_pem_x509_certificate(f.read())
    with open(os.path.join(state, "ca.key"), "rb") as f:
        ca_key = serialization.load_pem_private_key(f.read(), None)
    now = datetime.datetime.now(datetime.timezone.utc)
    key = ec.generate_private_key(ec.SECP256R1())
    cert = (
        x509.CertificateBuilder()
        .subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "sessionserver.it.test")]))
        .issuer_name(ca_cert.subject)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(days=1))
        .not_valid_after(now + datetime.timedelta(days=30))
        .add_extension(
            x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address(YGG_IP)), x509.DNSName("sessionserver.it.test")]),
            critical=False,
        )
        .add_extension(x509.AuthorityKeyIdentifier.from_issuer_public_key(ca_key.public_key()), critical=False)
        .add_extension(x509.SubjectKeyIdentifier.from_public_key(key.public_key()), critical=False)
        .sign(ca_key, hashes.SHA256())
    )
    with open(os.path.join(state, "ygg.key"), "wb") as f:
        f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    with open(os.path.join(state, "ygg.pem"), "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.PEM))


def leaves(state, target):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    with open(os.path.join(state, "ca.pem"), "rb") as f:
        ca_cert = x509.load_pem_x509_certificate(f.read())
    with open(os.path.join(state, "ca.key"), "rb") as f:
        ca_key = serialization.load_pem_private_key(f.read(), None)
    t = datetime.datetime.fromtimestamp(target, datetime.timezone.utc)
    hour = datetime.timedelta(hours=1)
    # right: valid only around the target time; wrong: expired an hour before it.
    for which, host, nb, na in [("right", "tls-right.it.test", t - hour, t + hour), ("wrong", "tls-wrong.it.test", t - 3 * hour, t - hour)]:
        key = ec.generate_private_key(ec.SECP256R1())
        cert = (
            x509.CertificateBuilder()
            .subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, host)]))
            .issuer_name(ca_cert.subject)
            .public_key(key.public_key())
            .serial_number(x509.random_serial_number())
            .not_valid_before(nb)
            .not_valid_after(na)
            .add_extension(x509.SubjectAlternativeName([x509.DNSName(host)]), critical=False)
            .sign(ca_key, hashes.SHA256())
        )
        with open(os.path.join(state, f"{which}.pem"), "wb") as f:
            f.write(cert.public_bytes(serialization.Encoding.PEM))
        with open(os.path.join(state, f"{which}.key"), "wb") as f:
            f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))


if __name__ == "__main__":
    cmd, state = sys.argv[1], sys.argv[2]
    os.makedirs(state, exist_ok=True)
    {"serve": lambda: serve(state), "ca": lambda: ca(state), "leaves": lambda: leaves(state, float(sys.argv[3]))}[cmd]()
